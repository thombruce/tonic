//! `tonic rm` / `tonic cd` worktree-resolution integration tests (#50).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::string_slice
)]

mod common;
use common::{Scratch, stderr, stdout};

/// The repo's local branch names.
fn branches(s: &Scratch) -> Vec<String> {
    s.git(&["branch", "--format=%(refname:short)"])
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn rm_auto_deletes_an_empty_branch() {
    let s = Scratch::new();
    s.tonic(&["add", "scratch"]); // no commit → empty branch
    let out = s.tonic(&["rm", "scratch"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        !branches(&s).iter().any(|b| b == "scratch"),
        "an empty branch should be auto-deleted on rm:\n{:?}",
        branches(&s)
    );
}

#[test]
fn rm_keeps_a_branch_that_has_commits() {
    let s = Scratch::new();
    s.tonic(&["add", "work"]);
    s.commit_in(&s.wt("work"), "wc"); // real commit → not empty
    let out = s.tonic(&["rm", "work"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        branches(&s).iter().any(|b| b == "work"),
        "a branch with commits must be kept (needs explicit -d):\n{:?}",
        branches(&s)
    );
}

#[test]
fn rm_of_a_detached_worktree_deletes_no_branch() {
    let s = Scratch::new();
    s.tonic(&["add", "foo"]); // empty branch — would auto-delete if attached
    // detach: the worktree no longer has a branch checked out
    s.git_in(&s.wt("foo"), &["switch", "-q", "--detach", "HEAD"]);
    let out = s.tonic(&["rm", "foo", "-f"]);
    assert!(out.status.success(), "{}", stderr(&out));
    // no branch was checked out, so nothing is auto-deleted — foo survives
    assert!(
        branches(&s).iter().any(|b| b == "foo"),
        "a detached worktree's rm must not delete any branch:\n{:?}",
        branches(&s)
    );
}

#[test]
fn rm_auto_deletes_an_empty_branch_stacked_on_a_descendant() {
    let s = Scratch::new();
    s.tonic(&["add", "a"]);
    s.commit_in(&s.wt("a"), "ac");
    s.tonic_in(&s.wt("a"), &["add", "b"]); // off a, no own commit → empty vs its base a
    let out = s.tonic(&["rm", "b"]);
    assert!(out.status.success(), "{}", stderr(&out));
    // measured against its recorded base (a), b is empty → auto-deleted (#78);
    // measuring against the trunk alone (the original #52) missed this case.
    assert!(
        !branches(&s).iter().any(|b| b == "b"),
        "an empty branch stacked on a descendant should be auto-deleted:\n{:?}",
        branches(&s)
    );
}

#[test]
fn rm_auto_deletes_an_empty_branch_from_inside_its_own_worktree() {
    let s = Scratch::new();
    s.tonic(&["add", "a"]);
    s.commit_in(&s.wt("a"), "ac");
    s.tonic_in(&s.wt("a"), &["add", "b"]); // b off a, empty
    // the common path: finish up, run rm from *inside* the worktree being removed.
    // emptiness must be decided before removal — cwd is gone afterwards.
    let out = s.tonic_in(&s.wt("b"), &["rm", "b", "-f"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        !branches(&s).iter().any(|x| x == "b"),
        "empty branch should be deleted even when removing its own worktree:\n{:?}",
        branches(&s)
    );
}

#[test]
fn rm_keeps_a_stacked_branch_with_its_own_commit() {
    let s = Scratch::new();
    s.tonic(&["add", "a"]);
    s.commit_in(&s.wt("a"), "ac");
    s.tonic_in(&s.wt("a"), &["add", "b"]);
    s.commit_in(&s.wt("b"), "bc"); // b has a commit of its own beyond a
    let out = s.tonic(&["rm", "b", "-f"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        branches(&s).iter().any(|b| b == "b"),
        "a stacked branch with its own commit must be kept:\n{:?}",
        branches(&s)
    );
}

#[test]
fn rm_is_blocked_by_a_failing_pre_remove_hook() {
    let s = Scratch::new();
    // pre_remove is fatal: a failing hook must block rm (nothing removed yet).
    std::fs::write(
        s.repo.join("tonic.toml"),
        "[[hooks]]\nevent = \"pre_remove\"\nrun = \"exit 4\"\n",
    )
    .unwrap();
    s.tonic(&["add", "foo"]);
    let out = s.tonic(&["rm", "foo", "-f"]);
    assert!(!out.status.success(), "a failing pre_remove must block rm");
    assert!(
        s.wt("foo").exists(),
        "the worktree must survive a blocked rm"
    );
}

#[test]
fn rm_removes_a_worktree() {
    let s = Scratch::new();
    s.tonic(&["add", "foo"]);
    assert!(s.wt("foo").exists());
    let out = s.tonic(&["rm", "foo", "-f"]);
    assert!(out.status.success());
    assert!(!s.wt("foo").exists(), "worktree not removed");
}

#[test]
fn rm_resolves_a_detached_worktree_by_name() {
    let s = Scratch::new();
    s.tonic(&["add", "foo"]);
    // detach HEAD in the worktree: its branch label no longer matches "foo"
    s.git_in(&s.wt("foo"), &["switch", "-q", "--detach", "HEAD"]);
    let out = s.tonic(&["rm", "foo", "-f"]);
    assert!(
        out.status.success(),
        "rm couldn't resolve a detached worktree"
    );
    assert!(!s.wt("foo").exists());
}

#[test]
fn cd_prints_the_worktree_path() {
    let s = Scratch::new();
    s.tonic(&["add", "foo"]);
    let out = s.tonic(&["cd", "foo"]);
    assert!(out.status.success());
    assert!(
        stdout(&out).trim().ends_with("repo-foo"),
        "cd printed unexpected path:\n{}",
        stdout(&out)
    );
}

#[test]
fn rm_current_returns_to_the_parent_worktree() {
    let s = Scratch::new();
    s.tonic(&["add", "a"]);
    s.commit_in(&s.wt("a"), "ac");
    s.tonic_in(&s.wt("a"), &["add", "b"]);
    s.commit_in(&s.wt("b"), "bc");
    // remove b from inside its own worktree: b is stacked on a, which has its own
    // worktree, so the return path is a's worktree — not main (#42).
    let out = s.tonic_in(&s.wt("b"), &["rm", "b", "-f"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stdout(&out).trim().ends_with("repo-a"),
        "should drop back to the parent worktree a, not main:\n{}",
        stdout(&out)
    );
}

#[test]
fn rm_current_falls_back_to_trunk_when_parent_has_no_worktree() {
    let s = Scratch::new();
    s.tonic(&["add", "a"]);
    s.commit_in(&s.wt("a"), "ac");
    s.tonic_in(&s.wt("a"), &["add", "b"]);
    s.commit_in(&s.wt("b"), "bc");
    // remove a's worktree but keep branch a — b's parent now exists without a worktree
    s.git(&["worktree", "remove", s.wt("a").to_str().unwrap()]);
    // rm b from inside: no parent worktree to drop back to → fall back to the trunk
    let out = s.tonic_in(&s.wt("b"), &["rm", "b", "-f"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stdout(&out).trim().ends_with("/repo"),
        "should fall back to the trunk worktree when the parent has none:\n{}",
        stdout(&out)
    );
}

#[test]
fn rm_of_the_current_worktree_prints_a_fallback_path() {
    let s = Scratch::new();
    s.tonic(&["add", "foo"]);
    // remove foo while standing in it — stdout should carry a path to cd to
    let out = s.tonic_in(&s.wt("foo"), &["rm", "foo", "-f"]);
    assert!(out.status.success());
    let path = stdout(&out);
    assert!(!path.trim().is_empty(), "no fallback path printed");
    assert!(
        path.contains("repo"),
        "fallback should be the main worktree:\n{path}"
    );
}

#[test]
fn shell_wrapper_cds_out_even_when_rm_fails_after_removing() {
    // `rm -d` removes the worktree, then git refuses to delete the unmerged
    // branch: the wrapper must still cd out of the deleted dir, and keep the
    // failing exit status.
    let s = Scratch::new();
    s.tonic(&["add", "-b", "feat"]);
    s.commit_in(&s.wt("feat"), "f1");
    let bin = std::path::Path::new(env!("CARGO_BIN_EXE_tonic"))
        .parent()
        .unwrap();
    for shell in ["bash", "zsh"] {
        if std::process::Command::new(shell)
            .arg("-c")
            .arg("true")
            .output()
            .is_err()
        {
            continue; // not installed
        }
        if !s.wt("feat").exists() {
            s.tonic(&["add", "feat"]);
        }
        let out = std::process::Command::new(shell)
            .arg("-c")
            .arg(format!(
                "eval \"$(tonic shell-init {shell})\"; tonic rm -d feat; echo \"rc=$? pwd=$PWD\""
            ))
            .current_dir(s.wt("feat"))
            .env(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            )
            .env("HOME", s.root_join(""))
            .env("XDG_CONFIG_HOME", s.root_join(".config"))
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .output()
            .unwrap();
        let o = stdout(&out);
        assert!(o.contains("rc=1 "), "{shell}: {o}{}", stderr(&out));
        assert!(
            o.contains(&format!(
                "pwd={}\n",
                // tonic prints git's real path (/private/var/… on macOS)
                std::fs::canonicalize(&s.repo).unwrap().display()
            )),
            "{shell}: {o}"
        );
    }
}

#[test]
fn shell_wrapper_fails_when_the_cd_fails() {
    // tonic printing a path the cd can't reach (here a stub on PATH) must fail
    // the call, so `tonic cd x && make` doesn't run in the wrong dir.
    let s = Scratch::new();
    let stub = s.root_join("stub");
    std::fs::create_dir(&stub).unwrap();
    std::fs::write(stub.join("tonic"), "#!/bin/sh\necho /nonexistent/dir\n").unwrap();
    std::fs::set_permissions(
        stub.join("tonic"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    for shell in ["bash", "zsh"] {
        if std::process::Command::new(shell)
            .arg("-c")
            .arg("true")
            .output()
            .is_err()
        {
            continue; // not installed
        }
        let out = std::process::Command::new(shell)
            .arg("-c")
            .arg(format!(
                "eval \"$({} shell-init {shell})\"; PATH={}:$PATH; tonic cd x && echo RAN; echo rc=$?",
                env!("CARGO_BIN_EXE_tonic"),
                stub.display()
            ))
            .current_dir(&s.repo)
            .env("HOME", s.root_join(""))
            .output()
            .unwrap();
        let o = stdout(&out);
        assert!(!o.contains("RAN") && !o.contains("rc=0"), "{shell}: {o}");
    }
}
