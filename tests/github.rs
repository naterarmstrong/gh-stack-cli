//! Flows that talk to GitHub, against the fake in `common/fake_github.rs`:
//! submit, sync, get, clear-merged and log.

mod common;

use common::{World, line_of, write_in};
use std::path::PathBuf;

/// feat-a ← feat-b, submitted: two PRs (#1, #2) linked as GitHub stack #1.
fn submitted() -> World {
    let w = World::with_github();
    w.create("feat-a", "a.rs", "a\n");
    w.create("feat-b", "b.rs", "b\n");
    w.gt_ok(&["submit"]);
    w
}

/// Another clone of origin set up like the first, for `gt get`.
fn second_clone(w: &World) -> PathBuf {
    let dir = w.tmp.path().join("other");
    w.git_in(w.tmp.path(), &["clone", "--quiet", w.origin.to_str().unwrap(), dir.to_str().unwrap()]);
    w.git_in(&dir, &["config", "remote.origin.url", &common::remote_url()]);
    w.git_in(&dir, &["config", &format!("url.{}.insteadOf", w.origin.display()), &common::remote_url()]);
    dir
}

#[test]
fn submit_pushes_opens_prs_and_links_the_stack() {
    let w = World::with_github();
    w.write("a.rs", "a\n");
    w.gt_ok(&["create", "feat-a", "-am", "Add a\n\nWhy a matters."]);
    w.create("feat-b", "b.rs", "b\n");
    let out = w.gt_ok(&["submit", "--draft"]);

    assert_eq!(w.remote_head("feat-a"), w.head("feat-a"));
    assert_eq!(w.remote_head("feat-b"), w.head("feat-b"));
    let prs = w.gh().prs();
    assert_eq!(prs.len(), 2);
    let a = w.gh().pr_for("feat-a");
    let b = w.gh().pr_for("feat-b");
    assert_eq!(
        (a.base.as_str(), a.title.as_str(), a.body.as_str(), a.draft),
        ("main", "Add a", "Why a matters.", true)
    );
    assert_eq!((b.base.as_str(), b.title.as_str()), ("feat-a", "Add b.rs"));

    let stacks = w.gh().stacks();
    assert_eq!(stacks.len(), 1);
    assert_eq!(stacks[0].prs, vec![a.number, b.number]);

    let s = w.state();
    assert_eq!(s["stacks"][0]["number"], 1);
    assert_eq!(w.branch_state("feat-a")["pullRequest"]["number"], a.number);
    assert_eq!(w.branch_state("feat-b")["pullRequest"]["url"], "https://github.com/acme/widgets/pull/2");
    assert_eq!(w.config("branch.feat-a.gtSynced"), w.head("feat-a"));
    assert_eq!(w.config("branch.feat-b.merge").as_deref(), Some("refs/heads/feat-b"));
    // Top of the stack first.
    assert!(out.stdout.find("pull/2").unwrap() < out.stdout.find("pull/1").unwrap(), "{out:?}");
    assert!(out.stderr.contains("linked stack #1"), "{out:?}");

    let ls = w.gt_ok(&["ls"]);
    let line = line_of(&ls.stdout, "feat-a");
    assert!(line.contains("#1") && !line.contains("pushed"), "{ls:?}");
}

#[test]
fn resubmitting_force_pushes_without_new_prs() {
    let w = submitted();
    w.gt_ok(&["bottom"]);
    w.write("a.rs", "a2\n");
    w.gt_ok(&["modify", "-a"]);
    let ls = w.gt_ok(&["ls"]);
    assert!(line_of(&ls.stdout, "feat-a").contains("needs push"), "{ls:?}");
    w.gh().clear_requests();

    w.gt_ok(&["submit"]);
    assert_eq!(w.remote_head("feat-a"), w.head("feat-a"));
    assert_eq!(w.remote_head("feat-b"), w.head("feat-b"));
    assert_eq!(w.gh().prs().len(), 2);
    assert_eq!(w.gh().stacks().len(), 1);
    assert!(w.gh().queries().iter().all(|q| !q.starts_with("mutation")), "nothing to create or retarget");
}

#[test]
fn submit_retargets_and_relinks_after_an_insert() {
    let w = submitted();
    w.gt_ok(&["bottom"]);
    w.create("feat-mid", "m.rs", "m\n");
    let out = w.gt_ok(&["submit"]);
    assert!(out.stderr.contains("retargeting #2 onto feat-mid"), "{out:?}");
    let mid = w.gh().pr_for("feat-mid");
    assert_eq!(mid.base, "feat-a");
    assert_eq!(w.gh().pr(2).base, "feat-mid");
    // GitHub's stack is [1, 2]; local is [1, 3, 2], which only --relink fixes.
    assert!(out.stderr.contains("--relink"), "{out:?}");
    assert_eq!(w.gh().stacks()[0].prs, vec![1, 2]);

    w.gt_ok(&["submit", "--relink"]);
    let stacks = w.gh().stacks();
    assert_eq!(stacks.len(), 1);
    assert_eq!(stacks[0].prs, vec![1, mid.number, 2]);
    assert_eq!(w.state()["stacks"][0]["number"], stacks[0].number);
}

#[test]
fn submit_adds_new_top_branches_to_the_existing_stack() {
    let w = submitted();
    w.create("feat-c", "c.rs", "c\n");
    w.gt_ok(&["submit"]);
    let c = w.gh().pr_for("feat-c");
    assert_eq!(c.base, "feat-b");
    assert_eq!(w.gh().stacks()[0].prs, vec![1, 2, c.number]);
}

#[test]
fn submit_wont_overwrite_a_push_it_never_saw() {
    let w = submitted();
    w.teammate_push("feat-a", "a.rs", "theirs\n", true);
    w.git(&["fetch", "--quiet", "origin"]);
    w.gt_ok(&["bottom"]);
    w.write("a.rs", "mine\n");
    w.gt_ok(&["modify", "-a"]);

    let out = w.gt_err(&["submit"]);
    assert!(out.stderr.contains("feat-a changed on origin since gt last synced"), "{out:?}");
    assert_eq!(w.show("origin/feat-a", "a.rs").as_deref(), Some("theirs\n"));
    assert_eq!(w.show(&w.remote_head("feat-a").unwrap(), "a.rs").as_deref(), Some("theirs\n"));
}

#[test]
fn submit_prefer_local_overwrites_a_push_sync_kept_local_over() {
    let w = submitted();
    w.teammate_push("feat-a", "a.rs", "theirs\n", true);
    w.gt_ok(&["bottom"]);
    w.write("a.rs", "mine\n");
    w.gt_ok(&["modify", "-a"]);

    // Sync keeps local and points at both ways out, not at a plain submit that would refuse.
    let out = w.gt_ok(&["sync"]);
    assert!(out.stderr.contains("`gt submit --prefer-local`"), "{out:?}");
    assert!(!out.stderr.contains("feat-a changed locally"), "{out:?}");
    let out = w.gt_err(&["submit"]);
    assert!(out.stderr.contains("--prefer-local"), "{out:?}");

    let out = w.gt_ok(&["submit", "--prefer-local"]);
    assert!(out.stderr.contains("overwriting feat-a on origin"), "{out:?}");
    assert_eq!(w.remote_head("feat-a"), w.head("feat-a"));
    assert_eq!(w.show(&w.remote_head("feat-a").unwrap(), "a.rs").as_deref(), Some("mine\n"));
}

#[test]
fn submit_prefer_local_wont_overwrite_a_push_it_never_fetched() {
    let w = submitted();
    w.teammate_push("feat-a", "a.rs", "theirs\n", true);
    w.gt_ok(&["bottom"]);
    w.write("a.rs", "mine\n");
    w.gt_ok(&["modify", "-a"]);
    w.gt_ok(&["sync"]);
    let late = w.teammate_push("feat-a", "a.rs", "later\n", true);

    w.gt_err(&["submit", "--prefer-local"]);
    assert_eq!(w.remote_head("feat-a").as_deref(), Some(late.as_str()));
}

#[test]
fn sync_prunes_a_merged_bottom_and_restacks_onto_trunk() {
    let w = submitted();
    let landed = w.merge_pr(1);
    let out = w.gt_ok(&["sync"]);

    assert!(out.stderr.contains("feat-a merged (#1)"), "{out:?}");
    assert!(out.stderr.contains("deleted merged branch feat-a"), "{out:?}");
    assert_eq!(w.head("feat-a"), None);
    assert_eq!(w.head("main").as_deref(), Some(landed.as_str()), "local trunk fast-forwarded");
    assert_eq!(w.parent("feat-b"), landed);
    assert_eq!(w.count("main..feat-b"), 1);
    assert!(out.stderr.contains("feat-b changed locally and aren't pushed"), "{out:?}");
    assert_ne!(w.remote_head("feat-b"), w.head("feat-b"), "sync never pushes");
    assert_eq!(w.branch_state("feat-a")["pullRequest"]["merged"], true);

    // Submit now pushes the restack and points #2 at main.
    let out = w.gt_ok(&["submit"]);
    assert!(out.stderr.contains("retargeting #2 onto main"), "{out:?}");
    assert_eq!(w.gh().pr(2).base, "main");
    assert_eq!(w.remote_head("feat-b"), w.head("feat-b"));
}

#[test]
fn sync_moves_off_a_merged_branch_before_deleting_it() {
    let w = submitted();
    w.merge_pr(1);
    w.gt_ok(&["bottom"]);
    let out = w.gt_ok(&["sync"]);
    assert!(out.stderr.contains("moved to feat-b"), "{out:?}");
    assert_eq!(w.current(), "feat-b");
    assert_eq!(w.head("feat-a"), None);
}

#[test]
fn sync_reports_a_fully_merged_stack() {
    let w = submitted();
    w.merge_pr(1);
    w.gt_ok(&["sync"]);
    w.gt_ok(&["submit"]);
    w.merge_pr(2);
    let out = w.gt_ok(&["sync"]);
    assert!(out.stderr.contains("stack on main is fully merged"), "{out:?}");
    assert_eq!(w.current(), "main");
    assert_eq!(w.head("feat-b"), None);
    assert_eq!(w.show("main", "b.rs").as_deref(), Some("b\n"));
    assert!(w.stacks().is_empty(), "the merged stack is dropped from state: {:?}", w.stacks());
}

#[test]
fn sync_keeps_a_merged_branch_that_differs_from_what_merged() {
    let w = submitted();
    w.merge_pr(1);
    w.gt_ok(&["bottom"]);
    w.write("a.rs", "unpushed\n");
    w.gt_ok(&["modify", "-a"]);
    let out = w.gt_ok(&["sync"]);
    assert!(out.stderr.contains("feat-a merged at"), "{out:?}");
    assert!(out.stderr.contains("keeping it"), "{out:?}");
    assert!(w.head("feat-a").is_some());
}

#[test]
fn sync_deletes_a_merged_branch_the_pr_moved_past_before_merging() {
    let w = submitted();
    // A bot pushes a fix and the PR merges before this clone ever fetches it.
    w.teammate_push("feat-a", "a.rs", "fixed by bot\n", false);
    let local = w.head("feat-a").unwrap();
    w.merge_pr(1);

    let out = w.gt_ok(&["sync"]);
    assert!(out.stderr.contains(&format!("deleted merged branch feat-a (was {})", &local[..8])), "{out:?}");
    assert_eq!(w.head("feat-a"), None);
}

#[test]
fn sync_deletes_a_merged_branch_rewritten_on_the_remote_using_push_history() {
    let w = submitted();
    // Nothing here records the old head: only GitHub's push history does.
    w.git(&["config", "--unset", "branch.feat-a.gtSynced"]);
    w.teammate_push("feat-a", "a.rs", "rewritten\n", true);
    w.merge_pr(1);

    let out = w.gt_ok(&["sync"]);
    assert!(out.stderr.contains("deleted merged branch feat-a"), "{out:?}");
    assert_eq!(w.head("feat-a"), None);
}

#[test]
fn sync_sees_a_reset_onto_the_remote_then_an_amend_as_built_on_it() {
    let w = submitted();
    w.teammate_push("feat-a", "a.rs", "theirs\n", true);
    w.git(&["fetch", "--quiet", "origin"]);
    w.gt_ok(&["bottom"]);
    w.git(&["reset", "--quiet", "--hard", "origin/feat-a"]);
    w.write("a.rs", "theirs, then mine\n");
    w.gt_ok(&["modify", "-a"]);

    let out = w.gt_ok(&["sync"]);
    assert!(!out.stderr.contains("changed both locally"), "{out:?}");
    assert_eq!(w.show("feat-a", "a.rs").as_deref(), Some("theirs, then mine\n"));
    assert_eq!(w.config("branch.feat-a.gtSynced"), w.remote_head("feat-a"));
    w.gt_ok(&["submit"]);
    assert_eq!(w.remote_head("feat-a"), w.head("feat-a"));
}

#[test]
fn sync_reports_a_closed_pr_once() {
    let w = submitted();
    w.gh().update(1, |p| p.state = "CLOSED".into());
    let out = w.gt_ok(&["sync"]);
    assert!(out.stderr.contains("feat-a's PR #1 was closed without merging; `gt delete feat-a`"), "{out:?}");
    let out = w.gt_ok(&["sync"]);
    assert!(!out.stderr.contains("closed without merging"), "{out:?}");

    // Reopened, then closed again: reported again.
    w.gh().update(1, |p| p.state = "OPEN".into());
    w.gt_ok(&["sync"]);
    w.gh().update(1, |p| p.state = "CLOSED".into());
    let out = w.gt_ok(&["sync"]);
    assert!(out.stderr.contains("closed without merging"), "{out:?}");
}

#[test]
fn sync_unlinks_a_pr_github_no_longer_has() {
    let w = submitted();
    w.edit_branch_state("feat-a", |b| b["pullRequest"]["number"] = 99.into());
    let out = w.gt_ok(&["sync"]);
    assert!(out.stderr.contains("feat-a's PR #99 no longer exists on GitHub; unlinked it"), "{out:?}");
    assert!(!out.stderr.contains("Could not resolve"), "{out:?}");

    // Looked up by name from then on, which finds its real PR.
    let out = w.gt_ok(&["sync"]);
    assert!(!out.stderr.contains("#99"), "{out:?}");
    assert_eq!(w.branch_state("feat-a")["pullRequest"]["number"], 1);
}

#[test]
fn sync_fetches_the_rest_when_a_branch_is_gone_from_the_remote() {
    let w = submitted();
    let theirs = w.teammate_push("feat-b", "b.rs", "fixed by bot\n", false);
    w.git_in(&w.teammate(), &["push", "--quiet", "origin", "--delete", "feat-a"]);

    let out = w.gt_ok(&["sync"]);
    assert!(out.stderr.contains("feat-a is gone from origin; fetching the rest"), "{out:?}");
    assert!(out.stderr.contains("pulled remote changes into feat-b"), "{out:?}");
    assert_eq!(w.show("feat-b", "b.rs").as_deref(), Some("fixed by bot\n"));
    assert_eq!(w.config("branch.feat-b.gtSynced").as_deref(), Some(theirs.as_str()));
}

#[test]
fn sync_takes_a_teammates_push_when_local_is_unedited() {
    let w = submitted();
    let theirs = w.teammate_push("feat-a", "a.rs", "fixed by bot\n", false);
    let out = w.gt_ok(&["sync"]);
    assert!(out.stderr.contains("pulled remote changes into feat-a"), "{out:?}");

    // Folded back into one commit, on the same base, with the bot's change.
    assert_eq!(w.count("main..feat-a"), 1);
    assert_eq!(w.show("feat-a", "a.rs").as_deref(), Some("fixed by bot\n"));
    assert_eq!(w.config("branch.feat-a.gtSynced").as_deref(), Some(theirs.as_str()));
    assert_eq!(w.parent("feat-b"), w.head("feat-a").unwrap());
    assert_eq!(w.read("b.rs"), "b\n");
}

#[test]
fn sync_tracks_prs_stacked_on_top_from_another_clone() {
    let w = submitted();
    let other = second_clone(&w);
    assert!(w.gt_in(&other, &["get", "2"]).ok());
    write_in(&other, "c.rs", "c\n");
    w.git_in(&other, &["add", "c.rs"]);
    assert!(w.gt_in(&other, &["create", "feat-c", "-m", "Add c"]).ok());
    assert!(w.gt_in(&other, &["submit"]).ok());
    let c = w.gh().pr_for("feat-c");
    assert_eq!(w.gh().stacks()[0].prs, vec![1, 2, c.number]);

    let out = w.gt_ok(&["sync"]);
    assert!(out.stderr.contains("tracking feat-c from GitHub stack #1"), "{out:?}");
    assert_eq!(w.stacks(), vec![vec!["feat-a", "feat-b", "feat-c"]]);
    assert_eq!(w.branch_state("feat-c")["pullRequest"]["number"], c.number);
    assert_eq!(w.head("feat-c"), w.remote_head("feat-c"));
    assert_eq!(w.parent("feat-c"), w.head("feat-b").unwrap());

    // Already tracked: a second sync adds nothing.
    let again = w.gt_ok(&["sync"]);
    assert!(!again.stderr.contains("tracking"), "{again:?}");
}

#[test]
fn sync_takes_a_push_onto_a_multi_commit_branch_as_it_is() {
    let w = submitted();
    w.gt_ok(&["bottom"]);
    w.write("a.rs", "second\n");
    w.gt_ok(&["modify", "-a", "--new-commit", "-m", "Second"]);
    w.gt_ok(&["submit"]);
    let theirs = w.teammate_push("feat-a", "a.rs", "fixed by bot\n", false);

    let out = w.gt_ok(&["sync"]);
    assert!(out.stderr.contains("pulled remote changes into feat-a"), "{out:?}");
    // Their commit lands on top of ours, unfolded.
    assert_eq!(w.head("feat-a").unwrap(), theirs);
    assert_eq!(w.count("main..feat-a"), 3);
    assert_eq!(w.parent("feat-b"), theirs);
}

#[test]
fn sync_keeps_local_when_both_sides_changed() {
    let w = submitted();
    w.teammate_push("feat-a", "a.rs", "theirs\n", true);
    w.gt_ok(&["bottom"]);
    w.write("a.rs", "mine\n");
    w.gt_ok(&["modify", "-a"]);

    let out = w.gt_ok(&["sync"]);
    assert!(out.stderr.contains("feat-a changed both locally and on origin"), "{out:?}");
    assert_eq!(w.show("feat-a", "a.rs").as_deref(), Some("mine\n"));

    let out = w.gt_ok(&["sync", "--prefer-remote"]);
    assert!(out.stderr.contains("pulled remote changes into feat-a"), "{out:?}");
    assert_eq!(w.show("feat-a", "a.rs").as_deref(), Some("theirs\n"));
}

#[test]
fn sync_uses_githubs_push_history_without_a_sync_record() {
    let w = submitted();
    w.git(&["config", "--unset", "branch.feat-a.gtSynced"]);
    let theirs = w.teammate_push("feat-a", "a.rs", "force-pushed\n", true);
    // Some other fetch already brought the new commit in, so the tracking ref says nothing.
    w.git(&["fetch", "--quiet", "origin"]);

    let out = w.gt_ok(&["sync"]);
    assert!(out.stderr.contains("pulled remote changes into feat-a"), "{out:?}");
    assert_eq!(w.head("feat-a").as_deref(), Some(theirs.as_str()));
    assert!(w.gh().queries().iter().any(|q| q.contains("HEAD_REF_FORCE_PUSHED_EVENT")), "asked for push history");
}

#[test]
fn sync_skips_a_conflicting_branch_and_marks_it() {
    let w = submitted();
    w.advance_main("a.rs", "conflicting\n");
    let a = w.head("feat-a").unwrap();
    let out = w.gt_ok(&["sync"]);

    assert!(out.stderr.contains("skipped feat-a: it conflicts with main"), "{out:?}");
    assert!(out.stderr.contains("need a rebase"), "{out:?}");
    assert_eq!(w.head("feat-a").as_deref(), Some(a.as_str()), "left where it was");
    assert_eq!(w.config("branch.feat-a.gtNeedsRebase").as_deref(), Some(a.as_str()));
    assert_eq!(w.parent("feat-b"), a);
    assert!(!w.common_dir().join("rebase-merge").exists(), "sync never stops for a conflict");
    let ls = w.gt_ok(&["ls"]);
    assert!(line_of(&ls.stdout, "feat-a").contains("needs rebase"), "{ls:?}");

    // Fixing it by hand: restack --trunk starts a rebase, abort leaves the mark.
    w.gt_ok(&["bottom"]);
    assert_eq!(w.gt(&["restack", "--trunk"]).code, 1);
    w.write("a.rs", "resolved\n");
    w.git(&["add", "a.rs"]);
    w.gt_ok(&["continue"]);
    // The mark only counts while the tip is unchanged. (Its config key outlives it for the
    // bottom branch, which the follow-up restack never lists as clean.)
    let ls = w.gt_ok(&["ls"]);
    assert!(!ls.stdout.contains("needs rebase"), "{ls:?}");
    assert_eq!(w.parent("feat-a"), w.git(&["rev-parse", "origin/main"]));
    assert_eq!(w.parent("feat-b"), w.head("feat-a").unwrap());
}

#[test]
fn sync_stays_quiet_about_a_conflict_it_already_marked() {
    let w = submitted();
    w.advance_main("a.rs", "conflicting\n");
    let a = w.head("feat-a").unwrap();
    w.gt_ok(&["sync"]);

    // main moves on without touching the conflict: feat-a stays marked, and sync says nothing of it.
    w.advance_main("other.rs", "other\n");
    let out = w.gt_ok(&["sync"]);
    assert!(!out.stderr.contains("skipped feat-a"), "{out:?}");
    assert!(!out.stderr.contains("need a rebase"), "{out:?}");
    assert_eq!(w.head("feat-a").as_deref(), Some(a.as_str()), "left where it was");
    assert_eq!(w.config("branch.feat-a.gtNeedsRebase").as_deref(), Some(a.as_str()));
    assert!(line_of(&out.stdout, "feat-a").contains("needs rebase"), "{out:?}");
}

#[test]
fn sync_reports_a_marked_branch_again_only_once_you_move_it() {
    let w = World::with_github();
    w.create("feat-a", "a.rs", "a\n");
    w.write("x.rs", "x\n");
    w.gt_ok(&["modify", "-a"]);
    w.create("feat-b", "b.rs", "b\n");
    w.gt_ok(&["submit"]);
    w.advance_main("a.rs", "conflicting\n");
    w.gt_ok(&["sync"]);

    // Now it conflicts in x.rs too, but still with main: not news.
    w.advance_main("x.rs", "conflicting\n");
    let out = w.gt_ok(&["sync"]);
    assert!(!out.stderr.contains("skipped feat-a"), "{out:?}");
    assert!(!out.stderr.contains("need a rebase"), "{out:?}");

    // Amending the branch makes any conflict after it news.
    w.gt_ok(&["bottom"]);
    w.write("b2.rs", "more\n");
    w.git(&["add", "b2.rs"]);
    w.git(&["commit", "--quiet", "--amend", "--no-edit"]);
    let out = w.gt_ok(&["sync"]);
    assert!(out.stderr.contains("skipped feat-a: it conflicts with main"), "{out:?}");
}

#[test]
fn sync_reports_a_marked_branch_again_once_it_conflicts_with_another_branch() {
    let w = submitted();
    w.advance_main("b.rs", "conflicting\n");
    let out = w.gt_ok(&["sync"]);
    assert!(out.stderr.contains("skipped feat-b: it conflicts with feat-a"), "{out:?}");

    // feat-a lands, so feat-b now sits on main and conflicts with it instead.
    w.merge_pr(w.gh().pr_for("feat-a").number);
    let out = w.gt_ok(&["sync"]);
    assert!(out.stderr.contains("skipped feat-b: it conflicts with main"), "{out:?}");
    assert!(out.stderr.contains("need a rebase"), "{out:?}");
}

#[test]
fn sync_stays_quiet_after_aborting_the_same_conflict() {
    let w = submitted();
    w.advance_main("a.rs", "conflicting\n");
    w.git(&["fetch", "--quiet", "origin"]);
    w.gt_ok(&["bottom"]);
    assert_eq!(w.gt(&["restack", "--trunk"]).code, 1);
    w.gt_ok(&["abort"]);

    let out = w.gt_ok(&["sync"]);
    assert!(!out.stderr.contains("skipped feat-a"), "{out:?}");
    assert!(line_of(&out.stdout, "feat-a").contains("needs rebase"), "{out:?}");
}

/// feat-a ← feat-b ← feat-c ← feat-d, unsubmitted, with feat-c skipped by sync on a conflict.
fn stack_with_a_marked_branch() -> World {
    let w = World::with_github();
    w.create("feat-a", "a.rs", "a\n");
    w.create("feat-b", "b.rs", "b\n");
    w.create("feat-c", "c.rs", "c\n");
    w.create("feat-d", "d.rs", "d\n");
    w.advance_main("c.rs", "conflicting\n");
    w.gt_ok(&["sync"]);
    assert!(w.config("branch.feat-c.gtNeedsRebase").is_some());
    w
}

#[test]
fn submit_skip_conflicts_stops_below_a_marked_branch() {
    let w = stack_with_a_marked_branch();
    let (c, d) = (w.head("feat-c"), w.head("feat-d"));
    w.gt_ok(&["bottom"]);

    let out = w.gt_ok(&["submit", "--skip-conflicts"]);
    assert!(out.stderr.contains("stopped at feat-c"), "{out:?}");
    assert_eq!(w.gh().prs().len(), 2);
    assert_eq!(w.gh().pr_for("feat-b").base, "feat-a");
    assert_eq!(w.remote_head("feat-b"), w.head("feat-b"));
    assert_eq!((w.remote_head("feat-c"), w.remote_head("feat-d")), (None, None));
    assert_eq!((w.head("feat-c"), w.head("feat-d")), (c, d), "left where they were");
    assert_eq!(w.current(), "feat-a");
    assert!(!w.common_dir().join("rebase-merge").exists());
    let ls = w.gt_ok(&["ls"]);
    assert!(line_of(&ls.stdout, "feat-c").contains("needs rebase"), "{ls:?}");
}

#[test]
fn submit_skip_conflicts_works_from_above_the_marked_branch() {
    let w = stack_with_a_marked_branch();
    assert_eq!(w.current(), "feat-d");
    w.gt_ok(&["submit", "--skip-conflicts"]);
    assert_eq!(w.gh().prs().len(), 2);
    assert_eq!(w.remote_head("feat-d"), None);
}

#[test]
fn submit_skip_conflicts_leaves_shared_branches_above_alone() {
    let w = World::with_github();
    w.create("feat-a", "a.rs", "a\n");
    w.create("feat-b", "b.rs", "b\n");
    w.create("feat-c", "c.rs", "c\n");
    w.gt_ok(&["submit"]);
    let c = w.remote_head("feat-c");
    w.advance_main("c.rs", "conflicting\n");
    w.gt_ok(&["sync"]);

    w.gt_ok(&["submit", "--skip-conflicts"]);
    assert_eq!(w.remote_head("feat-a"), w.head("feat-a"));
    assert_eq!(w.remote_head("feat-b"), w.head("feat-b"));
    assert_eq!(w.remote_head("feat-c"), c);
}

#[test]
fn submit_skip_conflicts_stops_at_a_new_conflict_and_marks_it() {
    let w = World::with_github();
    w.create("feat-a", "shared.rs", "one\n");
    w.create("feat-b", "shared.rs", "two\n");
    w.git(&["checkout", "--quiet", "feat-a"]);
    w.write("shared.rs", "uno\n");
    w.git(&["commit", "--quiet", "-a", "--amend", "--no-edit"]);
    let b = w.head("feat-b").unwrap();

    w.gt_ok(&["submit", "--skip-conflicts"]);
    assert_eq!(w.remote_head("feat-a"), w.head("feat-a"));
    assert_eq!(w.remote_head("feat-b"), None);
    assert_eq!(w.config("branch.feat-b.gtNeedsRebase").as_deref(), Some(b.as_str()));
    assert!(!w.common_dir().join("rebase-merge").exists());
}

#[test]
fn submit_skip_conflicts_refuses_when_the_bottom_needs_a_rebase() {
    let w = World::with_github();
    w.create("feat-a", "a.rs", "a\n");
    w.create("feat-b", "b.rs", "b\n");
    w.advance_main("a.rs", "conflicting\n");
    w.gt_ok(&["sync"]);

    let out = w.gt_err(&["submit", "--skip-conflicts"]);
    assert!(out.stderr.contains("nothing to submit: feat-a needs a rebase"), "{out:?}");
    assert!(w.gh().prs().is_empty());
}

#[test]
fn submit_skip_conflicts_submits_the_whole_stack_when_nothing_conflicts() {
    let w = World::with_github();
    w.create("feat-a", "a.rs", "a\n");
    w.create("feat-b", "b.rs", "b\n");
    w.gt_ok(&["bottom"]);

    let out = w.gt_ok(&["submit", "--skip-conflicts"]);
    assert_eq!(w.gh().prs().len(), 2);
    assert!(!out.stderr.contains("stopped at"), "{out:?}");
    assert!(!out.stderr.contains("stay local"), "{out:?}");
}

/// feat-a ← feat-b ← feat-c, submitted, with feat-b amended so feat-b and feat-c need a push.
fn submitted_with_b_amended() -> World {
    let w = World::with_github();
    w.create("feat-a", "a.rs", "a\n");
    w.create("feat-b", "b.rs", "b\n");
    w.create("feat-c", "c.rs", "c\n");
    w.gt_ok(&["submit"]);
    w.git(&["checkout", "--quiet", "feat-b"]);
    w.write("b.rs", "b2\n");
    w.gt_ok(&["modify", "-a"]);
    w
}

#[test]
fn submit_only_pushes_just_the_current_branch() {
    let w = submitted_with_b_amended();
    let (a, c) = (w.remote_head("feat-a"), w.remote_head("feat-c"));

    let out = w.gt_ok(&["submit", "--only"]);
    assert_eq!(w.remote_head("feat-b"), w.head("feat-b"));
    assert_eq!((w.remote_head("feat-a"), w.remote_head("feat-c")), (a, c), "the others stay as they were");
    assert_ne!(w.remote_head("feat-c"), w.head("feat-c"), "restacked locally");
    assert!(out.stderr.contains("feat-c not pushed"), "{out:?}");
    assert!(line_of(&out.stdout, "feat-b").contains("/pull/"), "{out:?}");
    assert!(!out.stdout.contains("feat-a"), "{out:?}");
}

#[test]
fn submit_only_opens_a_pr_for_a_new_branch_on_top() {
    let w = submitted();
    w.create("feat-c", "c.rs", "c\n");
    w.git(&["checkout", "--quiet", "feat-a"]);
    w.write("a.rs", "a2\n");
    w.gt_ok(&["modify", "-a"]);
    let a = w.remote_head("feat-a");
    w.git(&["checkout", "--quiet", "feat-c"]);

    let out = w.gt_ok(&["submit", "--only"]);
    assert_eq!(w.gh().prs().len(), 3);
    assert_eq!(w.gh().pr_for("feat-c").base, "feat-b");
    assert_eq!(w.remote_head("feat-a"), a);
    assert!(out.stderr.contains("feat-a, feat-b not pushed, so the PR for feat-c"), "{out:?}");
}

#[test]
fn submit_only_refuses_when_a_branch_below_isnt_submitted() {
    let w = World::with_github();
    w.create("feat-a", "a.rs", "a\n");
    w.create("feat-b", "b.rs", "b\n");

    let out = w.gt_err(&["submit", "--only"]);
    assert!(out.stderr.contains("feat-a isn't submitted yet"), "{out:?}");
    assert!(w.gh().prs().is_empty());
    assert_eq!(w.remote_head("feat-b"), None);
}

#[test]
fn submit_only_skips_a_conflict_above() {
    let w = World::with_github();
    w.create("feat-a", "shared.rs", "one\n");
    w.create("feat-b", "shared.rs", "two\n");
    w.gt_ok(&["submit"]);
    let b = w.head("feat-b").unwrap();
    w.git(&["checkout", "--quiet", "feat-a"]);
    w.write("shared.rs", "uno\n");
    w.git(&["commit", "--quiet", "-a", "--amend", "--no-edit"]);

    w.gt_ok(&["submit", "--only"]);
    assert_eq!(w.remote_head("feat-a"), w.head("feat-a"));
    assert_eq!(w.head("feat-b").as_deref(), Some(b.as_str()), "left where it was");
    assert_eq!(w.config("branch.feat-b.gtNeedsRebase").as_deref(), Some(b.as_str()));
    assert!(!w.common_dir().join("rebase-merge").exists());
}

#[test]
fn submit_only_and_skip_conflicts_dont_mix() {
    let w = submitted();
    w.gt_err(&["submit", "--only", "--skip-conflicts"]);
}

#[test]
fn sync_offline_never_calls_github() {
    let w = submitted();
    let landed = w.advance_main("m.rs", "m\n");
    w.gh().clear_requests();
    w.gt_ok(&["sync", "--offline"]);
    assert!(w.gh().requests().is_empty(), "{:?}", w.gh().requests());
    assert_eq!(w.parent("feat-a"), landed);
}

#[test]
fn sync_only_touches_the_current_stack_unless_all() {
    let w = submitted();
    w.git(&["checkout", "--quiet", "main"]);
    w.create("other", "o.rs", "o\n");
    let landed = w.advance_main("m.rs", "m\n");
    let a = w.head("feat-a").unwrap();

    w.gt_ok(&["sync"]);
    assert_eq!(w.parent("other"), landed);
    assert_eq!(w.head("feat-a").unwrap(), a);

    w.gt_ok(&["sync", "--all"]);
    assert_eq!(w.parent("feat-a"), landed);
}

/// Checks `branch` out in a new worktree and gives its path.
fn worktree(w: &World, name: &str, branch: &str) -> PathBuf {
    let wt = w.tmp.path().join(name);
    w.git(&["worktree", "add", "--quiet", wt.to_str().unwrap(), branch]);
    wt
}

#[test]
fn sync_leaves_a_trunk_checked_out_in_another_worktree() {
    let w = submitted();
    let wt = worktree(&w, "wt", "main");
    let old_main = w.head("main").unwrap();
    let landed = w.advance_main("m.rs", "m\n");

    let out = w.gt_ok(&["sync"]);
    assert_eq!(w.head("main").as_deref(), Some(old_main.as_str()), "trunk in another worktree left alone");
    assert!(!wt.join("m.rs").exists(), "{out:?}");
    assert_eq!(w.parent("feat-a"), landed, "the stack still restacks onto the remote trunk");
    assert!(out.stderr.contains("checked out in another worktree"), "{out:?}");
    assert!(out.stderr.contains(&format!("main in {}", wt.display())), "{out:?}");
}

#[test]
fn sync_restacks_around_a_branch_checked_out_in_another_worktree() {
    let w = submitted();
    let wt = worktree(&w, "wt", "feat-a");
    let a = w.head("feat-a").unwrap();
    let b = w.head("feat-b").unwrap();
    let landed = w.advance_main("m.rs", "m\n");

    let out = w.gt_ok(&["sync"]);
    assert_eq!(w.head("feat-a").as_deref(), Some(a.as_str()), "{out:?}");
    assert_eq!(w.head("feat-b").as_deref(), Some(b.as_str()), "feat-b stays on feat-a where it is");
    assert!(out.stderr.contains(&format!("feat-a in {}", wt.display())), "{out:?}");
    assert!(w.config("branch.feat-a.gtNeedsRebase").is_none(), "held, not marked");

    // Sync in that worktree moves its own branch, and leaves feat-b, checked out here.
    let out = w.gt_in(&wt, &["sync"]);
    assert!(out.ok(), "{out:?}");
    assert_eq!(w.parent("feat-a"), landed);
    assert_eq!(w.head("feat-b").as_deref(), Some(b.as_str()), "{out:?}");
    assert!(out.stderr.contains(&format!("feat-b in {}", w.repo.display())), "{out:?}");

    assert_eq!(w.config("branch.feat-b.gtHeldBase").as_deref(), Some(a.as_str()));

    // Back here, feat-b follows with only its own commit, even after an amend.
    w.write("b.rs", "b2\n");
    w.gt_ok(&["modify", "-a"]);
    let out = w.gt_ok(&["sync"]);
    assert_eq!(w.parent("feat-b"), w.head("feat-a").unwrap(), "{out:?}");
    assert_eq!(w.count("feat-a..feat-b"), 1);
    assert_eq!(w.read("b.rs"), "b2\n");
    assert_eq!(w.config("branch.feat-b.gtHeldBase"), None, "cleared once it restacks");
}

#[test]
fn sync_leaves_a_push_to_a_branch_checked_out_in_another_worktree() {
    let w = submitted();
    worktree(&w, "wt", "feat-a");
    let a = w.head("feat-a").unwrap();
    w.teammate_push("feat-a", "a.rs", "fixed by bot\n", false);

    let out = w.gt_ok(&["sync"]);
    assert!(!out.stderr.contains("pulled remote changes"), "{out:?}");
    assert_eq!(w.head("feat-a").as_deref(), Some(a.as_str()));
    assert!(out.stderr.contains("feat-a in "), "{out:?}");
}

#[test]
fn get_pulls_down_a_whole_stack() {
    let w = submitted();
    let other = second_clone(&w);
    let out = w.gt_in(&other, &["get", "2"]);
    assert!(out.ok(), "{out:?}");
    assert!(out.stderr.contains("tracked 2 branch(es) on main"), "{out:?}");

    let branch = w.git_in(&other, &["branch", "--show-current"]);
    assert_eq!(branch, "feat-b");
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(other.join(".git/gh-stack")).unwrap()).unwrap();
    assert_eq!(state["stacks"][0]["number"], 1);
    let names: Vec<&str> =
        state["stacks"][0]["branches"].as_array().unwrap().iter().map(|b| b["branch"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["feat-a", "feat-b"]);
    assert_eq!(w.git_in(&other, &["rev-parse", "feat-a"]), w.head("feat-a").unwrap());
    assert_eq!(w.git_in(&other, &["config", "branch.feat-a.gtSynced"]), w.head("feat-a").unwrap());

    // Already tracked: just checks it out.
    let out = w.gt_in(&other, &["get", "feat-a"]);
    assert!(out.ok() && out.stderr.contains("already tracked"), "{out:?}");
    assert_eq!(w.git_in(&other, &["branch", "--show-current"]), "feat-a");
}

#[test]
fn get_a_lone_pr_and_edit_it() {
    let w = World::with_github();
    let dir = w.teammate();
    w.git_in(&dir, &["checkout", "--quiet", "-b", "their-fix"]);
    write_in(&dir, "fix.rs", "fix\n");
    w.git_in(&dir, &["add", "-A"]);
    w.git_in(&dir, &["commit", "--quiet", "-m", "Their fix"]);
    w.git_in(&dir, &["push", "--quiet", "origin", "their-fix"]);
    let n = w.gh().add_pr(common::fake_github::FakePr::new("their-fix", "main"));

    w.gt_ok(&["get", &format!("https://github.com/acme/widgets/pull/{n}")]);
    assert_eq!(w.current(), "their-fix");
    assert_eq!(w.stacks(), vec![vec!["their-fix"]]);
    w.write("fix.rs", "better fix\n");
    w.gt_ok(&["modify", "-a"]);
    w.gt_ok(&["submit"]);
    assert_eq!(w.show("origin/their-fix", "fix.rs").as_deref(), Some("better fix\n"));
    assert_eq!(w.gh().prs().len(), 1, "reused the existing PR");

    let out = w.gt_err(&["get", "99"]);
    assert!(out.stderr.contains("PR #99 not found"), "{out:?}");
}

#[test]
fn clear_merged_deletes_exactly_merged_branches() {
    let w = World::with_github();
    let push_branch = |name: &str, file: &str| {
        w.git(&["checkout", "--quiet", "-b", name, "main"]);
        w.commit(file, "x\n", name);
        w.git(&["push", "--quiet", "origin", name]);
        w.gh().add_pr(common::fake_github::FakePr::new(name, "main"))
    };
    let done = push_branch("done", "d.rs");
    let diverged = push_branch("diverged", "v.rs");
    push_branch("still-open", "s.rs");
    w.gh().merge(done);
    w.gh().merge(diverged);
    w.git(&["checkout", "--quiet", "diverged"]);
    w.commit("v.rs", "local only\n", "After merge");
    w.git(&["checkout", "--quiet", "done"]);

    let out = w.gt_ok(&["clear-merged", "-f"]);
    assert!(out.stderr.contains("diverged: #2 merged, but local"), "{out:?}");
    assert!(out.stderr.contains("1 local commit(s) not in the PR"), "{out:?}");
    assert_eq!(w.head("done"), None);
    assert_eq!(w.current(), "main", "moved off the deleted branch");
    assert!(w.head("diverged").is_some());
    assert!(w.head("still-open").is_some());
    assert!(w.remote_head("done").is_some(), "remote branches stay");

    w.gt_ok(&["cm", "-f", "-D"]);
    assert_eq!(w.head("diverged"), None);
    assert!(w.head("still-open").is_some());

    let out = w.gt_ok(&["cm", "-f"]);
    assert!(out.stderr.contains("no merged branches to delete"), "{out:?}");
}

#[test]
fn log_shows_pr_status() {
    let w = World::with_github();
    w.create("feat-a", "a.rs", "a\n");
    w.create("feat-b", "b.rs", "b\n");
    w.gt_ok(&["submit", "--draft"]);
    w.gh().update(1, |p| {
        p.draft = false;
        p.checks = Some("SUCCESS".into());
        p.review_decision = Some("APPROVED".into());
    });
    w.gh().update(2, |p| p.checks = Some("FAILURE".into()));

    let out = w.gt_ok(&["log"]);
    let a = line_of(&out.stdout, "feat-a");
    assert!(a.contains("#1") && a.contains("✓ checks") && a.contains("approved") && !a.contains("draft"), "{a}");
    let b = line_of(&out.stdout, "feat-b");
    assert!(b.contains("#2") && b.contains("draft") && b.contains("✗ checks"), "{b}");
    assert!(b.contains("Add b.rs"), "{b}");
}
