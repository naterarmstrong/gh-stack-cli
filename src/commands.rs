use crate::ctx::{Ctx, Review};
use crate::git;
use crate::github::{MutationBatch, Pr, PrQuery, RemoteStack, ReviewPr};
use crate::history;
use crate::journal;
use crate::loc;
use crate::picker;
use crate::restack;
use crate::state::{BranchRef, PrRef, Stack};
use crate::ui;
use crate::{errln, outln};
use anyhow::{Result, anyhow, bail};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

// ───────────────────────────── log ─────────────────────────────

fn checks_badge(pr: &Pr) -> String {
    match pr.checks().as_deref() {
        Some("SUCCESS") => ui::green("✓ checks"),
        Some("FAILURE" | "ERROR") => ui::red("✗ checks"),
        Some("PENDING" | "EXPECTED") => ui::yellow("● checks"),
        _ => String::new(),
    }
}

fn pr_badges(pr: &Pr) -> Vec<String> {
    let mut out = vec![];
    match pr.state.as_str() {
        "MERGED" => out.push(ui::magenta("merged")),
        "CLOSED" => out.push(ui::red("closed")),
        _ => {
            if pr.is_draft {
                out.push(ui::dim("draft"));
            }
            let c = checks_badge(pr);
            if !c.is_empty() {
                out.push(c);
            }
            match pr.review_decision.as_deref() {
                Some("APPROVED") => out.push(ui::green("approved")),
                Some("CHANGES_REQUESTED") => out.push(ui::red("changes requested")),
                Some("REVIEW_REQUIRED") => out.push(ui::dim("needs review")),
                _ => {}
            }
            if pr.merge_queue_entry.is_some() {
                out.push(ui::magenta("queued"));
            } else if pr.auto_merge_request.is_some() {
                out.push(ui::cyan("auto-merge"));
            }
        }
    }
    out
}

/// Local-only status flags: is the branch restacked and pushed?
fn local_badges(ctx: &Ctx, stack: &Stack, idx: usize) -> Vec<String> {
    let b = &stack.branches[idx];
    let Some(c) = ctx.refs.heads.get(&b.branch) else { return vec![ui::red("missing locally")] };
    let mut out = vec![];
    if ctx.needs_rebase(&b.branch) {
        out.push(ui::red("needs rebase"));
    }
    let parent = stack.parent_of(idx);
    let parent_tip = if parent == stack.trunk.branch {
        ctx.refs.remote.get(parent).or(ctx.refs.heads.get(parent).map(|c| &c.sha))
    } else {
        ctx.refs.heads.get(parent).map(|c| &c.sha)
    };
    if let Some(p) = parent_tip {
        if c.parents.first() != Some(p) && c.sha != *p && !ctx.needs_rebase(&b.branch) {
            // Only off the happy path: read the branch's own commits (one git call).
            let own = git::own_chain(&c.sha, &below_heads(ctx, stack, idx)).unwrap_or_default();
            if own.len() > 1 {
                out.push(ui::dim(&format!("{} commits", own.len())));
            }
            // Several commits still sit on the parent when the oldest one does.
            if own.first().and_then(|(_, ps)| ps.first()) != Some(p) {
                out.push(if parent == stack.trunk.branch {
                    let behind = git::ahead_behind(&c.sha, p).map(|(_, n)| format!("{n} ")).unwrap_or_default();
                    ui::dim(&format!("{behind}behind {}", trunk_label(ctx, parent)))
                } else {
                    ui::yellow("needs restack")
                });
            }
        }
    }
    match ctx.refs.remote.get(&b.branch) {
        None => out.push(ui::yellow("not pushed")),
        Some(r) if *r != c.sha => out.push(ui::yellow("needs push")),
        _ => {}
    }
    out
}

/// Commits that belong below branch `idx`: the trunk (local and remote) and
/// every lower branch's current and last-recorded head. What's left on the
/// branch is its own work.
fn below_heads(ctx: &Ctx, stack: &Stack, idx: usize) -> Vec<String> {
    let trunk = &stack.trunk.branch;
    let mut below: Vec<String> = [ctx.refs.remote.get(trunk), ctx.refs.heads.get(trunk).map(|c| &c.sha)]
        .into_iter()
        .flatten()
        .cloned()
        .collect();
    for lower in &stack.branches[..idx] {
        below.push(lower.head.clone());
        below.extend(ctx.refs.head(&lower.branch).map(str::to_string));
        below.extend(ctx.rebase_base(&lower.branch).map(str::to_string));
    }
    below.extend(ctx.rebase_base(&stack.branches[idx].branch).map(str::to_string));
    below
}

/// One branch line's text after the graph column: name, PR, badges, and (in
/// detail mode) the commit subject.
struct Cols {
    width: usize,
    /// Reserve a PR-number column (only when some branch in the group has a PR).
    pr: bool,
    detail: bool,
    sizes: Sizes,
}

/// The size column: src lines changed, then the whole diff (every kind) in
/// fainter colors, each part padded to the widest in its group.
struct Sizes {
    /// Per branch, [src, all] as (plain, colored).
    cells: HashMap<String, [(String, String); 2]>,
    widths: [usize; 2],
}

impl Sizes {
    fn new(diffs: impl Iterator<Item = (String, loc::Diff)>) -> Sizes {
        let cells: HashMap<String, [(String, String); 2]> =
            diffs.map(|(b, d)| (b, [loc::counts(&d.total.src), loc::faint_counts(&d.total.sum())])).collect();
        let width = |i: usize| cells.values().map(|c| c[i].0.chars().count()).max().unwrap_or(0);
        let widths = [width(0), width(1)];
        Sizes { cells, widths }
    }

    /// `branch`'s padded cell plus the gap after it (blank when it has no
    /// size), or nothing when no branch in the group has one.
    fn cell(&self, branch: &str) -> String {
        let cell = self.cells.get(branch);
        (0..2)
            .filter(|&i| self.widths[i] > 0)
            .map(|i| match cell {
                Some(c) => format!("{}{}  ", c[i].1, " ".repeat(self.widths[i] - c[i].0.chars().count())),
                None => " ".repeat(self.widths[i] + 2),
            })
            .collect()
    }
}

fn branch_line(ctx: &Ctx, stack: &Stack, idx: usize, prs: &HashMap<String, Pr>, cols: &Cols) -> String {
    let width = cols.width;
    let b = &stack.branches[idx];
    let here = ctx.info.current_branch.as_deref() == Some(&b.branch);
    let name = format!("{:width$}", b.branch);
    let name = if here {
        ui::bold(&ui::cyan(&name))
    } else if b.merged() {
        ui::dim(&name)
    } else {
        name
    };
    let pr = prs.get(&b.branch);
    let num = match pr.map(|p| p.number).or(b.pr_number()) {
        Some(n) => {
            let url = pr
                .map(|p| p.url.clone())
                .filter(|u| !u.is_empty())
                .unwrap_or_else(|| b.pull_request.as_ref().map(|p| p.url.clone()).unwrap_or_default());
            ui::link(&url, &format!("#{n:<6}"))
        }
        None if cols.pr => format!("{:7}", ""),
        None => String::new(),
    };
    let mut badges: Vec<String> = worktree_badge(ctx, &b.branch).into_iter().collect();
    badges.extend(author_badge(ctx, &b.branch));
    if b.merged() {
        badges.push(ui::magenta("merged"));
    } else {
        badges.extend(local_badges(ctx, stack, idx));
        if let Some(p) = pr {
            badges.extend(pr_badges(p));
        }
    }
    let num = if num.is_empty() { num } else { format!("{num} ") };
    let size = cols.sizes.cell(&b.branch);
    let mut line = format!("{name}  {num}{size}{}", badges.join(&ui::dim(" · ")));
    if cols.detail && !b.merged() {
        if let Some(c) = ctx.refs.heads.get(&b.branch) {
            line += &format!("  {}", ui::dim(&c.subject));
        }
    }
    line.trim_end().to_string()
}

/// Draws stacks Graphite-style: each stack sharing a trunk gets its own
/// column, and the columns fan back into the trunk on the last line.
///
/// ```text
/// ◯    feat-b
/// ◉    feat-a
/// │ ◯  fix-top
/// │ ◯  fix-bottom
/// ◯─┘  main
/// ```
fn render_stacks(ctx: &Ctx, sis: &[usize], prs: &HashMap<String, Pr>, detail: bool) {
    for row in graph_rows(ctx, sis, prs, detail) {
        outln!("{}", row.text);
    }
}

/// "by <name>" for a branch whose commit someone else authored. Nothing when
/// it's yours, or when gt doesn't know who you are.
fn author_badge(ctx: &Ctx, branch: &str) -> Option<String> {
    let c = ctx.refs.heads.get(branch)?;
    if ctx.info.me.is_empty() || c.author_email.is_empty() && c.author_name.is_empty() {
        return None;
    }
    let mine = [&c.author_email, &c.author_name].iter().any(|v| ctx.info.me.contains(&v.to_lowercase()));
    (!mine).then(|| ui::blue(&format!("by {}", c.author_name)))
}

/// Dim "in <worktree>" badge for a branch checked out in another worktree.
fn worktree_badge(ctx: &Ctx, branch: &str) -> Option<String> {
    let wt = ctx.other_worktree(branch)?;
    Some(ui::dim(&format!("in {}", wt.file_name().map(|n| n.to_string_lossy()).unwrap_or_default())))
}

struct Row {
    text: String,
    /// The branch on this line, unless it's merged or missing locally.
    branch: Option<String>,
    is_trunk: bool,
}

/// The graph as lines, bottom stack last, trunk at the bottom of each group.
/// Merged branches are only drawn while they still exist locally (gh-stack
/// keeps them in its state as history).
fn graph_rows(ctx: &Ctx, sis: &[usize], prs: &HashMap<String, Pr>, detail: bool) -> Vec<Row> {
    let cur = ctx.info.current_branch.as_deref();
    let shown = |b: &BranchRef| !b.merged() || ctx.refs.heads.contains_key(&b.branch);
    let mut rows = vec![];
    let mut groups: Vec<(&str, Vec<&Stack>)> = vec![];
    for &si in sis {
        let s = &ctx.store.file.stacks[si];
        match groups.iter_mut().find(|(t, _)| *t == s.trunk.branch) {
            Some((_, g)) => g.push(s),
            None => groups.push((&s.trunk.branch, vec![s])),
        }
    }
    for (n, (trunk, stacks)) in groups.iter().enumerate() {
        if n > 0 {
            rows.push(Row { text: String::new(), branch: None, is_trunk: false });
        }
        let cols = stacks.len();
        let branches = || stacks.iter().flat_map(|s| &s.branches).filter(|b| shown(b));
        // Src lines and the overall size, to keep the graph narrow; `gt loc` has the full split.
        let sizes = Sizes::new(
            stacks
                .iter()
                .flat_map(|s| (0..s.branches.len()).map(move |i| (*s, i)))
                .filter_map(|(s, i)| Some((s.branches[i].branch.clone(), branch_loc(ctx, s, i)?))),
        );
        let layout = Cols {
            width: branches().map(|b| b.branch.len()).max().unwrap_or(0),
            pr: branches().any(|b| prs.contains_key(&b.branch) || b.pr_number().is_some()),
            detail,
            sizes,
        };
        for (col, stack) in stacks.iter().enumerate() {
            let rails = ui::dim(&"│ ".repeat(col));
            let pad = "  ".repeat(cols - col - 1);
            for (idx, b) in stack.branches.iter().enumerate().rev().filter(|(_, b)| shown(b)) {
                let marker = if b.merged() {
                    ui::dim("◌")
                } else if cur == Some(&b.branch) {
                    ui::cyan("◉")
                } else {
                    "◯".to_string()
                };
                rows.push(Row {
                    text: format!("{rails}{marker} {pad} {}", branch_line(ctx, stack, idx, prs, &layout)),
                    branch: (!b.merged() && ctx.refs.heads.contains_key(&b.branch)).then(|| b.branch.clone()),
                    is_trunk: false,
                });
            }
        }
        let marker = if cur == Some(*trunk) { ui::cyan("◉") } else { "◯".to_string() };
        let fan = (1..cols).map(|c| if c == cols - 1 { "─┘" } else { "─┴" }).collect::<String>();
        let name = if cur == Some(*trunk) { ui::bold(&ui::cyan(trunk)) } else { ui::dim(trunk) };
        let badges: Vec<String> = worktree_badge(ctx, trunk)
            .into_iter()
            .chain(trunk_badge(ctx, trunk))
            .chain(parked_badge(ctx, trunk))
            .collect();
        let badges = if badges.is_empty() { String::new() } else { format!("  {}", badges.join(&ui::dim(" · "))) };
        rows.push(Row {
            text: format!("{marker}{}  {name}{badges}", ui::dim(&fan)),
            branch: ctx.refs.heads.contains_key(*trunk).then(|| trunk.to_string()),
            is_trunk: true,
        });
    }
    rows
}

/// Dim "parked: wt-one, here" for the worktrees `gt park` left on this trunk.
fn parked_badge(ctx: &Ctx, trunk: &str) -> Option<String> {
    let names: Vec<String> = ctx
        .parked
        .iter()
        .filter(|p| p.trunk == trunk)
        .map(|p| {
            if p.worktree == ctx.info.toplevel {
                "here".to_string()
            } else {
                p.worktree.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
            }
        })
        .collect();
    (!names.is_empty()).then(|| ui::dim(&format!("parked: {}", names.join(", "))))
}

/// `origin/main` when the remote trunk is known (what stacks rebase onto), else `main`.
fn trunk_label(ctx: &Ctx, trunk: &str) -> String {
    if ctx.refs.remote.contains_key(trunk) { format!("{}/{trunk}", ctx.remote) } else { trunk.to_string() }
}

/// How the local trunk compares with the remote one, as of the last fetch.
fn trunk_badge(ctx: &Ctx, trunk: &str) -> Option<String> {
    let r = ctx.refs.remote.get(trunk)?;
    let remote = format!("{}/{trunk}", ctx.remote);
    let status = match ctx.refs.head(trunk) {
        None => ui::dim(&format!("only on {}", ctx.remote)),
        Some(l) if l == r => ui::dim(&format!("= {remote}")),
        Some(l) => match git::ahead_behind(l, r) {
            Some((0, behind)) => ui::yellow(&format!("{behind} behind {remote}")),
            Some((ahead, 0)) => ui::yellow(&format!("{ahead} ahead of {remote}")),
            Some((ahead, behind)) => ui::red(&format!("{ahead} ahead, {behind} behind {remote}")),
            None => return None,
        },
    };
    Some(match git::last_fetch(&ctx.info.common_dir) {
        Some(t) => format!("{status} {}", ui::dim(&format!("(fetched {})", ui::ago(t)))),
        None => status,
    })
}

/// How a review branch compares with its PR head as of the last fetch. `gt
/// sync` (or rerunning `gt review`) moves it to the PR head.
fn review_badge(ctx: &Ctx, r: &Review) -> String {
    let local = ctx.refs.head(&r.branch).unwrap_or_default();
    let Some(tip) = ctx.review_tip(r) else {
        return ui::yellow(if r.fork_pr().is_some() { "PR head not fetched" } else { "gone from remote" });
    };
    if tip == local {
        return ui::green("up to date");
    }
    match git::ahead_behind(local, tip) {
        Some((0, n)) => ui::yellow(&format!("{n} new commit{} (gt sync)", if n == 1 { "" } else { "s" })),
        Some((n, 0)) => ui::yellow(&format!("{n} local commit{} (gt sync drops)", if n == 1 { "" } else { "s" })),
        Some(_) => ui::red("force-pushed (gt sync)"),
        None => ui::red("can't compare with PR head"),
    }
}

/// Branches pulled down by `gt review`, below the stacks.
fn render_reviews(ctx: &Ctx, prs: &HashMap<String, Pr>, detail: bool) {
    if ctx.reviews.is_empty() {
        return;
    }
    let cur = ctx.info.current_branch.as_deref();
    let width = ctx.reviews.iter().map(|r| r.branch.len()).max().unwrap_or(0);
    let sizes = Sizes::new(
        ctx.reviews.iter().filter_map(|r| Some((r.branch.clone(), review_loc(ctx, r, ctx.refs.head(&r.branch)?)?))),
    );
    let has_pr = ctx.reviews.iter().any(|r| r.pr.is_some());
    // From the remote URL, not ctx.gh(), which would look up a token.
    let repo_url = git::remote_urls(&ctx.remote)
        .iter()
        .find_map(|u| crate::github::parse_remote(u))
        .map(|(host, owner, repo)| format!("https://{host}/{owner}/{repo}"));
    let line = |r: &Review| {
        let here = cur == Some(r.branch.as_str());
        let marker = if here { ui::cyan("◉") } else { "◯".to_string() };
        let name = format!("{:width$}", r.branch);
        let name = if here { ui::bold(&ui::cyan(&name)) } else { name };
        let pr = prs.get(&r.branch);
        let num = match r.pr {
            Some(n) => {
                let url = pr
                    .map(|p| p.url.clone())
                    .filter(|u| !u.is_empty())
                    .or_else(|| Some(format!("{}/pull/{n}", repo_url.as_ref()?)));
                format!("{} ", ui::link(&url.unwrap_or_default(), &format!("#{n:<6}")))
            }
            None if has_pr => format!("{:8}", ""),
            None => String::new(),
        };
        let size = sizes.cell(&r.branch);
        let mut badges: Vec<String> = worktree_badge(ctx, &r.branch).into_iter().collect();
        badges.extend(author_badge(ctx, &r.branch));
        badges.push(review_badge(ctx, r));
        if let Some(p) = pr {
            badges.extend(pr_badges(p));
        }
        let mut line = format!("{marker}  {name}  {num}{size}{}", badges.join(&ui::dim(" · ")));
        if detail {
            if let Some(c) = ctx.refs.heads.get(&r.branch) {
                line += &format!("  {}", ui::dim(&c.subject));
            }
        }
        line.trim_end().to_string()
    };
    let base = |r: &Review| r.base.clone().or_else(|| Some(prs.get(&r.branch)?.base_ref_name.clone()));
    let (stacks, alone) = review_stacks(&ctx.reviews, base, &ctx.default_trunk());
    outln!("\n{}", ui::dim("Reviewing"));
    for (n, (members, below)) in stacks.iter().enumerate() {
        if n > 0 {
            outln!();
        }
        for r in members {
            outln!("{}", line(r));
        }
        let here = cur == Some(below.as_str());
        let name = if here { ui::bold(&ui::cyan(below)) } else { ui::dim(below) };
        outln!("{}  {name}", if here { ui::cyan("◉") } else { ui::dim("◯") });
    }
    if !alone.is_empty() {
        if !stacks.is_empty() {
            outln!();
        }
        for r in alone {
            outln!("{}", line(r));
        }
    }
}

/// Splits review branches into stacks and standalone branches. A review branch
/// is stacked when its base is another review branch, or anything but trunk.
/// Each stack is listed top first, followed by the branch it sits on.
fn review_stacks<'a>(
    reviews: &'a [Review],
    base: impl Fn(&Review) -> Option<String>,
    trunk: &str,
) -> (Vec<(Vec<&'a Review>, String)>, Vec<&'a Review>) {
    let bases: Vec<Option<String>> = reviews.iter().map(&base).collect();
    let parent =
        |i: usize| reviews.iter().position(|r| Some(&r.branch) == bases[i].as_ref() && r.branch != reviews[i].branch);
    let mut stacks = vec![];
    let mut alone = vec![];
    for i in 0..reviews.len() {
        if parent(i).is_some() {
            continue;
        }
        let has_child = (0..reviews.len()).any(|j| parent(j) == Some(i));
        let below = bases[i].clone();
        if !has_child && below.as_deref().is_none_or(|b| b == trunk) {
            alone.push(&reviews[i]);
            continue;
        }
        // Depth-first from the bottom, then reversed so the top comes first.
        let mut members = vec![];
        let mut todo = vec![i];
        let mut seen = HashSet::new();
        while let Some(k) = todo.pop() {
            if seen.insert(k) {
                members.push(&reviews[k]);
                todo.extend((0..reviews.len()).rev().filter(|&j| parent(j) == Some(k)));
            }
        }
        members.reverse();
        stacks.push((members, below.unwrap_or_else(|| trunk.to_string())));
    }
    // Bases that loop have no bottom to start from; list those branches on their own.
    let placed: HashSet<&str> =
        stacks.iter().flat_map(|(m, _)| m.iter()).chain(&alone).map(|r| r.branch.as_str()).collect();
    alone.extend(reviews.iter().filter(|r| !placed.contains(r.branch.as_str())));
    (stacks, alone)
}

/// The diff of a stacked branch's own commit, or nothing for merged or
/// missing branches (and when it can't be computed).
fn branch_loc(ctx: &Ctx, stack: &Stack, idx: usize) -> Option<loc::Diff> {
    let b = &stack.branches[idx];
    if b.merged() {
        return None;
    }
    let c = ctx.refs.heads.get(&b.branch)?;
    let parent = stack.parent_of(idx);
    let parent_tips = [ctx.refs.head(parent), ctx.refs.remote.get(parent).map(String::as_str)];
    if parent_tips.contains(&Some(c.sha.as_str())) {
        // No commit of its own yet.
        return Some(loc::Diff::empty(&c.sha));
    }
    match c.parents.first() {
        Some(p) if parent_tips.contains(&Some(p.as_str())) => loc::of_commit(&ctx.info.common_dir, &c.sha, None).ok(),
        // Off the happy path (several commits, or not restacked).
        _ => own_loc(ctx, &c.sha, &below_heads(ctx, stack, idx)),
    }
}

/// The diff of `tip`'s own commits, those not reachable from `below`, measured
/// from its best common ancestor with all of `below` so the size covers all of
/// its work but none of what's below it (including work since squash-merged,
/// and trunk merged into the branch).
fn own_loc(ctx: &Ctx, tip: &str, below: &[String]) -> Option<loc::Diff> {
    let own = git::own_commits(tip, below).ok()?;
    let base = match own.first() {
        None => return Some(loc::Diff::empty(tip)),
        Some(oldest) if oldest == tip => None,
        // On linear history this is the oldest own commit's parent; with a
        // merge from trunk, that parent is old trunk and would count everything since.
        Some(oldest) => Some(git::merge_base_of(tip, below).or_else(|| git::rev_parse(&format!("{oldest}^")))?),
    };
    loc::of_commit(&ctx.info.common_dir, tip, base.as_deref()).ok()
}

/// The diff of a branch pulled down by `gt review`: its own commits on top of
/// its PR's base branch (when that's here) and trunk, as GitHub sizes the PR.
fn review_loc(ctx: &Ctx, r: &Review, tip: &str) -> Option<loc::Diff> {
    let trunk = ctx.default_trunk();
    let base = r.base.as_deref().filter(|b| *b != trunk && *b != r.branch);
    let Some(base) = base else {
        return untracked_loc(ctx, &r.branch, tip).ok();
    };
    let mut below: Vec<String> = [ctx.remote_ref(&trunk), format!("refs/heads/{trunk}")]
        .iter()
        .chain([ctx.remote_ref(base), format!("refs/heads/{base}")].iter())
        .filter_map(|r| git::rev_parse(r))
        .collect();
    below.dedup();
    own_loc(ctx, tip, &below)
}

/// The diff of a branch no stack tracks: its own commits on top of trunk, local
/// or remote, so neither a stale local trunk nor several commits skew it.
fn untracked_loc(ctx: &Ctx, branch: &str, tip: &str) -> Result<loc::Diff> {
    let trunk = ctx.default_trunk();
    let below: Vec<String> =
        [ctx.remote_ref(&trunk), format!("refs/heads/{trunk}")].iter().filter_map(|r| git::rev_parse(r)).collect();
    if branch == trunk || below.is_empty() {
        return loc::of_commit(&ctx.info.common_dir, tip, None);
    }
    own_loc(ctx, tip, &below).ok_or_else(|| anyhow!("couldn't size {branch}'s own commits against {trunk}"))
}

pub fn loc_cmd(target: Option<String>, json: bool) -> Result<()> {
    let ctx = Ctx::new(false)?;
    let target = target.or_else(|| ctx.info.current_branch.clone()).unwrap_or_else(|| "HEAD".into());
    let (branch, diff) = match resolve_branch(&ctx, &target) {
        Ok(b) => {
            let diff = match ctx.store.file.find(&b) {
                Some(si) => {
                    let s = &ctx.store.file.stacks[si];
                    let idx = s.branches.iter().position(|x| x.branch == b).unwrap();
                    match branch_loc(&ctx, s, idx) {
                        Some(d) => d,
                        None => loc::of_commit(&ctx.info.common_dir, ctx.refs.head(&b).unwrap(), None)?,
                    }
                }
                None => {
                    let tip = ctx.refs.head(&b).unwrap();
                    match ctx.reviews.iter().find(|r| r.branch == b) {
                        Some(r) => review_loc(&ctx, r, tip)
                            .ok_or_else(|| anyhow!("couldn't size {b}'s own commits against its PR base"))?,
                        None => untracked_loc(&ctx, &b, tip)?,
                    }
                }
            };
            (Some(b), diff)
        }
        Err(e) => match git::rev_parse(&target) {
            Some(sha) => (None, loc::of_commit(&ctx.info.common_dir, &sha, None)?),
            None => return Err(e),
        },
    };
    if json {
        let mut v = serde_json::to_value(&diff)?;
        v["version"] = 1.into();
        v["branch"] = branch.into();
        outln!("{}", serde_json::to_string(&v)?);
        return Ok(());
    }
    let (_, total) = loc::summary(&diff.total);
    let name = branch.unwrap_or_else(|| ui::short(&diff.commit).to_string());
    outln!("{}  {}", ui::bold(&name), if total.is_empty() { ui::dim("no changes") } else { total });
    let width = diff.files.iter().map(|f| f.path.chars().count()).max().unwrap_or(0);
    for f in &diff.files {
        let (_, size) = loc::summary(&f.lines);
        let size = if f.binary { ui::dim("binary") } else { size };
        let path = format!("{:width$}", f.path);
        let path = if f.kind == loc::Kind::Src { path } else { ui::dim(&path) };
        let from = f.old_path.as_ref().map(|o| ui::dim(&format!("  (from {o})"))).unwrap_or_default();
        outln!("  {} {path}  {size}{from}", ui::dim(&f.status));
    }
    Ok(())
}

fn stacks_to_show(ctx: &Ctx, all: bool) -> Vec<usize> {
    match ctx.info.current_branch.as_deref().and_then(|c| ctx.store.file.find(c)) {
        Some(si) if !all => vec![si],
        _ => (0..ctx.store.file.stacks.len()).filter(|&i| !ctx.store.file.stacks[i].fully_merged()).collect(),
    }
}

fn fetch_prs(ctx: &Ctx, sis: &[usize], include_merged: bool) -> Result<(String, HashMap<String, Pr>)> {
    query_prs(ctx, sis.iter().flat_map(|&si| ctx.pr_queries(si, include_merged)).collect(), true)
}

/// Looks up PRs for (branch, query) pairs, 50 per GraphQL request. With
/// `strict`, a closed or merged PR found by branch name only counts if it
/// points at a commit the branch has (the name may have been reused).
fn query_prs(ctx: &Ctx, queries: Vec<(String, PrQuery)>, strict: bool) -> Result<(String, HashMap<String, Pr>)> {
    if queries.is_empty() {
        return Ok((String::new(), HashMap::new()));
    }
    let (names, qs): (Vec<_>, Vec<_>) = queries.into_iter().unzip();
    let mut repo_id = String::new();
    let mut results = vec![];
    for chunk in qs.chunks(50) {
        let (id, r) = ctx.gh()?.prs(chunk)?;
        repo_id = id;
        results.extend(r);
    }
    let mut map = HashMap::new();
    for ((name, q), pr) in names.into_iter().zip(qs.iter()).zip(results) {
        let Some(pr) = pr else { continue };
        // A head lookup can find an old PR from a reused branch name; only
        // trust a non-open one if it points at a commit we actually have.
        if strict && matches!(q, PrQuery::Head(_)) && pr.state != "OPEN" {
            let ours =
                ctx.refs.head(&name) == Some(&pr.head_ref_oid) || ctx.refs.remote.get(&name) == Some(&pr.head_ref_oid);
            if !ours {
                continue;
            }
        }
        map.insert(name, pr);
    }
    Ok((repo_id, map))
}

pub fn log(stack_only: bool, offline: bool) -> Result<()> {
    let ctx = Ctx::new(false)?;
    if let Some(p) = ctx.parked_here() {
        ui::info(&parked_note(&ctx, p));
    }
    let sis = stacks_to_show(&ctx, !stack_only);
    // Review branches belong to no stack, so only the full view shows them.
    let show_reviews =
        !stack_only || ctx.info.current_branch.as_deref().is_none_or(|c| ctx.store.file.find(c).is_none());
    if sis.is_empty() && (!show_reviews || ctx.reviews.is_empty()) {
        outln!("No stacks. Start one with `gt create <name> -m <message>`.");
        return Ok(());
    }
    let prs = if offline {
        HashMap::new()
    } else {
        let mut queries: Vec<(String, PrQuery)> = sis.iter().flat_map(|&si| ctx.pr_queries(si, false)).collect();
        if show_reviews {
            queries.extend(ctx.reviews.iter().filter_map(|r| Some((r.branch.clone(), PrQuery::Number(r.pr?)))));
        }
        match query_prs(&ctx, queries, true) {
            Ok((_, m)) => m,
            Err(e) => {
                ui::warn(&format!("couldn't load PR status: {e:#}"));
                HashMap::new()
            }
        }
    };
    // Keep each review branch's recorded base current, so `gt ls` can still
    // group them into stacks offline (and after a PR is retargeted).
    for r in &ctx.reviews {
        if let Some(p) = prs.get(&r.branch).filter(|p| r.base.as_deref() != Some(p.base_ref_name.as_str())) {
            let _ = git::run(&["config", &review_base_key(&r.branch), &p.base_ref_name]);
        }
    }
    render_stacks(&ctx, &sis, &prs, !offline);
    if show_reviews {
        render_reviews(&ctx, &prs, !offline);
    }
    Ok(())
}

// ───────────────────────────── navigation ─────────────────────────────

fn checkout(ctx: &Ctx, branch: &str) -> Result<()> {
    if ctx.info.current_branch.as_deref() == Some(branch) {
        ui::info(&format!("already on {}", ui::bold(branch)));
        return Ok(());
    }
    if let Some(wt) = ctx.other_worktree(branch) {
        bail!("{branch} is checked out in {}", wt.display());
    }
    let out = git::run_raw(None, &["checkout", "--quiet", branch], None, &[])?;
    if !out.ok {
        bail!("{}", out.stderr.trim());
    }
    git::clear_parked(&ctx.info.git_dir);
    ctx.ensure_upstreams([branch]);
    ui::ok(&format!("checked out {}", ui::bold(branch)));
    Ok(())
}

pub enum Nav {
    Up(usize),
    Down(usize),
    Top,
    Bottom,
    Trunk,
}

pub fn nav(dir: Nav) -> Result<()> {
    let ctx = Ctx::new(false)?;
    let cur = ctx.current()?.to_string();
    if ctx.store.file.find(&cur).is_none() && ctx.reviews.iter().any(|r| r.branch == cur) {
        return nav_review(&ctx, &cur, dir);
    }
    let si = ctx.current_stack()?;
    let stack = &ctx.store.file.stacks[si];
    let active: Vec<usize> = stack.active().map(|(i, _)| i).collect();
    if active.is_empty() {
        bail!("every branch in this stack is merged");
    }
    // Position among active branches; a merged current branch sits just below the next active one.
    let idx = stack.index_of(&cur).unwrap();
    let pos = active.iter().position(|&i| i >= idx).unwrap_or(active.len());
    let on_active = active.get(pos) == Some(&idx);
    let target = match dir {
        Nav::Top => Some(*active.last().unwrap()),
        Nav::Bottom => Some(active[0]),
        Nav::Trunk => None,
        Nav::Up(n) => {
            let t = if on_active { pos + n } else { pos + n - 1 };
            Some(active[t.min(active.len() - 1)])
        }
        Nav::Down(n) => pos.checked_sub(n).map(|p| active[p]),
    };
    match target {
        Some(i) => checkout(&ctx, &stack.branches[i].branch),
        None => checkout(&ctx, &stack.trunk.branch.clone()),
    }
}

/// `gt up`/`down`/`top`/`bottom`/`trunk` through a review stack, which is
/// built from each review branch's PR base (as `gt ls` draws it). Going up
/// where the stack forks names the branches to choose from.
fn nav_review(ctx: &Ctx, cur: &str, dir: Nav) -> Result<()> {
    let trunk = ctx.default_trunk();
    let (stacks, _) = review_stacks(&ctx.reviews, |r| r.base.clone(), &trunk);
    let Some((members, below)) = stacks.iter().find(|(m, _)| m.iter().any(|r| r.branch == cur)) else {
        bail!("{cur} is a review branch with no stack above or below it");
    };
    let base_of = |b: &str| members.iter().find(|r| r.branch == b).and_then(|r| r.base.clone());
    let children = |b: &str| -> Vec<String> {
        // Members are listed top first; children in bottom-up order read naturally.
        members.iter().rev().filter(|r| r.base.as_deref() == Some(b)).map(|r| r.branch.clone()).collect()
    };
    let in_stack = |b: &str| members.iter().any(|r| r.branch == b);
    let up = |b: &str| -> Result<Option<String>> {
        match children(b).as_slice() {
            [] => Ok(None),
            [one] => Ok(Some(one.clone())),
            many => bail!("the review stack forks above {b}: {}; use `gt co <branch>`", many.join(", ")),
        }
    };
    let mut at = cur.to_string();
    match dir {
        Nav::Trunk => return checkout(ctx, below),
        Nav::Up(n) => {
            for _ in 0..n {
                match up(&at)? {
                    Some(next) => at = next,
                    None => break,
                }
            }
        }
        Nav::Top => {
            while let Some(next) = up(&at)? {
                at = next;
            }
        }
        Nav::Down(n) => {
            for _ in 0..n {
                match base_of(&at) {
                    Some(b) if in_stack(&b) => at = b,
                    _ => return checkout(ctx, below),
                }
            }
        }
        Nav::Bottom => {
            while let Some(b) = base_of(&at).filter(|b| in_stack(b)) {
                at = b;
            }
        }
    }
    checkout(ctx, &at)
}

fn parse_pr(target: &str) -> Option<u64> {
    let t = target.trim_start_matches('#');
    t.parse().ok().or_else(|| t.split("/pull/").nth(1)?.split(['/', '#', '?']).next()?.parse().ok())
}

pub fn checkout_cmd(target: Option<String>) -> Result<()> {
    let ctx = Ctx::new(false)?;
    let branch = match target {
        Some(t) if t == "-" => previous_branch(&ctx)?,
        Some(t) => resolve_branch(&ctx, &t)?,
        None => {
            let sis = stacks_to_show(&ctx, true);
            pick_branch(&ctx, "checkout", &sis, |r| r.branch.as_ref().is_some_and(|b| ctx.other_worktree(b).is_none()))?
        }
    };
    checkout(&ctx, &branch)
}

/// The branch most recently switched away from, per HEAD's reflog, skipping
/// ones since deleted and the current branch, like `git checkout -` but past
/// branches that are gone.
fn previous_branch(ctx: &Ctx) -> Result<String> {
    let repo = git::open()?;
    let cur = ctx.info.current_branch.as_deref();
    history::reflog(&repo, "HEAD")
        .iter()
        .rev()
        .filter_map(|e| e.message.strip_prefix("checkout: moving from ")?.split_once(" to ").map(|(from, _)| from))
        .find(|b| Some(*b) != cur && ctx.refs.heads.contains_key(*b))
        .map(str::to_string)
        .ok_or_else(|| anyhow!("no previous branch to switch back to"))
}

/// Interactive branch picker over the `gt ls` graph, starting on the current branch.
/// `selectable` decides which lines can be picked.
fn pick_branch(ctx: &Ctx, prompt: &str, sis: &[usize], selectable: impl Fn(&Row) -> bool) -> Result<String> {
    let rows: Vec<picker::Item> = graph_rows(ctx, sis, &HashMap::new(), false)
        .into_iter()
        .map(|r| picker::Item { key: r.branch.clone().filter(|_| selectable(&r)), text: r.text })
        .collect();
    picker::pick(prompt, &rows, ctx.info.current_branch.as_deref())?.ok_or_else(|| anyhow!("cancelled"))
}

/// Resolves a branch name or PR number (`123`, `#123`, or a PR URL) to a tracked or local branch.
fn resolve_branch(ctx: &Ctx, t: &str) -> Result<String> {
    if ctx.refs.heads.contains_key(t) {
        return Ok(t.to_string());
    }
    if let Some((si, bi)) = parse_pr(t).and_then(|n| ctx.store.file.find_pr(n)) {
        let b = &ctx.store.file.stacks[si].branches[bi];
        if b.merged() {
            bail!("#{} ({}) is already merged", b.pr_number().unwrap(), b.branch);
        }
        return Ok(b.branch.clone());
    }
    bail!("no local branch or tracked PR matches {t} (use `gt get {t}` to pull it down)")
}

// ───────────────────────────── create / modify ─────────────────────────────

fn slug(msg: &str) -> String {
    let mut s = String::new();
    for ch in msg.lines().next().unwrap_or("").chars() {
        if ch.is_ascii_alphanumeric() {
            s.push(ch.to_ascii_lowercase());
        } else if !s.ends_with('_') && !s.is_empty() {
            s.push('_');
        }
        if s.len() >= 50 {
            break;
        }
    }
    s.trim_end_matches('_').to_string()
}

pub fn create(name: Option<String>, message: Option<String>, all: bool, base: Option<String>) -> Result<()> {
    let mut ctx = Ctx::new(true)?;
    // A parked worktree starts the branch on its trunk, from the commit it's parked on.
    let parked_trunk = base.is_none().then(|| ctx.parked_here().map(|p| p.trunk.clone())).flatten();
    let cur = match (&base, &parked_trunk) {
        (Some(b), _) => resolve_branch(&ctx, b)?,
        (None, Some(t)) => t.clone(),
        (None, None) => ctx.current()?.to_string(),
    };
    let start = if parked_trunk.is_some() { "HEAD".to_string() } else { cur.clone() };
    let name = match (name, &message) {
        (Some(n), _) => n,
        (None, Some(m)) if !slug(m).is_empty() => slug(m),
        _ => bail!("give a branch name or a message (-m)"),
    };
    if ctx.refs.heads.contains_key(&name) {
        bail!("branch {name} already exists");
    }

    // Where the new branch goes: right above the base (the current branch by default).
    let (si, insert_at) = match ctx.store.file.find(&cur) {
        Some(si) => (si, ctx.store.file.stacks[si].index_of(&cur).unwrap() + 1),
        None => {
            let is_trunk = parked_trunk.is_some()
                || cur == ctx.default_trunk()
                || ctx.store.file.stacks.iter().any(|s| s.trunk.branch == cur);
            let mut stack = Stack {
                trunk: BranchRef::new(&if is_trunk { cur.clone() } else { ctx.default_trunk() }),
                local: true,
                ..Default::default()
            };
            if !is_trunk {
                ui::info(&format!("tracking {} as the bottom of a new stack", ui::bold(&cur)));
                stack.branches.push(BranchRef { local: true, ..BranchRef::new(&cur) });
            }
            let at = stack.branches.len();
            ctx.store.file.stacks.push(stack);
            (ctx.store.file.stacks.len() - 1, at)
        }
    };

    if all {
        git::run(&["add", "-A"])?;
    }
    let staged = git::has_staged_changes()?;
    // A short alias makes a typo (`gt c loud` for `gt cloud`) create a branch;
    // in a terminal, check before making an empty one. Scripts still get it.
    if !staged
        && picker::confirm(&format!("Nothing is staged. Create {name} as an empty branch?")).is_ok_and(|yes| !yes)
    {
        bail!("nothing created");
    }
    git::run(&["checkout", "--quiet", "-b", &name, &start])?;
    git::clear_parked(&ctx.info.git_dir);
    if staged {
        let ok = match &message {
            Some(m) => git::run_interactive(None, &["commit", "--quiet", "-m", m])?,
            None => git::run_interactive(None, &["commit", "--quiet"])?,
        };
        if !ok {
            ui::warn("commit failed; the branch was created empty");
        }
    } else {
        ui::warn("nothing staged; created an empty branch (commit, then `gt modify`)");
    }

    // New branches stay local until submitted, unless one above them is already shared.
    let stack = &mut ctx.store.file.stacks[si];
    let local = stack.branches[insert_at..].iter().all(|b| b.local);
    stack.branches.insert(insert_at, BranchRef { local, ..BranchRef::new(&name) });
    ctx.reload()?;
    ui::ok(&format!("created {}", ui::bold(&name)));
    let clean = if insert_at + 1 < ctx.store.file.stacks[si].branches.len() {
        restack::run(&mut ctx, si, false)?
    } else {
        restack::record_heads(&mut ctx);
        true
    };
    ctx.save()?;
    exit_on_conflict(clean)
}

fn exit_on_conflict(clean: bool) -> Result<()> {
    if !clean {
        journal::exit(1);
    }
    Ok(())
}

pub fn modify(all: bool, message: Option<String>, new_commit: bool) -> Result<()> {
    let mut ctx = Ctx::new(true)?;
    let cur = ctx.current()?.to_string();
    let si = ctx.store.file.find(&cur);
    // What belongs below the branch, and whether it has a commit of its own yet:
    // a branch sitting exactly on its parent has none, so make one instead of amending.
    let (below, empty) = match si {
        Some(si) => {
            let stack = &ctx.store.file.stacks[si];
            let idx = stack.index_of(&cur).unwrap();
            let parent = stack.parent_of(idx).to_string();
            let head = ctx.refs.head(&cur).unwrap_or_default();
            let empty =
                ctx.refs.head(&parent) == Some(head) || ctx.refs.remote.get(&parent).map(String::as_str) == Some(head);
            (below_heads(&ctx, stack, idx), empty)
        }
        // Outside a stack there's no parent to compare with, so go by trunk: a branch
        // with nothing of its own on top of it has no commit yet.
        None => {
            let trunk = ctx.default_trunk();
            let trunks: Vec<String> =
                [ctx.remote_ref(&trunk), trunk].into_iter().filter(|t| git::rev_parse(t).is_some()).collect();
            let empty = trunks.iter().any(|t| git::is_ancestor("HEAD", t));
            (trunks, empty)
        }
    };
    // A branch that already has several commits grows by commits; one with a
    // single commit keeps it, amended, unless asked for another.
    let amend = !empty && !new_commit && git::own_commits("HEAD", &below)?.len() <= 1;

    if all {
        git::run(&["add", "-A"])?;
    }
    let mut args = vec!["commit", "--quiet"];
    if amend {
        args.push("--amend");
    }
    match &message {
        Some(m) => args.extend(["-m", m.as_str()]),
        None if amend => args.push("--no-edit"),
        None => {}
    }
    // A message alone still rewords an amend; a new commit needs something staged.
    if !empty && (message.is_none() || !amend) && !git::has_staged_changes()? {
        ui::info(if si.is_some() { "nothing staged; just restacking" } else { "nothing staged" });
    } else if !git::run_interactive(None, &args)? {
        bail!("git commit failed");
    }
    // Not stacked: nothing above it to restack.
    let Some(si) = si else { return Ok(()) };
    ctx.reload()?;
    let clean = restack::run(&mut ctx, si, false)?;
    ctx.save()?;
    exit_on_conflict(clean)
}

// ───────────────────────────── restack / continue ─────────────────────────────

pub fn restack_cmd(onto_trunk: bool) -> Result<()> {
    let mut ctx = Ctx::new(true)?;
    let si = ctx.current_stack()?;
    let plan = restack::plan(&ctx, si, onto_trunk, false)?;
    if plan.updates.is_empty() && plan.conflicts.is_empty() {
        ui::ok("stack is already restacked");
        return Ok(());
    }
    let clean = restack::run(&mut ctx, si, onto_trunk)?;
    ctx.save()?;
    exit_on_conflict(clean)
}

pub fn squash_cmd() -> Result<()> {
    let mut ctx = Ctx::new(true)?;
    let si = ctx.current_stack()?;
    let updates = restack::squash(&ctx, si)?;
    if updates.is_empty() {
        ui::ok("every branch already has one commit");
        return Ok(());
    }
    restack::apply(&mut ctx, &updates)?;
    ctx.save()
}

pub fn continue_cmd() -> Result<()> {
    let git_dir = git::repo_info(&git::open()?)?.git_dir;
    let note = restack::abort_file(&git_dir);
    // The branch the restack started from, to return to once the stack is done.
    let orig = std::fs::read_to_string(&note).ok().and_then(|s| s.lines().next().map(str::to_string));
    if git::rebase_in_progress(&git_dir) {
        let started = std::time::Instant::now();
        let status = std::process::Command::new(git::git_bin())
            .args(["rebase", "--continue"])
            .env("GIT_EDITOR", "true")
            .status()?;
        git::log_git(&["rebase", "--continue"], status.code().unwrap_or(-1), started, b"", None, None);
        let ok = status.success();
        if !ok {
            bail!("rebase still has conflicts; resolve, `git add`, and run `gt continue` again (or `gt abort`)");
        }
    }
    let _ = std::fs::remove_file(&note);
    let mut ctx = Ctx::new(true)?;
    let si = ctx.current_stack()?;
    let clean = restack::run(&mut ctx, si, false)?;
    ctx.save()?;
    let orig = orig.filter(|o| !o.is_empty());
    if !clean {
        // A further conflict noted the branch it was on; keep pointing at the first one.
        if let (Some(o), Ok(text)) = (&orig, std::fs::read_to_string(&note)) {
            let rest: Vec<&str> = text.lines().skip(1).collect();
            std::fs::write(&note, format!("{o}\n{}\n", rest.join("\n")))?;
        }
        journal::exit(1);
    }
    ui::ok("stack restacked");
    if let Some(o) = orig {
        if ctx.info.current_branch.as_deref() != Some(o.as_str()) && ctx.refs.heads.contains_key(&o) {
            if let Err(e) = checkout(&ctx, &o) {
                ui::warn(&format!("couldn't return to {o}: {e:#}"));
            }
        }
    }
    Ok(())
}

/// Gives up on a restack conflict: aborts the `git rebase`, marks the branch
/// as needing a rebase, and goes back to the branch you were on. Branches
/// below it that already restacked cleanly stay restacked.
pub fn abort_cmd() -> Result<()> {
    let git_dir = git::repo_info(&git::open()?)?.git_dir;
    let note = std::fs::read_to_string(restack::abort_file(&git_dir)).unwrap_or_default();
    let mut lines = note.lines();
    let (orig, branch, base, conflict) = (
        lines.next().unwrap_or(""),
        lines.next().unwrap_or(""),
        lines.next().filter(|l| !l.is_empty()),
        lines.next().filter(|l| !l.is_empty()),
    );
    if !git::rebase_in_progress(&git_dir) {
        let _ = std::fs::remove_file(restack::abort_file(&git_dir));
        bail!("no rebase in progress");
    }
    if !git::run_interactive(None, &["rebase", "--abort"])? {
        bail!("git rebase --abort failed");
    }
    let _ = std::fs::remove_file(restack::abort_file(&git_dir));
    let mut ctx = Ctx::new(false)?;
    let branch = if branch.is_empty() { ctx.info.current_branch.clone().unwrap_or_default() } else { branch.into() };
    if !branch.is_empty() {
        // Noting the branch it conflicted with keeps a later sync quiet about the same conflict.
        ctx.mark_needs_rebase(&branch, base, conflict)?;
        ui::ok(&format!("aborted restacking {}; marked it as needing a rebase", ui::bold(&branch)));
    }
    if !orig.is_empty() && ctx.info.current_branch.as_deref() != Some(orig) && ctx.refs.heads.contains_key(orig) {
        if let Err(e) = checkout(&ctx, orig) {
            ui::warn(&format!("couldn't return to {orig}: {e:#}"));
        }
    }
    Ok(())
}

// ───────────────────────────── track ─────────────────────────────

pub fn track(branches: Vec<String>, trunk: Option<String>) -> Result<()> {
    let mut ctx = Ctx::new(true)?;
    let trunk = trunk.unwrap_or_else(|| ctx.default_trunk());
    let branches = if branches.is_empty() { vec![ctx.current()?.to_string()] } else { branches };
    for b in &branches {
        if !ctx.refs.heads.contains_key(b) {
            bail!("no local branch {b}");
        }
        if *b == trunk {
            bail!("{b} is the trunk");
        }
        if ctx.store.file.find(b).is_some() {
            bail!("{b} is already in a stack");
        }
    }
    ctx.store.file.stacks.push(Stack {
        trunk: BranchRef::new(&trunk),
        branches: branches.iter().map(|b| BranchRef { local: true, ..BranchRef::new(b) }).collect(),
        local: true,
        ..Default::default()
    });
    ctx.reload()?;
    restack::record_heads(&mut ctx);
    ctx.save()?;
    ui::ok(&format!("tracking {} on {trunk}", branches.join(" ← ")));
    Ok(())
}

/// Deletes `target` and every branch above it in its stack, locally only:
/// remote branches, PRs and the GitHub stack are left alone.
pub fn delete_upstack(target: Option<String>, force: bool) -> Result<()> {
    let mut ctx = Ctx::new(true)?;
    let from = match target {
        Some(t) => resolve_branch(&ctx, &t)?,
        None => {
            let sis = stacks_to_show(&ctx, true);
            pick_branch(&ctx, "delete from (and everything above)", &sis, |r| r.branch.is_some() && !r.is_trunk)?
        }
    };
    let si = ctx.store.file.find(&from).ok_or_else(|| anyhow!("{from} is not part of a stack"))?;
    let stack = ctx.store.file.stacks[si].clone();
    let idx = stack.index_of(&from).unwrap();
    let doomed = &stack.branches[idx..];

    let busy: Vec<String> = doomed
        .iter()
        .filter_map(|b| ctx.other_worktree(&b.branch).map(|wt| format!("{} ({})", b.branch, wt.display())))
        .collect();
    if !busy.is_empty() {
        bail!("can't delete branches checked out in other worktrees: {}", busy.join(", "));
    }

    let local: Vec<(String, String)> =
        doomed.iter().filter_map(|b| ctx.refs.head(&b.branch).map(|h| (b.branch.clone(), h.to_string()))).collect();
    errln!("Deleting {} local branch(es); remote branches and PRs stay as they are:", local.len());
    for (b, h) in local.iter().rev() {
        let note = match ctx.refs.remote.get(b) {
            None => ui::yellow("  never pushed"),
            Some(r) if r != h => ui::yellow("  has unpushed changes"),
            _ => String::new(),
        };
        errln!("  {} {}{note}", ui::bold(b), ui::dim(ui::short(h)));
    }
    if !force && !picker::confirm("Delete them?")? {
        bail!("aborted; nothing deleted");
    }

    // Step off the doomed branches first, onto whatever they were stacked on.
    if ctx.info.current_branch.as_deref().is_some_and(|c| doomed.iter().any(|b| b.branch == c)) {
        let dest = stack.parent_of(idx).to_string();
        let free = ctx.refs.heads.contains_key(&dest) && ctx.other_worktree(&dest).is_none();
        let (args, label) = if free {
            (vec!["checkout".to_string(), "--quiet".into(), dest.clone()], dest.clone())
        } else {
            let tip = if dest == stack.trunk.branch {
                ctx.trunk_tip(&dest)?
            } else {
                ctx.refs.head(&dest).unwrap_or_default().to_string()
            };
            (
                vec!["checkout".to_string(), "--quiet".into(), "--detach".into(), tip.clone()],
                format!("{dest} (detached at {})", ui::short(&tip)),
            )
        };
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = git::run_raw(None, &args, None, &[])?;
        if !out.ok {
            bail!("couldn't move off {from}; nothing deleted: {}", out.stderr.trim());
        }
        ui::info(&format!("moved to {}", ui::bold(&label)));
    }

    for (b, h) in local.iter().rev() {
        git::run(&["branch", "--quiet", "-D", b])?;
        ui::ok(&format!("deleted {} {}", ui::bold(b), ui::dim(&format!("(was {})", ui::short(h)))));
    }
    ctx.store.file.stacks[si].branches.truncate(idx);
    if ctx.store.file.stacks[si].branches.is_empty() {
        ctx.store.file.stacks.remove(si);
    }
    ctx.save()
}

/// Which record a forgotten stack lives in.
enum Forget {
    /// One of your stacks in `.git/gh-stack` and `.git/gt-stack`.
    Own(usize),
    /// A review stack recorded in `.git/gh-stack` by `gt review` or `gt cloud`.
    Review(usize),
    /// Review branches with no recorded stack, grouped by their PR bases.
    Loose,
}

/// The stack holding `t` (a branch name, or a PR number or URL), and its branches bottom first.
fn stack_to_forget(ctx: &Ctx, t: &str) -> Result<(Forget, Vec<String>)> {
    let names = |s: &Stack| s.branches.iter().map(|b| b.branch.clone()).collect::<Vec<_>>();
    let pr = parse_pr(t);
    let holds = |s: &Stack| s.branches.iter().any(|b| b.branch == t || (pr.is_some() && b.pr_number() == pr));
    if let Some(si) = ctx.store.file.stacks.iter().position(holds) {
        return Ok((Forget::Own(si), names(&ctx.store.file.stacks[si])));
    }
    if let Some(ri) = ctx.store.reviews.iter().position(holds) {
        return Ok((Forget::Review(ri), names(&ctx.store.reviews[ri])));
    }
    let r = ctx
        .reviews
        .iter()
        .find(|r| r.branch == t || (pr.is_some() && r.pr == pr))
        .ok_or_else(|| anyhow!("{t} is not part of a stack gt tracks"))?;
    let (stacks, _) = review_stacks(&ctx.reviews, |r| r.base.clone(), &ctx.default_trunk());
    let chain = stacks
        .into_iter()
        .find(|(members, _)| members.iter().any(|m| m.branch == r.branch))
        .map(|(members, _)| members.iter().rev().map(|m| m.branch.clone()).collect())
        .unwrap_or_else(|| vec![r.branch.clone()]);
    Ok((Forget::Loose, chain))
}

/// Forgets a whole stack locally: deletes its local branches (and their
/// `branch.<b>` config with them), any fork PR refs `gt review` fetched, and
/// its entry in `.git/gh-stack` and `.git/gt-stack`. Works on your own
/// stacks and on review stacks alike. Remote branches, PRs and the GitHub
/// stack are left alone.
pub fn forget(target: Option<String>, force: bool) -> Result<()> {
    let mut ctx = Ctx::new(true)?;
    let target = match target {
        Some(t) => t,
        None => match ctx.info.current_branch.clone() {
            Some(c) if ctx.store.file.find(&c).is_some() || ctx.reviews.iter().any(|r| r.branch == c) => c,
            _ => {
                let sis: Vec<usize> = (0..ctx.store.file.stacks.len()).collect();
                if sis.is_empty() {
                    bail!("no stacks to forget; name a review branch or PR to forget one of those");
                }
                pick_branch(&ctx, "forget the stack of", &sis, |r| r.branch.is_some() && !r.is_trunk)?
            }
        },
    };
    let (which, branches) = stack_to_forget(&ctx, &target)?;
    let trunk = match &which {
        Forget::Own(si) => ctx.store.file.stacks[*si].trunk.branch.clone(),
        Forget::Review(ri) => ctx.store.reviews[*ri].trunk.branch.clone(),
        Forget::Loose => ctx.default_trunk(),
    };

    let busy: Vec<String> =
        branches.iter().filter_map(|b| ctx.other_worktree(b).map(|wt| format!("{b} ({})", wt.display()))).collect();
    if !busy.is_empty() {
        bail!("can't forget a stack with branches checked out in other worktrees: {}", busy.join(", "));
    }

    let local: Vec<(String, String)> =
        branches.iter().filter_map(|b| ctx.refs.head(b).map(|h| (b.clone(), h.to_string()))).collect();
    let fork_refs: Vec<String> = ctx
        .reviews
        .iter()
        .filter(|r| r.fork_pr().is_some() && branches.contains(&r.branch))
        .map(|r| ctx.review_ref(r))
        .collect();
    errln!(
        "Forgetting the stack on {} ({} branch(es), {} local); remote branches and PRs stay as they are:",
        ui::bold(&trunk),
        branches.len(),
        local.len()
    );
    for b in branches.iter().rev() {
        let note = match (ctx.refs.head(b), ctx.refs.remote.get(b)) {
            (None, _) => ui::dim("  no local branch"),
            (Some(_), None) if matches!(which, Forget::Own(_)) => ui::yellow("  never pushed"),
            (Some(h), Some(r)) if r != h && matches!(which, Forget::Own(_)) => ui::yellow("  has unpushed changes"),
            _ => String::new(),
        };
        let sha = ctx.refs.head(b).map(|h| ui::dim(ui::short(h))).unwrap_or_default();
        errln!("  {} {sha}{note}", ui::bold(b));
    }
    if !force && !picker::confirm("Forget it?")? {
        bail!("aborted; nothing forgotten");
    }

    // Step off the stack first, onto its trunk.
    if ctx.info.current_branch.as_deref().is_some_and(|c| branches.iter().any(|b| b == c)) {
        let free = ctx.refs.heads.contains_key(&trunk) && ctx.other_worktree(&trunk).is_none();
        let (args, label) = if free {
            (vec!["checkout".to_string(), "--quiet".into(), trunk.clone()], trunk.clone())
        } else {
            let tip = ctx.trunk_tip(&trunk)?;
            (
                vec!["checkout".to_string(), "--quiet".into(), "--detach".into(), tip.clone()],
                format!("{trunk} (detached at {})", ui::short(&tip)),
            )
        };
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = git::run_raw(None, &args, None, &[])?;
        if !out.ok {
            bail!("couldn't move off {target}; nothing forgotten: {}", out.stderr.trim());
        }
        ui::info(&format!("moved to {}", ui::bold(&label)));
    }

    for (b, h) in local.iter().rev() {
        git::run(&["branch", "--quiet", "-D", b])?;
        ui::ok(&format!("deleted {} {}", ui::bold(b), ui::dim(&format!("(was {})", ui::short(h)))));
    }
    for r in &fork_refs {
        git::run(&["update-ref", "-d", r])?;
    }
    match which {
        Forget::Own(si) => {
            ctx.store.file.stacks.remove(si);
        }
        Forget::Review(ri) => {
            ctx.store.reviews.remove(ri);
        }
        Forget::Loose => {}
    }
    ctx.save()?;
    ui::ok(&format!("forgot the stack on {}", ui::bold(&trunk)));
    Ok(())
}

// ───────────────────────────── fetch / push helpers ─────────────────────────────

/// Fetches the given branches into remote-tracking refs in a single `git fetch`.
fn fetch(ctx: &Ctx, branches: &[String]) -> Result<()> {
    let specs: Vec<String> = branches.iter().map(|b| format!("+refs/heads/{b}:{}", ctx.remote_ref(b))).collect();
    let mut args = vec!["fetch", "--quiet", "--no-tags", ctx.remote.as_str()];
    args.extend(specs.iter().map(String::as_str));
    let out = git::run_raw(None, &args, None, &[])?;
    if !out.ok {
        bail!("git fetch failed: {}", out.stderr.trim());
    }
    Ok(())
}

/// Which of `branches` exist on the remote right now, from one `git ls-remote`.
fn remote_heads(ctx: &Ctx, branches: &[String]) -> Result<HashSet<String>> {
    let refs: Vec<String> = branches.iter().map(|b| format!("refs/heads/{b}")).collect();
    let mut args = vec!["ls-remote", "--heads", ctx.remote.as_str()];
    args.extend(refs.iter().map(String::as_str));
    let out = git::run(&args)?;
    Ok(out.lines().filter_map(|l| l.split_once("\trefs/heads/").map(|(_, b)| b.to_string())).collect())
}

/// The PR behind each review branch, by branch name. Empty offline, or when
/// GitHub can't be reached (which only warns).
fn review_prs(ctx: &Ctx, offline: bool) -> HashMap<String, Pr> {
    let queries: Vec<(String, PrQuery)> =
        ctx.reviews.iter().filter_map(|r| Some((r.branch.clone(), PrQuery::Number(r.pr?)))).collect();
    if offline || queries.is_empty() {
        return HashMap::new();
    }
    match query_prs(ctx, queries, false) {
        Ok((_, m)) => m,
        Err(e) => {
            ui::warn(&format!("couldn't check review PRs: {e:#}"));
            HashMap::new()
        }
    }
}

/// Refreshes what each review branch is compared against, never the branch
/// itself. A PR GitHub says is closed or merged is skipped, since its head
/// branch is usually deleted. One fetch, then one per branch if that fails;
/// failures only warn.
fn fetch_reviews(ctx: &Ctx, prs: &HashMap<String, Pr>) {
    let spec = |r: &Review| match r.fork_pr() {
        Some(n) => format!("+refs/pull/{n}/head:{}", ctx.review_ref(r)),
        None => format!("+refs/heads/{}:{}", r.branch, ctx.review_ref(r)),
    };
    let fetch = |specs: &[String]| {
        let mut args = vec!["fetch", "--quiet", "--no-tags", ctx.remote.as_str()];
        args.extend(specs.iter().map(String::as_str));
        git::run_raw(None, &args, None, &[]).map(|o| o.ok).unwrap_or(false)
    };
    let open: Vec<&Review> =
        ctx.reviews.iter().filter(|r| prs.get(&r.branch).is_none_or(|p| p.state == "OPEN")).collect();
    let specs: Vec<String> = open.iter().map(|r| spec(r)).collect();
    if specs.is_empty() || fetch(&specs) {
        return;
    }
    for (r, s) in open.iter().zip(&specs) {
        if !fetch(std::slice::from_ref(s)) {
            ui::warn(&format!("couldn't fetch the PR head of review branch {}", r.branch));
        }
    }
}

/// Moves each review branch to its PR head, whether the PR gained commits or
/// was force-pushed. Local commits on it are dropped (the reflog keeps them);
/// a checkout whose uncommitted changes are in the way is left alone, and so
/// is one checked out in another worktree. One whose PR merged is left for
/// `prune_reviews`.
fn update_reviews(ctx: &Ctx, prs: &HashMap<String, Pr>, held: &mut Vec<(String, PathBuf)>) {
    for r in ctx.reviews.iter().filter(|r| prs.get(&r.branch).is_none_or(|p| p.state != "MERGED")) {
        let (Some(local), Some(tip)) = (ctx.refs.head(&r.branch), ctx.review_tip(r)) else { continue };
        if local == tip {
            continue;
        }
        if let Some(wt) = ctx.other_worktree(&r.branch) {
            held.push((r.branch.clone(), wt.clone()));
            continue;
        }
        let forced = !git::is_ancestor(local, tip);
        if let Err(e) = ctx.set_branch(&r.branch, Some(local), tip, "gt sync: review branch to PR head") {
            ui::warn(&format!("couldn't update review branch {}: {e:#}", r.branch));
            continue;
        }
        let (old, new) = (ui::short(local), ui::short(tip));
        ui::ok(&if forced {
            format!("reset {} to the force-pushed PR head {new} (was {})", ui::bold(&r.branch), ui::dim(old))
        } else {
            format!("updated {} {} → {new}", ui::bold(&r.branch), ui::dim(old))
        });
    }
}

/// Force-pushes branches atomically, each leased against its last known remote
/// sha, and records each pushed commit as what the branch is synced with.
fn push(ctx: &mut Ctx, branches: &[String], no_verify: bool) -> Result<()> {
    if branches.is_empty() {
        return Ok(());
    }
    let mut args: Vec<String> = vec!["push".into(), "--quiet".into(), "--atomic".into()];
    if no_verify {
        args.push("--no-verify".into());
    }
    for b in branches {
        let expect = ctx.refs.remote.get(b).cloned().unwrap_or_default();
        args.push(format!("--force-with-lease=refs/heads/{b}:{expect}"));
    }
    args.push(ctx.remote.clone());
    args.extend(branches.iter().map(|b| format!("refs/heads/{b}:refs/heads/{b}")));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if !git::run_interactive(None, &args)? {
        bail!("git push failed");
    }
    for b in branches {
        if let Some(sha) = ctx.refs.head(b).map(str::to_string) {
            ctx.set_synced(b, &sha)?;
        }
    }
    ui::ok(&format!("pushed {}", branches.join(", ")));
    Ok(())
}

/// Whether `sha` carries the same patch as any of `others`, so a restack of a
/// commit matches it. A commit that isn't in this repo matches nothing. With
/// several commits of its own (`below` decides which), the patch is the
/// branch's whole change, so a restack of every commit matches.
fn same_patch_as_any(ctx: &Ctx, sha: &str, others: &[&str], below: &[String]) -> bool {
    let base_of = |s: &str| -> Option<String> {
        let own = git::own_chain(s, below).ok()?;
        own.first().and_then(|(_, ps)| ps.first().cloned()).filter(|_| own.len() > 1)
    };
    // One commit: its own diff, as every earlier run measured it.
    let Some(base) = base_of(sha) else {
        let all: Vec<(&str, Option<&str>)> =
            std::iter::once(sha).chain(others.iter().copied()).map(|s| (s, None)).collect();
        let ids = history::patch_ids_of(&ctx.info.common_dir, &all).unwrap_or_default();
        return ids.get(sha).is_some_and(|p| others.iter().any(|o| ids.get(*o) == Some(p)));
    };
    let mine = history::patch_ids_of(&ctx.info.common_dir, &[(sha, Some(&base))]).unwrap_or_default();
    let Some(p) = mine.get(sha) else { return false };
    others.iter().any(|o| {
        let theirs = base_of(o);
        history::patch_ids_of(&ctx.info.common_dir, &[(o, theirs.as_deref())]).is_ok_and(|ids| ids.get(*o) == Some(p))
    })
}

/// Branches whose remote-tracking ref holds a commit that gt never synced the
/// branch with and that was never on the local branch: someone else pushed it
/// and a fetch (sync's or any other) brought it in. The push lease is that
/// tracking ref, so it wouldn't stop a push from overwriting it.
fn moved_since_sync(ctx: &Ctx, branches: &[String]) -> Result<Vec<String>> {
    let repo = git::open()?;
    Ok(branches
        .iter()
        .filter(|b| {
            let (Some(remote), Some(synced)) = (ctx.refs.remote.get(*b), ctx.synced(b)) else { return false };
            remote != synced && !history::reflog(&repo, &format!("refs/heads/{b}")).iter().any(|e| e.sha == *remote)
        })
        .cloned()
        .collect())
}

/// Shared branches whose remote branch isn't the local one. Local-only
/// branches wait for `gt submit` to share them.
fn needs_push(ctx: &Ctx, si: usize) -> Vec<String> {
    ctx.store.file.stacks[si]
        .shared()
        .filter(|(_, b)| {
            ctx.refs.head(&b.branch).is_some()
                && ctx.refs.head(&b.branch) != ctx.refs.remote.get(&b.branch).map(String::as_str)
        })
        .map(|(_, b)| b.branch.clone())
        .collect()
}

/// Takes a remote branch that someone else pushed to (a bot fix, a teammate)
/// and folds it back into a single commit on the branch. A branch that
/// already has several commits takes the remote's commits as they are instead,
/// as long as they sit in a line on the commit its own commits sit on.
fn adopt_remote(ctx: &mut Ctx, branch: &str, parent_ref: &str, below: &[String]) -> Result<()> {
    let remote = ctx.refs.remote[branch].clone();
    let local = ctx.refs.heads.get(branch).cloned();
    if let Some(l) = &local {
        let own = git::own_chain(&l.sha, below)?;
        if let Some(base) = own.first().and_then(|(_, ps)| ps.first()).filter(|_| own.len() > 1) {
            let linear = git::is_ancestor(base, &remote)
                && git::own_chain(&remote, std::slice::from_ref(base))?.iter().all(|(_, ps)| ps.len() == 1);
            if linear {
                ctx.set_branch(branch, Some(&l.sha), &remote, "gt sync: pull remote")?;
                ctx.set_synced(branch, &remote)?;
                ui::ok(&format!("pulled remote changes into {}", ui::bold(branch)));
                return Ok(());
            }
        }
    }
    let base = match &local {
        Some(l) if l.parents.len() == 1 && git::is_ancestor(&l.sha, &remote) => l.parents[0].clone(),
        _ => {
            git::merge_base(&remote, parent_ref).ok_or_else(|| anyhow!("{branch}: no merge base with {parent_ref}"))?
        }
    };
    let remote_parent = git::rev_parse(&format!("{remote}^"));
    let new = if remote_parent.as_deref() == Some(base.as_str()) {
        remote.clone()
    } else {
        let meta_src = local.as_ref().map(|l| l.sha.clone()).unwrap_or_else(|| remote.clone());
        git::commit_tree(&git::tree_of(&remote)?, &base, &git::commit_meta(&meta_src)?)?
    };
    ctx.set_branch(branch, local.as_ref().map(|l| l.sha.as_str()), &new, "gt sync: pull remote")?;
    ctx.set_synced(branch, &remote)?;
    ui::ok(&format!("pulled remote changes into {}", ui::bold(branch)));
    Ok(())
}

// ───────────────────────────── sync ─────────────────────────────

pub struct SyncOpts {
    pub all: bool,
    pub no_prune: bool,
    pub prefer_remote: bool,
    pub offline: bool,
}

/// Stores PR numbers/ids from GitHub in the stack state and marks merged ones.
fn record_prs(ctx: &mut Ctx, sis: &[usize], prs: &HashMap<String, Pr>) {
    for &si in sis {
        for b in ctx.store.file.stacks[si].branches.iter_mut() {
            let Some(pr) = prs.get(&b.branch) else { continue };
            let r = b.pull_request.get_or_insert_with(PrRef::default);
            r.number = pr.number;
            r.id = pr.id.clone();
            r.url = pr.url.clone();
            if pr.state == "MERGED" && !r.merged {
                r.merged = true;
                ui::ok(&format!("{} merged (#{})", ui::bold(&b.branch), pr.number));
            } else if pr.state == "CLOSED" && !r.closed {
                r.closed = true;
                ui::warn(&format!(
                    "{}'s PR #{} was closed without merging; `gt delete {}` removes it locally",
                    b.branch, pr.number, b.branch
                ));
            } else if pr.state != "CLOSED" {
                r.closed = false;
            }
        }
    }
}

/// Drops the PR link of each unmerged branch whose PR GitHub no longer has (a
/// deleted PR comes back empty when asked for by number), so later syncs look
/// the branch up by name instead of asking for it forever.
fn unlink_missing_prs(ctx: &mut Ctx, sis: &[usize], prs: &HashMap<String, Pr>) {
    for &si in sis {
        let by_number: HashSet<String> = ctx
            .pr_queries(si, true)
            .into_iter()
            .filter(|(_, q)| matches!(q, PrQuery::Number(_)))
            .map(|(b, _)| b)
            .collect();
        for b in ctx.store.file.stacks[si].branches.iter_mut() {
            if b.merged() || !by_number.contains(&b.branch) || prs.contains_key(&b.branch) {
                continue;
            }
            if let Some(n) = b.pr_number() {
                ui::warn(&format!("{}'s PR #{n} no longer exists on GitHub; unlinked it", b.branch));
                b.pull_request = None;
            }
        }
    }
}

pub fn sync(opts: SyncOpts) -> Result<()> {
    let mut ctx = Ctx::new(true)?;
    let sis = stacks_to_show(&ctx, opts.all);
    if sis.is_empty() {
        if ctx.parked_here().is_some() {
            sync_parked(&mut ctx)?;
            if ctx.reviews.is_empty() {
                return Ok(());
            }
        } else if ctx.reviews.is_empty() {
            bail!("nothing to sync");
        }
        let review_prs = review_prs(&ctx, opts.offline);
        fetch_reviews(&ctx, &review_prs);
        ctx.reload()?;
        let mut held = vec![];
        update_reviews(&ctx, &review_prs, &mut held);
        ctx.reload()?;
        if !opts.no_prune {
            prune_reviews(&mut ctx, &review_prs)?;
        }
        refresh_review_stacks(&mut ctx, opts.offline)?;
        report_held(&held);
        return Ok(());
    }

    // PRs stacked on top elsewhere (another clone, the web UI) join first, so
    // the steps below fetch, pull and restack them like the rest.
    if !opts.offline {
        track_new_stack_members(&mut ctx, &sis)?;
    }

    // Merged branches are pruned from every stack, not just the ones being synced.
    let prune_sis: Vec<usize> = if opts.no_prune {
        vec![]
    } else {
        (0..ctx.store.file.stacks.len())
            .filter(|&si| ctx.store.file.stacks[si].branches.iter().any(|b| ctx.refs.heads.contains_key(&b.branch)))
            .collect()
    };
    let mut pr_sis = sis.clone();
    pr_sis.extend(prune_sis.iter().filter(|si| !sis.contains(si)));

    // 1. One GraphQL round trip for every PR: learn numbers and what merged.
    let prs = if opts.offline { HashMap::new() } else { fetch_prs(&ctx, &pr_sis, true)?.1 };
    if !opts.offline {
        unlink_missing_prs(&mut ctx, &pr_sis, &prs);
    }
    record_prs(&mut ctx, &pr_sis, &prs);

    // 2. One fetch for the trunks and every branch whose head still exists on the remote.
    let old_remote = ctx.refs.remote.clone();
    let mut to_fetch: Vec<String> = vec![];
    for &si in &sis {
        let s = &ctx.store.file.stacks[si];
        to_fetch.push(s.trunk.branch.clone());
        for (_, b) in s.active() {
            let on_remote = match prs.get(&b.branch) {
                Some(pr) => pr.state == "OPEN",
                None => old_remote.contains_key(&b.branch),
            };
            if on_remote {
                to_fetch.push(b.branch.clone());
            }
        }
    }
    to_fetch.extend(ctx.parked_here().map(|p| p.trunk.clone()));
    to_fetch.sort();
    to_fetch.dedup();
    if let Err(e) = fetch(&ctx, &to_fetch) {
        // One head gone from the remote (deleted, renamed) fails the whole
        // fetch, so ask which still exist and fetch those.
        let there = remote_heads(&ctx, &to_fetch)?;
        let (present, gone): (Vec<String>, Vec<String>) = to_fetch.into_iter().partition(|b| there.contains(b));
        if gone.is_empty() {
            return Err(e);
        }
        ui::warn(&format!(
            "{} {} gone from {}; fetching the rest",
            gone.join(", "),
            if gone.len() == 1 { "is" } else { "are" },
            ctx.remote
        ));
        fetch(&ctx, &present)?;
    }
    // Sync never moves a branch checked out in another worktree, so running it
    // in one checkout can't reach into another; each is listed at the end.
    let mut held: Vec<(String, PathBuf)> = vec![];
    let review_prs = review_prs(&ctx, opts.offline);
    fetch_reviews(&ctx, &review_prs);
    ctx.reload()?;
    update_reviews(&ctx, &review_prs, &mut held);
    ctx.reload()?;
    if !opts.no_prune {
        prune_reviews(&mut ctx, &review_prs)?;
    }
    refresh_review_stacks(&mut ctx, opts.offline)?;

    // 3. Delete local branches whose PRs merged, as long as the local head
    // holds nothing the PR never had. Done before restacking so a stack that
    // can't be restacked still gets cleaned up.
    prune(&mut ctx, &prune_sis, &prs, opts.offline)?;

    // 4. Pull in commits pushed to our branches from elsewhere (a bot fix, a
    // teammate, another machine). A branch takes the remote when its local
    // commit holds nothing the remote never had. The first test is what gt
    // last synced the branch with: if local is that commit, or a restack of
    // it, there are no local edits. Without that, GitHub's record of every
    // commit the PR's head has pointed at stands in for it.
    struct Pull {
        branch: String,
        parent_ref: String,
        /// Commits that belong below the branch.
        below: Vec<String>,
        local: Option<String>,
        pr: Option<u64>,
        /// Whether there's evidence the remote moved past what local came from.
        moved: bool,
        /// Whether local holds nothing the remote never had.
        stale: bool,
    }
    let repo = git::open()?;
    let mut pulls = vec![];
    for &si in &sis {
        let s = ctx.store.file.stacks[si].clone();
        for (idx, b) in s.active() {
            let Some(remote) = ctx.refs.remote.get(&b.branch).cloned() else { continue };
            let local = ctx.refs.head(&b.branch).map(str::to_string);
            if local.as_ref().is_some_and(|l| *l == remote || git::is_ancestor(&remote, l)) {
                ctx.set_synced(&b.branch, &remote)?;
                continue;
            }
            // The remote is where gt last left it, so anything local is unpushed work.
            let synced = ctx.synced(&b.branch).map(str::to_string);
            if synced.as_deref() == Some(remote.as_str()) {
                continue;
            }
            // Local held the remote commit before it was edited (a reset onto
            // the remote, then an amend), so it's built on it already.
            if local.is_some()
                && history::reflog(&repo, &format!("refs/heads/{}", b.branch)).iter().any(|e| e.sha == remote)
            {
                ctx.set_synced(&b.branch, &remote)?;
                continue;
            }
            let old_r = old_remote.get(&b.branch);
            let below = below_heads(&ctx, &s, idx);
            let stale = match &local {
                None => true,
                Some(l) => {
                    Some(l) == old_r
                        || git::is_ancestor(l, &remote)
                        || synced.as_deref().is_some_and(|s| s == l || same_patch_as_any(&ctx, l, &[s], &below))
                }
            };
            let parent = s.parent_of(idx);
            pulls.push(Pull {
                branch: b.branch.clone(),
                parent_ref: if parent == s.trunk.branch {
                    ctx.remote_ref(parent)
                } else {
                    format!("refs/heads/{parent}")
                },
                below,
                local,
                pr: prs.get(&b.branch).map(|p| p.number).or(b.pr_number()),
                moved: synced.is_some() || old_r != Some(&remote),
                stale,
            });
        }
    }
    let ask: Vec<u64> = pulls.iter().filter(|p| !p.stale).filter_map(|p| p.pr).collect();
    if !ask.is_empty() && !opts.offline {
        match ctx.gh().and_then(|gh| gh.past_heads(&ask)) {
            Ok(heads) => {
                for p in pulls.iter_mut().filter(|p| !p.stale) {
                    let (Some(l), Some(h)) = (&p.local, p.pr.and_then(|n| heads.get(&n))) else { continue };
                    let h: Vec<&str> = h.iter().map(String::as_str).collect();
                    // Local was once the PR's head, or is a restack of one: the remote has moved on from it.
                    if h.contains(&l.as_str()) || same_patch_as_any(&ctx, l, &h, &p.below) {
                        p.stale = true;
                        p.moved = true;
                    }
                }
            }
            Err(e) => ui::warn(&format!("couldn't read push history from GitHub: {e:#}")),
        }
    }
    let mut diverged = vec![];
    for p in pulls {
        if let Some(wt) = ctx.other_worktree(&p.branch).filter(|_| p.stale || p.moved) {
            held.push((p.branch, wt.clone()));
        } else if p.stale || (p.moved && opts.prefer_remote) {
            adopt_remote(&mut ctx, &p.branch, &p.parent_ref, &p.below)?;
        } else if p.moved {
            ui::warn(&format!("{} changed both locally and on {} — keeping local", p.branch, ctx.remote));
            diverged.push(p.branch);
        }
    }
    ctx.reload()?;

    // 5. Fast-forward local trunks, including one checked out in this worktree,
    // but only when they have no commits that aren't on the remote. Restacking
    // goes onto the remote trunk, so a trunk held in another worktree is fine.
    let mut trunks: Vec<String> = sis.iter().map(|&si| ctx.store.file.stacks[si].trunk.branch.clone()).collect();
    trunks.dedup();
    for trunk in trunks {
        let (Some(l), Some(r)) = (ctx.refs.head(&trunk), ctx.refs.remote.get(&trunk)) else { continue };
        if l == r || !git::is_ancestor(l, r) {
            continue;
        }
        if let Some(wt) = ctx.other_worktree(&trunk) {
            held.push((trunk, wt.clone()));
            continue;
        }
        let (l, r) = (l.to_string(), r.clone());
        match ctx.worktrees.get(&trunk) {
            None => ctx.set_branch(&trunk, Some(&l), &r, "gt sync: fast-forward trunk")?,
            Some(wt) => {
                let out = git::run_raw(Some(wt), &["merge", "--ff-only", "--quiet", &r], None, &[])?;
                if !out.ok {
                    ui::warn(&format!("couldn't fast-forward {trunk}: {}", out.stderr.trim()));
                    continue;
                }
            }
        }
        ui::ok(&format!("fast-forwarded {trunk} {} → {}", ui::dim(ui::short(&l)), ui::short(&r)));
    }
    advance_parked(&ctx);
    ctx.reload()?;

    // 6. Restack every stack onto its updated trunk. A branch that conflicts
    // is left where it is and marked as needing a rebase; the branches above
    // it are restacked onto it. A stack that can't be restacked at all (e.g.
    // multi-commit branches) is skipped, not fatal.
    let mut restacked = vec![];
    let mut skipped = vec![];
    for &si in &sis {
        if ctx.store.file.stacks[si].fully_merged() {
            continue;
        }
        let hold: Vec<String> = ctx.store.file.stacks[si]
            .branches
            .iter()
            .filter(|b| ctx.other_worktree(&b.branch).is_some())
            .map(|b| b.branch.clone())
            .collect();
        match restack::run_skipping(&mut ctx, si, true, &hold) {
            Ok((s, h)) => {
                restacked.push(si);
                skipped.extend(s);
                for b in h {
                    if !held.iter().any(|(x, _)| *x == b) {
                        let wt = ctx.other_worktree(&b).cloned().unwrap_or_default();
                        held.push((b, wt));
                    }
                }
            }
            Err(e) => {
                ui::warn(&format!("not restacking the stack on {}: {e:#}", ctx.store.file.stacks[si].trunk.branch))
            }
        }
    }

    if !opts.offline {
        share_local_prs(&mut ctx, &sis, &prs)?;
    }

    // Sync never pushes; `gt submit` does, once you've looked at the result.
    let unpushed: Vec<String> = restacked
        .iter()
        .flat_map(|&si| needs_push(&ctx, si))
        .filter(|b| ctx.refs.remote.contains_key(b) && !diverged.contains(b))
        .collect();

    restack::record_heads(&mut ctx);
    ctx.save()?;
    ctx.ensure_upstreams(ctx.all_branches().iter().map(String::as_str));
    let (done, live): (Vec<usize>, Vec<usize>) = sis.iter().partition(|&&si| ctx.store.file.stacks[si].fully_merged());
    for si in done {
        ui::ok(&format!("stack on {} is fully merged", ctx.store.file.stacks[si].trunk.branch));
    }
    render_stacks(&ctx, &live, &prs, true);
    // A stack whose PRs all merged or closed, with every branch deleted, has
    // nothing left to sync or show; dropping it keeps the state file from
    // growing forever.
    let before = ctx.store.file.stacks.len();
    let heads = &ctx.refs.heads;
    ctx.store.file.stacks.retain(|s| {
        s.branches.is_empty() || s.branches.iter().any(|b| !(b.merged() || b.closed()) || heads.contains_key(&b.branch))
    });
    if ctx.store.file.stacks.len() != before {
        ctx.save()?;
    }
    if !skipped.is_empty() {
        errln!(
            "\n{} need a rebase. To resolve one: `gt checkout <branch> && gt restack --trunk`.",
            skipped.iter().map(|b| ui::bold(b)).collect::<Vec<_>>().join(", ")
        );
    }
    if !unpushed.is_empty() {
        errln!(
            "\n{} changed locally and aren't pushed; `gt submit` pushes them.",
            unpushed.iter().map(|b| ui::bold(b)).collect::<Vec<_>>().join(", ")
        );
    }
    report_held(&held);
    // Submit won't push these until one side wins.
    if !diverged.is_empty() {
        errln!(
            "\n{} changed both locally and on {}; `gt sync --prefer-remote` takes theirs, `gt submit --prefer-local` overwrites them with yours.",
            diverged.iter().map(|b| ui::bold(b)).collect::<Vec<_>>().join(", "),
            ctx.remote
        );
    }
    Ok(())
}

/// Lists the branches sync left alone because another worktree has them checked out.
fn report_held(held: &[(String, PathBuf)]) {
    if held.is_empty() {
        return;
    }
    let lines: Vec<String> = held.iter().map(|(b, wt)| format!("    {} in {}", ui::bold(b), wt.display())).collect();
    errln!("\nLeft alone, checked out in another worktree; run `gt sync` there to update:\n{}", lines.join("\n"));
}

/// Tracks the open PRs GitHub's stack has above the highest one tracked
/// locally. PRs it has in between are left to `gt submit --relink`, and a run
/// stops at a PR another local stack already tracks.
fn track_new_stack_members(ctx: &mut Ctx, sis: &[usize]) -> Result<()> {
    let mut changed = false;
    for &si in sis {
        let s = ctx.store.file.stacks[si].clone();
        if s.number == 0 {
            continue;
        }
        let remote = match ctx.gh()?.get_stack(s.number) {
            Ok(Some(r)) => r,
            Ok(None) => continue,
            Err(e) => {
                ui::warn(&format!("couldn't read GitHub stack #{}: {e:#}", s.number));
                continue;
            }
        };
        let tracked = |p: &crate::github::RemoteStackPr| {
            s.branches.iter().any(|b| b.pr_number() == Some(p.number) || b.branch == p.head.ref_name)
        };
        let Some(top) = remote.pull_requests.iter().rposition(tracked) else { continue };
        let mut added = vec![];
        for p in &remote.pull_requests[top + 1..] {
            if p.merged_at.is_some() || !p.state.eq_ignore_ascii_case("open") {
                continue;
            }
            let head = &p.head.ref_name;
            if ctx.store.file.find(head).is_some() || ctx.store.file.find_pr(p.number).is_some() {
                ui::warn(&format!(
                    "#{} ({head}) is in GitHub stack #{} but another local stack tracks it; not adding it",
                    p.number, s.number
                ));
                break;
            }
            // A branch `gt review` pulled down stops being read-only.
            for key in [review_key(head), review_base_key(head)] {
                let _ = git::run_raw(None, &["config", "--unset", &key], None, &[]);
            }
            added.push(BranchRef {
                branch: head.clone(),
                pull_request: Some(PrRef { number: p.number, url: ctx.gh()?.pr_url(p.number), ..Default::default() }),
                ..Default::default()
            });
        }
        if added.is_empty() {
            continue;
        }
        ui::ok(&format!(
            "tracking {} from GitHub stack #{}",
            added.iter().map(|b| ui::bold(&b.branch)).collect::<Vec<_>>().join(", "),
            s.number
        ));
        ctx.store.file.stacks[si].branches.extend(added);
        changed = true;
    }
    if changed {
        ctx.reload()?;
    }
    Ok(())
}

/// Git config key holding the PR number whose stacking the user declined.
fn no_link_key(branch: &str) -> String {
    format!("branch.{branch}.gtNoLink")
}

/// Shares local-only branches that turn out to have a PR (opened by hand or by
/// another tool), lowest first, as long as each PR is based on the branch below
/// it. When GitHub doesn't stack the PR with the one below, asks whether to.
fn share_local_prs(ctx: &mut Ctx, sis: &[usize], prs: &HashMap<String, Pr>) -> Result<()> {
    for &si in sis {
        let stack = ctx.store.file.stacks[si].clone();
        // Only the lowest local branches can be shared: gh-stack can't skip one.
        for (idx, b) in stack.active().filter(|(_, b)| b.local) {
            let Some(pr) = prs.get(&b.branch).filter(|p| p.state == "OPEN") else { break };
            let (n, parent) = (pr.number, stack.parent_of(idx));
            if pr.base_ref_name != parent {
                ui::warn(&format!(
                    "{}'s PR #{n} is based on {}, but it's stacked on {parent} here; keeping it local-only",
                    b.branch, pr.base_ref_name
                ));
                break;
            }
            let share = |ctx: &mut Ctx| ctx.store.file.stacks[si].branches[idx].local = false;
            if parent == stack.trunk.branch {
                share(ctx);
                continue;
            }
            let Some(parent_pr) = stack.branches.iter().find(|x| x.branch == parent).and_then(BranchRef::pr_number)
            else {
                break;
            };
            match ctx.gh()?.stack_for_pr(n)? {
                Some(r) if r.pull_requests.iter().any(|p| p.number == parent_pr) => {
                    share(ctx);
                    continue;
                }
                Some(r) => {
                    ui::warn(&format!(
                        "{}'s PR #{n} is in GitHub stack #{} without #{parent_pr}; keeping it local-only",
                        b.branch, r.number
                    ));
                    break;
                }
                None => {}
            }
            if git::run(&["config", "--get", &no_link_key(&b.branch)]).ok() == Some(n.to_string()) {
                break;
            }
            let question = format!(
                "{} has PR #{n} on {parent}, but GitHub doesn't stack it with #{parent_pr}. Stack them on GitHub?",
                b.branch
            );
            match picker::confirm(&question) {
                Ok(true) => {
                    share(ctx);
                    if let Err(e) = link_stack(ctx, si, false) {
                        ctx.store.file.stacks[si].branches[idx].local = true;
                        ui::warn(&format!("couldn't stack #{n} on GitHub: {e:#}"));
                        break;
                    }
                    ui::ok(&format!("stacked #{n} on #{parent_pr} on GitHub"));
                }
                Ok(false) => {
                    git::run(&["config", &no_link_key(&b.branch), &n.to_string()])?;
                    ui::info(&format!("keeping {} local-only; `gt submit` from it stacks it", b.branch));
                    break;
                }
                Err(_) => {
                    ui::info(&format!(
                        "{} has PR #{n} on {parent}, not stacked with #{parent_pr} on GitHub; run `gt sync` in a \
                         terminal to stack them, or `gt submit` from {}",
                        b.branch, b.branch
                    ));
                    break;
                }
            }
        }
    }
    Ok(())
}

/// Deletes review branches whose PR merged. They're read-only copies, so
/// nothing local is lost, but one checked out in another worktree is kept.
fn prune_reviews(ctx: &mut Ctx, prs: &HashMap<String, Pr>) -> Result<()> {
    let trunk = ctx.default_trunk();
    for r in ctx.reviews.clone() {
        let Some(pr) = prs.get(&r.branch).filter(|p| p.state == "MERGED") else { continue };
        if let Some(wt) = ctx.other_worktree(&r.branch) {
            ui::info(&format!("{} merged; not deleting it, it's checked out in {}", r.branch, wt.display()));
            continue;
        }
        if ctx.info.current_branch.as_deref() == Some(r.branch.as_str()) && !leave_branch(ctx, &r.branch, None, &trunk)?
        {
            continue;
        }
        // Also drops its branch.<b> config: the review marks and the PR link.
        git::run(&["branch", "--quiet", "-D", &r.branch])?;
        if r.fork_pr().is_some() {
            let _ = git::run(&["update-ref", "-d", &ctx.review_ref(&r)]);
        }
        ui::ok(&format!("deleted review branch {} (#{} merged)", ui::bold(&r.branch), pr.number));
    }
    ctx.reload()
}

/// Whether `local` holds nothing `branch`'s remote never had: it's `remote` or
/// behind it, gt synced it (or a restack of what gt synced), or a fetch or
/// push once put it on the remote-tracking ref.
fn on_remote_once(
    ctx: &Ctx,
    repo: &gix::Repository,
    branch: &str,
    local: &str,
    remote: &str,
    below: &[String],
) -> bool {
    local == remote
        || git::is_ancestor(local, remote)
        || ctx.synced(branch).is_some_and(|s| s == local || same_patch_as_any(ctx, local, &[s], below))
        || history::reflog(repo, &ctx.remote_ref(branch)).iter().any(|e| e.sha == local)
}

fn prune(ctx: &mut Ctx, sis: &[usize], prs: &HashMap<String, Pr>, offline: bool) -> Result<()> {
    // Delete a merged branch when the local head holds nothing the PR's head
    // never had: the PR may have moved on (a bot fix, another checkout's
    // push) before it merged, and nothing here ever fetched that.
    struct Merged {
        si: usize,
        idx: usize,
        local: String,
        merged_head: String,
        pr: Option<u64>,
        below: Vec<String>,
        pushed: bool,
    }
    let repo = git::open()?;
    let mut merged = vec![];
    for &si in sis {
        let s = &ctx.store.file.stacks[si];
        for (idx, b) in s.branches.iter().enumerate().filter(|(_, b)| b.merged()) {
            let Some(local) = ctx.refs.head(&b.branch).map(str::to_string) else { continue };
            let merged_head = match prs.get(&b.branch).map(|p| &p.head_ref_oid).or(ctx.refs.remote.get(&b.branch)) {
                Some(h) => h.clone(),
                None => {
                    ui::warn(&format!("{} merged, but can't confirm what was merged (offline?); keeping it", b.branch));
                    continue;
                }
            };
            let below = below_heads(ctx, s, idx);
            let pushed = on_remote_once(ctx, &repo, &b.branch, &local, &merged_head, &below);
            let pr = prs.get(&b.branch).map(|p| p.number).or(b.pr_number());
            merged.push(Merged { si, idx, local, merged_head, pr, below, pushed });
        }
    }
    let ask: Vec<u64> = merged.iter().filter(|m| !m.pushed).filter_map(|m| m.pr).collect();
    if !ask.is_empty() && !offline {
        match ctx.gh().and_then(|gh| gh.past_heads(&ask)) {
            Ok(heads) => {
                for m in merged.iter_mut().filter(|m| !m.pushed) {
                    let Some(h) = m.pr.and_then(|n| heads.get(&n)) else { continue };
                    let h: Vec<&str> = h.iter().map(String::as_str).collect();
                    // Local was once the PR's head, or is a restack of one.
                    m.pushed = h.contains(&m.local.as_str()) || same_patch_as_any(ctx, &m.local, &h, &m.below);
                }
            }
            Err(e) => ui::warn(&format!("couldn't read push history from GitHub: {e:#}")),
        }
    }

    for m in merged {
        let s = ctx.store.file.stacks[m.si].clone();
        let b = &s.branches[m.idx];
        if !m.pushed {
            ui::warn(&format!(
                "{} merged at {}, but the local branch is at {} with changes the PR never had; keeping it",
                b.branch,
                ui::short(&m.merged_head),
                ui::short(&m.local)
            ));
            continue;
        }
        if let Some(wt) = ctx.other_worktree(&b.branch) {
            ui::info(&format!("{} merged; not deleting it, it's checked out in {}", b.branch, wt.display()));
            continue;
        }
        if ctx.info.current_branch.as_deref() == Some(&b.branch) && !leave_merged(ctx, &s, m.idx)? {
            continue;
        }
        git::run(&["branch", "--quiet", "-D", &b.branch])?;
        // The branch's reflog goes with it, so name a local head that never merged.
        if m.local == m.merged_head {
            ui::ok(&format!("deleted merged branch {}", b.branch));
        } else {
            ui::ok(&format!(
                "deleted merged branch {} {}",
                b.branch,
                ui::dim(&format!("(was {})", ui::short(&m.local)))
            ));
        }
    }
    ctx.reload()
}

// ───────────────────────────── park ─────────────────────────────

/// Leaves this worktree on its trunk's remote tip with no branch checked out,
/// so it holds no branch any other worktree or `gt sync` might want to move.
/// `gt sync` run here keeps it on the tip; `gt co`/`gt create` end it.
pub fn park(trunk: Option<String>) -> Result<()> {
    let mut ctx = Ctx::new(false)?;
    let trunk = trunk
        .or_else(|| ctx.parked_here().map(|p| p.trunk.clone()))
        .or_else(|| {
            let si = ctx.store.file.find(ctx.info.current_branch.as_deref()?)?;
            Some(ctx.store.file.stacks[si].trunk.branch.clone())
        })
        .unwrap_or_else(|| ctx.default_trunk());
    if git::rebase_in_progress(&ctx.info.git_dir) {
        bail!("a rebase is in progress; finish it with `gt continue` or back out with `gt abort` first");
    }
    if git::has_tracked_changes()? {
        bail!("this worktree has uncommitted changes; commit or stash them before parking");
    }
    if let Err(e) = fetch(&ctx, std::slice::from_ref(&trunk)) {
        ui::warn(&format!("{e:#}; parking on what was last fetched"));
    }
    ctx.reload()?;
    let tip = ctx.trunk_tip(&trunk)?;
    let left = ctx.info.current_branch.clone();
    let out = git::run_raw(None, &["checkout", "--quiet", "--detach", &tip], None, &[])?;
    if !out.ok {
        bail!("{}", out.stderr.trim());
    }
    git::write_parked(&ctx.info.git_dir, &trunk, &tip)?;
    ctx.reload()?;
    let p = ctx.parked_here().ok_or_else(|| anyhow!("internal: park mark not found"))?;
    ui::ok(&parked_note(&ctx, p));
    if let Some(b) = left {
        ui::info(&format!("left {}; `gt co -` goes back to it", ui::bold(&b)));
    }
    Ok(())
}

/// "parked on origin/main at 1a2b3c4d, no branch checked out".
fn parked_note(ctx: &Ctx, p: &git::Parked) -> String {
    let moved = if p.moved { " (HEAD has moved since)" } else { "" };
    format!("parked on {} at {}{moved}, no branch checked out", trunk_label(ctx, &p.trunk), ui::short(&p.sha))
}

/// `gt sync` in a parked worktree with no stacks or review branches to sync:
/// fetch its trunk and move HEAD to the new tip.
fn sync_parked(ctx: &mut Ctx) -> Result<()> {
    let Some(trunk) = ctx.parked_here().map(|p| p.trunk.clone()) else { return Ok(()) };
    fetch(ctx, &[trunk])?;
    ctx.reload()?;
    advance_parked(ctx);
    ctx.reload()
}

/// Moves this parked worktree's HEAD to its trunk's remote tip, carrying local
/// changes the way `git checkout` does. A HEAD that moved off where gt left it
/// (a commit made while parked) stays put, so nothing is orphaned.
fn advance_parked(ctx: &Ctx) {
    let Some(p) = ctx.parked_here() else { return };
    let Some(tip) = ctx.refs.remote.get(&p.trunk) else { return };
    if p.moved {
        ui::warn(&format!(
            "HEAD moved off where gt parked it on {}; leaving it (`gt create` keeps commits made since, `gt park` moves to the tip)",
            trunk_label(ctx, &p.trunk)
        ));
        return;
    }
    if *tip == p.sha {
        return;
    }
    let ok = git::run_raw(None, &["checkout", "--quiet", "--detach", tip], None, &[]);
    match ok {
        Ok(o) if o.ok => {
            if let Err(e) = git::write_parked(&ctx.info.git_dir, &p.trunk, tip) {
                ui::warn(&format!("couldn't update the park mark: {e:#}"));
            }
            ui::ok(&format!(
                "moved parked worktree to {} {} → {}",
                trunk_label(ctx, &p.trunk),
                ui::dim(ui::short(&p.sha)),
                ui::short(tip)
            ));
        }
        Ok(o) => ui::warn(&format!("couldn't move parked worktree (local changes in the way?): {}", o.stderr.trim())),
        Err(e) => ui::warn(&format!("couldn't move parked worktree: {e:#}")),
    }
}

/// Moves this worktree off a merged branch: to the next unmerged branch in the
/// stack, else the trunk, else (trunk checked out elsewhere) a detached remote trunk.
fn leave_merged(ctx: &mut Ctx, s: &Stack, idx: usize) -> Result<bool> {
    let next = s.branches[idx + 1..]
        .iter()
        .find(|x| !x.merged() && ctx.refs.heads.contains_key(&x.branch) && !ctx.worktrees.contains_key(&x.branch))
        .map(|x| x.branch.clone());
    leave_branch(ctx, &s.branches[idx].branch, next, &s.trunk.branch)
}

/// Checks out `next` if given, else `trunk`, else (trunk busy elsewhere) a detached remote trunk.
fn leave_branch(ctx: &mut Ctx, b: &str, next: Option<String>, trunk: &str) -> Result<bool> {
    let (args, dest): (Vec<String>, String) = match next {
        Some(n) => (vec!["checkout".into(), "--quiet".into(), n.clone()], n),
        None if !ctx.worktrees.contains_key(trunk) && ctx.refs.heads.contains_key(trunk) => {
            (vec!["checkout".into(), "--quiet".into(), trunk.to_string()], trunk.to_string())
        }
        None => {
            let tip = ctx.trunk_tip(trunk)?;
            (
                vec!["checkout".into(), "--quiet".into(), "--detach".into(), tip.clone()],
                format!("{} (detached)", ctx.remote_ref(trunk).trim_start_matches("refs/remotes/")),
            )
        }
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if !git::run_raw(None, &args, None, &[])?.ok {
        ui::info(&format!("{b} merged; couldn't switch away to delete it (local changes?)"));
        return Ok(false);
    }
    ui::info(&format!("moved to {}", ui::bold(&dest)));
    ctx.reload()?;
    Ok(true)
}

/// Deletes every local branch, stacked or not, whose PR merged with exactly
/// the commit the branch points at (or any commit, with `diverged`).
/// Remote branches are left alone.
pub fn clear_merged(force: bool, diverged: bool) -> Result<()> {
    let mut ctx = Ctx::new(true)?;
    let default_trunk = ctx.default_trunk();
    let mut trunks: std::collections::HashSet<String> =
        ctx.store.file.stacks.iter().map(|s| s.trunk.branch.clone()).collect();
    trunks.insert(default_trunk.clone());

    let all: Vec<usize> = (0..ctx.store.file.stacks.len()).collect();
    let mut queries: Vec<(String, PrQuery)> = all.iter().flat_map(|&si| ctx.pr_queries(si, true)).collect();
    let mut untracked: Vec<String> =
        ctx.refs.heads.keys().filter(|b| !trunks.contains(*b) && ctx.store.file.find(b).is_none()).cloned().collect();
    untracked.sort();
    queries.extend(untracked.iter().map(|b| (b.clone(), PrQuery::Head(b.clone()))));
    let n_checked = queries.iter().filter(|(b, _)| ctx.refs.heads.contains_key(b)).count();
    let prs = query_prs(&ctx, queries, !diverged)?.1;
    record_prs(&mut ctx, &all, &prs);

    // (branch, local head, PR number, note about local commits the PR didn't have)
    let mut doomed: Vec<(String, String, u64, Option<String>)> = vec![];
    let mut names: Vec<&String> = prs.keys().collect();
    names.sort();
    for name in names {
        let pr = &prs[name];
        let Some(local) = ctx.refs.head(name) else { continue };
        if pr.state != "MERGED" {
            continue;
        }
        let note = (pr.head_ref_oid != local).then(|| {
            let extra = git::rev_parse(&pr.head_ref_oid)
                .and_then(|m| git::own_commits(local, &[m]).ok())
                .map(|c| format!("{} local commit(s) not in the PR", c.len()))
                .unwrap_or_else(|| "unrelated to what merged".into());
            format!("local {} ≠ merged {}: {extra}", ui::short(local), ui::short(&pr.head_ref_oid))
        });
        if let (Some(n), false) = (&note, diverged) {
            ui::warn(&format!("{name}: #{} merged, but {n}; keeping it (--include-diverged deletes it)", pr.number));
            continue;
        }
        if let Some(wt) = ctx.other_worktree(name) {
            ui::info(&format!("{name}: #{} merged; skipping, it's checked out in {}", pr.number, wt.display()));
            continue;
        }
        doomed.push((name.clone(), local.to_string(), pr.number, note));
    }
    if doomed.is_empty() {
        ui::ok(&format!("no merged branches to delete ({n_checked} checked)"));
        restack::record_heads(&mut ctx);
        return ctx.save();
    }
    errln!("Deleting {} merged local branch(es); remote branches stay as they are:", doomed.len());
    for (b, h, n, note) in &doomed {
        let note = note.as_ref().map(|n| format!("  {}", ui::yellow(n))).unwrap_or_default();
        errln!("  {} {} {}{note}", ui::bold(b), ui::dim(ui::short(h)), ui::magenta(&format!("#{n} merged")));
    }
    if !force && !picker::confirm("Delete them?")? {
        restack::record_heads(&mut ctx);
        ctx.save()?;
        bail!("aborted; nothing deleted");
    }

    for (b, h, _, _) in &doomed {
        if ctx.info.current_branch.as_deref() == Some(b) {
            let moved = match ctx.store.file.find(b) {
                Some(si) => {
                    let s = ctx.store.file.stacks[si].clone();
                    leave_merged(&mut ctx, &s, s.index_of(b).unwrap())?
                }
                None => leave_branch(&mut ctx, b, None, &default_trunk)?,
            };
            if !moved {
                continue;
            }
        }
        git::run(&["branch", "--quiet", "-D", b])?;
        ui::ok(&format!("deleted {} {}", ui::bold(b), ui::dim(&format!("(was {})", ui::short(h)))));
    }
    ctx.reload()?;
    restack::record_heads(&mut ctx);
    ctx.save()
}

// ───────────────────────────── submit ─────────────────────────────

pub fn submit(
    draft: bool,
    no_verify: bool,
    relink: bool,
    skip_conflicts: bool,
    only: bool,
    prefer_local: bool,
) -> Result<()> {
    let mut ctx = Ctx::new(true)?;
    let si = ctx.current_stack()?;
    // Submitting shares the current branch and everything below it with gh-stack;
    // local branches above it stay local. With `skip_conflicts` it's instead every
    // branch below the nearest one needing a rebase, wherever you are in the stack,
    // and nothing from that branch up is touched, shared or not. With `only` it's
    // the current branch alone, on branches below it that are already submitted.
    let stop = if skip_conflicts { Some(restack::run_below_conflict(&mut ctx, si)?) } else { None };
    if let Some(i) = stop {
        let stack = &ctx.store.file.stacks[si];
        if let Some(b) = stack.branches.get(i).filter(|_| stack.branches[..i].iter().all(|b| b.merged())) {
            bail!(
                "nothing to submit: {0} needs a rebase. To resolve it: `gt checkout {0} && gt restack --trunk`.",
                b.branch
            );
        }
    }
    let idx = ctx.store.file.stacks[si].index_of(ctx.current()?).unwrap();
    if only {
        let stack = &ctx.store.file.stacks[si];
        let unsubmitted = stack
            .active()
            .take_while(|(i, _)| *i < idx)
            .find(|(_, b)| b.local || !ctx.refs.remote.contains_key(&b.branch));
        if let Some((_, b)) = unsubmitted {
            bail!(
                "{} isn't submitted yet, so there's nothing for {} to sit on; submit it first, or drop --only to submit both",
                b.branch,
                stack.branches[idx].branch
            );
        }
    }
    for b in &mut ctx.store.file.stacks[si].branches[..stop.unwrap_or(idx + 1)] {
        b.local = false;
    }
    // With `only`, a conflict above the current branch doesn't hold it up: that branch is marked and left where it is.
    let conflict_above = only && {
        let first = restack::plan(&ctx, si, false, false)?.conflicts.into_iter().next();
        first.and_then(|c| ctx.store.file.stacks[si].index_of(&c.branch)).is_some_and(|i| i > idx)
    };
    if conflict_above {
        restack::run_skipping(&mut ctx, si, false, &[])?;
    } else if stop.is_none() && !restack::run(&mut ctx, si, false)? {
        ctx.save()?;
        journal::exit(1);
    }
    let in_scope = |i: usize| if only { i == idx } else { stop.is_none_or(|s| i < s) };

    let (repo_id, prs) = fetch_prs(&ctx, &[si], false)?;
    let stack = &ctx.store.file.stacks[si];
    let (to_push, unpushed): (Vec<String>, Vec<String>) =
        needs_push(&ctx, si).into_iter().partition(|b| stack.index_of(b).is_some_and(in_scope));
    if only {
        let below: Vec<&String> = unpushed.iter().filter(|b| stack.index_of(b).is_some_and(|i| i < idx)).collect();
        if !below.is_empty() {
            ui::warn(&format!(
                "{} not pushed, so the PR for {} may show their changes too",
                below.iter().map(|b| ui::bold(b)).collect::<Vec<_>>().join(", "),
                ui::bold(&stack.branches[idx].branch)
            ));
        }
    }
    let moved = moved_since_sync(&ctx, &to_push)?;
    if !moved.is_empty() && !prefer_local {
        bail!(
            "{} changed on {} since gt last synced; run `gt sync` to take those changes, or `gt submit --prefer-local` to overwrite them",
            moved.join(", "),
            ctx.remote
        );
    }
    // The lease is still the remote commit gt fetched, so a push made after that fails instead of being lost.
    for b in &moved {
        ui::warn(&format!("overwriting {b} on {} with the local branch", ctx.remote));
    }
    push(&mut ctx, &to_push, no_verify)?;
    ctx.reload()?;
    ctx.ensure_upstreams(ctx.all_branches().iter().map(String::as_str));

    let stack = ctx.store.file.stacks[si].clone();
    let mut batch = MutationBatch::default();
    let mut created = vec![];
    for (idx, b) in stack.shared().filter(|(idx, _)| in_scope(*idx)) {
        let parent = stack.parent_of(idx);
        match prs.get(&b.branch).filter(|p| p.state == "OPEN") {
            Some(pr) if pr.base_ref_name != parent => {
                batch.set_base(&format!("b{idx}"), &pr.id, parent);
                ui::info(&format!("retargeting #{} onto {parent}", pr.number));
            }
            Some(_) => {}
            None => {
                // With several commits, the first one says what the branch is for.
                let tip = ctx.refs.head(&b.branch).unwrap();
                let own = git::own_commits(tip, &below_heads(&ctx, &stack, idx))?;
                let meta = git::commit_meta(own.first().map_or(tip, String::as_str))?;
                let (title, body) = meta.message.split_once('\n').unwrap_or((&meta.message, ""));
                batch.create_pr(&format!("c{idx}"), &repo_id, parent, &b.branch, title.trim(), body.trim(), draft);
                created.push(idx);
            }
        }
    }
    let mut result = serde_json::Value::Null;
    if !batch.is_empty() {
        result = batch.run(ctx.gh()?)?;
    }

    // Record PR refs: existing ones from the query, new ones from the mutation.
    let stack = &mut ctx.store.file.stacks[si];
    for (idx, b) in stack.branches.iter_mut().enumerate().filter(|(_, b)| !b.local) {
        if let Some(pr) = prs.get(&b.branch).filter(|p| p.state == "OPEN") {
            b.pull_request =
                Some(PrRef { number: pr.number, id: pr.id.clone(), url: pr.url.clone(), ..Default::default() });
        } else if created.contains(&idx) {
            let p = &result[format!("c{idx}")]["pullRequest"];
            if let Some(n) = p["number"].as_u64() {
                b.pull_request = Some(PrRef {
                    number: n,
                    id: p["id"].as_str().unwrap_or_default().into(),
                    url: p["url"].as_str().unwrap_or_default().into(),
                    ..Default::default()
                });
                ui::ok(&format!("created #{n} for {}", ui::bold(&b.branch)));
            }
        }
    }

    if let Err(e) = link_stack(&mut ctx, si, relink) {
        ui::warn(&format!("couldn't link the stack on GitHub: {e:#}"));
    }
    restack::record_heads(&mut ctx);
    ctx.save()?;

    let gh = ctx.gh()?;
    let stack = &ctx.store.file.stacks[si];
    for (_, b) in stack.shared().filter(|(i, _)| !only || *i == idx).collect::<Vec<_>>().into_iter().rev() {
        if let Some(n) = b.pr_number() {
            outln!("{:<40} {}", b.branch, gh.pr_url(n));
        }
    }
    if let Some(b) = stop.and_then(|i| stack.branches.get(i)) {
        ui::warn(&format!(
            "stopped at {}: it needs a rebase, so it and the branches above it weren't submitted",
            ui::bold(&b.branch)
        ));
        return Ok(());
    }
    if only {
        let above: Vec<String> =
            unpushed.iter().filter(|b| stack.index_of(b).is_some_and(|i| i > idx)).map(|b| ui::bold(b)).collect();
        if !above.is_empty() {
            ui::info(&format!("{} not pushed; run `gt submit` without --only to push them", above.join(", ")));
        }
    }
    let above: Vec<String> = stack.active().filter(|(_, b)| b.local).map(|(_, b)| ui::bold(&b.branch)).collect();
    if !above.is_empty() {
        ui::info(&format!("{} stay local; submit from one to share it", above.join(", ")));
    }
    Ok(())
}

/// Makes GitHub's stack object match the local order of open PRs.
fn link_stack(ctx: &mut Ctx, si: usize, relink: bool) -> Result<()> {
    let stack = &ctx.store.file.stacks[si];
    let open: Vec<u64> = stack.shared().filter_map(|(_, b)| b.pr_number()).collect();
    if open.len() < 2 {
        return Ok(());
    }
    let gh = ctx.gh()?;
    let remote = match stack.number {
        0 => None,
        n => gh.get_stack(n)?,
    };
    let remote = match remote {
        Some(r) => Some(r),
        None => gh.stack_for_pr(open[0])?,
    };
    let linked = match remote {
        None => gh.create_stack(&open)?,
        Some(r) => {
            let r_open: Vec<u64> = r.pull_requests.iter().filter(|p| p.merged_at.is_none()).map(|p| p.number).collect();
            if r_open == open {
                r
            } else if open.starts_with(&r_open) {
                gh.add_to_stack(r.number, &open[r_open.len()..])?
            } else if relink {
                gh.unstack(r.number)?;
                gh.create_stack(&open)?
            } else {
                bail!(
                    "GitHub stack #{} is {:?} but local is {:?}; re-run with --relink to replace it",
                    r.number,
                    r_open,
                    open
                );
            }
        }
    };
    let stack = &mut ctx.store.file.stacks[si];
    if stack.number != linked.number {
        ui::ok(&format!("linked stack #{}", linked.number));
    }
    stack.number = linked.number;
    stack.id = linked.id.to_string();
    Ok(())
}

// ───────────────────────────── get ─────────────────────────────

pub fn get(target: String) -> Result<()> {
    let mut ctx = Ctx::new(true)?;
    let number = match parse_pr(&target) {
        Some(n) => n,
        None => {
            let (_, r) = ctx.gh()?.prs(&[PrQuery::Head(target.clone())])?;
            r.into_iter().flatten().next().ok_or_else(|| anyhow!("no PR for branch {target}"))?.number
        }
    };
    track_pr(&mut ctx, number, false)
}

/// Tracks PR `number` and the rest of its GitHub stack, then checks it out.
/// A PR GitHub doesn't stack is tracked alone on its base, or, with `chain`,
/// along with the PRs it sits on down to trunk and the one PR at a time
/// stacked on top of it.
fn track_pr(ctx: &mut Ctx, number: u64, chain: bool) -> Result<()> {
    if let Some((si, bi)) = ctx.store.file.find_pr(number) {
        let b = ctx.store.file.stacks[si].branches[bi].branch.clone();
        ui::info(&format!("#{number} is already tracked; checking out {b} (run `gt sync` to update)"));
        return checkout(ctx, &b);
    }

    let gh = ctx.gh()?;
    // (number, head, merged)
    let (trunk, entries, stack_num, stack_id): (String, Vec<(u64, String, bool)>, u64, String) =
        match gh.stack_for_pr(number)? {
            Some(r) => (
                r.base.ref_name.clone(),
                r.pull_requests.iter().map(|p| (p.number, p.head.ref_name.clone(), p.merged_at.is_some())).collect(),
                r.number,
                r.id.to_string(),
            ),
            None if chain => {
                let (trunk, entries) = pr_chain(ctx, number)?;
                (trunk, entries, 0, String::new())
            }
            None => {
                let (_, r) = gh.prs(&[PrQuery::Number(number)])?;
                let pr = r.into_iter().flatten().next().ok_or_else(|| anyhow!("PR #{number} not found"))?;
                (pr.base_ref_name, vec![(number, pr.head_ref_name, pr.state == "MERGED")], 0, String::new())
            }
        };
    for (_, head, _) in &entries {
        if ctx.store.file.find(head).is_some() {
            bail!("{head} is already in another local stack");
        }
    }

    let mut to_fetch: Vec<String> = entries.iter().filter(|e| !e.2).map(|e| e.1.clone()).collect();
    to_fetch.push(trunk.clone());
    fetch(ctx, &to_fetch)?;
    ctx.reload()?;

    let mut branches = vec![];
    for (n, head, merged) in &entries {
        if !merged {
            // A branch `gt review` or an older `gt cloud` pulled down stops being read-only.
            for key in [review_key(head), review_base_key(head)] {
                let _ = git::run_raw(None, &["config", "--unset", &key], None, &[]);
            }
            let remote = ctx.refs.remote.get(head).cloned().ok_or_else(|| anyhow!("{head} missing after fetch"))?;
            let at_remote = match ctx.refs.head(head).map(str::to_string) {
                None => ctx.set_branch(head, None, &remote, "gt get").map(|_| true)?,
                Some(l) if l == remote => true,
                Some(l) if git::is_ancestor(&l, &remote) => {
                    ctx.set_branch(head, Some(&l), &remote, "gt get").map(|_| true)?
                }
                Some(_) => {
                    ui::warn(&format!("{head} differs from {}; keeping local (sync to reconcile)", ctx.remote));
                    false
                }
            };
            if at_remote {
                ctx.set_synced(head, &remote)?;
            }
        }
        branches.push(BranchRef {
            branch: head.clone(),
            pull_request: Some(PrRef { number: *n, url: ctx.gh()?.pr_url(*n), merged: *merged, ..Default::default() }),
            ..Default::default()
        });
    }
    ctx.store.file.stacks.push(Stack {
        id: stack_id,
        number: stack_num,
        trunk: BranchRef::new(&trunk),
        branches,
        ..Default::default()
    });
    ctx.reload()?;
    restack::record_heads(ctx);
    ctx.save()?;
    ctx.ensure_upstreams(ctx.all_branches().iter().map(String::as_str));
    let target_branch = entries.iter().find(|e| e.0 == number).map(|e| e.1.clone()).unwrap();
    ui::ok(&format!("tracked {} branch(es) on {trunk}", entries.len()));
    checkout(ctx, &target_branch)
}

/// The stack PR `number` forms through its PRs' bases, as `track_pr` takes it:
/// the PRs below it, walking down to trunk or a PR that's closed or from a fork,
/// then those above it while exactly one open PR sits on the last. Drafts are
/// taken, since cloud agents leave their work in draft.
fn pr_chain(ctx: &Ctx, number: u64) -> Result<(String, Vec<(u64, String, bool)>)> {
    let gh = ctx.gh()?;
    let pr = gh.review_pr(&PrQuery::Number(number))?.ok_or_else(|| anyhow!("PR #{number} not found"))?;
    if pr.is_cross_repository {
        bail!("#{number} is from a fork, so it can't be tracked; use `gt review {number}` to check it out read-only");
    }
    let trunk = ctx.default_trunk();
    let mut seen = HashSet::from([pr.head_ref_name.clone()]);
    let mut entries = vec![(number, pr.head_ref_name.clone(), pr.state == "MERGED")];
    let mut base = pr.base_ref_name.clone();
    while base != trunk && seen.insert(base.clone()) {
        let Some(p) = gh.review_pr(&PrQuery::Head(base.clone()))? else { break };
        if !matches!(p.state.as_str(), "OPEN" | "MERGED") || p.is_cross_repository {
            break;
        }
        entries.insert(0, (p.number, p.head_ref_name.clone(), p.state == "MERGED"));
        base = p.base_ref_name;
    }
    let mut top = pr.head_ref_name;
    loop {
        let above: Vec<ReviewPr> = gh
            .review_prs_on(&top)?
            .into_iter()
            .filter(|p| p.state == "OPEN" && !p.is_cross_repository && !seen.contains(&p.head_ref_name))
            .collect();
        if above.len() > 1 {
            let nums: Vec<String> = above.iter().map(|p| format!("#{}", p.number)).collect();
            ui::info(&format!("not tracking {}: they all sit on {}", nums.join(", "), ui::bold(&top)));
        }
        let [p] = above.as_slice() else { break };
        seen.insert(p.head_ref_name.clone());
        entries.push((p.number, p.head_ref_name.clone(), false));
        top = p.head_ref_name.clone();
    }
    Ok((base, entries))
}

// ───────────────────────────── open ─────────────────────────────

// ───────────────────────────── review ─────────────────────────────

/// Git config key marking a branch pulled down by `gt review` (value: PR number).
fn review_key(branch: &str) -> String {
    format!("branch.{branch}.gtReview")
}

fn review_base_key(branch: &str) -> String {
    format!("branch.{branch}.gtReviewBase")
}

/// Splits review requests into stacks and standalone PRs, keeping the search's
/// newest-first order. A PR is stacked when its base is another listed PR's head,
/// or anything but trunk. Each stack is a list of chains, each top first.
fn review_groups<'a>(prs: &'a [ReviewPr], trunk: &str) -> (Vec<Vec<&'a ReviewPr>>, Vec<&'a ReviewPr>) {
    let parent = |p: &ReviewPr| prs.iter().position(|q| q.number != p.number && q.head_ref_name == p.base_ref_name);
    let root = |mut i: usize| {
        let mut seen = HashSet::new();
        while let Some(j) = parent(&prs[i]).filter(|_| seen.insert(i)) {
            i = j;
        }
        i
    };
    let mut stacks: Vec<(usize, Vec<&ReviewPr>)> = vec![];
    let mut alone = vec![];
    for (i, p) in prs.iter().enumerate() {
        let r = root(i);
        let has_child = prs.iter().any(|q| parent(q) == Some(i));
        if r == i && !has_child && p.base_ref_name == trunk {
            alone.push(p);
        } else if !stacks.iter().any(|(sr, _)| *sr == r) {
            stacks.push((r, vec![]));
        }
    }
    for (r, members) in &mut stacks {
        // Depth-first from the root, then reversed so the top of the stack comes first.
        let mut todo = vec![*r];
        let mut seen = HashSet::new();
        while let Some(i) = todo.pop() {
            if !seen.insert(i) {
                continue;
            }
            members.push(&prs[i]);
            todo.extend((0..prs.len()).rev().filter(|&j| parent(&prs[j]) == Some(i)));
        }
        members.reverse();
    }
    (stacks.into_iter().map(|(_, m)| m).collect(), alone)
}

/// Picker rows for `gt review`: each stack above its base branch, then the other PRs.
fn review_items(prs: &[ReviewPr], trunk: &str) -> Vec<picker::Item> {
    let num_w = prs.iter().map(|p| p.number.to_string().len()).max().unwrap_or(0) + 1;
    let line = |p: &ReviewPr, marker: &str| {
        let title: String = p.title.chars().take(70).collect();
        let mut badges = vec![
            ui::green(&format!("+{}", loc::human(p.additions as u32))),
            ui::red(&format!("−{}", loc::human(p.deletions as u32))),
        ];
        if let Some(a) = &p.author {
            badges.push(ui::blue(&format!("by {}", a.login)));
        }
        if p.is_draft {
            badges.push(ui::dim("draft"));
        }
        if let Some(t) = p.opened() {
            badges.push(ui::dim(&format!("opened {}", ui::ago(t))));
        }
        picker::Item {
            text: format!("{marker}{:num_w$}  {title}  {}", format!("#{}", p.number), badges.join(" ")),
            // Filtering matches on the key, so include the title and branch.
            key: Some(format!("{}\t{} {}", p.number, p.title, p.head_ref_name)),
        }
    };
    let decor = |text: String| picker::Item { text, key: None };
    let (stacks, alone) = review_groups(prs, trunk);
    let mut items = vec![];
    if !stacks.is_empty() {
        items.push(decor(ui::dim("Stacks")));
    }
    for (n, stack) in stacks.iter().enumerate() {
        if n > 0 {
            items.push(decor(String::new()));
        }
        items.extend(stack.iter().map(|p| line(p, "◯ ")));
        let base = &stack.last().unwrap().base_ref_name;
        items.push(decor(ui::dim(&format!("└ {base}"))));
    }
    if !alone.is_empty() {
        if !stacks.is_empty() {
            items.push(decor(String::new()));
            items.push(decor(ui::dim("Other PRs")));
        }
        items.extend(alone.into_iter().map(|p| line(p, "")));
    }
    items
}

pub fn review(target: Option<String>) -> Result<()> {
    let mut ctx = Ctx::new(true)?;
    let (pr, head) = match target {
        None => {
            let prs = ctx.gh()?.review_requests()?;
            if prs.is_empty() {
                outln!("No open PRs are waiting on your review.");
                return Ok(());
            }
            pick_review(&ctx, "Review", prs)?
        }
        Some(t) => find_review(&ctx, t)?,
    };
    pull_down(&mut ctx, pr, head)
}

/// `gt get` for your own PRs that cloud agents work on, picked from those you
/// don't have locally yet. A PR GitHub doesn't stack is tracked with the PRs
/// its base chains it to, drafts included, or alone if there are none.
pub fn cloud(target: Option<String>) -> Result<()> {
    let number = {
        let ctx = Ctx::new(false)?;
        match target {
            None => {
                let mut prs = ctx.gh()?.authored_prs()?;
                prs.retain(|p| ctx.refs.head(&review_branch(p)).is_none());
                if prs.is_empty() {
                    outln!("All your open PRs already have local branches.");
                    return Ok(());
                }
                pick_review(&ctx, "Cloud PR", prs)?.0.unwrap().number
            }
            Some(t) => match parse_pr(&t) {
                Some(n) => n,
                None => {
                    ctx.gh()?
                        .review_pr(&PrQuery::Head(t.clone()))?
                        .ok_or_else(|| anyhow!("no PR for branch {t}"))?
                        .number
                }
            },
        }
    };
    let mut ctx = Ctx::new(true)?;
    track_pr(&mut ctx, number, true)
}

/// Asks which of `prs` to pull down.
fn pick_review(ctx: &Ctx, prompt: &str, prs: Vec<ReviewPr>) -> Result<(Option<ReviewPr>, String)> {
    let items = review_items(&prs, &ctx.default_trunk());
    let picked = picker::pick(prompt, &items, None)?.ok_or_else(|| anyhow!("cancelled"))?;
    let n: u64 = picked.split('\t').next().unwrap().parse()?;
    let pr = prs.into_iter().find(|p| p.number == n).unwrap();
    let head = pr.head_ref_name.clone();
    Ok((Some(pr), head))
}

/// Resolves a branch name, PR number or PR URL to its PR and head branch.
fn find_review(ctx: &Ctx, target: String) -> Result<(Option<ReviewPr>, String)> {
    let query = match parse_pr(&target) {
        Some(n) => PrQuery::Number(n),
        None => PrQuery::Head(target.clone()),
    };
    match ctx.gh()?.review_pr(&query)? {
        Some(pr) => {
            let head = pr.head_ref_name.clone();
            Ok((Some(pr), head))
        }
        None if parse_pr(&target).is_some() => bail!("PR {target} not found"),
        // A branch with no PR can still be pulled down frozen.
        None => Ok((None, target)),
    }
}

/// Pulls down a PR and the rest of its stack, then checks it out.
fn pull_down(ctx: &mut Ctx, pr: Option<ReviewPr>, head: String) -> Result<()> {
    if let Some(p) = &pr {
        let author = p.author.as_ref().map(|a| format!(" by {}", a.login)).unwrap_or_default();
        ui::info(&format!("#{} {}{author}", p.number, ui::bold(&p.title)));
        if p.state != "OPEN" {
            ui::warn(&format!("#{} is {}", p.number, p.state.to_lowercase()));
        }
    }
    let name = pull_review(ctx, pr.as_ref(), &head)?;
    if let Some(p) = &pr {
        review_stack(ctx, p)?;
        if !p.is_cross_repository {
            if let Some(rs) = ctx.gh()?.stack_for_pr(p.number)? {
                record_review_stack(ctx, &rs)?;
            }
            ctx.save()?;
        }
    }
    if let Some(wt) = ctx.other_worktree(&name) {
        ui::info(&format!("{name} is checked out in {}", wt.display()));
        return Ok(());
    }
    checkout(ctx, &name)
}

/// Pulls down the rest of a stacked PR's stack so it can be reviewed whole:
/// the PRs it sits on, nearest parent first, then every PR stacked above it.
/// Each walk stops at trunk or at a PR `pull_stacked` rejects, so a draft cuts
/// off whatever is beyond it.
fn review_stack(ctx: &mut Ctx, pr: &ReviewPr) -> Result<()> {
    let trunk = ctx.default_trunk();
    let mut seen = HashSet::from([pr.head_ref_name.clone()]);
    let mut base = pr.base_ref_name.clone();
    while base != trunk && seen.insert(base.clone()) {
        let Some(p) = ctx.gh()?.review_pr(&PrQuery::Head(base.clone()))? else {
            break;
        };
        if !pull_stacked(ctx, &p)? {
            break;
        }
        base = p.base_ref_name.clone();
    }
    let mut todo = vec![pr.head_ref_name.clone()];
    while let Some(head) = todo.pop() {
        for p in ctx.gh()?.review_prs_on(&head)? {
            if seen.insert(p.head_ref_name.clone()) && pull_stacked(ctx, &p)? {
                todo.push(p.head_ref_name.clone());
            }
        }
    }
    Ok(())
}

/// Pulls down one PR from the reviewed PR's stack, or says why it won't.
/// Returns whether it did, i.e. whether to keep walking past it.
fn pull_stacked(ctx: &mut Ctx, p: &ReviewPr) -> Result<bool> {
    let why = if p.state != "OPEN" {
        Some(format!("is {}", p.state.to_lowercase()))
    } else if p.is_draft {
        Some("is a draft".to_string())
    } else if p.is_cross_repository {
        Some("is from a fork".to_string())
    } else if ctx.store.file.find(&p.head_ref_name).is_some() {
        Some("is one of your stacked branches".to_string())
    } else if ctx.refs.head(&p.head_ref_name).is_some() && !ctx.reviews.iter().any(|r| r.branch == p.head_ref_name) {
        Some("is a local branch you didn't pull down with gt review".to_string())
    } else {
        None
    };
    if let Some(why) = why {
        ui::info(&format!("stopped at #{} {}: it {why}", p.number, ui::bold(&p.head_ref_name)));
        return Ok(false);
    }
    ui::info(&format!("also pulling down #{} {}", p.number, ui::bold(&p.title)));
    pull_review(ctx, Some(p), &p.head_ref_name)?;
    Ok(true)
}

/// The local branch a PR is pulled down to. Branches from forks don't exist on
/// our remote, so they're named after the PR.
fn review_branch(p: &ReviewPr) -> String {
    if p.is_cross_repository { format!("pr/{}", p.number) } else { p.head_ref_name.clone() }
}

/// Fetches a PR's head into a local branch, marks it as a review branch and
/// ties it to its PR. Returns the local branch name.
fn pull_review(ctx: &mut Ctx, pr: Option<&ReviewPr>, head: &str) -> Result<String> {
    let cross = pr.is_some_and(|p| p.is_cross_repository);
    let name = pr.map(review_branch).unwrap_or_else(|| head.to_string());
    if ctx.store.file.find(&name).is_some() {
        bail!("{name} is one of your stacked branches; use `gt co {name}`");
    }
    let sha = if cross {
        let n = pr.unwrap().number;
        // Kept in a ref so `gt ls` can tell when the PR moves on.
        let dest = ctx.review_ref(&Review { branch: name.clone(), pr: Some(n), base: None });
        let refspec = format!("+refs/pull/{n}/head:{dest}");
        let out = git::run_raw(None, &["fetch", "--quiet", "--no-tags", &ctx.remote, &refspec], None, &[])?;
        if !out.ok {
            bail!("git fetch refs/pull/{n}/head failed: {}", out.stderr.trim());
        }
        git::rev_parse(&dest).ok_or_else(|| anyhow!("fetched refs/pull/{n}/head but {dest} is missing"))?
    } else {
        fetch(ctx, &[head.to_string()])?;
        ctx.reload()?;
        ctx.refs.remote.get(head).cloned().ok_or_else(|| anyhow!("{head} isn't on {}", ctx.remote))?
    };

    match ctx.refs.head(&name).map(str::to_string) {
        None => ctx.set_branch(&name, None, &sha, "gt review")?,
        Some(l) if l == sha => {}
        Some(l) if git::is_ancestor(&l, &sha) => {
            ctx.set_branch(&name, Some(&l), &sha, "gt review")?;
            ui::ok(&format!("updated {} {} → {}", ui::bold(&name), ui::dim(ui::short(&l)), ui::short(&sha)));
        }
        Some(l) => {
            ctx.set_branch(&name, Some(&l), &sha, "gt review")?;
            ui::ok(&format!(
                "reset {} to the PR head {} (was {})",
                ui::bold(&name),
                ui::short(&sha),
                ui::dim(ui::short(&l))
            ));
        }
    }
    let marker = pr.map(|p| p.number.to_string()).unwrap_or_else(|| "true".into());
    git::run(&["config", &review_key(&name), &marker])?;
    if let Some(p) = pr {
        // What the GitHub Pull Requests extension (and its checkout) uses to tie
        // a branch to its PR; fork branches have no upstream to match on.
        let gh = ctx.gh()?;
        let link = format!("{}#{}#{}", gh.owner, gh.repo, p.number);
        git::run(&["config", &format!("branch.{name}.github-pr-owner-number"), &link])?;
        git::run(&["config", &review_base_key(&name), &p.base_ref_name])?;
    }
    ctx.reload()?;
    if !cross {
        ctx.ensure_upstreams([name.as_str()]);
    }
    Ok(name)
}

/// Records a GitHub stack whose PRs were pulled down for review in
/// `.git/gh-stack`, as `gh stack checkout` would: its merged PRs, then each
/// review branch at its local head, up to the first PR that wasn't pulled
/// down. Drops the entry once none of its open PRs are pulled down. A stack
/// that shares a branch with one of your own stacks is left to that stack.
fn record_review_stack(ctx: &mut Ctx, rs: &RemoteStack) -> Result<()> {
    let id = rs.id.to_string();
    let old = ctx.store.reviews.iter().position(|s| s.id == id || (rs.number != 0 && s.number == rs.number));
    let old = old.map(|i| ctx.store.reviews.remove(i));
    if rs.pull_requests.iter().any(|p| ctx.store.file.find(&p.head.ref_name).is_some()) {
        return Ok(());
    }
    let queries = rs.pull_requests.iter().map(|p| (p.head.ref_name.clone(), PrQuery::Number(p.number))).collect();
    let (_, prs) = query_prs(ctx, queries, false)?;
    let pr_ref = |p: &crate::github::RemoteStackPr, merged: bool| {
        let pr = prs.get(&p.head.ref_name);
        PrRef {
            number: p.number,
            id: pr.map(|x| x.id.clone()).unwrap_or_default(),
            url: pr.map(|x| x.url.clone()).unwrap_or_default(),
            merged,
            ..Default::default()
        }
    };
    let trunk = rs.base.ref_name.clone();
    let trunk_head = ctx.trunk_tip(&trunk).unwrap_or_default();
    let mut below = trunk_head.clone();
    let mut branches = vec![];
    for p in &rs.pull_requests {
        let name = &p.head.ref_name;
        if p.merged_at.is_some() {
            branches.push(BranchRef {
                head: ctx.refs.head(name).unwrap_or(&p.head.sha).to_string(),
                pull_request: Some(pr_ref(p, true)),
                ..BranchRef::new(name)
            });
            continue;
        }
        let pulled = ctx.reviews.iter().any(|r| &r.branch == name && r.pr == Some(p.number));
        let Some(head) = ctx.refs.head(name).filter(|_| pulled).map(str::to_string) else { break };
        let base = if below.is_empty() || git::is_ancestor(&below, &head) {
            below.clone()
        } else {
            git::merge_base(&below, &head).unwrap_or_default()
        };
        branches.push(BranchRef {
            head: head.clone(),
            base,
            pull_request: Some(pr_ref(p, false)),
            ..BranchRef::new(name)
        });
        below = head;
    }
    if branches.iter().all(|b| b.merged()) {
        return Ok(());
    }
    if ctx.store.file.repository.is_empty() {
        let gh = ctx.gh()?;
        ctx.store.file.repository = format!("{}:{}/{}", gh.host, gh.owner, gh.repo);
    }
    ctx.store.reviews.push(Stack {
        id,
        number: rs.number,
        trunk: BranchRef { head: trunk_head, ..BranchRef::new(&trunk) },
        branches,
        extra: old.map(|s| s.extra).unwrap_or_default(),
        local: false,
    });
    Ok(())
}

/// Brings each recorded review stack in line with GitHub and the review
/// branches sync just moved or deleted.
fn refresh_review_stacks(ctx: &mut Ctx, offline: bool) -> Result<()> {
    if offline || ctx.store.reviews.is_empty() {
        return Ok(());
    }
    for s in ctx.store.reviews.clone() {
        let remote = match s.number {
            0 => None,
            n => ctx.gh()?.get_stack(n)?,
        };
        let remote = match remote {
            Some(rs) => Some(rs),
            // The stack was unstacked or replaced; find it again through a PR still in it.
            None => match s.branches.iter().filter(|b| !b.merged()).find_map(|b| b.pr_number()) {
                Some(n) => ctx.gh()?.stack_for_pr(n)?,
                None => None,
            },
        };
        match remote {
            Some(rs) => {
                ctx.store.reviews.retain(|x| x.id != s.id);
                record_review_stack(ctx, &rs)?;
            }
            None => ctx.store.reviews.retain(|x| x.id != s.id),
        }
    }
    ctx.save()
}

pub fn open(target: Option<String>) -> Result<()> {
    let ctx = Ctx::new(false)?;
    let branch = match target {
        Some(t) if parse_pr(&t).is_some() => {
            let url = ctx.gh()?.pr_url(parse_pr(&t).unwrap());
            return open_url(&url);
        }
        Some(t) => t,
        None => ctx.current()?.to_string(),
    };
    let tracked = ctx.store.file.find(&branch).and_then(|si| {
        let s = &ctx.store.file.stacks[si];
        s.branches[s.index_of(&branch)?].pull_request.clone()
    });
    let url = match tracked {
        Some(p) if !p.url.is_empty() => p.url,
        Some(p) => ctx.gh()?.pr_url(p.number),
        None => {
            let (_, r) = ctx.gh()?.prs(&[PrQuery::Head(branch.clone())])?;
            r.into_iter().flatten().next().ok_or_else(|| anyhow!("no PR for {branch}"))?.url
        }
    };
    open_url(&url)
}

fn open_url(url: &str) -> Result<()> {
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    std::process::Command::new(opener).arg(url).status()?;
    outln!("{url}");
    Ok(())
}

// ───────────────────────────── history ─────────────────────────────

/// The branch `gt history` works on (default: the current one), and where it sits.
fn history_target(ctx: &Ctx, target: Option<String>) -> Result<(String, history::Placement)> {
    let branch = match target {
        Some(t) => resolve_branch(ctx, &t)?,
        None => ctx.current()?.to_string(),
    };
    let placement = match ctx.store.file.find(&branch) {
        Some(si) => {
            let stack = &ctx.store.file.stacks[si];
            let idx = stack.index_of(&branch).unwrap();
            history::Placement {
                parent: stack.parent_of(idx).to_string(),
                below: below_heads(ctx, stack, idx),
                lower: stack.branches[..idx].iter().map(|b| b.branch.clone()).collect(),
            }
        }
        None => {
            let trunk = ctx.default_trunk();
            history::Placement {
                below: [ctx.refs.remote.get(&trunk), ctx.refs.heads.get(&trunk).map(|c| &c.sha)]
                    .into_iter()
                    .flatten()
                    .cloned()
                    .collect(),
                parent: trunk,
                lower: vec![],
            }
        }
    };
    Ok((branch, placement))
}

pub fn history_list(target: Option<String>, json: bool) -> Result<()> {
    let ctx = Ctx::new(false)?;
    let (branch, at) = history_target(&ctx, target)?;
    let mut h = match history::load(&ctx.info.common_dir, &ctx.remote, &branch, &at, true) {
        Ok(h) => h,
        // A branch with nothing of its own yet has an empty history, not a broken one.
        Err(e) if json && e.downcast_ref::<history::NoVersions>().is_some() => {
            let tip = ctx.refs.head(&branch).unwrap_or_default();
            let v = serde_json::json!({ "branch": branch, "parent": at.parent, "tip": tip, "versions": [] });
            outln!("{}", serde_json::to_string_pretty(&v)?);
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    if json {
        h.versions.reverse();
        outln!("{}", serde_json::to_string_pretty(&h)?);
        return Ok(());
    }
    history::render(&h);
    Ok(())
}

/// With neither side given, the version before the current one against the current one.
pub fn history_compare(from: Option<String>, to: Option<String>, target: Option<String>, json: bool) -> Result<()> {
    let ctx = Ctx::new(false)?;
    let (branch, at) = history_target(&ctx, target)?;
    let mut h = history::load(&ctx.info.common_dir, &ctx.remote, &branch, &at, false)?;
    let (from, to) = match (from, to) {
        (Some(f), Some(t)) => (f, t),
        (None, None) => {
            let cur = h.current().or(h.versions.last()).unwrap();
            let Some(prev) = h.versions.iter().find(|v| v.version + 1 == cur.version) else {
                bail!("{} is {branch}'s first version; name two versions to compare others", cur.label());
            };
            (prev.label(), cur.label())
        }
        _ => bail!("compare takes two versions, or none to compare the current one with the one before"),
    };
    let (a, b, left, right) = h.compare(&from, &to)?;
    if json {
        let point = |p: &history::Point| serde_json::json!({ "label": p.label, "sha": p.sha });
        let v = serde_json::json!({
            "branch": branch,
            "parent": h.parent,
            "a": point(&a),
            "b": point(&b),
            "left_tree": git::tree_of(&left)?,
            "right_tree": git::tree_of(&right)?,
            "files": history::changed_files(&left, &right)?,
        });
        outln!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    outln!("{}  {}", ui::bold(&branch), ui::dim(&format!("on {}", h.parent)));
    outln!(
        "{} ({}) → {} ({})\n",
        ui::cyan(&a.label),
        ui::yellow(ui::short(&a.sha)),
        ui::cyan(&b.label),
        ui::yellow(ui::short(&b.sha))
    );
    use std::io::Write;
    let _ = std::io::stdout().flush();
    // git's own diff, with the user's pager, colors and diff settings.
    git::run_interactive(None, &["diff", &left, &right])?;
    Ok(())
}

pub fn history_revert(
    version: String,
    target: Option<String>,
    exact: bool,
    yes: bool,
    paths: Vec<String>,
) -> Result<()> {
    let mut ctx = Ctx::new(true)?;
    let (branch, at) = history_target(&ctx, target)?;
    let mut h = history::load(&ctx.info.common_dir, &ctx.remote, &branch, &at, false)?;
    let point = h.resolve(&version)?;
    if point.sha == h.tip {
        bail!("{} is already {branch}'s tip; nothing to revert", point.label);
    }
    if git::own_commits(&h.tip, &at.below)?.is_empty() {
        bail!("{branch} has no commit of its own to revert");
    }
    let paths = history::repo_relative(&paths, &ctx.info.toplevel)?;
    let history::Revert { new, mode } = h.plan_revert(&point, &paths, exact)?;

    let scope = match paths.len() {
        0 => branch.clone(),
        1 => format!("{} on {branch}", paths[0]),
        n => format!("{n} paths on {branch}"),
    };
    ui::info(&format!("reverting {} to {} ({})", ui::bold(&scope), ui::cyan(&point.label), ui::short(&point.sha)));
    errln!("  {}", ui::dim(&mode));
    for line in git::run(&["diff", "--numstat", &h.tip, &new])?.lines() {
        let mut f = line.splitn(3, '\t');
        let (add, del, path) = (f.next().unwrap_or(""), f.next().unwrap_or(""), f.next().unwrap_or(""));
        errln!("    {} {path} {}", ui::dim("±"), ui::dim(&format!("+{add} −{del}")));
    }
    if !yes && !picker::confirm("Revert?")? {
        bail!("cancelled");
    }

    let reason = format!("gt history: revert to {}", point.label);
    ctx.set_branch(&branch, Some(&h.tip), &new, &reason)?;
    ui::ok(&format!("{} {} → {}", ui::bold(&branch), ui::dim(ui::short(&h.tip)), ui::short(&new)));
    let undo = h.versions.iter().find(|v| v.current).map(|v| v.label()).unwrap_or_else(|| ui::short(&h.tip).into());

    let mut clean = true;
    match ctx.store.file.find(&branch) {
        Some(_) if exact && paths.is_empty() => {
            ui::warn("--exact kept the old base; `gt restack` moves it (and anything above it) onto its parent")
        }
        Some(si) => {
            ctx.reload()?;
            clean = restack::run(&mut ctx, si, false)?;
            ctx.save()?;
        }
        None => {}
    }
    errln!("{}", ui::dim(&format!("Undo with `gt history revert {undo}`. Not pushed: `gt submit` updates the PR.")));
    exit_on_conflict(clean)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pr(number: u64, head: &str, base: &str) -> ReviewPr {
        ReviewPr {
            number,
            title: format!("PR {number}"),
            state: "OPEN".into(),
            is_draft: false,
            head_ref_name: head.into(),
            base_ref_name: base.into(),
            is_cross_repository: false,
            additions: 0,
            deletions: 0,
            author: None,
            created_at: String::new(),
        }
    }

    fn rv(branch: &str, base: &str) -> Review {
        Review { branch: branch.into(), pr: None, base: Some(base.into()) }
    }

    fn names(rs: &[&Review]) -> Vec<String> {
        rs.iter().map(|r| r.branch.clone()).collect()
    }

    #[test]
    fn review_stacks_group_branches_by_base() {
        let reviews = [rv("a1", "main"), rv("b", "main"), rv("a3", "a2"), rv("a2", "a1"), rv("c2", "c1"), rv("x", "y")];
        let (stacks, alone) = review_stacks(&reviews, |r| r.base.clone(), "main");
        let got: Vec<(Vec<String>, String)> = stacks.iter().map(|(m, b)| (names(m), b.clone())).collect();
        assert_eq!(
            got,
            vec![
                (vec!["a3".into(), "a2".into(), "a1".into()], "main".to_string()),
                // Sits on a branch that wasn't pulled down (say, a draft).
                (vec!["c2".into()], "c1".to_string()),
                (vec!["x".into()], "y".to_string()),
            ]
        );
        assert_eq!(names(&alone), vec!["b"]);
    }

    #[test]
    fn review_stacks_keep_branches_whose_bases_loop() {
        let reviews = [rv("p", "q"), rv("q", "p"), rv("s", "main")];
        let (stacks, alone) = review_stacks(&reviews, |r| r.base.clone(), "main");
        assert!(stacks.is_empty());
        assert_eq!(names(&alone), vec!["s", "p", "q"]);
    }

    #[test]
    fn review_groups_split_stacks_from_other_prs() {
        let prs = vec![
            pr(5, "b", "a"),
            pr(1, "solo", "main"),
            pr(4, "a", "main"),
            pr(7, "x", "other-feature"),
            pr(6, "c", "b"),
            pr(2, "solo2", "main"),
        ];
        let (stacks, alone) = review_groups(&prs, "main");
        let nums = |v: &[&ReviewPr]| v.iter().map(|p| p.number).collect::<Vec<_>>();
        assert_eq!(stacks.iter().map(|s| nums(s)).collect::<Vec<_>>(), vec![vec![6, 5, 4], vec![7]]);
        assert_eq!(nums(&alone), vec![1, 2]);
    }

    #[test]
    fn picker_rows_say_when_each_pr_was_opened() {
        let mut p = pr(1, "a", "main");
        p.created_at = "2020-02-29T00:00:00Z".into();
        assert_eq!(p.opened(), Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_582_934_400)));
        let text = |p: &ReviewPr| review_items(std::slice::from_ref(p), "main")[0].text.clone();
        assert!(text(&p).contains("opened ") && text(&p).contains("d ago"), "{}", text(&p));
        p.created_at = "not a date".into();
        assert!(p.opened().is_none());
        assert!(!text(&p).contains("opened"));
    }
}
