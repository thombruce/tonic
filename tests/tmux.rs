//! tmux mode (#125): a session per worktree, switched to by tonic's lateral
//! moves. Driven against a real tmux server on a private socket, through a shim
//! on PATH that logs every call and fakes the client side (tests have no
//! attached client): `list-clients` reports one viewer, `fake` (none once
//! `no_client()` is called, plus a `broken` one after `broken_client()`), and
//! `switch-client` is a no-op (that fails for `broken`). Skipped when tmux
//! isn't installed.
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
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static N: AtomicUsize = AtomicUsize::new(0);

struct Tmux {
    s: Scratch,
    real: String,
    /// Kept short: a unix socket path is capped at ~108 bytes.
    sock: PathBuf,
    bin: PathBuf,
    log: PathBuf,
}

impl Tmux {
    /// A repo with tmux mode on, or `None` (skip) without tmux installed.
    fn new() -> Option<Self> {
        let which = Command::new("sh")
            .args(["-c", "command -v tmux"])
            .output()
            .unwrap();
        if !which.status.success() {
            eprintln!("tmux not installed; skipping");
            return None;
        }
        let real = String::from_utf8(which.stdout).unwrap().trim().to_string();
        let s = Scratch::new();
        std::fs::write(s.repo.join(".git/tonic.toml"), "tmux = true\n").unwrap();
        let sock = PathBuf::from(format!(
            "/tmp/tonic-t{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let bin = s.root_join("fakebin");
        std::fs::create_dir(&bin).unwrap();
        let shim = bin.join("tmux");
        std::fs::write(
            &shim,
            format!(
                "#!/bin/sh\necho \"$*\" >> \"$TMUX_LOG\"\ncase \"$1\" in\n  switch-client) [ \"$3\" = broken ] && exit 1; exit 0 ;;\n  list-clients) [ -e \"$TMUX_LOG.noclient\" ] || echo fake; [ -e \"$TMUX_LOG.broken\" ] && echo broken; exit 0 ;;\nesac\nexec {real} -S {} \"$@\"\n",
                sock.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let log = s.root_join("tmux.log");
        let t = Tmux {
            s,
            real,
            sock,
            bin,
            log,
        };
        t.cmd(&["new-session", "-d", "-s", "keepalive"]); // a server to talk to
        Some(t)
    }

    /// Real tmux on the private server; returns trimmed stdout.
    fn cmd(&self, args: &[&str]) -> String {
        let out = Command::new(&self.real)
            .arg("-S")
            .arg(&self.sock)
            .args(args)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// `name start-dir` of every session, sorted.
    fn sessions(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .cmd(&["list-sessions", "-F", "#{session_name} #{session_path}"])
            .lines()
            .map(String::from)
            .collect();
        v.sort();
        v
    }

    fn has_session_at(&self, name: &str, dir: &Path) -> bool {
        self.sessions()
            .contains(&format!("{name} {}", dir.display()))
    }

    /// A new session started in `dir`; returns its pane id (for `$TMUX_PANE`).
    fn session(&self, name: &str, dir: &Path) -> String {
        self.cmd(&["new-session", "-d", "-s", name, "-c", dir.to_str().unwrap()]);
        self.cmd(&["display", "-p", "-t", &format!("={name}:"), "#{pane_id}"])
    }

    /// From now on, no client is viewing any session.
    fn no_client(&self) {
        std::fs::write(format!("{}.noclient", self.log.display()), "").unwrap();
    }

    /// From now on, a second client views every session, and switching it fails.
    fn broken_client(&self) {
        std::fs::write(format!("{}.broken", self.log.display()), "").unwrap();
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// Run tonic in `dir`, inside tmux (in `pane`) or outside (`None`);
    /// `Some("")` is inside tmux with no `$TMUX_PANE`.
    fn run(&self, dir: &Path, args: &[&str], pane: Option<&str>) -> Output {
        let path = format!("{}:{}", self.bin.display(), std::env::var("PATH").unwrap());
        let tmux_env = format!("{},1,0", self.sock.display());
        let log = self.log.to_str().unwrap();
        let mut env = vec![("PATH", path.as_str()), ("TMUX_LOG", log)];
        if let Some(p) = pane {
            env.push(("TMUX", tmux_env.as_str()));
            if !p.is_empty() {
                env.push(("TMUX_PANE", p));
            }
        }
        self.s.tonic_env(dir, args, &env)
    }

    /// `run`, asserting success.
    fn tonic(&self, dir: &Path, args: &[&str], pane: Option<&str>) -> Output {
        let out = self.run(dir, args, pane);
        assert!(out.status.success(), "tonic {args:?}: {}", stderr(&out));
        out
    }
}

impl Drop for Tmux {
    fn drop(&mut self) {
        self.cmd(&["kill-server"]);
        let _ = std::fs::remove_file(&self.sock);
    }
}

#[test]
fn add_inside_tmux_switches_to_a_new_session_instead_of_printing() {
    let Some(t) = Tmux::new() else { return };
    let pane = t.cmd(&["display", "-p", "-t", "=keepalive:", "#{pane_id}"]);
    let out = t.tonic(&t.s.repo, &["add", "-b", "feat/v1.2"], Some(&pane));
    assert_eq!(stdout(&out), "", "a switch prints no path to cd to");
    // named after the worktree dir, `.` sanitized; found by its start dir
    assert!(t.has_session_at("repo-feat-v1_2", &t.s.wt("feat/v1.2")));
    assert!(
        t.log().contains("switch-client -c fake -t $"),
        "{}",
        t.log()
    );

    // arriving again reuses it, even under another name (found by dir)
    t.cmd(&["rename-session", "-t", "=repo-feat-v1_2", "renamed"]);
    let out = t.tonic(&t.s.repo, &["cd", "feat/v1.2"], Some(&pane));
    assert_eq!(stdout(&out), "");
    assert_eq!(t.sessions().len(), 2, "{:?}", t.sessions());
}

#[test]
fn outside_tmux_or_mode_off_prints_the_path() {
    let Some(t) = Tmux::new() else { return };
    t.tonic(&t.s.repo, &["add", "-b", "feat"], None);
    let out = t.tonic(&t.s.repo, &["cd", "feat"], None);
    assert_eq!(stdout(&out).trim(), t.s.wt("feat").to_str().unwrap());
    assert_eq!(t.sessions().len(), 1, "no session made outside tmux");

    std::fs::write(t.s.repo.join(".git/tonic.toml"), "").unwrap();
    let pane = t.cmd(&["display", "-p", "-t", "=keepalive:", "#{pane_id}"]);
    let out = t.tonic(&t.s.repo, &["cd", "feat"], Some(&pane));
    assert_eq!(stdout(&out).trim(), t.s.wt("feat").to_str().unwrap());
    assert_eq!(t.log(), "", "mode off never calls tmux");
}

#[test]
fn rm_kills_the_worktree_session_inside_or_outside_tmux() {
    let Some(t) = Tmux::new() else { return };
    for b in ["a", "b"] {
        t.tonic(&t.s.repo, &["add", "-b", b], None);
        t.session(&format!("repo-{b}"), &t.s.wt(b));
    }
    t.tonic(&t.s.repo, &["rm", "a"], None);
    assert!(!t.has_session_at("repo-a", &t.s.wt("a")));

    let pane = t.cmd(&["display", "-p", "-t", "=keepalive:", "#{pane_id}"]);
    let out = t.tonic(&t.s.repo, &["rm", "b"], Some(&pane));
    assert_eq!(stdout(&out), "");
    assert_eq!(t.sessions().len(), 1, "{:?}", t.sessions());
}

#[test]
fn rm_of_your_own_session_switches_away_then_kills_it() {
    let Some(t) = Tmux::new() else { return };
    t.tonic(&t.s.repo, &["add", "-b", "feat"], None);
    let pane = t.session("repo-feat", &t.s.wt("feat"));

    let out = t.tonic(&t.s.wt("feat"), &["rm", "feat"], Some(&pane));
    assert_eq!(stdout(&out), "", "{}", stderr(&out));
    assert!(!t.s.wt("feat").exists());
    // switched to the trunk worktree's session (created), then killed ours
    assert!(t.has_session_at("repo", &t.s.repo), "{:?}", t.sessions());
    assert!(!t.sessions().iter().any(|s| s.starts_with("repo-feat ")));
    let log = t.log();
    let switch = log.find("switch-client").unwrap();
    let kill = log.find("kill-session").unwrap();
    assert!(switch < kill, "switch before kill:\n{log}");
}

#[test]
fn rm_of_the_current_worktree_from_a_surviving_session_still_prints_the_path() {
    let Some(t) = Tmux::new() else { return };
    t.tonic(&t.s.repo, &["add", "-b", "feat"], None);
    // the pane's session started in the trunk, but the pane is cd'd into feat
    let pane = t.session("repo", &t.s.repo);

    let out = t.tonic(&t.s.wt("feat"), &["rm", "feat"], Some(&pane));
    assert_eq!(
        stdout(&out).trim(),
        t.s.repo.to_str().unwrap(),
        "cd out of the deleted dir"
    );
    assert!(!t.log().contains("switch-client"), "{}", t.log());
}

#[test]
fn rm_whose_branch_delete_fails_keeps_your_own_session() {
    let Some(t) = Tmux::new() else { return };
    t.tonic(&t.s.repo, &["add", "-b", "feat"], None);
    t.s.commit_in(&t.s.wt("feat"), "f1"); // unmerged → `branch -d` refuses
    let pane = t.session("repo-feat", &t.s.wt("feat"));
    t.cmd(&[
        "new-session",
        "-d",
        "-s",
        "extra",
        "-c",
        t.s.wt("feat").to_str().unwrap(),
    ]);

    let out = t.run(&t.s.wt("feat"), &["rm", "-d", "feat"], Some(&pane));
    assert!(!out.status.success());
    assert!(!t.s.wt("feat").exists(), "the worktree itself was removed");
    // the pane still gets its way out of the deleted dir
    assert_eq!(stdout(&out).trim(), t.s.repo.to_str().unwrap());
    // the other session went; ours stays (no switch), so you see the error
    let names: Vec<String> = t
        .sessions()
        .iter()
        .map(|s| s.split(' ').next().unwrap().into())
        .collect();
    assert_eq!(names, ["keepalive", "repo-feat"]);
    assert!(!t.log().contains("switch-client"), "{}", t.log());
}

#[test]
fn inside_tmux_without_a_pane_id_neither_switches_nor_kills() {
    let Some(t) = Tmux::new() else { return };
    t.tonic(&t.s.repo, &["add", "-b", "feat"], None);
    t.session("repo-feat", &t.s.wt("feat"));

    let out = t.tonic(&t.s.repo, &["cd", "feat"], Some(""));
    assert_eq!(stdout(&out).trim(), t.s.wt("feat").to_str().unwrap());
    t.tonic(&t.s.repo, &["rm", "feat"], Some(""));
    assert!(
        t.sessions().iter().any(|s| s.starts_with("repo-feat ")),
        "can't tell which is ours, so none killed"
    );
}

#[test]
fn a_session_nobody_is_viewing_moves_no_client() {
    let Some(t) = Tmux::new() else { return };
    t.tonic(&t.s.repo, &["add", "-b", "feat"], None);
    t.no_client();
    let pane = t.cmd(&["display", "-p", "-t", "=keepalive:", "#{pane_id}"]);
    let out = t.tonic(&t.s.repo, &["cd", "feat"], Some(&pane));
    assert_eq!(stdout(&out).trim(), t.s.wt("feat").to_str().unwrap());
    assert!(!t.log().contains("switch-client"), "{}", t.log());
}

#[test]
fn a_stale_pane_id_neither_switches_nor_kills() {
    let Some(t) = Tmux::new() else { return };
    t.tonic(&t.s.repo, &["add", "-b", "feat"], None);
    t.session("repo-feat", &t.s.wt("feat"));

    // $TMUX and $TMUX_PANE set, but the server doesn't know the pane
    let out = t.tonic(&t.s.repo, &["cd", "feat"], Some("%999"));
    assert_eq!(stdout(&out).trim(), t.s.wt("feat").to_str().unwrap());
    t.tonic(&t.s.repo, &["rm", "feat"], Some("%999"));
    assert!(
        t.sessions().iter().any(|s| s.starts_with("repo-feat ")),
        "can't tell which is ours, so none killed"
    );
}

#[test]
fn one_client_moving_counts_as_switched() {
    let Some(t) = Tmux::new() else { return };
    t.tonic(&t.s.repo, &["add", "-b", "feat"], None);
    t.broken_client();
    let pane = t.cmd(&["display", "-p", "-t", "=keepalive:", "#{pane_id}"]);
    let out = t.tonic(&t.s.repo, &["cd", "feat"], Some(&pane));
    assert_eq!(stdout(&out), "", "a moved client mustn't also be cd'd");
    assert!(stderr(&out).contains("broken"), "{}", stderr(&out));
}

#[test]
fn a_kept_session_is_always_reported() {
    let Some(t) = Tmux::new() else { return };
    t.tonic(&t.s.repo, &["add", "-b", "feat"], None);
    t.s.commit_in(&t.s.wt("feat"), "f1"); // unmerged → `branch -d` refuses
    let pane = t.session("repo-feat", &t.s.wt("feat"));

    // our session started in feat, but the pane has moved to the trunk
    let out = t.run(&t.s.repo, &["rm", "-d", "feat"], Some(&pane));
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("kept this tmux session"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn going_to_your_own_session_prints_the_path() {
    let Some(t) = Tmux::new() else { return };
    t.tonic(&t.s.repo, &["add", "-b", "feat"], None);
    // our session started in feat, but the pane has cd'd to the trunk
    let pane = t.session("repo-feat", &t.s.wt("feat"));
    let out = t.tonic(&t.s.repo, &["cd", "feat"], Some(&pane));
    assert_eq!(stdout(&out).trim(), t.s.wt("feat").to_str().unwrap());
    assert!(!t.log().contains("switch-client"), "{}", t.log());
}

#[test]
fn rm_keeps_your_session_unless_every_viewer_moved() {
    let Some(t) = Tmux::new() else { return };
    t.tonic(&t.s.repo, &["add", "-b", "feat"], None);
    let pane = t.session("repo-feat", &t.s.wt("feat"));
    t.broken_client();

    let out = t.tonic(&t.s.wt("feat"), &["rm", "feat"], Some(&pane));
    assert!(t.log().contains("switch-client -c fake"), "{}", t.log());
    // the broken viewer stayed, so the session stays and the pane gets the cd
    assert!(t.sessions().iter().any(|s| s.starts_with("repo-feat ")));
    assert_eq!(stdout(&out).trim(), t.s.repo.to_str().unwrap());
    assert!(
        stderr(&out).contains("kept this tmux session"),
        "{}",
        stderr(&out)
    );
}
