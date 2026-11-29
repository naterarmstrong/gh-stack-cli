use crate::git::{self, Parked, Refs, RepoInfo};
use crate::github::{Client, PrQuery};
use crate::state::{Lock, Store};
use anyhow::{Result, anyhow, bail};
use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// Branches whose commits need decoding: every stacked branch, trunk and review branch.
fn tracked(store: &Store, reviews: &[Review]) -> HashSet<String> {
    store
        .file
        .stacks
        .iter()
        .flat_map(|s| std::iter::once(&s.trunk).chain(&s.branches))
        .map(|b| b.branch.clone())
        .chain(reviews.iter().map(|r| r.branch.clone()))
        .collect()
}

/// A branch pulled down by `gt review`, marked by `branch.<b>.gtReview`.
#[derive(Clone, Debug)]
pub struct Review {
    pub branch: String,
    pub pr: Option<u64>,
    /// The PR's base branch as of the last `gt review` or `gt log`
    /// (`branch.<b>.gtReviewBase`), which places it in a stack offline.
    pub base: Option<String>,
}

impl Review {
    /// Fork PRs are checked out as `pr/<N>` and have no branch on our remote.
    pub fn fork_pr(&self) -> Option<u64> {
        self.pr.filter(|n| self.branch == format!("pr/{n}"))
    }
}

fn reviews(repo: &gix::Repository) -> Vec<Review> {
    let cfg = repo.config_snapshot();
    let mut v: Vec<Review> = cfg
        .plumbing()
        .sections_by_name("branch")
        .into_iter()
        .flatten()
        .filter_map(|s| {
            let branch = s.header().subsection_name()?.to_string();
            let marker = s.value("gtReview")?.to_string();
            let base = s.value("gtReviewBase").map(|v| v.to_string()).filter(|v| !v.is_empty());
            Some(Review { branch, pr: marker.parse().ok(), base })
        })
        .collect();
    v.sort_by(|a, b| a.branch.cmp(&b.branch));
    v.dedup_by(|a, b| a.branch == b.branch);
    v
}

/// Every branch that sets `branch.<b>.<key>` in git config, with its value.
fn branch_values(repo: &gix::Repository, key: &str) -> HashMap<String, String> {
    let cfg = repo.config_snapshot();
    cfg.plumbing()
        .sections_by_name("branch")
        .into_iter()
        .flatten()
        .filter_map(|s| Some((s.header().subsection_name()?.to_string(), s.value(key)?.to_string())))
        .collect()
}

/// Branches `gt sync` couldn't restack cleanly, marked by `branch.<b>.gtNeedsRebase`
/// (value: the branch's tip at the time, then the commit its own commits sit on
/// when that isn't the tip's parent). A mark only counts while the tip is unchanged.
fn rebase_marks(repo: &gix::Repository) -> HashMap<String, (String, Option<String>)> {
    branch_values(repo, "gtNeedsRebase")
        .into_iter()
        .map(|(b, v)| {
            let mut f = v.split_whitespace().map(str::to_string);
            (b, (f.next().unwrap_or_default(), f.next()))
        })
        .collect()
}

/// Branches `gt sync` held in place because another worktree has them checked
/// out, marked by `branch.<b>.gtHeldBase` (value: the commit its own commits sit
/// on). Once the branch below moves, that is the only record of where its own
/// commits start. Unlike a needs-rebase mark it survives amends, so it counts
/// while the branch still contains it.
fn held_bases(repo: &gix::Repository) -> HashMap<String, String> {
    branch_values(repo, "gtHeldBase")
}

/// The branch a needs-rebase mark's conflict was with, `branch.<b>.gtConflict`,
/// so `gt sync` can tell a conflict it already reported from a new one.
fn conflicts(repo: &gix::Repository) -> HashMap<String, String> {
    branch_values(repo, "gtConflict")
}

/// The remote commit gt last reconciled each branch with, `branch.<b>.gtSynced`:
/// what it last pushed there, or last took from there. The local branch is that
/// commit plus whatever was done locally since, so it holds no edits of its own
/// while it carries the same patch.
fn synced(repo: &gix::Repository) -> HashMap<String, String> {
    branch_values(repo, "gtSynced")
}

/// Each tracked branch's configured upstream: (branch.<b>.remote, branch.<b>.merge).
fn upstreams(repo: &gix::Repository, branches: &HashSet<String>) -> HashMap<String, (String, String)> {
    let cfg = repo.config_snapshot();
    let get =
        |b: &str, k: &str| cfg.string(format!("branch.{b}.{k}").as_str()).map(|v| v.to_string()).unwrap_or_default();
    branches.iter().map(|b| (b.clone(), (get(b, "remote"), get(b, "merge")))).collect()
}

pub struct Ctx {
    pub info: RepoInfo,
    pub store: Store,
    pub remote: String,
    pub refs: Refs,
    pub worktrees: HashMap<String, PathBuf>,
    /// Worktrees `gt park` left with no branch, this one included.
    pub parked: Vec<Parked>,
    /// Review branches that still exist locally.
    pub reviews: Vec<Review>,
    rebase_marks: HashMap<String, (String, Option<String>)>,
    held_bases: HashMap<String, String>,
    conflicts: HashMap<String, String>,
    synced: HashMap<String, String>,
    upstreams: HashMap<String, (String, String)>,
    lock: Option<Lock>,
    gh: OnceCell<Client>,
}

impl Ctx {
    /// Mutating commands take gh-stack's locks before reading state so the
    /// snapshot they modify can't be changed underneath them.
    pub fn new(mutating: bool) -> Result<Ctx> {
        let repo = git::open()?;
        let info = git::repo_info(&repo)?;
        let lock = if mutating { Some(Lock::acquire(&info.common_dir)?) } else { None };
        let mut reviews = reviews(&repo);
        let marked: HashSet<String> = reviews.iter().map(|r| r.branch.clone()).collect();
        let store = Store::load(&info.common_dir, &marked)?;
        let remote = std::env::var("GT_REMOTE").unwrap_or_else(|_| "origin".into());
        let tracked = tracked(&store, &reviews);
        let refs = Refs::load(&repo, &remote, &tracked)?;
        reviews.retain(|r| refs.heads.contains_key(&r.branch));
        let worktrees = git::worktrees(&info.common_dir);
        let parked = git::parked(&info.common_dir);
        let upstreams = upstreams(&repo, &tracked);
        let rebase_marks = rebase_marks(&repo);
        let held_bases = held_bases(&repo);
        let conflicts = conflicts(&repo);
        let synced = synced(&repo);
        Ok(Ctx {
            info,
            store,
            remote,
            refs,
            worktrees,
            parked,
            reviews,
            rebase_marks,
            held_bases,
            conflicts,
            synced,
            upstreams,
            lock,
            gh: OnceCell::new(),
        })
    }

    pub fn gh(&self) -> Result<&Client> {
        if let Some(c) = self.gh.get() {
            return Ok(c);
        }
        let urls = git::remote_urls(&self.remote);
        let url = urls
            .iter()
            .find(|u| crate::github::parse_remote(u).is_some())
            .or(urls.first())
            .ok_or_else(|| anyhow!("no remote named {}", self.remote))?;
        let client = Client::new(url)?;
        Ok(self.gh.get_or_init(|| client))
    }

    pub fn reload(&mut self) -> Result<()> {
        // A fresh handle so ref and object caches see what git just wrote.
        let repo = git::open()?;
        self.info = git::repo_info(&repo)?;
        let mut reviews = reviews(&repo);
        let tracked = tracked(&self.store, &reviews);
        self.refs = Refs::load(&repo, &self.remote, &tracked)?;
        reviews.retain(|r| self.refs.heads.contains_key(&r.branch));
        self.reviews = reviews;
        self.worktrees = git::worktrees(&self.info.common_dir);
        self.parked = git::parked(&self.info.common_dir);
        self.upstreams = upstreams(&repo, &tracked);
        self.rebase_marks = rebase_marks(&repo);
        self.held_bases = held_bases(&repo);
        self.conflicts = conflicts(&repo);
        self.synced = synced(&repo);
        Ok(())
    }

    /// Whether `gt sync` skipped this branch on a conflict and it hasn't moved since.
    pub fn needs_rebase(&self, branch: &str) -> bool {
        self.rebase_marks.get(branch).is_some_and(|(sha, _)| self.refs.head(branch) == Some(sha.as_str()))
    }

    /// The commit a marked or held branch still sits on: its parent's tip from
    /// before the parent was restacked. It belongs below the branch and everything above it.
    pub fn rebase_base(&self, branch: &str) -> Option<&str> {
        if !self.needs_rebase(branch) {
            let base = self.held_bases.get(branch)?;
            return self.refs.head(branch).is_some_and(|tip| git::is_ancestor(base, tip)).then_some(base.as_str());
        }
        match &self.rebase_marks.get(branch)?.1 {
            Some(base) => Some(base),
            None => self.refs.heads.get(branch)?.parents.first().map(String::as_str),
        }
    }

    /// Marks `branch` as needing a hand rebase, at its current tip. `base` is
    /// the commit its own commits sit on, when known; `conflict` is the
    /// branch it conflicted with, when known.
    pub fn mark_needs_rebase(&mut self, branch: &str, base: Option<&str>, conflict: Option<&str>) -> Result<()> {
        let Some(c) = self.refs.heads.get(branch) else { return Ok(()) };
        // With one commit of its own the base is the tip's parent, so the tip alone says it.
        let base = base.filter(|b| c.parents.first().map(String::as_str) != Some(*b)).map(str::to_string);
        let value = match &base {
            Some(b) => format!("{} {b}", c.sha),
            None => c.sha.clone(),
        };
        git::run(&["config", &format!("branch.{branch}.gtNeedsRebase"), &value])?;
        self.rebase_marks.insert(branch.to_string(), (c.sha.clone(), base));
        match conflict {
            Some(fp) => {
                git::run(&["config", &format!("branch.{branch}.gtConflict"), fp])?;
                self.conflicts.insert(branch.to_string(), fp.to_string());
            }
            None => self.clear_conflict(branch),
        }
        Ok(())
    }

    /// Whether `branch` is still marked as needing a rebase for a conflict with
    /// `onto`: its tip hasn't moved and it conflicted with that same branch.
    pub fn known_conflict(&self, branch: &str, onto: &str) -> bool {
        self.needs_rebase(branch) && self.conflicts.get(branch).is_some_and(|b| b == onto)
    }

    /// Drops a branch's needs-rebase mark, if it has one.
    pub fn clear_needs_rebase(&mut self, branch: &str) {
        if self.rebase_marks.remove(branch).is_some() {
            let _ = git::run(&["config", "--unset", &format!("branch.{branch}.gtNeedsRebase")]);
        }
        self.clear_conflict(branch);
    }

    fn clear_conflict(&mut self, branch: &str) {
        if self.conflicts.remove(branch).is_some() {
            let _ = git::run(&["config", "--unset", &format!("branch.{branch}.gtConflict")]);
        }
    }

    /// Records that sync held `branch` in place, with its own commits sitting on `base`.
    pub fn mark_held(&mut self, branch: &str, base: &str) -> Result<()> {
        git::run(&["config", &format!("branch.{branch}.gtHeldBase"), base])?;
        self.held_bases.insert(branch.to_string(), base.to_string());
        Ok(())
    }

    /// Drops a branch's held mark, if it has one.
    pub fn clear_held(&mut self, branch: &str) {
        if self.held_bases.remove(branch).is_some() {
            let _ = git::run(&["config", "--unset", &format!("branch.{branch}.gtHeldBase")]);
        }
    }

    /// The remote commit gt last pushed to or took from `branch`, if any.
    pub fn synced(&self, branch: &str) -> Option<&str> {
        self.synced.get(branch).map(String::as_str)
    }

    /// Records that `branch` is now reconciled with `sha` on the remote.
    pub fn set_synced(&mut self, branch: &str, sha: &str) -> Result<()> {
        if self.synced(branch) != Some(sha) {
            git::run(&["config", &format!("branch.{branch}.gtSynced"), sha])?;
            self.synced.insert(branch.to_string(), sha.to_string());
        }
        Ok(())
    }

    /// Points each branch's upstream at the same-named branch on the remote,
    /// which is what `gh pr view`/`gh pr status` and editors use to find its PR.
    /// Only touches branches that exist on the remote and aren't already set up.
    pub fn ensure_upstreams<'a>(&self, branches: impl IntoIterator<Item = &'a str>) {
        for b in branches {
            if !self.refs.heads.contains_key(b) || !self.refs.remote.contains_key(b) {
                continue;
            }
            let want = (self.remote.clone(), format!("refs/heads/{b}"));
            if self.upstreams.get(b) == Some(&want) {
                continue;
            }
            let upstream = format!("--set-upstream-to={}", self.remote_ref(b));
            if let Err(e) = git::run(&["branch", "--quiet", &upstream, b]) {
                crate::ui::warn(&format!("couldn't set upstream of {b}: {e:#}"));
            }
        }
    }

    /// Every stacked branch and trunk across all stacks.
    pub fn all_branches(&self) -> Vec<String> {
        let mut v: Vec<String> = tracked(&self.store, &[]).into_iter().collect();
        v.sort();
        v
    }

    pub fn save(&mut self) -> Result<()> {
        let lock = self.lock.as_ref().ok_or_else(|| anyhow!("internal: save without lock"))?;
        self.store.save(lock)
    }

    pub fn current(&self) -> Result<&str> {
        if let Some(b) = self.info.current_branch.as_deref() {
            return Ok(b);
        }
        match self.parked_here() {
            Some(p) => bail!(
                "this worktree is parked on {} with no branch; `gt co <branch>` picks one up, `gt create` starts one on {}",
                p.trunk,
                p.trunk
            ),
            None => bail!("HEAD is detached"),
        }
    }

    /// This worktree's park mark, if `gt park` left it with no branch.
    pub fn parked_here(&self) -> Option<&Parked> {
        self.parked.iter().find(|p| p.worktree == self.info.toplevel)
    }

    /// Index of the stack containing the current branch.
    pub fn current_stack(&self) -> Result<usize> {
        let cur = self.current()?;
        self.store.file.find(cur).ok_or_else(|| anyhow!("{cur} is not part of a stack (see `gt ls`, `gt track`)"))
    }

    pub fn remote_ref(&self, branch: &str) -> String {
        format!("refs/remotes/{}/{branch}", self.remote)
    }

    /// Where a review branch's PR head was last fetched to: the remote-tracking
    /// branch, or for a fork PR, `refs/gt/pull/<N>`.
    pub fn review_ref(&self, r: &Review) -> String {
        match r.fork_pr() {
            Some(n) => format!("refs/gt/pull/{n}"),
            None => self.remote_ref(&r.branch),
        }
    }

    /// The commit at `review_ref`, if it's been fetched.
    pub fn review_tip(&self, r: &Review) -> Option<&str> {
        match r.fork_pr() {
            Some(n) => self.refs.pulls.get(&n),
            None => self.refs.remote.get(&r.branch),
        }
        .map(String::as_str)
    }

    /// The commit a stack's bottom branch should be rebased onto: the remote trunk when known.
    pub fn trunk_tip(&self, trunk: &str) -> Result<String> {
        self.refs
            .remote
            .get(trunk)
            .or_else(|| self.refs.heads.get(trunk).map(|c| &c.sha))
            .cloned()
            .ok_or_else(|| anyhow!("trunk branch {trunk} not found locally or on {}", self.remote))
    }

    /// Worktree (other than this one) where `branch` is checked out.
    pub fn other_worktree(&self, branch: &str) -> Option<&PathBuf> {
        self.worktrees.get(branch).filter(|p| **p != self.info.toplevel)
    }

    /// Move a branch to `new`, keeping any worktree that has it checked out in step.
    /// `reason` heads the reflog entry (`gt history` reads it back as the action).
    pub fn set_branch(&self, branch: &str, old: Option<&str>, new: &str, reason: &str) -> Result<()> {
        if let Some(wt) = self.worktrees.get(branch) {
            let out =
                git::run_raw(Some(wt), &["reset", "--keep", "--quiet", new], None, &[("GIT_REFLOG_ACTION", reason)])?;
            if !out.ok {
                bail!(
                    "couldn't move {branch} in worktree {} (local changes in the way?): {}",
                    wt.display(),
                    out.stderr.trim()
                );
            }
            if *wt != self.info.toplevel {
                crate::ui::info(&format!("updated checked-out {branch} in {}", wt.display()));
            }
            return Ok(());
        }
        let refname = format!("refs/heads/{branch}");
        let mut args = vec!["update-ref", "-m", reason, refname.as_str(), new];
        if let Some(o) = old {
            args.push(o);
        }
        git::run(&args)?;
        Ok(())
    }

    /// Which PR query to use for each branch in a stack (by number when known, else by head).
    /// `include_merged` adds merged branches that still exist locally (prune candidates).
    pub fn pr_queries(&self, si: usize, include_merged: bool) -> Vec<(String, PrQuery)> {
        self.store.file.stacks[si]
            .branches
            .iter()
            .filter(|b| !b.merged() || (include_merged && self.refs.heads.contains_key(&b.branch)))
            .map(|b| {
                let q = match b.pr_number() {
                    Some(n) => PrQuery::Number(n),
                    None => PrQuery::Head(b.branch.clone()),
                };
                (b.branch.clone(), q)
            })
            .collect()
    }

    pub fn default_trunk(&self) -> String {
        git::run(&["symbolic-ref", "--short", &format!("refs/remotes/{}/HEAD", self.remote)])
            .ok()
            .and_then(|s| s.split_once('/').map(|(_, b)| b.to_string()))
            .unwrap_or_else(|| "main".into())
    }
}
