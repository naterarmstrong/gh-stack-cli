mod commands;
mod ctx;
mod git;
mod github;
mod history;
mod journal;
mod loc;
mod picker;
mod restack;
mod state;
mod ui;

use clap::{Parser, Subcommand};
use commands::Nav;

/// Fast, Graphite-style stacked PRs on top of gh-stack's state and GitHub's stacks API.
/// Built around one commit per branch; a branch with several treats each commit as a version.
#[derive(Parser)]
#[command(name = "gt", version)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Show every local stack and review branch with PR, CI and review status
    #[command(visible_alias = "l")]
    Log {
        /// Only the stack containing the current branch
        #[arg(short, long)]
        stack: bool,
    },
    /// Show every local stack and review branch, compactly, from local state only (no network)
    Ls {
        #[arg(short, long)]
        stack: bool,
    },
    /// Check out the branch above
    #[command(visible_alias = "u")]
    Up { steps: Option<usize> },
    /// Check out the branch below
    #[command(visible_alias = "d")]
    Down { steps: Option<usize> },
    /// Check out the top of the stack
    #[command(visible_alias = "t")]
    Top,
    /// Check out the bottom of the stack
    #[command(visible_alias = "b")]
    Bottom,
    /// Check out the stack's trunk
    Trunk,
    /// Check out a branch by name or PR number, or `-` for the last branch you were on
    /// (interactive picker if omitted)
    #[command(visible_alias = "co")]
    Checkout { target: Option<String> },
    /// Leave this worktree on the trunk's latest remote commit with no branch checked out,
    /// so it holds none. `gt sync` here keeps it on the tip; `gt co` or `gt create` picks a
    /// branch back up.
    Park {
        /// Trunk to park on (default: the current stack's trunk, else the remote's default branch)
        #[arg(long)]
        trunk: Option<String>,
    },
    /// Create a branch above the current one and commit staged changes to it
    #[command(visible_alias = "c")]
    Create {
        /// Branch name (derived from the message if omitted)
        name: Option<String>,
        #[arg(short, long)]
        message: Option<String>,
        /// Stage all changes first
        #[arg(short, long)]
        all: bool,
        /// Branch to create the new branch above (name or PR number) instead of the current one
        #[arg(long)]
        base: Option<String>,
    },
    /// Amend the current branch's commit (or add one, if it has several) and restack everything above it
    #[command(visible_alias = "m")]
    Modify {
        /// Stage all changes first
        #[arg(short, long)]
        all: bool,
        /// Replace the commit message (or, for a new commit, set it)
        #[arg(short, long)]
        message: Option<String>,
        /// Add a commit instead of amending a branch's only one. A branch with
        /// several commits always gets a new one.
        #[arg(long)]
        new_commit: bool,
    },
    /// Rebase each branch onto its parent (in memory, no checkouts)
    #[command(visible_alias = "r")]
    Restack {
        /// Also move the bottom branch onto the latest remote trunk
        #[arg(long)]
        trunk: bool,
    },
    /// Fold each branch in the stack down to one commit (content unchanged)
    Squash,
    /// Continue after resolving a restack conflict; returns you to where you started once done
    Continue,
    /// Abort a conflicted restack: undo the `git rebase`, mark the branch as needing a
    /// rebase, and return to the branch you were on
    Abort,
    /// Fetch, mark merged PRs, pull in remote fixes, restack onto trunk. Never pushes; use
    /// `gt submit` for that. Branches that conflict are left in place and marked as needing a
    /// rebase. Also moves review branches to their PR heads, overwriting local commits, and
    /// deletes review branches whose PR merged.
    #[command(visible_alias = "s")]
    Sync {
        #[arg(short, long)]
        all: bool,
        /// Keep local branches of merged PRs, review branches included
        #[arg(long)]
        no_prune: bool,
        /// When a branch changed both locally and remotely, take the remote
        #[arg(long)]
        prefer_remote: bool,
        /// Skip GitHub API calls (git fetch only)
        #[arg(long)]
        offline: bool,
    },
    /// Push the stack, create/retarget PRs, and link them as a GitHub stack
    #[command(visible_alias = "ss")]
    Submit {
        /// Create new PRs as drafts
        #[arg(long)]
        draft: bool,
        #[arg(long)]
        no_verify: bool,
        /// Replace the GitHub stack if it doesn't match the local order
        #[arg(long)]
        relink: bool,
        /// Submit every branch below the nearest one needing a rebase, from anywhere in the stack
        #[arg(long, conflicts_with = "only")]
        skip_conflicts: bool,
        /// Push and create or retarget the PR for the current branch alone; the branches below
        /// it must already be submitted
        #[arg(long)]
        only: bool,
        /// Push branches that changed on the remote since gt last synced, overwriting what's there
        #[arg(long)]
        prefer_local: bool,
    },
    /// Pull down a stack from GitHub by PR number, URL, or branch
    Get { target: String },
    /// Start tracking existing branches (bottom first) as a stack
    Track {
        branches: Vec<String>,
        #[arg(long)]
        trunk: Option<String>,
    },
    /// Delete a branch and everything above it in its stack, locally only (picker if omitted)
    #[command(visible_alias = "dl")]
    Delete {
        /// Lowest branch to delete (name or PR number)
        target: Option<String>,
        /// Don't ask for confirmation
        #[arg(short, long)]
        force: bool,
    },
    /// Forget a whole stack locally, yours or a review stack: delete its local branches and
    /// its entries in .git/gh-stack and .git/gt-stack (current branch's stack, or picker)
    Forget {
        /// Any branch in the stack (name or PR number)
        target: Option<String>,
        /// Don't ask for confirmation
        #[arg(short, long)]
        force: bool,
    },
    /// Delete every local branch whose PR merged (only if the branch is exactly what merged)
    #[command(name = "clear-merged", visible_alias = "cm")]
    ClearMerged {
        /// Don't ask for confirmation
        #[arg(short, long)]
        force: bool,
        /// Also delete branches whose local commit differs from what merged
        #[arg(short = 'D', long)]
        include_diverged: bool,
    },
    /// Check out a PR to review, read-only: `gt sync` moves it to the PR head (even after a
    /// force push, dropping local commits) but never restacks or pushes it. A stacked PR also
    /// pulls down the open, non-draft PRs below and above it, stopping at trunk or a draft.
    /// Without a target, pick from PRs where you're a requested reviewer (not via a team).
    #[command(visible_alias = "rv")]
    Review {
        /// Branch name, PR number, or PR URL
        target: Option<String>,
    },
    /// Track a PR of yours that a cloud agent keeps updating, as `gt get` does. A PR GitHub
    /// doesn't stack is tracked with the PRs its base chains it to, drafts included.
    /// Without a target, pick from your open PRs that have no local branch.
    Cloud {
        /// Branch name, PR number, or PR URL
        target: Option<String>,
    },
    /// Lines changed by a branch's commit, per file, split into src/test/doc/gen
    Loc {
        /// Branch, PR number, or any commit (defaults to the current branch)
        target: Option<String>,
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// A branch's commit, version by version, from its reflog: list the versions,
    /// diff them, or put the branch back on an earlier one
    #[command(visible_alias = "h", args_conflicts_with_subcommands = true)]
    History {
        #[command(subcommand)]
        action: Option<HistoryCmd>,
        /// Branch or PR number (defaults to the current branch)
        branch: Option<String>,
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Open a branch's PR in the browser
    #[command(visible_alias = "pr")]
    Open { target: Option<String> },
}

/// Versions are named `p3` or `3`; any commit works too.
#[derive(Subcommand)]
enum HistoryCmd {
    /// What a version changed over its own base (the PR as of that version)
    Show {
        version: String,
        /// Branch or PR number (defaults to the current branch)
        #[arg(short, long)]
        branch: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// What changed from one version to another, even across restacks.
    /// Defaults to the previous version against the current one; `base` is the other side's parent
    Compare {
        from: Option<String>,
        to: Option<String>,
        #[arg(short, long)]
        branch: Option<String>,
        /// Endpoints, trees and changed files instead of a diff
        #[arg(long)]
        json: bool,
    },
    /// Put the branch, or only the paths after `--`, back on an earlier version,
    /// then restack. The revert is itself a version, so it can be undone the same way
    Revert {
        version: String,
        #[arg(short, long)]
        branch: Option<String>,
        /// Take the version exactly as it was (its old base, or its files verbatim)
        /// instead of re-applying it onto the branch's current base
        #[arg(long)]
        exact: bool,
        /// Don't ask for confirmation
        #[arg(short, long)]
        yes: bool,
        #[arg(last = true)]
        paths: Vec<String>,
    },
}

fn main() {
    journal::start();
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            // --help and --version land here too, with code 0.
            let code = e.exit_code();
            journal::end(code, (code != 0).then(|| e.kind().to_string()).as_deref());
            e.exit()
        }
    };
    let res = match cli.cmd {
        Cmd::Log { stack } => commands::log(stack, false),
        Cmd::Ls { stack } => commands::log(stack, true),
        Cmd::Up { steps } => commands::nav(Nav::Up(steps.unwrap_or(1))),
        Cmd::Down { steps } => commands::nav(Nav::Down(steps.unwrap_or(1))),
        Cmd::Top => commands::nav(Nav::Top),
        Cmd::Bottom => commands::nav(Nav::Bottom),
        Cmd::Trunk => commands::nav(Nav::Trunk),
        Cmd::Checkout { target } => commands::checkout_cmd(target),
        Cmd::Park { trunk } => commands::park(trunk),
        Cmd::Create { name, message, all, base } => commands::create(name, message, all, base),
        Cmd::Modify { all, message, new_commit } => commands::modify(all, message, new_commit),
        Cmd::Restack { trunk } => commands::restack_cmd(trunk),
        Cmd::Squash => commands::squash_cmd(),
        Cmd::Continue => commands::continue_cmd(),
        Cmd::Abort => commands::abort_cmd(),
        Cmd::Sync { all, no_prune, prefer_remote, offline } => {
            commands::sync(commands::SyncOpts { all, no_prune, prefer_remote, offline })
        }
        Cmd::Submit { draft, no_verify, relink, skip_conflicts, only, prefer_local } => {
            commands::submit(draft, no_verify, relink, skip_conflicts, only, prefer_local)
        }
        Cmd::Get { target } => commands::get(target),
        Cmd::Track { branches, trunk } => commands::track(branches, trunk),
        Cmd::Delete { target, force } => commands::delete_upstack(target, force),
        Cmd::Forget { target, force } => commands::forget(target, force),
        Cmd::ClearMerged { force, include_diverged } => commands::clear_merged(force, include_diverged),
        Cmd::Review { target } => commands::review(target),
        Cmd::Cloud { target } => commands::cloud(target),
        Cmd::Loc { target, json } => commands::loc_cmd(target, json),
        Cmd::Open { target } => commands::open(target),
        Cmd::History { action, branch, json } => match action {
            None => commands::history_list(branch, json),
            Some(HistoryCmd::Show { version, branch, json }) => {
                commands::history_compare(Some("base".into()), Some(version), branch, json)
            }
            Some(HistoryCmd::Compare { from, to, branch, json }) => commands::history_compare(from, to, branch, json),
            Some(HistoryCmd::Revert { version, branch, exact, yes, paths }) => {
                commands::history_revert(version, branch, exact, yes, paths)
            }
        },
    };
    if let Err(e) = res {
        journal::print_line(true, &format!("{} {e:#}", ui::red("error:")));
        journal::end(1, Some(&format!("{e:#}")));
        std::process::exit(1);
    }
    journal::end(0, None);
}
