use anyhow::{Context, Result, anyhow, bail};
use owo_colors::{OwoColorize, Stream};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::process::Command;

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct Config {
    /// Path template for new worktrees, resolved relative to the repo's parent
    /// dir. Placeholders: {repo}, {branch}. Default: "{repo}-{branch}" (normal
    /// repo) or "{branch}" (bare).
    worktree_path: Option<String>,
    /// Path template for `add --pr` worktrees. Placeholders: {repo}, {branch},
    /// {pr}. Default: `worktree_path` with `pr-{pr}` as the branch (#27).
    pr_worktree_path: Option<String>,
    /// Default start-point (any ref) for a *new* branch when `--base` isn't
    /// given; with neither, a new branch is created from HEAD. No effect when
    /// checking out an existing local or remote branch.
    base: Option<String>,
    /// Fetch before resolving a non-local branch, so a branch that exists on a
    /// remote but hasn't been fetched is picked up. Mirrors the `--fetch` flag.
    fetch: Option<bool>,
    /// The repo's trunk branch, used as the base for `list` stack lineage and as
    /// the preferred main worktree for bare-repo fallbacks. Tried before the
    /// built-in `main`/`master` detection; ignored if no such branch exists.
    default_branch: Option<String>,
    /// Per-pattern mode overrides for entries listed in `.worktreeinclude`.
    include: Option<Vec<Include>>,
    hooks: Option<Vec<Hook>>,
    /// tmux mode (#125): inside tmux, moving to a worktree switches to its
    /// session instead of cd'ing, and `rm` kills the worktree's sessions.
    tmux: Option<bool>,
}

#[derive(Deserialize, Clone)]
struct Include {
    pattern: String,
    #[serde(default)]
    mode: Mode,
}

#[derive(Deserialize, Clone, Copy, Default, PartialEq, Debug)]
#[serde(rename_all = "lowercase")]
enum Mode {
    #[default]
    Copy,
    Symlink,
}

#[derive(Deserialize, Clone)]
struct Hook {
    event: String,
    run: String,
}

impl Config {
    /// Load and merge the config chain, lowest priority first. Later files win
    /// per key, mirroring git's system < global < local precedence:
    ///   1. ~/.config/tonic/config.toml   (global defaults)
    ///   2. <repo>/tonic.toml             (shared, committed — later)
    ///   3. <gitdir>/tonic.toml           (per-repo, private — highest)
    fn load(repo: &Repo) -> Result<Config> {
        let mut cfg = Config::default();
        let global = dirs::config_dir().map(|d| d.join("tonic/config.toml"));
        let chain = [
            global,
            repo.root.as_ref().map(|r| r.join("tonic.toml")),
            Some(repo.git_dir.join("tonic.toml")),
        ];
        for path in chain.into_iter().flatten() {
            if path.exists() {
                let text = std::fs::read_to_string(&path)
                    .with_context(|| format!("reading {}", path.display()))?;
                let next: Config =
                    toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
                cfg.merge(next);
            }
        }
        Ok(cfg)
    }

    fn merge(&mut self, higher: Config) {
        if higher.worktree_path.is_some() {
            self.worktree_path = higher.worktree_path;
        }
        if higher.pr_worktree_path.is_some() {
            self.pr_worktree_path = higher.pr_worktree_path;
        }
        if higher.base.is_some() {
            self.base = higher.base;
        }
        if higher.fetch.is_some() {
            self.fetch = higher.fetch;
        }
        if higher.default_branch.is_some() {
            self.default_branch = higher.default_branch;
        }
        if higher.include.is_some() {
            self.include = higher.include;
        }
        if higher.hooks.is_some() {
            self.hooks = higher.hooks;
        }
        if higher.tmux.is_some() {
            self.tmux = higher.tmux;
        }
    }

    fn mode_for(&self, pattern: &str) -> Mode {
        self.include
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .find(|i| i.pattern == pattern)
            .map(|i| i.mode)
            .unwrap_or(Mode::Copy)
    }
}

// ---------------------------------------------------------------------------
// Repo discovery
// ---------------------------------------------------------------------------

struct Repo {
    /// The working tree tonic was invoked in. `None` when invoked from a bare
    /// dir (no working tree). Used as the `.worktreeinclude` source and the dir
    /// to run git from — not for identity, which must not vary by worktree.
    root: Option<PathBuf>,
    /// The common git dir: `.git` for a normal repo, the bare dir itself for a
    /// bare repo.
    git_dir: PathBuf,
    /// The repository's main worktree (or the bare dir if bare). Identity and
    /// worktree layout derive from this, so they're the same from any worktree.
    main: PathBuf,
    name: String,
    bare: bool,
}

impl Repo {
    fn discover() -> Result<Repo> {
        // Whether the *current dir* has no working tree (a bare dir): needed
        // only because --show-toplevel errors there. Not the same as the repo
        // being bare — a linked worktree of a bare repo has a working tree.
        // First git call — a failure here almost always means we're not in a repo.
        let no_worktree = git_capture(None, &["rev-parse", "--is-bare-repository"])
            .context("not a git repository")?
            == "true";
        let root = if no_worktree {
            None
        } else {
            let toplevel = git_capture(None, &["rev-parse", "--show-toplevel"])?;
            (!toplevel.is_empty()).then(|| PathBuf::from(toplevel))
        };
        // --git-common-dir is relative to the dir git ran in.
        let here = root.clone().map(Ok).unwrap_or_else(std::env::current_dir)?;
        let common = git_capture(Some(&here), &["rev-parse", "--git-common-dir"])?;
        let git_dir = abs(&here, Path::new(&common));
        // --git-common-dir is often ".", leaving "/./" in derived paths; clean it.
        let git_dir = std::fs::canonicalize(&git_dir).unwrap_or(git_dir);

        // `core.bare` in the shared config is the authoritative bare flag and is
        // independent of cwd — unlike `--is-bare-repository`, which is false
        // inside a linked worktree of a bare repo. Reading it also avoids
        // misclassifying --separate-git-dir / submodule repos as bare.
        let bare = is_bare(&git_dir);

        // Identity and layout derive from the *repository's main worktree*, not
        // the invoking working tree — otherwise running from a linked worktree
        // named after its branch (e.g. bare.git/main) would use "main" as the
        // name. git lists the main worktree first; for a bare repo that entry is
        // the bare dir. (Under --separate-git-dir git reports the git dir here
        // rather than the checkout, so the name is best-effort in that setup;
        // bare-ness is still correct via core.bare above.)
        let list = git_capture(Some(&here), &["worktree", "list", "--porcelain"])?;
        let main = parse_worktrees(&list)
            .into_iter()
            .next()
            .map(|w| w.path)
            .unwrap_or_else(|| git_dir.clone());
        let name = main
            .file_name()
            .map(|n| {
                let n = n.to_string_lossy();
                // strip the bare dir's ".git" suffix (barerepo.git -> barerepo)
                if bare {
                    n.trim_end_matches(".git").to_string()
                } else {
                    n.into_owned()
                }
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "repo".into());
        Ok(Repo {
            root,
            git_dir,
            main,
            name,
            bare,
        })
    }

    /// Directory to run git subcommands from.
    fn cwd(&self) -> &Path {
        self.root.as_deref().unwrap_or(&self.git_dir)
    }
}

/// Directory to source `.worktreeinclude` entries from. For a normal repo (or
/// when invoked inside a worktree) that's the current working tree. For a bare
/// repo invoked from the bare dir there is no working tree, so fall back to the
/// configured default / main / master worktree; `None` if none exists yet.
fn resolve_source(repo: &Repo, cfg: &Config) -> Result<Option<PathBuf>> {
    if let Some(root) = &repo.root {
        return Ok(Some(root.clone()));
    }
    let list = git_capture(Some(repo.cwd()), &["worktree", "list", "--porcelain"])?;
    for branch in trunk_candidates(cfg) {
        if let Some(path) = parse_worktree(&list, branch) {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

/// True if `rel` (relative to `dir`) is gitignored.
fn is_ignored(dir: &Path, rel: &Path) -> bool {
    // check-ignore exits 0 when ignored, 1 when not — can't use git_run.
    Command::new("git")
        .args(["check-ignore", "--quiet"])
        .arg(rel)
        .current_dir(dir)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// True if `branch` exists as a local branch.
fn branch_exists(repo: &Repo, branch: &str) -> bool {
    Command::new("git")
        .args(["show-ref", "--verify", "--quiet"])
        .arg(format!("refs/heads/{branch}"))
        .current_dir(repo.cwd())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Refuse a new branch whose name already resolves to a commit — a tag, SHA,
/// remote ref (`origin/x`) or `HEAD` (#106). git would create the branch at the
/// start point, not at that commit, and leave the name ambiguous.
fn names_a_ref(repo: &Repo, name: &str) -> bool {
    // Prints the full ref name for a ref (`refs/tags/2024`), nothing for a bare
    // SHA, and fails for a name that resolves to nothing.
    let Ok(full) = git_capture(
        Some(repo.cwd()),
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--symbolic-full-name",
            name,
        ],
    ) else {
        return false;
    };
    // ponytail: a bare SHA only counts at 7+ chars (git's default abbrev) —
    // short word-like names (`cafe`, `fade`) would otherwise match a big repo's
    // abbreviated SHAs at random. Refs (tags like `2024`) count at any length.
    if full.is_empty() {
        // `--verify` alone accepts any object; a blob/tree prefix isn't a commit.
        // Length first, so a short name skips the second git call.
        let commit = format!("{name}^{{commit}}");
        if name.len() < 7
            || git_capture(
                Some(repo.cwd()),
                &["rev-parse", "--verify", "--quiet", &commit],
            )
            .is_err()
        {
            return false;
        }
    }
    true
}

fn refuse_ref_name(repo: &Repo, name: &str) -> Result<()> {
    if !names_a_ref(repo, name) {
        return Ok(());
    }
    bail!(
        "'{name}' already names a commit (a tag, SHA or other ref), not a branch\n       for a worktree at it: tonic add --detach {name}\n       for a new branch from it: tonic add <new-name> --base {name}"
    )
}

/// Append the git args for creating a new branch from HEAD (or from `base`).
fn new_branch_args(args: &mut Vec<String>, branch: &str, path: &str, base: Option<&str>) {
    args.extend(["-b".into(), branch.into(), path.to_string()]);
    if let Some(b) = base {
        args.push(b.to_string());
    }
}

/// The start point for a *new* branch when the user gave neither `--base` nor a
/// config base. Without one, git roots the branch at the HEAD of the dir it runs
/// in — fine when that's a worktree on a named branch, but silently surprising in
/// two cases, so warn (never block — git's behaviour is legitimate) (#74):
///
/// - **Bare-dir invocation:** the run dir is the bare repo, whose HEAD is an
///   arbitrary/stale symref unrelated to any worktree's checkout. Default to the
///   resolved trunk instead, so the base is predictable, and say so.
/// - **Detached HEAD in a worktree:** git would root the branch at that commit
///   (maybe an ancestor of the branch you think you're on, e.g. after
///   `gh stack checkout`). Legitimate, but name it so a mismatch is visible.
///
/// Returns `(start_point, parent)`: `start_point` is what to pass git (`None` =
/// "use HEAD"); `parent` is the base **branch** to record as the new branch's
/// lineage parent (`branch.<new>.tonicbase`, #78) — `None` when there's no named
/// parent (a commit/tag base, or a detached HEAD). An explicit base returns
/// unchanged with no warning; it's recorded only when it names a branch.
fn resolve_new_base(
    repo: &Repo,
    cfg: &Config,
    explicit: Option<&str>,
) -> (Option<String>, Option<String>) {
    if let Some(b) = explicit {
        let parent = branch_exists(repo, b).then(|| b.to_string());
        return (Some(b.to_string()), parent);
    }
    if repo.root.is_none() {
        let tips = branch_tips(repo);
        if let Some(d) = default_branch(repo, cfg, &tips) {
            // No indent: this fires *before* the `✓ created` header, so it's a
            // standalone notice, not a sub-item of it (unlike `  tracking …`).
            eprintln!(
                "no base given; starting from {d} (run from a worktree or pass --base to choose)"
            );
            return (Some(d.clone()), Some(d));
        }
        return (None, None); // no trunk resolved — fall back to git's HEAD default
    }
    // Worktree: HEAD is the current checkout — record it as the parent when it's a
    // named branch; `symbolic-ref --short` fails (and we warn) when detached.
    match git_capture(
        Some(repo.cwd()),
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
    ) {
        Ok(b) if !b.is_empty() => (None, Some(b)),
        _ => {
            let head = git_capture(Some(repo.cwd()), &["rev-parse", "--short", "HEAD"])
                .unwrap_or_default();
            eprintln!(
                "HEAD is detached; starting from {head} (pass --base to root the branch elsewhere)"
            );
            (None, None)
        }
    }
}

/// Remotes that have a remote-tracking ref for `branch` (requires a prior fetch;
/// tonic matches existing `refs/remotes/*` refs, it does not fetch).
fn remotes_with_branch(repo: &Repo, branch: &str) -> Vec<String> {
    let remotes = git_capture(Some(repo.cwd()), &["remote"]).unwrap_or_default();
    remotes
        .lines()
        .filter(|r| {
            Command::new("git")
                .args(["show-ref", "--verify", "--quiet"])
                .arg(format!("refs/remotes/{r}/{branch}"))
                .current_dir(repo.cwd())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        })
        .map(|s| s.to_string())
        .collect()
}

/// Pick the remote to track `branch` from when it has no local branch. `explicit`
/// forces a remote (error if it lacks the branch). Otherwise prefer `origin`,
/// else the sole remote that has it; `None` if none do, error if ambiguous.
fn choose_remote(repo: &Repo, branch: &str, explicit: Option<&str>) -> Result<Option<String>> {
    let have = remotes_with_branch(repo, branch);
    if let Some(r) = explicit {
        return if have.iter().any(|x| x == r) {
            Ok(Some(r.to_string()))
        } else {
            bail!("remote '{r}' has no branch '{branch}'")
        };
    }
    if have.iter().any(|r| r == "origin") {
        return Ok(Some("origin".into()));
    }
    match have.len() {
        0 => Ok(None),
        1 => Ok(have.into_iter().next()),
        _ => bail!(
            "branch '{branch}' exists on multiple remotes: {}. use --remote <name>",
            have.join(", ")
        ),
    }
}

/// The repository's `core.bare` flag, read from the shared config so it doesn't
/// depend on cwd (a linked worktree of a bare repo reads the same value).
fn is_bare(git_dir: &Path) -> bool {
    Command::new("git")
        .arg("config")
        .arg("--file")
        .arg(git_dir.join("config"))
        .args(["--get", "core.bare"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "true")
        .unwrap_or(false)
}

/// Base dir that a `worktree_path` template resolves against: the parent of the
/// main working tree for a normal repo, or the bare dir itself for a bare repo
/// (so worktrees land as siblings inside `barerepo.git/`). `main` is the repo's
/// main worktree, so this is the same regardless of which worktree tonic runs in.
fn worktree_base(bare: bool, main: &Path) -> PathBuf {
    if bare {
        main.to_path_buf()
    } else {
        main.parent().unwrap_or(main).to_path_buf()
    }
}

/// A worktree path shortened for display: relative to `base` (the dir siblings
/// live in) when it's under there — usually just the worktree's own dir name —
/// else home-collapsed to `~/…`, else the full path. Keeps `list` narrow (#58).
fn short_path(path: &Path, base: &Path) -> String {
    if let Ok(rel) = path.strip_prefix(base) {
        if rel.as_os_str().is_empty() {
            // path == base (e.g. the bare anchor): show its own name, not "".
            return path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
        }
        return rel.display().to_string();
    }
    if let Some(home) = dirs::home_dir()
        && let Ok(rel) = path.strip_prefix(&home)
    {
        return format!("~/{}", rel.display());
    }
    path.display().to_string()
}

/// The path where `add` places (and `rm`/`cd` look for) the worktree for
/// `branch`: the `worktree_path` template rendered and resolved against
/// `worktree_base`. `/` in the branch name is flattened to `-` so the worktree
/// is one directory, not nested subdirs (git/hooks still get the real name).
fn worktree_path_for(repo: &Repo, cfg: &Config, branch: &str) -> PathBuf {
    let default_template = if repo.bare {
        "{branch}"
    } else {
        "{repo}-{branch}"
    };
    let template = cfg.worktree_path.as_deref().unwrap_or(default_template);
    path_from_template(repo, template, branch, &[])
}

/// Render a worktree path template (`/` in the branch flattened to `-`, for the
/// path only), resolved against the worktree base unless absolute.
fn path_from_template(
    repo: &Repo,
    template: &str,
    branch: &str,
    extra: &[(&str, &str)],
) -> PathBuf {
    let path_branch = branch.replace('/', "-");
    let mut vars = vec![("repo", repo.name.as_str()), ("branch", &path_branch)];
    vars.extend_from_slice(extra);
    let p = PathBuf::from(render(template, &vars));
    if p.is_absolute() {
        p
    } else {
        worktree_base(repo.bare, &repo.main).join(p)
    }
}

/// Resolve `name` to an existing worktree entry for `rm`/`cd`. A worktree is a
/// directory, so we don't rely on its current branch alone (it may be detached
/// or switched, e.g. after `gh stack checkout`). Match, in order: the branch
/// currently checked out; the path `add` would use for `name`; the worktree's
/// directory basename.
fn resolve_worktree(repo: &Repo, cfg: &Config, name: &str) -> Result<Worktree> {
    let list = git_capture(Some(repo.cwd()), &["worktree", "list", "--porcelain"])?;
    let worktrees = parse_worktrees(&list);

    // 1. currently checked out on branch `name`.
    if let Some(w) = worktrees.iter().find(|w| !w.bare && w.label == name) {
        return Ok(w.clone());
    }
    // 2. the path add would create for `name` (handles detached/switched HEAD).
    // Canonicalize both sides the same way (falling back to raw) so a symlinked
    // base like macOS /tmp -> /private/tmp doesn't cause a spurious miss.
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let expected = canon(&worktree_path_for(repo, cfg, name));
    if let Some(w) = worktrees
        .iter()
        .find(|w| !w.bare && canon(&w.path) == expected)
    {
        return Ok(w.clone());
    }
    // 3. the worktree's directory basename (handles template drift / rm by dir).
    if let Some(w) = worktrees
        .iter()
        .find(|w| !w.bare && w.path.file_name().and_then(|n| n.to_str()) == Some(name))
    {
        return Ok(w.clone());
    }
    bail!("no worktree found for '{name}'")
}

/// Refuse to hand the shell wrapper a worktree path whose folder was deleted by
/// hand but not yet pruned (#105) — its `cd` would fail. `tonic rm` cleans it up
/// (`git worktree remove` accepts a missing folder).
fn ensure_present(path: &Path, name: &str) -> Result<()> {
    if !path.exists() {
        bail!(
            "worktree for '{name}' is missing at {} (folder deleted?)\n       clean it up: tonic rm {name}",
            path.display()
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// add
// ---------------------------------------------------------------------------

pub fn add(
    branch: &str,
    new_branch: bool,
    base: Option<&str>,
    remote: Option<&str>,
    fetch: bool,
    detach: bool,
) -> Result<()> {
    let repo = Repo::discover()?;
    let cfg = Config::load(&repo)?;
    let fetch = fetch || cfg.fetch.unwrap_or(false);

    let path = worktree_path_for(&repo, &cfg, branch);
    if path.exists() {
        bail!("worktree path already exists: {}", path.display());
    }

    // --detach (#107): a worktree at any commit-ish (tag, SHA, `origin/x`), no
    // branch. `branch` is the ref here; it names the path and is hooks' {branch}.
    // clap rejects it alongside -b/--base/--remote.
    if detach {
        // A detached worktree named after a local branch would be shadowed for
        // `cd`/`rm`: `resolve_worktree` matches a checked-out branch first, so
        // `rm feat` could remove feat's real worktree instead. Refuse every local
        // branch name, not just checked-out ones — one can be checked out later.
        if branch_exists(&repo, branch) {
            bail!(
                "'{branch}' is a local branch; a detached worktree named after it would be shadowed for cd/rm\n       for a detached snapshot: tonic add --detach heads/{branch} (or its SHA)"
            );
        }
        if fetch {
            fetch_remotes(&repo, None);
        }
        let commit = format!("{branch}^{{commit}}");
        let Ok(short) = git_capture(
            Some(repo.cwd()),
            &["rev-parse", "--verify", "--quiet", "--short", &commit],
        ) else {
            bail!("'{branch}' doesn't name a commit");
        };
        let path_str = path.to_string_lossy();
        git_run(
            repo.cwd(),
            &["worktree", "add", "--detach", &path_str, &commit],
        )?;
        return finish_add(
            &repo,
            &cfg,
            branch,
            &path,
            Some(format!("detached at {short}")),
        );
    }

    // `-b` and `--base` both mean "make a new branch" (from HEAD, or from base),
    // skipping the remote-tracking DWIM below.
    let force_new = new_branch || base.is_some();
    let local = branch_exists(&repo, branch);

    // `--remote` only has meaning on the remote-tracking path; if it can't apply,
    // say so rather than silently ignoring the user's explicit choice.
    if remote.is_some() {
        if force_new {
            bail!(
                "--remote can't be combined with -b/--base, which create a new branch rather than track a remote"
            );
        }
        if local {
            bail!(
                "branch '{branch}' already exists locally; --remote only applies when creating a new branch from a remote"
            );
        }
    }

    // A branch that already exists can't be re-created or checked out twice —
    // catch both cases with a clear message instead of git's raw error.
    if local {
        if force_new {
            bail!(
                "branch '{branch}' already exists\n       omit -b/--base to check it out, or choose a new name"
            );
        }
        // #16: a branch can only be checked out in one worktree.
        let list = git_capture(Some(repo.cwd()), &["worktree", "list", "--porcelain"])?;
        if let Some(p) = parse_worktree(&list, branch) {
            bail!(
                "branch '{branch}' is already checked out at {}\n       try: tonic cd {branch}",
                p.display()
            );
        }
    }

    // #18: optionally fetch first so a branch that exists on a remote but hasn't
    // been fetched is picked up (only on the remote-tracking path). Non-fatal —
    // offline still resolves against existing refs.
    if fetch && !force_new && !local {
        fetch_remotes(&repo, remote);
    }

    // Every non-local path creates a branch named `branch` (new or tracking).
    // After the fetch (fetched tags count), before base resolution (so a refused
    // add doesn't first warn about a base it never uses).
    if !local {
        refuse_ref_name(&repo, branch)?;
    }

    // Start point for a new branch: --base flag, else the config `base` default.
    // The config only supplies the start point; it never forces a new branch
    // (checking out an existing/remote branch above is unaffected).
    let effective_base = base.or(cfg.base.as_deref());

    let path_str = path.to_string_lossy().into_owned();
    let mut args: Vec<String> = vec!["worktree".into(), "add".into()];
    let mut tracking: Option<String> = None;
    // The base branch to record as the new branch's lineage parent (#78), set on
    // the new-branch paths below. None when checking out an existing/remote branch
    // (nothing new to record) or when there's no named parent.
    let mut record_parent: Option<String> = None;

    if !force_new && local {
        // Existing local branch, not checked out anywhere: check it out.
        args.push(path_str.clone());
        args.push(branch.into());
    } else if !force_new {
        // No local branch: check remotes. #15 — if exactly one remote (origin
        // preferred) has it, create a local branch tracking it. Otherwise fall
        // through to a new branch from HEAD.
        match choose_remote(&repo, branch, remote)? {
            Some(r) => {
                args.extend([
                    "--track".into(),
                    "-b".into(),
                    branch.into(),
                    path_str.clone(),
                ]);
                args.push(format!("{r}/{branch}"));
                tracking = Some(format!("{r}/{branch}"));
            }
            None => {
                let (start, parent) = resolve_new_base(&repo, &cfg, effective_base);
                record_parent = parent;
                new_branch_args(&mut args, branch, &path_str, start.as_deref());
            }
        }
    } else {
        // -b / --base: force a new branch.
        let (start, parent) = resolve_new_base(&repo, &cfg, effective_base);
        record_parent = parent;
        new_branch_args(&mut args, branch, &path_str, start.as_deref());
    }

    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    git_run(repo.cwd(), &arg_refs)?;

    // Record the new branch's lineage parent in git's own branch config (#78), so
    // an empty branch — whose tip coincides with its base's, leaving the commit
    // graph unable to tell child from parent — still shows the right lineage. git
    // prunes this on branch delete/rename, so it can't go stale or orphan.
    if let Some(parent) = &record_parent {
        let key = format!("branch.{branch}.tonicbase");
        // Best-effort: a failed record mustn't abort an otherwise-good add.
        let _ = git_run(repo.cwd(), &["config", &key, parent]);
    }

    finish_add(
        &repo,
        &cfg,
        branch,
        &path,
        tracking.map(|t| format!("tracking {t}")),
    )
}

/// Fetch before resolving (#18), from `remote` or all remotes. Non-fatal —
/// offline still resolves against existing refs.
fn fetch_remotes(repo: &Repo, remote: Option<&str>) {
    let mut fargs = vec!["fetch", "--quiet"];
    match remote {
        Some(r) => fargs.push(r),
        None => fargs.push("--all"),
    }
    if git_run(repo.cwd(), &fargs).is_err() {
        eprintln!("warning: fetch failed; resolving with existing refs");
    }
}

/// The shared tail of `add` once the worktree exists: includes, post_create
/// hooks, status, and the path on stdout. `note` is an extra status line.
fn finish_add(
    repo: &Repo,
    cfg: &Config,
    name: &str,
    path: &Path,
    note: Option<String>,
) -> Result<()> {
    transfer_includes(repo, path, cfg)?;
    // post_create is best-effort: a failing hook warns but doesn't abort (the
    // worktree exists), so `add` still prints the path and the wrapper cd's (#76).
    run_hooks(cfg, "post_create", repo, name, path, false)?;

    // Human status → stderr; the worktree path → stdout only, so the shell
    // integration (`tonic shell-init`) can `cd "$(tonic add ...)"`.
    eprintln!(
        "{} created worktree for {name}",
        "✓".if_supports_color(Stream::Stderr, |t| t.green())
    );
    if let Some(n) = note {
        eprintln!("  {n}");
    }
    arrive(cfg, path);
    Ok(())
}

// ---------------------------------------------------------------------------
// add --pr (#27)
// ---------------------------------------------------------------------------
//
// tonic makes the worktree; the forge's own CLI does the checkout inside it, so
// the CLI resolves the PR's head (fork remote included) and sets up tracking —
// `git push` works afterwards. The forge is picked from origin's URL so other
// CLIs (glab, tea) can slot in as more arms; only GitHub (`gh`) so far.

/// The head of a PR, as `gh pr view --json` reports it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PrHead {
    head_ref_name: String,
    is_cross_repository: bool,
}

pub fn add_pr(number: u32) -> Result<()> {
    let repo = Repo::discover()?;
    let cfg = Config::load(&repo)?;
    let cli = forge_cli(&repo)?;
    let n = number.to_string();

    let json = forge_capture(
        cli,
        repo.cwd(),
        &["pr", "view", &n, "--json", "headRefName,isCrossRepository"],
    )?;
    let pr: PrHead = serde_json::from_str(&json).context("reading the PR from gh")?;
    // Local branch: a same-repo PR's head *is* a branch on origin, so keep its
    // name (an existing worktree for it is found). A fork's head name is the
    // contributor's (often their `main`) and could collide with anything of
    // ours, so fork PRs are `pr-N`; gh's pushremote still targets the fork.
    let pr_name = format!("pr-{n}");
    let name = if pr.is_cross_repository {
        pr_name.clone()
    } else {
        pr.head_ref_name
    };
    // A new branch mustn't shadow another ref (#106), e.g. a head named like a
    // tag. --pr can't pick a name, so fall back to `pr-N` rather than refuse; an
    // existing local branch keeps its name (re-checking out a PR branch).
    let name = if !branch_exists(&repo, &name) && names_a_ref(&repo, &name) {
        // pr-N may already be ours from an earlier run — reuse it, don't refuse
        if !branch_exists(&repo, &pr_name) {
            refuse_ref_name(&repo, &pr_name)?;
        }
        pr_name.clone()
    } else {
        name
    };

    let path = match cfg.pr_worktree_path.as_deref() {
        // a template naming no PR would map every PR to one folder, and the
        // "already has a worktree" check would silently cd into another PR's
        Some(t) if !t.contains("{pr}") && !t.contains("{branch}") => {
            bail!("pr_worktree_path must contain {{pr}} or {{branch}} to keep PRs apart: {t}")
        }
        Some(t) => path_from_template(&repo, t, &name, &[("pr", &n)]),
        None => worktree_path_for(&repo, &cfg, &pr_name),
    };

    // Already has a worktree → go there, like `checkout`: one with the branch
    // checked out, or the PR's own folder even if its HEAD has since moved.
    let list = git_capture(Some(repo.cwd()), &["worktree", "list", "--porcelain"])?;
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let existing = parse_worktree(&list, &name).or_else(|| {
        parse_worktrees(&list)
            .into_iter()
            .find(|w| !w.bare && canon(&w.path) == canon(&path))
            .map(|w| w.path)
    });
    if let Some(p) = existing {
        // name the folder in the hint: `tonic rm <dir>` always resolves, while
        // the branch may no longer be checked out there
        let dir = p.file_name().and_then(|d| d.to_str()).unwrap_or(&name);
        ensure_present(&p, dir)?;
        eprintln!(
            "{} PR #{n} ({name}): switched to its worktree",
            "✓".if_supports_color(Stream::Stderr, |t| t.green())
        );
        arrive(&cfg, &p);
        return Ok(());
    }

    if path.exists() {
        bail!("worktree path already exists: {}", path.display());
    }
    let path_str = path.to_string_lossy().into_owned();
    // A temporary start point (the checkout moves HEAD off it). From the bare dir
    // use the trunk: the bare repo's own HEAD may name a missing branch (#74).
    let mut args = vec!["worktree", "add", "--detach", &path_str];
    let trunk = if repo.root.is_none() {
        default_branch(&repo, &cfg, &branch_tips(&repo))
    } else {
        None
    };
    if let Some(t) = trunk.as_deref() {
        args.push(t);
    }
    git_run(repo.cwd(), &args)?;
    // Undo on failure, so a failed checkout doesn't leave a stray worktree.
    if let Err(e) = forge_run(cli, &path, &["pr", "checkout", &n, "--branch", &name]) {
        let _ = git_run(repo.cwd(), &["worktree", "remove", "--force", &path_str]);
        return Err(e);
    }
    finish_add(&repo, &cfg, &name, &path, Some(format!("PR #{n}")))
}

/// The forge CLI for origin's host. ponytail: a substring check on the URL —
/// catches github.com and GitHub Enterprise hosts named `github.*`; parse the
/// host properly if a non-GitHub URL containing "github" ever misroutes.
fn forge_cli(repo: &Repo) -> Result<&'static str> {
    let url = git_capture(Some(repo.cwd()), &["remote", "get-url", "origin"])
        .map_err(|_| anyhow!("--pr needs an `origin` remote to find the forge"))?;
    if url.contains("github") {
        return Ok("gh");
    }
    bail!("--pr supports GitHub (via gh) so far; origin is {url}")
}

fn forge_command(cli: &str, dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(cli);
    cmd.args(args).current_dir(dir);
    cmd
}

fn forge_spawn_error(cli: &str, e: &std::io::Error) -> anyhow::Error {
    if e.kind() == std::io::ErrorKind::NotFound {
        anyhow!("{cli} not found on PATH — --pr needs the forge's CLI ({cli}) installed")
    } else {
        anyhow!("running {cli}: {e}")
    }
}

/// Run the forge CLI and return its trimmed stdout; its stderr (errors, auth
/// prompts) passes through to the user.
fn forge_capture(cli: &str, dir: &Path, args: &[&str]) -> Result<String> {
    let out = forge_command(cli, dir, args)
        .stderr(std::process::Stdio::inherit())
        .output()
        .map_err(|e| forge_spawn_error(cli, &e))?;
    if !out.status.success() {
        bail!("{cli} {} failed", args.join(" "));
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_string())
}

/// Run the forge CLI with its stdout routed to stderr (tonic's stdout carries
/// only the path for the shell wrapper).
fn forge_run(cli: &str, dir: &Path, args: &[&str]) -> Result<()> {
    let mut cmd = forge_command(cli, dir, args);
    redirect_stdout_to_stderr(&mut cmd);
    let status = cmd.status().map_err(|e| forge_spawn_error(cli, &e))?;
    if !status.success() {
        bail!("{cli} {} failed", args.join(" "));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// rm
// ---------------------------------------------------------------------------

pub fn rm(branch: &str, force: bool, delete_branch: bool) -> Result<()> {
    let repo = Repo::discover()?;
    let cfg = Config::load(&repo)?;

    let wt = resolve_worktree(&repo, &cfg, branch)?;

    // The branch the worktree actually has checked out (may differ from `branch`
    // if resolved by dir/path, or be absent when detached). Taken from git's
    // worktree registry, not by running git *in* the worktree, so it still works
    // when the folder was deleted by hand (#105). Drives the empty-branch
    // auto-clean.
    let wt_branch = (!wt.detached).then_some(wt.label);
    let path = wt.path;

    // Decide the empty-branch auto-clean *before* removal: `is_empty_branch` reads
    // via `repo.cwd()` (branch tips, the recorded base), which is the invoking
    // worktree — dead once we remove the current one. Computing it now (cwd alive)
    // keeps the clean-up working from inside the worktree being removed (#52/#78).
    let auto_delete_empty = !delete_branch
        && wt_branch
            .as_deref()
            .is_some_and(|b| is_empty_branch(&repo, &cfg, b));

    // Are we standing in the worktree we're about to remove? (compare the
    // invoking working tree to the target). Computed before removal, since the
    // dir won't be canonicalizable afterwards.
    let removing_current = repo
        .root
        .as_deref()
        .and_then(|r| std::fs::canonicalize(r).ok())
        .zip(std::fs::canonicalize(&path).ok())
        .is_some_and(|(here, target)| here == target);

    // tmux mode (#125): the sessions started in this worktree, killed after
    // removal. Found before removal, while the path still canonicalizes. If
    // we're in one of them, we must switch away first (see below). If we can't
    // tell which session is ours, killing it unawares would take this process
    // down mid-rm — so leave them all.
    let here = if cfg.tmux == Some(true) {
        tmux_here()
    } else {
        TmuxHere::Outside
    };
    let doomed = if cfg.tmux == Some(true) && !matches!(here, TmuxHere::Unknown) {
        tmux_sessions_at(&tmux_sessions(), &path)
    } else {
        Vec::new()
    };
    let own = match here {
        TmuxHere::In(s) if doomed.contains(&s) => Some(s),
        _ => None,
    };

    // Where to go after removing the current worktree (or leaving its doomed
    // tmux session) — the parent worktree if stacked, else the trunk (#42).
    // Computed before removal (cwd still alive).
    let return_path = (removing_current || own.is_some())
        .then(|| current_return_path(&repo, &cfg, wt_branch.as_deref(), &path));

    // pre_remove is fatal: nothing is removed yet, so a failing hook blocks rm.
    // A folder deleted by hand can't host the hooks (they run inside it), and
    // running them elsewhere could act on the wrong checkout — skip them (#105).
    if path.exists() {
        run_hooks(&cfg, "pre_remove", &repo, branch, &path, true)?;
    } else {
        eprintln!("warning: worktree folder is already gone; skipping pre_remove hooks");
    }

    // Run git from the main worktree, not the target: if we're removing the
    // current worktree, its dir is about to disappear from under us.
    let path_str = path.to_string_lossy().into_owned();
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(&path_str);
    git_run(&repo.main, &args)?;

    // The other doomed sessions go now, before the branch delete can fail and
    // return early. Ours stays until we've switched away (below).
    for id in doomed.iter().filter(|s| Some(*s) != own.as_ref()) {
        let _ = tmux_capture(&["kill-session", "-t", id]);
    }

    // A failed branch delete is returned only at the end: the worktree is gone
    // either way, so you still need the way out (cd path / session) below.
    let deleted = if delete_branch {
        // -d refuses unmerged branches; -f opts into -D's force delete.
        let flag = if force { "-D" } else { "-d" };
        git_run(&repo.main, &["branch", flag, branch])
    } else if auto_delete_empty {
        // Auto-clean an empty/unborn branch (no commits of its own beyond its base)
        // — removing its worktree leaves nothing behind and no work is lost
        // (#52/#78). Emptiness was decided before removal (see above). Real branches
        // still need the explicit `-d`.
        match wt_branch.as_deref() {
            Some(b) => git_run(&repo.main, &["branch", "-D", b]).map(|()| {
                eprintln!(
                    "{} deleted empty branch: {}",
                    "✓".if_supports_color(Stream::Stderr, |t| t.green()),
                    b
                );
            }),
            None => Ok(()),
        }
    } else {
        Ok(())
    };

    eprintln!(
        "{} removed worktree: {}",
        "✓".if_supports_color(Stream::Stderr, |t| t.green()),
        path.display()
    );
    // If we just deleted the worktree we were in, print a path on stdout so the
    // shell integration can `cd` there instead of being stranded in a deleted dir
    // (#29) — the parent worktree if stacked, else the trunk (#42). If our tmux
    // session is doomed, switch to that worktree's session instead (#125); a
    // pane in a surviving session still needs the cd. After a failed branch
    // delete, stay put (cd'd out) so you see the error where you ran rm.
    // Only if *every* viewer moved: one left behind would be detached when we
    // kill the session, and the pane it's watching still needs the cd.
    let switched = deleted.is_ok()
        && own
            .as_deref()
            .zip(return_path.as_deref())
            .is_some_and(|(o, p)| tmux_switch(o, p) == Moved::All);
    if removing_current
        && !switched
        && let Some(p) = &return_path
    {
        println!("{}", p.display());
    }

    // Kill our own session last, and only once we've switched away: it takes
    // this process (and, otherwise, your terminal) down with it.
    if let Some(id) = &own {
        if switched {
            let _ = tmux_capture(&["kill-session", "-t", id]);
        } else {
            eprintln!("warning: kept this tmux session, though its worktree is gone");
        }
    }
    deleted
}

/// A worktree to return to after removing the current one: the main working tree
/// for a normal repo; for a bare repo the `main`/`master` (or any remaining)
/// worktree, since `repo.main` there is the bare dir, which has no checkout (#35).
/// Never `removing` (still listed, since this runs before removal) or a worktree
/// whose folder was deleted by hand (#105).
fn home_checkout(repo: &Repo, cfg: &Config, removing: &Path) -> PathBuf {
    if !repo.bare {
        return repo.main.clone();
    }
    // Run from repo.main (the bare dir, which exists) — the current worktree we
    // just removed may be gone.
    if let Ok(list) = git_capture(Some(&repo.main), &["worktree", "list", "--porcelain"]) {
        let usable = |p: &Path| p != removing && p.exists();
        for branch in trunk_candidates(cfg) {
            if let Some(p) = parse_worktree(&list, branch).filter(|p| usable(p)) {
                return p;
            }
        }
        if let Some(w) = parse_worktrees(&list)
            .into_iter()
            .find(|w| !w.bare && usable(&w.path))
        {
            return w.path;
        }
    }
    repo.main.clone()
}

/// Where to land after removing the *current* worktree (#42). If the removed
/// branch is stacked on a parent branch that has **its own worktree**, return
/// there — you were working up the stack, so drop back one level rather than all
/// the way to the trunk. Otherwise fall back to the trunk worktree
/// (`home_checkout`, #35). The parent is the predecessor in the record-aware
/// lineage chain (so an empty branch's parent is right too, #78/#83). Must be
/// called **before** removal — `lineage`/`branch_tips` read `repo.cwd()`, which is
/// the worktree about to vanish.
fn current_return_path(
    repo: &Repo,
    cfg: &Config,
    branch: Option<&str>,
    removing: &Path,
) -> PathBuf {
    if let Some(b) = branch {
        let tips = branch_tips(repo);
        if let Some(default) = default_branch(repo, cfg, &tips) {
            let list = git_capture(Some(repo.cwd()), &["worktree", "list", "--porcelain"])
                .unwrap_or_default();
            let worktrees = parse_worktrees(&list);
            let wt: HashSet<&str> = worktrees
                .iter()
                .filter(|w| !w.bare)
                .map(|w| w.label.as_str())
                .collect();
            let mut memo: HashMap<String, Vec<String>> = HashMap::new();
            let chain = lineage_cached(repo, b, &tips, &default, &wt, &mut memo);
            // predecessor of `b` in its root-anchored chain = its parent branch
            if let Some(parent) = chain.iter().rev().nth(1) {
                // reuse the already-parsed worktrees rather than re-parsing `list`
                // (skip a parent whose folder was deleted — it can't be cd'd to, #105)
                if let Some(w) = worktrees
                    .iter()
                    .find(|w| !w.bare && &w.label == parent && w.path.exists())
                {
                    return w.path.clone(); // parent has a worktree → drop back one level
                }
            }
        }
    }
    home_checkout(repo, cfg, removing)
}

/// Whether `branch` is safe to auto-delete after removing its worktree (#52):
/// it exists, isn't the trunk, and has **no commits of its own beyond its base** —
/// an empty/unborn branch (or one ff-folded into its base). In every such case
/// deletion loses nothing. Conservative: a branch carrying any of its own commits
/// (including squash-merged work, which isn't an ancestor of its base — that's
/// #26) is left for the explicit `-d`.
///
/// The base is the branch's **recorded parent** when valid, else the trunk (#78).
/// Measuring against the trunk alone (the original #52) missed an empty branch
/// stacked on a *descendant* — its ancestors' commits are beyond the trunk, so it
/// looked non-empty; measuring against its actual base catches it.
///
/// No child guard is needed: a branch with nothing beyond its base can't be a
/// meaningful stack base of its own — anything "stacked on it" is really stacked
/// on that base and survives independently.
fn is_empty_branch(repo: &Repo, cfg: &Config, branch: &str) -> bool {
    let tips = branch_tips(repo);
    let Some(default) = default_branch(repo, cfg, &tips) else {
        return false;
    };
    if branch == default {
        return false;
    }
    // Short-circuit a missing branch before git prints an "unknown revision"
    // warning (the rev-list below would error → false anyway).
    if !tips.values().flatten().any(|b| b == branch) {
        return false;
    }
    let base = recorded_base(repo, branch, &default, &tips).unwrap_or_else(|| default.clone());
    let range = format!("{base}..{branch}");
    matches!(
        git_capture(Some(&repo.main), &["rev-list", "--count", &range]).as_deref(),
        Ok("0")
    )
}

// ---------------------------------------------------------------------------
// list
// ---------------------------------------------------------------------------

/// Output format for `list`. The compact/verbose human view and the two machine
/// views (`--porcelain`, `--json`) are three renderers over the same
/// `WorktreeView` model, so the machine forms are lossless while the human form
/// shortens/decorates (#13, #59).
pub enum ListFormat {
    Human,
    Porcelain,
    Json,
}

/// Everything `list` knows about one worktree — the row model. Serialized as-is
/// for `--json`; the human and porcelain renderers read the same fields, so the
/// compaction/decoration lives only in the human renderer (nothing lossy leaks
/// into the machine output).
#[derive(Serialize)]
struct WorktreeView {
    /// The checked-out branch, or `null` for the bare anchor / a detached HEAD.
    branch: Option<String>,
    /// Absolute worktree path (the human view shortens it for display).
    path: String,
    bare: bool,
    current: bool,
    detached: bool,
    /// Root-anchored lineage `[trunk, …, branch]`, full names; empty when the
    /// branch isn't rooted on a known trunk.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    lineage: Vec<String>,
    /// Immediate child branch names (empty if none, or if the descendant set was
    /// too large to enumerate — see `children_overflow`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    children: Vec<String>,
    /// Set when the descendant set exceeded the filter cap: the raw count, with
    /// names left unenumerated (mirrors the human `[N+]`).
    #[serde(skip_serializing_if = "Option::is_none")]
    children_overflow: Option<usize>,
    status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    ahead: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    behind: Option<usize>,
    /// The path as a `PathBuf` for `short_path` (human view); not serialized.
    #[serde(skip)]
    abs: PathBuf,
    /// The dir is exactly the path `add` would make for `branch`, so it already
    /// spells the name — the human view caps `*self` (#101). Not serialized.
    #[serde(skip)]
    dir_names_branch: bool,
}

pub fn list(format: ListFormat, verbose: bool) -> Result<()> {
    let repo = Repo::discover()?;
    let cfg = Config::load(&repo)?;
    let views = collect_views(&repo, &cfg)?;
    match format {
        ListFormat::Human => render_human(&views, verbose, &worktree_base(repo.bare, &repo.main)),
        ListFormat::Porcelain => render_porcelain(&views),
        ListFormat::Json => {
            let json = serde_json::to_string_pretty(&views).context("serializing list to JSON")?;
            println!("{json}");
        }
    }
    Ok(())
}

/// Build the row model for every worktree: lineage + children (inferred once,
/// memoized — #37/#47), plus dirty status and ahead/behind. Shared by all three
/// `list` renderers.
fn collect_views(repo: &Repo, cfg: &Config) -> Result<Vec<WorktreeView>> {
    let out = git_capture(Some(repo.cwd()), &["worktree", "list", "--porcelain"])?;
    let worktrees = parse_worktrees(&out);
    // The current worktree is the one whose path is the invoking working tree.
    let current = repo
        .root
        .as_deref()
        .and_then(|r| std::fs::canonicalize(r).ok());
    let tips = branch_tips(repo);
    let default = default_branch(repo, cfg, &tips);

    // Pass 1: infer each branch-bearing worktree's lineage and direct children
    // from the commit graph. Memoized so a descendant isn't re-walked per base.
    let wt: HashSet<&str> = worktrees
        .iter()
        .filter(|w| !w.bare)
        .map(|w| w.label.as_str())
        .collect();
    let mut memo: HashMap<String, Vec<String>> = HashMap::new();
    let mut children: HashMap<String, Children> = HashMap::new();
    for w in worktrees.iter().filter(|w| !w.bare) {
        if let Some(d) = default.as_deref() {
            lineage_cached(repo, &w.label, &tips, d, &wt, &mut memo);
            // The trunk isn't a stack base — every branch is trivially its child.
            let kids = if d == w.label {
                Children::None
            } else {
                direct_children(repo, &w.label, d, &tips, &wt, &mut memo)
            };
            children.insert(w.label.clone(), kids);
        }
    }

    // Pass 2: assemble the views.
    let mut views = Vec::new();
    for w in &worktrees {
        let current =
            !w.bare && current.is_some() && std::fs::canonicalize(&w.path).ok() == current;
        let detached = w.detached;
        let branch = (!w.bare && !detached).then(|| w.label.clone());

        // Lineage is exposed once the branch is rooted on a known trunk (len >= 2,
        // so a plain base branch still reports its parent for machine readers);
        // the human renderer applies its own "is this a stack" display gate.
        let empty = Vec::new();
        let chain = if w.bare {
            &empty
        } else {
            memo.get(&w.label).unwrap_or(&empty)
        };
        let lineage = if chain.len() >= 2 {
            chain.clone()
        } else {
            Vec::new()
        };
        let (kid_names, overflow) = match children.get(&w.label).unwrap_or(&Children::None) {
            Children::None => (Vec::new(), None),
            Children::Immediate(names) => (names.clone(), None),
            Children::Many(n) => (Vec::new(), Some(*n)),
        };

        let (status, ahead, behind) = if w.bare {
            (Status::default(), None, None)
        } else {
            let ab = ahead_behind(&w.path);
            (
                worktree_status(&w.path),
                ab.as_ref().map(|a| a.ahead),
                ab.as_ref().map(|a| a.behind),
            )
        };

        let dir_names_branch = branch
            .as_deref()
            .is_some_and(|b| w.path == worktree_path_for(repo, cfg, b));
        views.push(WorktreeView {
            branch,
            // ponytail: display() is lossy on a non-UTF8 worktree path (→ U+FFFD).
            // Vanishingly rare on tonic's target platforms; serializing PathBuf
            // directly avoids it but yields a byte array on some, which is worse.
            path: w.path.display().to_string(),
            bare: w.bare,
            current,
            detached,
            lineage,
            children: kid_names,
            children_overflow: overflow,
            status,
            ahead,
            behind,
            dir_names_branch,
            abs: w.path.clone(),
        });
    }
    Ok(views)
}

/// The default human view (#71): one row per worktree, worktree **dir first**
/// (the aligned left column, relative to `base`), then the branch folded into its
/// own lineage — named and flagged with `*`, not a separate column. The current
/// worktree is marked `»`. Verbose expands the trailing status and shows the
/// full, uncompacted lineage (compact mode elides/caps it, #99).
fn render_human(views: &[WorktreeView], verbose: bool, base: &Path) {
    let dirs: Vec<String> = views.iter().map(|v| short_path(&v.abs, base)).collect();
    let width = dirs.iter().map(|d| d.chars().count()).max().unwrap_or(0);
    for (v, dir) in views.iter().zip(&dirs) {
        let dir_pad = format!("{dir:<width$}");

        if v.bare {
            // The bare entry is the anchor, not an actionable worktree: dim it.
            println!(
                "  {}  {}",
                dir_pad.if_supports_color(Stream::Stdout, |t| t.dimmed()),
                "(bare)".if_supports_color(Stream::Stdout, |t| t.dimmed()),
            );
            continue;
        }

        let marker = if v.current {
            format!("{}", "»".if_supports_color(Stream::Stdout, |t| t.green()))
        } else {
            " ".to_string()
        };
        // Dir leads, so it carries the current-worktree emphasis (green + bold).
        let dir_col = if v.current {
            let style = owo_colors::Style::new().green().bold();
            format!(
                "{}",
                dir_pad.if_supports_color(Stream::Stdout, |t| t.style(style))
            )
        } else {
            dir_pad
        };

        let cell = lineage_cell(v, verbose);
        let status = status_cell(v, verbose);
        println!("{marker} {dir_col}  {cell}{status}");
    }
}

/// Non-self names in a compact lineage (trunk, parent, child) are cut to this
/// many chars, `…` included (#99). Cutting from the end keeps a leading ticket
/// ID (`abcd1234_descr…`).
const LINEAGE_NAME_CAP: usize = 16;

/// `name`, cut to `LINEAGE_NAME_CAP` chars with a trailing `…` when longer.
fn cap_name(name: &str) -> String {
    if name.chars().count() <= LINEAGE_NAME_CAP {
        return name.to_string();
    }
    let mut s: String = name
        .chars()
        .take(LINEAGE_NAME_CAP.saturating_sub(1))
        .collect();
    s.push('…');
    s
}

/// The lineage cell for a row: the branch name (bold) flagged with a green `*`,
/// preceded by its ancestors only when it's actually stacked (an ancestor
/// above the trunk, i.e. `lineage` len >= 3 — a branch directly on the trunk
/// shows bare), and followed by its children (`→ child` / `→ [N]`). A detached
/// HEAD has no branch, so it reads `(detached)`.
///
/// Compact (non-verbose) mode keeps a deep stack of long names on one line
/// (#99): ancestors between the trunk and the parent collapse to `⋯N` (only
/// when that hides 2+ names), and every name but the row's own is cut to
/// `LINEAGE_NAME_CAP`. The row's own name is capped too when its dir already
/// spells it (`dir_names_branch`, #101) — a full `*self` then flags a worktree
/// whose dir has drifted from its branch. Verbose shows the full chain.
fn lineage_cell(v: &WorktreeView, verbose: bool) -> String {
    let Some(name) = &v.branch else {
        return format!(
            "{}",
            "(detached)".if_supports_color(Stream::Stdout, |t| t.dimmed())
        );
    };
    let dim = |s: String| format!("{}", s.if_supports_color(Stream::Stdout, |t| t.dimmed()));
    let other = |s: &str| if verbose { s.to_string() } else { cap_name(s) };
    let mut cell = String::new();
    // Ancestors above the trunk (drop the trunk itself for a bare base branch).
    if v.lineage.len() >= 3
        && let Some((_branch, ancestors)) = v.lineage.split_last()
    {
        // [trunk, ⋯hidden, parent] once the middle hides 2+ names.
        let hidden = ancestors.len().saturating_sub(2);
        if !verbose
            && hidden >= 2
            && let (Some(trunk), Some(parent)) = (ancestors.first(), ancestors.last())
        {
            cell.push_str(&dim(format!(
                "{} → ⋯{hidden} → {} → ",
                other(trunk),
                other(parent)
            )));
        } else {
            for anc in ancestors {
                cell.push_str(&dim(format!("{} → ", other(anc))));
            }
        }
    }
    cell.push_str(&format!(
        "{}",
        "*".if_supports_color(Stream::Stdout, |t| t.green())
    ));
    let own = if v.dir_names_branch {
        other(name)
    } else {
        name.clone()
    };
    cell.push_str(&format!(
        "{}",
        own.if_supports_color(Stream::Stdout, |t| t.bold())
    ));
    if let Some(n) = v.children_overflow {
        // `+` marks an unfiltered descendant count (cap hit).
        cell.push_str(&dim(format!(" → [{n}+]")));
    } else if let [only] = v.children.as_slice() {
        cell.push_str(&dim(format!(" → {}", other(only))));
    } else if v.children.len() > 1 {
        cell.push_str(&dim(format!(" → [{}]", v.children.len())));
    }
    cell
}

/// The trailing status for a row: dirty count (yellow) + ahead/behind (cyan) —
/// distinct colors, since ahead/behind isn't dirtiness (#30). Empty when clean
/// and up-to-date; leading spaces only when non-empty.
fn status_cell(v: &WorktreeView, verbose: bool) -> String {
    let dirty = format_dirty(&v.status, verbose);
    let upstream = format_upstream(v.ahead, v.behind);
    let mut seg: Vec<String> = Vec::new();
    if !dirty.is_empty() {
        seg.push(format!(
            "{}",
            dirty.if_supports_color(Stream::Stdout, |t| t.yellow())
        ));
    }
    if !upstream.is_empty() {
        seg.push(format!(
            "{}",
            upstream.if_supports_color(Stream::Stdout, |t| t.cyan())
        ));
    }
    if seg.is_empty() {
        String::new()
    } else {
        format!("  {}", seg.join(" "))
    }
}

/// `tonic stack` (#82): the current branch's stack as a vertical column —
/// tip at top, trunk at bottom — rather than `list`'s flat per-worktree view.
/// Shows what `up`/`down`/`top`/`bottom` move along. Reuses the same inference
/// (record-aware `lineage_cached` for ancestors, `direct_children` for the climb)
/// — no new source of truth. The current branch is marked `»`. The climb follows
/// single children; a fork stops it with a note naming the children (as `up`/`top`
/// do). (A per-branch has-a-worktree flag is deferred — see #90.)
pub fn stack() -> Result<()> {
    let repo = Repo::discover()?;
    if repo.root.is_none() {
        bail!("stack view must run from inside a worktree");
    }
    let cfg = Config::load(&repo)?;
    let current = current_branch(&repo)?;
    let tips = branch_tips(&repo);
    let default = default_branch(&repo, &cfg, &tips).ok_or_else(|| {
        anyhow!(
            "no trunk branch found — stack view needs main/master or a configured default_branch"
        )
    })?;
    let list = git_capture(Some(repo.cwd()), &["worktree", "list", "--porcelain"])?;
    let worktrees = parse_worktrees(&list);
    let wt: HashSet<&str> = worktrees
        .iter()
        .filter(|w| !w.bare)
        .map(|w| w.label.as_str())
        .collect();
    let mut memo: HashMap<String, Vec<String>> = HashMap::new();

    // Spine trunk→tip: ancestors (incl. current) from the record-aware chain, then
    // climb single children toward the tip; a fork halts the climb.
    let mut spine = lineage_cached(&repo, &current, &tips, &default, &wt, &mut memo);
    let mut cur = current.clone();
    let mut fork: Option<Vec<String>> = None;
    loop {
        match direct_children(&repo, &cur, &default, &tips, &wt, &mut memo) {
            Children::None => break,
            Children::Immediate(kids) => match kids.split_first() {
                Some((only, [])) => {
                    spine.push(only.clone());
                    cur = only.clone();
                }
                _ => {
                    fork = Some(kids.clone());
                    break;
                }
            },
            Children::Many(n) => {
                fork = Some(vec![format!("{n}+ branches")]);
                break;
            }
        }
    }

    // Render tip (top) → trunk (bottom). The fork note, if any, sits above the tip.
    if let Some(kids) = &fork {
        let note = format!("  ⋔ forks into {}", kids.join(", "));
        println!("{}", note.if_supports_color(Stream::Stdout, |t| t.dimmed()));
    }
    for b in spine.iter().rev() {
        let is_current = *b == current;
        let marker = if is_current {
            format!("{}", "»".if_supports_color(Stream::Stdout, |t| t.green()))
        } else {
            " ".to_string()
        };
        let name = if is_current {
            let style = owo_colors::Style::new().green().bold();
            format!(
                "{}",
                b.if_supports_color(Stream::Stdout, |t| t.style(style))
            )
        } else {
            b.clone()
        };
        println!("{marker} {name}");
    }
    Ok(())
}

/// Machine-readable records, one per worktree, git-`--porcelain`-style: blank-line
/// separated, `key value` lines, presence flags. Unknown keys can be added later
/// without breaking positional parsers. Lossless — full names, absolute paths.
fn render_porcelain(views: &[WorktreeView]) {
    for (i, v) in views.iter().enumerate() {
        if i > 0 {
            println!();
        }
        println!("worktree {}", v.path);
        if let Some(branch) = &v.branch {
            println!("branch {branch}");
        }
        if v.bare {
            println!("bare");
        }
        if v.detached {
            println!("detached");
        }
        if v.current {
            println!("current");
        }
        if !v.lineage.is_empty() {
            println!("lineage {}", v.lineage.join(" "));
        }
        if !v.children.is_empty() {
            println!("children {}", v.children.join(" "));
        }
        if let Some(n) = v.children_overflow {
            println!("children-overflow {n}");
        }
        println!(
            "status files={} staged={} unstaged={} untracked={}",
            v.status.files, v.status.staged, v.status.unstaged, v.status.untracked
        );
        if let Some(a) = v.ahead {
            println!("ahead {a}");
        }
        if let Some(b) = v.behind {
            println!("behind {b}");
        }
    }
}

/// Map of commit sha → local branch name(s) whose tip is that commit. One
/// `for-each-ref` — the basis for cheap lineage (no per-pair git calls).
fn branch_tips(repo: &Repo) -> HashMap<String, Vec<String>> {
    let out = git_capture(
        Some(repo.cwd()),
        &[
            "for-each-ref",
            "--format=%(objectname) %(refname:short)",
            "refs/heads/",
        ],
    )
    .unwrap_or_default();
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for line in out.lines() {
        if let Some((sha, name)) = line.split_once(' ') {
            map.entry(sha.to_string())
                .or_default()
                .push(name.to_string());
        }
    }
    map
}

/// Candidate trunk branch names in resolution order: the configured
/// `default_branch` first (if any), then `main`, then `master`. Shared by every
/// spot that needs the repo's trunk, so config overrides them consistently.
fn trunk_candidates(cfg: &Config) -> Vec<&str> {
    let mut names = Vec::new();
    if let Some(d) = cfg.default_branch.as_deref() {
        names.push(d);
    }
    for d in ["main", "master"] {
        if !names.contains(&d) {
            names.push(d);
        }
    }
    names
}

/// The branch `origin/HEAD` points at — the remote's default — stripped to a
/// bare branch name (`refs/remotes/origin/develop` → `develop`). `None` when
/// unset (no remote, or `origin/HEAD` never recorded). Set by `git clone` and
/// `git remote set-head`. Only `origin` is consulted (the conventional default).
fn remote_head_branch(repo: &Repo) -> Option<String> {
    let full = git_capture(
        Some(repo.cwd()),
        &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
    )
    .ok()?;
    full.strip_prefix("refs/remotes/origin/")
        .map(str::to_string)
}

/// The repo's trunk among the local branches, resolved in order and requiring
/// that the chosen branch actually exists (so a stale hint never points lineage
/// at a phantom ref):
///   1. configured `default_branch` (#46)
///   2. `origin/HEAD` — the remote's default, so a `develop`-trunk clone works
///      with no config (#55)
///   3. `main`, then `master`
///   4. `init.defaultBranch` — a weak, global hint; last resort, only when the
///      conventional names are absent
fn default_branch(
    repo: &Repo,
    cfg: &Config,
    tips: &HashMap<String, Vec<String>>,
) -> Option<String> {
    let names: HashSet<&str> = tips.values().flatten().map(String::as_str).collect();
    let exists = |b: &str| names.contains(b);

    if let Some(d) = cfg.default_branch.as_deref()
        && exists(d)
    {
        return Some(d.to_string());
    }
    if let Some(d) = remote_head_branch(repo)
        && exists(d.as_str())
    {
        return Some(d);
    }
    for d in ["main", "master"] {
        if exists(d) {
            return Some(d.to_string());
        }
    }
    if let Ok(d) = git_capture(Some(repo.cwd()), &["config", "init.defaultBranch"])
        && !d.is_empty()
        && exists(d.as_str())
    {
        return Some(d);
    }
    None
}

/// True if `a` and `b` share a common ancestor (a merge-base exists). Bounds the
/// lineage walk: with a common ancestor, `default..branch` is limited to the
/// divergent commits; unrelated roots would otherwise span all of branch.
fn share_history(repo: &Repo, a: &str, b: &str) -> bool {
    git_capture(Some(repo.cwd()), &["merge-base", a, b]).is_ok_and(|s| !s.is_empty())
}

/// The stack lineage for `branch` as `root → … → branch`, read from a single
/// first-parent walk of the range `default..branch` (so cost is the stack
/// height, not the repo's history). Intermediate branch tips on that walk are
/// the stack's lower branches. A chain of length < 3 means "not a stack" (a
/// branch directly on the trunk yields `[default, branch]`) → no annotation.
///
/// `--boundary` includes the fork commit at the bottom of the range, so a base
/// branch whose tip has been absorbed into `default` (main drifted/merged past
/// it) is still named — it wouldn't be with a plain `^default` exclusion.
///
/// `branch`'s own tip is skipped, so an empty branch sitting at its base's
/// commit yields `[default, branch]` — no lineage until it has a commit of its
/// own (transient, self-healing). ~2 git calls total, independent of the number
/// of branches and of history depth (contrast the old per-pair scan).
///
/// Assumes linear stacks (`--first-parent`): an ancestor branch reachable only
/// through a merge's second parent won't be named — matches the stated scope.
fn lineage(
    repo: &Repo,
    branch: &str,
    tips: &HashMap<String, Vec<String>>,
    default: &str,
    wt: &HashSet<&str>,
) -> Vec<String> {
    // Guard: the branch must share history with the trunk. This is the cost
    // bound (without a common ancestor, `default..branch` spans all of branch),
    // and it admits a branch that has *diverged* from the trunk — a base whose
    // fork is now behind an advanced main is still a stack, unlike a plain
    // "is main an ancestor" test which would wrongly reject it.
    if branch == default || !share_history(repo, default, branch) {
        return vec![branch.to_string()];
    }
    let revs = git_capture(
        Some(repo.cwd()),
        &[
            "rev-list",
            "--first-parent",
            "--boundary",
            &format!("{default}..{branch}"),
        ],
    )
    .unwrap_or_default();
    let mut chain = vec![branch.to_string()];
    // skip(1): the first rev is branch's own tip; ancestors are strictly below.
    for line in revs.lines().skip(1) {
        // boundary commits (the fork) are prefixed with '-'.
        let sha = line.strip_prefix('-').unwrap_or(line);
        let Some(names) = tips.get(sha) else {
            continue;
        };
        // Skip default's own tip commit: branches sitting there — empty branches
        // off the trunk, or a base that has landed in the trunk — are siblings of
        // the stack, not ancestors. (This is why the boundary can't be taken at
        // face value: it's the fork, where such branches cluster.)
        if names.iter().any(|n| n == default) {
            continue;
        }
        // Several branches can share this commit (e.g. an empty branch twinning a
        // real one). They're one stack level: take a single representative,
        // preferring one with a worktree — the empty twin usually has none.
        let pick = names
            .iter()
            .find(|n| wt.contains(n.as_str()))
            .or_else(|| names.first());
        if let Some(name) = pick
            && name != branch
            && !chain.iter().any(|c| c == name)
        {
            chain.push(name.clone());
        }
    }
    chain.push(default.to_string());
    chain.reverse();
    chain
}

/// Memoized `lineage`: computed once per branch and reused, since a descendant
/// is queried once per base above it during the child scans.
fn lineage_cached(
    repo: &Repo,
    branch: &str,
    tips: &HashMap<String, Vec<String>>,
    default: &str,
    wt: &HashSet<&str>,
    memo: &mut HashMap<String, Vec<String>>,
) -> Vec<String> {
    if let Some(chain) = memo.get(branch) {
        return chain.clone();
    }
    // The trunk is the root of every chain — never extend it via a record (its own
    // base, if any, is above the configured trunk and not part of this stack).
    if branch == default {
        let chain = vec![branch.to_string()];
        memo.insert(branch.to_string(), chain.clone());
        return chain;
    }
    // A recorded base (set by `add`, #78) is the one case pure inference can't
    // resolve: an empty branch shares its base's tip commit, so the commit graph
    // alone can't tell child from parent. When present *and still valid* (the
    // parent exists and is an ancestor — a deleted/rebased-away record is ignored,
    // so a stale hint never yields a wrong chain), build the chain from it:
    // parent's lineage + this branch. Recurses parent→parent, memoized.
    if let Some(parent) = recorded_base(repo, branch, default, tips) {
        // Break any pathological record cycle: a tentative entry means a re-entry
        // for `branch` during the recursion returns early instead of looping.
        memo.insert(branch.to_string(), vec![branch.to_string()]);
        let mut chain = lineage_cached(repo, &parent, tips, default, wt, memo);
        if !chain.iter().any(|c| c == branch) {
            chain.push(branch.to_string());
        }
        memo.insert(branch.to_string(), chain.clone());
        return chain;
    }
    let chain = lineage(repo, branch, tips, default, wt);
    memo.insert(branch.to_string(), chain.clone());
    chain
}

/// The branch `add` recorded as `branch`'s base (`branch.<branch>.tonicbase`),
/// used **only** when inference genuinely can't resolve the parent: an empty
/// branch whose tip coincides with another branch. A branch with a unique tip is
/// resolved reliably by the commit walk, so defer to it — which also means a
/// stale record can't override a *correct* inferred chain after a re-parenting
/// rebase (#78). When consulted, the record is still **validated**: the parent
/// must exist and be an ancestor, else it's dropped and inference resumes.
///
/// Perf: the "is the tip shared" gate is in-memory over the `tips` map already in
/// hand, so the common case (unique tip) costs **no** git calls — the `git config`
/// read and `merge-base` only run for the rare ambiguous branch. git prunes the
/// config entry on branch delete/rename, so records don't accumulate.
fn recorded_base(
    repo: &Repo,
    branch: &str,
    default: &str,
    tips: &HashMap<String, Vec<String>>,
) -> Option<String> {
    // In-memory gate (no git): does another non-trunk branch sit at `branch`'s
    // tip? If not, the tip is unique and inference is reliable — skip the record.
    let shares_tip = tips.values().any(|names| {
        names.iter().any(|n| n == branch) && names.iter().any(|n| n != branch && n != default)
    });
    if !shares_tip {
        return None;
    }
    let key = format!("branch.{branch}.tonicbase");
    let parent = git_capture(Some(repo.cwd()), &["config", &key]).ok()?;
    if parent.is_empty() || parent == branch {
        return None;
    }
    if !tips.values().flatten().any(|b| b == &parent) {
        return None; // recorded parent no longer exists
    }
    // Ancestor check inspects the raw exit (0 = ancestor, 1 = not), like is_ignored.
    let is_ancestor = Command::new("git")
        .args(["merge-base", "--is-ancestor", &parent, branch])
        .current_dir(repo.cwd())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    is_ancestor.then_some(parent)
}

/// The branches stacked directly on a branch (`list`'s child annotation).
enum Children {
    None,
    /// Immediate child branches, filtered and sorted.
    Immediate(Vec<String>),
    /// Too many descendants to filter cheaply — the descendant count, rendered
    /// `[N+]` to mark it as unfiltered (vs `Immediate`'s exact fork width).
    Many(usize),
}

/// Cap on descendants we'll filter to immediate children. A normal stack base
/// has a handful; beyond this we skip the per-descendant filter and just report
/// the count, so a pathological "thousands built on one commit" can't restorm.
const CHILDREN_FILTER_CAP: usize = 100;

/// Direct child branches of `parent`: branches whose history contains `parent`'s
/// tip (`git branch --contains` — git returns only descendants, cheap even with
/// thousands of branches) and whose *immediate* inferred parent is `parent`.
/// Branch-scoped, not worktree-scoped: a child stacked on `parent` shows even
/// without its own worktree, since a stack is navigated by branch. The immediate
/// filter runs a (memoized) lineage per descendant, so it's bounded by
/// `CHILDREN_FILTER_CAP` for a pathological descendant set.
fn direct_children(
    repo: &Repo,
    parent: &str,
    default: &str,
    tips: &HashMap<String, Vec<String>>,
    wt: &HashSet<&str>,
    memo: &mut HashMap<String, Vec<String>>,
) -> Children {
    let desc: Vec<String> = git_capture(
        Some(repo.cwd()),
        &["branch", "--contains", parent, "--format=%(refname:short)"],
    )
    .map(|s| {
        s.lines()
            .filter(|b| *b != parent && *b != default)
            .map(str::to_string)
            .collect()
    })
    .unwrap_or_default();

    if desc.is_empty() {
        return Children::None;
    }
    if desc.len() > CHILDREN_FILTER_CAP {
        return Children::Many(desc.len());
    }
    // Immediate children: descendants whose inferred parent is `parent` itself
    // (not a deeper branch between them).
    let mut kids: Vec<String> = desc
        .into_iter()
        .filter(|x| {
            lineage_cached(repo, x, tips, default, wt, memo)
                .iter()
                .rev()
                .nth(1)
                .map(String::as_str)
                == Some(parent)
        })
        .collect();
    // Dedup twins: several branches can share one commit (an empty branch
    // twinning a real child); they're one child. Keep one per commit, preferring
    // a worktree branch — otherwise a twin inflates the fork count (→ [2]).
    let name_sha: HashMap<&str, &str> = tips
        .iter()
        .flat_map(|(sha, names)| names.iter().map(move |n| (n.as_str(), sha.as_str())))
        .collect();
    kids.sort_by(|a, b| {
        (!wt.contains(a.as_str()))
            .cmp(&!wt.contains(b.as_str()))
            .then_with(|| a.cmp(b))
    });
    let mut seen: HashSet<&str> = HashSet::new();
    kids.retain(|k| name_sha.get(k.as_str()).is_none_or(|sha| seen.insert(sha)));
    if kids.is_empty() {
        Children::None
    } else {
        Children::Immediate(kids)
    }
}

/// Working-tree change counts for a worktree, split the way git's porcelain
/// `XY` status does: `X` = index (staged), `Y` = worktree (unstaged), `??` =
/// untracked. Drives the `list` dirty indicator — compact `!N` (the total) or
/// verbose `+staged *unstaged ?untracked` (#30).
#[derive(Default, Serialize)]
struct Status {
    /// Distinct changed files — one per porcelain line, so a file that is both
    /// staged and unstaged (`MM`) counts once. This is the compact `!N`.
    files: usize,
    staged: usize,
    unstaged: usize,
    untracked: usize,
}

/// Parse `git status --porcelain` into staged/unstaged/untracked counts. Bypasses
/// git_capture (like `is_ignored`) since a nonzero exit is tolerable and we want
/// the raw lines. A malformed/empty read yields an all-zero (clean) Status.
fn worktree_status(path: &Path) -> Status {
    let mut st = Status::default();
    let Some(out) = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(path)
        .output()
        .ok()
    else {
        return st;
    };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        st.files = st.files.saturating_add(1);
        let mut chars = line.chars();
        let x = chars.next().unwrap_or(' ');
        let y = chars.next().unwrap_or(' ');
        if x == '?' && y == '?' {
            st.untracked = st.untracked.saturating_add(1);
        } else {
            if x != ' ' {
                st.staged = st.staged.saturating_add(1);
            }
            if y != ' ' {
                st.unstaged = st.unstaged.saturating_add(1);
            }
        }
    }
    st
}

/// Commits `HEAD` is ahead of / behind its upstream, or `None` when there's no
/// upstream (a `@{u}`-less branch, or detached HEAD — `rev-list` errors there).
struct AheadBehind {
    ahead: usize,
    behind: usize,
}

fn ahead_behind(path: &Path) -> Option<AheadBehind> {
    // `--left-right --count @{u}...HEAD` prints "<behind>\t<ahead>": left is
    // reachable from the upstream only (behind), right from HEAD only (ahead).
    let out = git_capture(
        Some(path),
        &["rev-list", "--left-right", "--count", "@{u}...HEAD"],
    )
    .ok()?;
    let mut it = out.split_whitespace();
    let behind = it.next()?.parse().ok()?;
    let ahead = it.next()?.parse().ok()?;
    Some(AheadBehind { ahead, behind })
}

/// The dirty portion of a row's status: compact `!N` (changed file count) or,
/// verbose, the split `+staged *unstaged ?untracked`. Empty when clean. Rendered
/// yellow. Kept separate from the upstream part so the two carry distinct colors.
fn format_dirty(st: &Status, verbose: bool) -> String {
    if verbose {
        let mut parts: Vec<String> = Vec::new();
        if st.staged > 0 {
            parts.push(format!("+{}", st.staged));
        }
        if st.unstaged > 0 {
            parts.push(format!("*{}", st.unstaged));
        }
        if st.untracked > 0 {
            parts.push(format!("?{}", st.untracked));
        }
        parts.join(" ")
    } else if st.files > 0 {
        format!("!{}", st.files)
    } else {
        String::new()
    }
}

/// The ahead/behind portion of a row's status: `↑A ↓B`, each shown only when
/// non-zero. Empty when up-to-date or upstream-less. Rendered separately (not in
/// the dirty color, since ahead/behind isn't dirtiness).
fn format_upstream(ahead: Option<usize>, behind: Option<usize>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(a) = ahead
        && a > 0
    {
        parts.push(format!("↑{a}"));
    }
    if let Some(b) = behind
        && b > 0
    {
        parts.push(format!("↓{b}"));
    }
    parts.join(" ")
}

// ---------------------------------------------------------------------------
// cd / shell integration
// ---------------------------------------------------------------------------

/// Print the path of the worktree checked out for `branch` to stdout, for use
/// as `cd "$(tonic cd <branch>)"` (see `shell_init`) — or, in tmux mode inside
/// tmux, switch to its session and print nothing (#125).
pub fn cd(branch: &str) -> Result<()> {
    let repo = Repo::discover()?;
    let cfg = Config::load(&repo)?;
    let path = resolve_worktree(&repo, &cfg, branch)?.path;
    ensure_present(&path, branch)?;
    arrive(&cfg, &path);
    Ok(())
}

// ---------------------------------------------------------------------------
// Vertical stack navigation (#43)
// ---------------------------------------------------------------------------
//
// Lateral movement (cd between worktrees) plus vertical movement along a stack
// of dependent branches. The lineage is *inferred* from the commit graph, the
// same source `list` uses (#37) — no stored state. The novel part is that a step
// resolves to whichever mechanism applies: if the target branch has a worktree,
// print its path so the shell wrapper cd's there (lateral); if it doesn't,
// `git checkout` it in place within the current worktree (vertical). So a stack
// can span many worktrees, one, or a mix, and navigation just works.
//
// Directions (the column metaphor): `up`/`top` climb toward the tip (child,
// newer work); `down`/`bottom` descend toward the trunk (parent). `top`/`bottom`
// jump to the ends. No rebase/re-parenting — structure and movement only.

enum Nav {
    Up,
    Down,
    Top,
    Bottom,
}

/// A resolved navigation: either a branch to move to, or a no-op with the reason
/// (already at an end of the stack). A fork with no single target is an error,
/// not a `Stay` — handled at resolution.
enum NavStep {
    Go(String),
    Stay(&'static str),
}

pub fn up() -> Result<()> {
    navigate(&Nav::Up)
}
pub fn down() -> Result<()> {
    navigate(&Nav::Down)
}
pub fn top() -> Result<()> {
    navigate(&Nav::Top)
}
pub fn bottom() -> Result<()> {
    navigate(&Nav::Bottom)
}

/// The branch checked out in the invoking worktree, or an error if HEAD is
/// detached (nothing to navigate relative to).
fn current_branch(repo: &Repo) -> Result<String> {
    let head = git_capture(
        Some(repo.cwd()),
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
    )
    .map_err(|_| anyhow!("HEAD is detached — stack navigation needs a branch checked out"))?;
    if head.is_empty() {
        bail!("HEAD is detached — stack navigation needs a branch checked out");
    }
    Ok(head)
}

fn navigate(nav: &Nav) -> Result<()> {
    let repo = Repo::discover()?;
    if repo.root.is_none() {
        bail!("stack navigation must run from inside a worktree");
    }
    let cfg = Config::load(&repo)?;
    let current = current_branch(&repo)?;
    let tips = branch_tips(&repo);
    let default = default_branch(&repo, &cfg, &tips).ok_or_else(|| {
        anyhow!(
            "no trunk branch found — stack lineage needs main/master or a configured default_branch"
        )
    })?;
    let list = git_capture(Some(repo.cwd()), &["worktree", "list", "--porcelain"])?;
    let worktrees = parse_worktrees(&list);
    let wt: HashSet<&str> = worktrees
        .iter()
        .filter(|w| !w.bare)
        .map(|w| w.label.as_str())
        .collect();

    let step = match nav {
        Nav::Down => parent_of(&repo, &current, &tips, &default, &wt),
        Nav::Bottom => base_of(&repo, &current, &tips, &default, &wt),
        Nav::Up => child_of(&repo, &current, &tips, &default, &wt),
        Nav::Top => tip_of(&repo, &current, &tips, &default, &wt),
    }?;

    match step {
        NavStep::Stay(msg) => {
            eprintln!("{msg}");
            Ok(())
        }
        // nav targets are lineage branches, always local: no remote resolution
        NavStep::Go(branch) => goto(&repo, &cfg, &worktrees, &branch, None),
    }
}

/// One step toward the trunk: the branch immediately below `current` in its
/// inferred lineage (`root → … → current`).
fn parent_of(
    repo: &Repo,
    current: &str,
    tips: &HashMap<String, Vec<String>>,
    default: &str,
    wt: &HashSet<&str>,
) -> Result<NavStep> {
    // lineage_cached (not raw lineage) so nav honours the `tonicbase` record and
    // agrees with `list`: an empty branch's parent is its recorded base, not the
    // grandparent the commit walk would land on (#83).
    let mut memo: HashMap<String, Vec<String>> = HashMap::new();
    let chain = lineage_cached(repo, current, tips, default, wt, &mut memo);
    // chain is root-anchored with `current` last; its predecessor is the parent.
    match chain.iter().rev().nth(1) {
        Some(parent) => Ok(NavStep::Go(parent.clone())),
        None => Ok(NavStep::Stay(
            "already at the bottom of the stack (on the trunk)",
        )),
    }
}

/// Jump to the base of the stack: the branch directly on the trunk (`chain[1]`,
/// the trunk being `chain[0]`).
fn base_of(
    repo: &Repo,
    current: &str,
    tips: &HashMap<String, Vec<String>>,
    default: &str,
    wt: &HashSet<&str>,
) -> Result<NavStep> {
    // lineage_cached so the base is computed from the same record-aware chain
    // `list` and `down` use (#83).
    let mut memo: HashMap<String, Vec<String>> = HashMap::new();
    let chain = lineage_cached(repo, current, tips, default, wt, &mut memo);
    match chain.get(1) {
        None => Ok(NavStep::Stay(
            "already at the bottom of the stack (on the trunk)",
        )),
        Some(base) if base == current => Ok(NavStep::Stay("already at the bottom of the stack")),
        Some(base) => Ok(NavStep::Go(base.clone())),
    }
}

/// One step toward the tip: the single branch stacked on `current`. A fork
/// (several children) has no single target — that's an error, naming them.
fn child_of(
    repo: &Repo,
    current: &str,
    tips: &HashMap<String, Vec<String>>,
    default: &str,
    wt: &HashSet<&str>,
) -> Result<NavStep> {
    let mut memo: HashMap<String, Vec<String>> = HashMap::new();
    match direct_children(repo, current, default, tips, wt, &mut memo) {
        Children::None => Ok(NavStep::Stay("already at the top of the stack")),
        Children::Immediate(kids) => match kids.split_first() {
            Some((only, [])) => Ok(NavStep::Go(only.clone())),
            _ => bail!(
                "'{current}' forks into {} — pick one with `tonic cd <branch>` or `tonic add <branch>`",
                kids.join(", ")
            ),
        },
        Children::Many(n) => bail!(
            "'{current}' has {n}+ branches stacked on it — pick one with `tonic cd`/`tonic add`"
        ),
    }
}

/// Jump to the tip: climb single children until a leaf (the tip) is reached. A
/// fork on the way up is ambiguous — error, since there's no one tip.
fn tip_of(
    repo: &Repo,
    current: &str,
    tips: &HashMap<String, Vec<String>>,
    default: &str,
    wt: &HashSet<&str>,
) -> Result<NavStep> {
    let mut memo: HashMap<String, Vec<String>> = HashMap::new();
    let mut cur = current.to_string();
    // Each step is strictly higher in the commit graph (a child contains its
    // parent's tip), so the walk terminates — no cycle guard needed.
    loop {
        match direct_children(repo, &cur, default, tips, wt, &mut memo) {
            Children::None => break,
            Children::Immediate(kids) => match kids.split_first() {
                Some((only, [])) => cur = only.clone(),
                _ => bail!(
                    "stack forks at '{cur}' into {} — navigate with `tonic cd`/`tonic add`",
                    kids.join(", ")
                ),
            },
            Children::Many(n) => bail!(
                "'{cur}' has {n}+ branches stacked on it — navigate with `tonic cd`/`tonic add`"
            ),
        }
    }
    if cur == current {
        Ok(NavStep::Stay("already at the top of the stack"))
    } else {
        Ok(NavStep::Go(cur))
    }
}

/// Put me on `branch`, wherever it lives (#89): cd-or-checkout for any branch,
/// not just a stack step. A lateral cd works from anywhere (even the bare dir,
/// like `cd`); an in-place checkout needs a worktree to check out into. A
/// branch only on a remote is created locally, tracking it, like `add` (#108).
pub fn checkout(branch: &str, remote: Option<&str>) -> Result<()> {
    let repo = Repo::discover()?;
    if remote.is_some() && branch_exists(&repo, branch) {
        bail!(
            "branch '{branch}' already exists locally; --remote only applies when creating it from a remote"
        );
    }
    let list = git_capture(Some(repo.cwd()), &["worktree", "list", "--porcelain"])?;
    let worktrees = parse_worktrees(&list);
    let has_wt = worktrees
        .iter()
        .any(|w| !w.bare && !w.detached && w.label == branch);
    if repo.root.is_none() && !has_wt {
        bail!("'{branch}' has no worktree — run from inside a worktree to check it out in place");
    }
    let cfg = Config::load(&repo)?;
    goto(&repo, &cfg, &worktrees, branch, remote)
}

/// Move to `branch`, cd-or-checkout: if it has a worktree, go there via `arrive`
/// (print its path for the shell wrapper to cd to, or switch tmux session in
/// tmux mode — lateral); otherwise `git checkout` it in place in
/// the current worktree (vertical). A branch that exists only on a remote is
/// created locally tracking it (`remote` disambiguates, as for `add`).
fn goto(
    repo: &Repo,
    cfg: &Config,
    worktrees: &[Worktree],
    branch: &str,
    remote: Option<&str>,
) -> Result<()> {
    let check = "✓".if_supports_color(Stream::Stderr, |t| t.green());
    if let Some(w) = worktrees
        .iter()
        .find(|w| !w.bare && !w.detached && w.label == branch)
    {
        // not an in-place fallback: git refuses a branch held by a missing worktree
        ensure_present(&w.path, branch)?;
        eprintln!("{check} {branch}: switched to its worktree");
        // stdout path only in the cd case (and not after a tmux switch) — the
        // wrapper cd's when it's non-empty.
        arrive(cfg, &w.path);
    } else {
        // A local branch, or one a remote has (#108: created tracking it, the
        // same resolution as `add`). Anything else is refused: a missing name
        // would make `git checkout` treat it as a pathspec (restore files, report
        // success), and a tag/SHA/remote ref would silently detach HEAD.
        let tracking = if branch_exists(repo, branch) {
            None
        } else {
            match choose_remote(repo, branch, remote)? {
                Some(r) => {
                    refuse_ref_name(repo, branch)?; // #106: e.g. also a tag
                    Some(format!("{r}/{branch}"))
                }
                None => bail!("'{branch}' is not a local branch or on any remote"),
            }
        };
        // In-place checkout, unlike a lateral cd, touches this worktree's files.
        // `git checkout <branch>` *carries* uncommitted changes across on success,
        // which for *tracked* edits would silently move your work onto another
        // branch — refuse those up front. Untracked files also carry across, but
        // harmlessly (they're committed nowhere and don't attach to the branch),
        // and git itself permits the checkout, so we don't block on them (#63).
        let st = worktree_status(repo.cwd());
        if st.staged > 0 || st.unstaged > 0 {
            bail!(
                "worktree has uncommitted changes to tracked files — commit or stash before checking out '{branch}' in place"
            );
        }
        match &tracking {
            Some(t) => {
                git_run(repo.cwd(), &["checkout", "-b", branch, "--track", t])?;
                eprintln!("{check} {branch}: checked out in place, tracking {t}");
            }
            None => {
                git_run(repo.cwd(), &["checkout", branch])?;
                eprintln!("{check} {branch}: checked out in place");
            }
        }
    }
    Ok(())
}

/// Print a shell function that wraps `tonic` so that `add`/`cd` change the
/// shell's directory. tonic can't cd its parent shell itself (it's a child
/// process); the sourced function captures the path tonic prints and cd's.
pub fn shell_init(shell: &str) -> Result<()> {
    let script = shell_wrapper(shell)
        .ok_or_else(|| anyhow!("unsupported shell '{shell}' (expected bash, zsh, or fish)"))?;
    print!("{script}");
    Ok(())
}

fn shell_wrapper(shell: &str) -> Option<&'static str> {
    match shell {
        "bash" | "zsh" => Some(BASH_ZSH_WRAPPER),
        "fish" => Some(FISH_WRAPPER),
        _ => None,
    }
}

// add/cd (and rm when it removes the current worktree) print a path on stdout
// (status is on stderr), so the wrapper captures stdout and cd's when non-empty
// — even on failure: `rm -d` can remove your worktree, then fail the branch
// delete, and still needs to get you out. A failed cd fails the call (so
// `tonic cd x && make` can't run in the wrong dir); otherwise tonic's status
// passes through. Everything else passes through. rm/remove usually print nothing → no cd, and
// nor does a tmux-mode switch (#125), which moves the client instead.
// Uses `local`, so this is bash/zsh only — not portable to a pure POSIX sh.
const BASH_ZSH_WRAPPER: &str = r#"tonic() {
    case "$1" in
        add|cd|checkout|rm|remove|up|down|top|bottom)
            # --help prints to stdout at exit 0; don't capture it as a path.
            case " $* " in
                *" -h "*|*" --help "*) command tonic "$@"; return ;;
            esac
            local __tonic_dir __tonic_rc
            __tonic_dir="$(command tonic "$@")"
            __tonic_rc=$?
            if [ -n "$__tonic_dir" ]; then
                cd "$__tonic_dir" || return
            fi
            return $__tonic_rc
            ;;
        *)
            command tonic "$@"
            ;;
    esac
}
"#;

const FISH_WRAPPER: &str = r#"function tonic
    switch $argv[1]
        case add cd checkout rm remove up down top bottom
            # --help prints to stdout at exit 0; don't capture it as a path.
            if contains -- -h $argv; or contains -- --help $argv
                command tonic $argv
                return
            end
            set -l __tonic_dir (command tonic $argv)
            set -l __tonic_rc $status
            if test -n "$__tonic_dir"
                cd $__tonic_dir; or return
            end
            return $__tonic_rc
        case '*'
            command tonic $argv
    end
end
"#;

#[derive(Clone)]
struct Worktree {
    path: PathBuf,
    /// Branch name, or "detached". Display label; use `bare`/`detached` to test
    /// the anchor / a detached HEAD (a branch may legitimately be named either).
    label: String,
    /// True only for the bare-repo anchor entry (the standalone `bare` line),
    /// not for a branch that happens to be named "bare".
    bare: bool,
    /// True only for a detached HEAD (the standalone `detached` line), not for a
    /// branch literally named "detached".
    detached: bool,
}

/// Parse `git worktree list --porcelain`. Each block is a `worktree <path>`
/// line plus `branch refs/heads/<name>`, or a standalone `bare` / `detached`.
fn parse_worktrees(porcelain: &str) -> Vec<Worktree> {
    let mut out = Vec::new();
    let mut path: Option<PathBuf> = None;
    let mut label = String::from("detached");
    let mut bare = false;
    let mut detached = false;
    for line in porcelain.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            if let Some(prev) = path.take() {
                out.push(Worktree {
                    path: prev,
                    label: std::mem::replace(&mut label, "detached".into()),
                    bare: std::mem::take(&mut bare),
                    detached: std::mem::take(&mut detached),
                });
            }
            path = Some(PathBuf::from(p));
        } else if let Some(b) = line.strip_prefix("branch refs/heads/") {
            label = b.to_string();
        } else if line == "bare" {
            // Standalone `bare` line = the anchor entry; distinct from a branch
            // literally named "bare" (which arrives as `branch refs/heads/bare`).
            bare = true;
            label = "bare".to_string();
        } else if line == "detached" {
            // Standalone `detached` line = a detached HEAD; distinct from a branch
            // named "detached" (which arrives as `branch refs/heads/detached`).
            detached = true;
            label = "detached".to_string();
        }
    }
    if let Some(p) = path {
        out.push(Worktree {
            path: p,
            label,
            bare,
            detached,
        });
    }
    out
}

/// Path of the worktree checked out for `branch`, if any (never the bare anchor).
fn parse_worktree(porcelain: &str, branch: &str) -> Option<PathBuf> {
    parse_worktrees(porcelain)
        .into_iter()
        .find(|w| !w.bare && w.label == branch)
        .map(|w| w.path)
}

fn transfer_includes(repo: &Repo, worktree: &Path, cfg: &Config) -> Result<()> {
    let Some(source) = resolve_source(repo, cfg)? else {
        return Ok(());
    };
    let list = source.join(".worktreeinclude");
    if !list.exists() {
        return Ok(());
    }
    let text = std::fs::read_to_string(&list)?;
    for line in text.lines() {
        let pattern = line.trim();
        if pattern.is_empty() || pattern.starts_with('#') {
            continue;
        }
        // ponytail: glob is top-level/relative, not full gitignore semantics
        // (e.g. bare `node_modules` won't match at every depth). It also globs
        // the whole absolute path, so a `[ * ?` metacharacter in a *parent* dir
        // name mis-parses and matches nothing. Swap in the `ignore` crate if
        // either ceiling bites.
        let full = source.join(pattern);
        let mode = cfg.mode_for(pattern);
        // A malformed pattern shouldn't abort mid-add after the worktree exists;
        // warn and skip that line instead.
        let entries = match glob::glob(&full.to_string_lossy()) {
            Ok(entries) => entries,
            Err(err) => {
                eprintln!("warning: skipping invalid .worktreeinclude pattern '{pattern}': {err}");
                continue;
            }
        };
        for entry in entries.flatten() {
            let rel = entry.strip_prefix(&source).unwrap_or(&entry);
            // Only transfer gitignored files — never fork a tracked/committed
            // file into the worktree. Matches Claude/worktrunk's guardrail.
            if !is_ignored(&source, rel) {
                continue;
            }
            let dest = worktree.join(rel);
            transfer(&entry, &dest, mode)
                .with_context(|| format!("transferring {}", rel.display()))?;
        }
    }
    Ok(())
}

fn transfer(src: &Path, dest: &Path, mode: Mode) -> Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match mode {
        Mode::Symlink => {
            let target = std::fs::canonicalize(src)?;
            // ponytail: unix-only. Add windows symlink_dir/symlink_file if asked.
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, dest)?;
            #[cfg(not(unix))]
            bail!("symlink mode is unix-only for now");
        }
        Mode::Copy => copy_recursive(src, dest)?,
    }
    Ok(())
}

fn copy_recursive(src: &Path, dest: &Path) -> Result<()> {
    if src.is_dir() {
        std::fs::create_dir_all(dest)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copy_recursive(&entry.path(), &dest.join(entry.file_name()))?;
        }
    } else {
        std::fs::copy(src, dest)?;
    }
    Ok(())
}

/// Run the configured hooks for `event` in the worktree dir. `fatal` picks the
/// failure policy (#76): `pre_remove` is fatal — nothing's been removed yet, so a
/// failing hook must block the operation. `post_create` is **not** — the worktree
/// already exists and `add`'s core job is done, so a failing setup hook only
/// warns (and the remaining hooks still run), leaving `add` to finish (print the
/// path, exit 0) so the shell wrapper still `cd`s in. A best-effort provisioning
/// step shouldn't strand you outside a worktree that was created fine.
fn run_hooks(
    cfg: &Config,
    event: &str,
    repo: &Repo,
    branch: &str,
    worktree: &Path,
    fatal: bool,
) -> Result<()> {
    let wt = worktree.to_string_lossy();
    let vars = [
        ("repo", repo.name.as_str()),
        ("branch", branch),
        ("worktree_path", &wt),
    ];
    for hook in cfg
        .hooks
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter(|h| h.event == event)
    {
        let cmd = render(&hook.run, &vars);
        eprintln!("[{event}] {cmd}");
        let mut command = Command::new("sh");
        command.arg("-c").arg(&cmd).current_dir(worktree);
        // Hook stdout → our stderr (streamed, so long hooks like npm install
        // stay live) so it can't pollute the worktree path on tonic's stdout.
        redirect_stdout_to_stderr(&mut command);
        // A nonzero exit or a spawn failure are both "the hook didn't succeed".
        let outcome = command.status();
        let failure = match &outcome {
            Ok(s) if s.success() => None,
            Ok(s) => Some(s.to_string()),
            Err(e) => Some(format!("could not run: {e}")),
        };
        if let Some(reason) = failure {
            if fatal {
                bail!("hook failed ({event}): {cmd} ({reason})");
            }
            eprintln!(
                "{} hook failed ({event}): {cmd} ({reason}) — worktree kept, continuing",
                "!".if_supports_color(Stream::Stderr, |t| t.yellow())
            );
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// tmux mode (#125)
// ---------------------------------------------------------------------------
//
// One session per worktree. tmux owns the state: a worktree's session is the
// one *started* in its dir (`session_path`), not one with a given name, so it's
// found whatever it's called, and a worktree made with plain git gets one
// lazily on first arrival. tonic stores nothing.

/// Where this process is, as far as tmux goes. One answer for both questions
/// that depend on it — may we switch (only `In`), and may `rm` kill sessions
/// (not when `Unknown`: one of them might be ours).
enum TmuxHere {
    /// Neither `$TMUX` nor `$TMUX_PANE`: not in any tmux session.
    Outside,
    /// Our session's id. `$TMUX` names the server tmux commands reach;
    /// `$TMUX_PANE` pins our session (a bare `display` reports the client's
    /// *current* session, which may be another).
    In(String),
    /// In tmux, but our session can't be told: one variable without the other
    /// (e.g. `env -u TMUX` when nesting, so commands reach the default server,
    /// maybe ours), or a pane id that server doesn't know.
    Unknown,
}

fn tmux_here() -> TmuxHere {
    match (std::env::var_os("TMUX"), std::env::var("TMUX_PANE").ok()) {
        (None, None) => TmuxHere::Outside,
        (Some(_), Some(pane)) => tmux_capture(&["display", "-p", "-t", &pane, "#{session_id}"])
            .ok()
            .filter(|s| !s.is_empty())
            .map_or(TmuxHere::Unknown, TmuxHere::In),
        _ => TmuxHere::Unknown,
    }
}

/// Take the user to the worktree at `path`: in tmux mode inside tmux, switch
/// the client to its session (creating it if needed); otherwise, or if that
/// fails, print the path for the shell wrapper to cd to. A switch prints
/// nothing, so the old pane stays put in its own worktree.
fn arrive(cfg: &Config, path: &Path) {
    // Any viewer moving counts: printing too would cd the old session's pane
    // into another worktree.
    let switched = cfg.tmux == Some(true)
        && matches!(tmux_here(), TmuxHere::In(own) if tmux_switch(&own, path) != Moved::None);
    if !switched {
        println!("{}", path.display());
    }
}

/// How many of the clients viewing our session `tmux_switch` moved.
#[derive(PartialEq)]
enum Moved {
    None,
    Partial,
    All,
}

/// Switch the clients viewing our session (`own`) to the session for the
/// worktree at `path`, creating it if needed. Each client is named with `-c`:
/// without it, tmux picks one, and from a session nobody is viewing that moves
/// some other terminal. Failures warn. `None` with no viewer (no one to move)
/// or when the target *is* our session (the pane may have cd'd elsewhere, so
/// it needs the path instead).
fn tmux_switch(own: &str, path: &Path) -> Moved {
    let clients = match tmux_capture(&["list-clients", "-t", own, "-F", "#{client_name}"]) {
        Ok(c) if !c.is_empty() => c,
        Ok(_) => return Moved::None,
        Err(e) => {
            tmux_warn(&e);
            return Moved::None;
        }
    };
    let id = match tmux_session_for(path) {
        Ok(id) if id != own => id,
        Ok(_) => return Moved::None,
        Err(e) => {
            tmux_warn(&e);
            return Moved::None;
        }
    };
    let (mut any, mut all) = (false, true);
    for c in clients.lines() {
        let ok = tmux_capture(&["switch-client", "-c", c, "-t", &id])
            .map_err(|e| tmux_warn(&e))
            .is_ok();
        any |= ok;
        all &= ok;
    }
    match (any, all) {
        (true, true) => Moved::All,
        (true, false) => Moved::Partial,
        _ => Moved::None,
    }
}

fn tmux_warn(e: &anyhow::Error) {
    eprintln!(
        "{} tmux: {e:#}",
        "!".if_supports_color(Stream::Stderr, |t| t.yellow())
    );
}

/// `(id, name, start dir)` of every session; empty when no server is running.
fn tmux_sessions() -> Vec<(String, String, PathBuf)> {
    let out = tmux_capture(&[
        "list-sessions",
        "-F",
        "#{session_id}\t#{session_name}\t#{session_path}",
    ])
    .unwrap_or_default();
    out.lines()
        .filter_map(|l| {
            let mut f = l.splitn(3, '\t');
            Some((f.next()?.into(), f.next()?.into(), PathBuf::from(f.next()?)))
        })
        .collect()
}

/// Ids of the `sessions` started in `path`.
fn tmux_sessions_at(sessions: &[(String, String, PathBuf)], path: &Path) -> Vec<String> {
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let target = canon(path);
    sessions
        .iter()
        .filter(|(_, _, p)| canon(p) == target)
        .map(|(id, _, _)| id.clone())
        .collect()
}

/// The session for the worktree at `path`, created detached if there's none.
/// Named after the worktree dir; if another session already has that name
/// (e.g. same-named worktrees of two repos), tmux numbers it instead.
fn tmux_session_for(path: &Path) -> Result<String> {
    let sessions = tmux_sessions();
    if let Some(id) = tmux_sessions_at(&sessions, path).into_iter().next() {
        return Ok(id);
    }
    let name = session_name(path);
    let dir = path.to_string_lossy();
    let mut args = vec!["new-session", "-d", "-P", "-F", "#{session_id}", "-c", &dir];
    if !sessions.iter().any(|(_, n, _)| *n == name) {
        args.extend(["-s", &name]);
    }
    tmux_capture(&args)
}

/// A session name from the worktree dir: `.` and `:` are tmux target
/// separators, so they become `_`.
fn session_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().replace(['.', ':'], "_"))
        .unwrap_or_default()
}

/// Run tmux and return its trimmed stdout; its stderr becomes the error.
fn tmux_capture(args: &[&str]) -> Result<String> {
    let out = Command::new("tmux").args(args).output().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            anyhow!("tmux not found on PATH — tmux mode (`tmux = true`) needs it installed")
        } else {
            anyhow!("running tmux: {e}")
        }
    })?;
    if !out.status.success() {
        bail!(
            "tmux {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    // ponytail: lossy, so one non-UTF-8 session path can't blank the whole
    // listing; that worktree just never matches (a new session per visit).
    // Parse bytes via OsStr if anyone hits it.
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn render(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = template.to_string();
    for (k, v) in vars {
        out = out.replace(&format!("{{{k}}}"), v);
    }
    out
}

fn abs(base: &Path, p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    }
}

fn git_run(dir: &Path, args: &[&str]) -> Result<()> {
    let mut cmd = Command::new("git");
    cmd.args(args).current_dir(dir);
    // git worktree add prints "HEAD is now at ..." to stdout; keep it (and any
    // other git chatter) off tonic's stdout so the worktree path stays clean.
    redirect_stdout_to_stderr(&mut cmd);
    let status = cmd.status().context("running git")?;
    if !status.success() {
        bail!("git {} failed", args.join(" "));
    }
    Ok(())
}

/// Route a child's stdout to our stderr, so subprocess chatter never lands on
/// tonic's stdout (which carries the worktree path for shell `cd` integration).
#[cfg(unix)]
fn redirect_stdout_to_stderr(cmd: &mut Command) {
    if let Ok(fd) = std::io::stderr().as_fd().try_clone_to_owned() {
        cmd.stdout(std::process::Stdio::from(fd));
    }
}

#[cfg(not(unix))]
fn redirect_stdout_to_stderr(_cmd: &mut Command) {}

fn git_capture(dir: Option<&Path>, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("git");
    cmd.args(args);
    if let Some(d) = dir {
        cmd.current_dir(d);
    }
    let out = cmd.output().context("running git")?;
    if !out.status.success() {
        bail!("git {} failed", args.join(" "));
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_string())
}

#[cfg(test)]
// Tests may unwrap and index freely — the deny-panic lints target production.
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn cap_name_cuts_long_names_keeping_the_prefix() {
        assert_eq!(cap_name("main"), "main");
        assert_eq!(cap_name("abcd1234_sixteen"), "abcd1234_sixteen"); // exactly at cap
        assert_eq!(cap_name("abcd1234_description_of"), "abcd1234_descri…");
        assert_eq!(
            cap_name("abcd1234_description_of").chars().count(),
            LINEAGE_NAME_CAP
        );
    }

    #[test]
    fn shell_wrapper_per_shell() {
        assert!(shell_wrapper("zsh").unwrap().contains("tonic()"));
        assert!(shell_wrapper("bash").unwrap().contains("tonic()"));
        assert!(shell_wrapper("fish").unwrap().contains("function tonic"));
        assert!(shell_wrapper("elvish").is_none());
    }

    #[test]
    fn render_substitutes() {
        let out = render(
            "{repo}.git/{branch}",
            &[("repo", "tonic"), ("branch", "feat/x")],
        );
        assert_eq!(out, "tonic.git/feat/x");
    }

    #[test]
    fn session_name_sanitizes_tmux_separators() {
        assert_eq!(session_name(Path::new("/x/app-v1.2:rc")), "app-v1_2_rc");
    }

    #[test]
    fn merge_later_wins_per_key() {
        let mut base = Config {
            worktree_path: Some("a".into()),
            ..Config::default()
        };
        base.merge(Config {
            worktree_path: Some("b".into()),
            ..Config::default()
        });
        assert_eq!(base.worktree_path.as_deref(), Some("b"));
    }

    #[test]
    fn worktree_base_normal_vs_bare() {
        // normal: base is the parent of the main working tree
        assert_eq!(
            worktree_base(false, Path::new("/src/myrepo")),
            PathBuf::from("/src")
        );
        // bare: base is the bare dir itself (siblings land inside it)
        assert_eq!(
            worktree_base(true, Path::new("/src/myrepo.git")),
            PathBuf::from("/src/myrepo.git")
        );
    }

    #[test]
    fn parse_worktree_finds_branch() {
        let out = "worktree /repo/main\nHEAD abc\nbranch refs/heads/main\n\n\
                   worktree /repo/.worktrees/feat\nHEAD def\nbranch refs/heads/feat\n";
        assert_eq!(
            parse_worktree(out, "feat"),
            Some(PathBuf::from("/repo/.worktrees/feat"))
        );
        assert_eq!(parse_worktree(out, "nope"), None);
    }

    #[test]
    fn worktree_path_default_flattens_slash() {
        let repo = Repo {
            root: None,
            git_dir: PathBuf::from("/x/r/.git"),
            main: PathBuf::from("/x/r"),
            name: "r".into(),
            bare: false,
        };
        // default template "{repo}-{branch}", resolved against the main worktree's
        // parent; "feat/x" flattens to one dir.
        assert_eq!(
            worktree_path_for(&repo, &Config::default(), "feat/x"),
            PathBuf::from("/x/r-feat-x")
        );
    }

    #[test]
    fn new_branch_args_from_head_and_base() {
        let mut a = vec!["worktree".to_string(), "add".to_string()];
        new_branch_args(&mut a, "foo", "/p", None);
        assert_eq!(a, ["worktree", "add", "-b", "foo", "/p"]);

        let mut b: Vec<String> = Vec::new();
        new_branch_args(&mut b, "foo", "/p", Some("main"));
        assert_eq!(b, ["-b", "foo", "/p", "main"]);
    }

    #[test]
    fn bare_anchor_distinct_from_branch_named_bare() {
        let out = "worktree /repo.git\nbare\n\n\
                   worktree /repo.git/bare\nHEAD abc\nbranch refs/heads/bare\n";
        let wts = parse_worktrees(out);
        // anchor: bare flag set, not a resolvable branch
        assert!(wts[0].bare);
        // the branch literally named "bare": not the anchor, and cd finds it
        assert!(!wts[1].bare);
        assert_eq!(
            parse_worktree(out, "bare"),
            Some(PathBuf::from("/repo.git/bare"))
        );
    }

    #[test]
    fn mode_defaults_to_copy() {
        let cfg = Config {
            include: Some(vec![Include {
                pattern: "node_modules".into(),
                mode: Mode::Symlink,
            }]),
            ..Config::default()
        };
        assert_eq!(cfg.mode_for("node_modules"), Mode::Symlink);
        assert_eq!(cfg.mode_for(".env"), Mode::Copy);
    }
}
