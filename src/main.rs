//! npb — a persistent fact store for iterating on nixpkgs changes.
//!
//! See DESIGN.md for the architecture. The pure data model lives in [`model`];
//! `npb` is a single command that evaluates a `base → head` change, builds
//! whatever the changed set needs, and renders a Markdown report.

mod build;
mod cache;
mod cacheversion;
mod clean;
mod eval;
mod evalfile;
mod live;
mod model;
mod paths;
mod prompt;
mod report;
mod store;

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Command as Proc;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, Parser};
use clap_complete::Shell;

use crate::model::{BuildPolicy, Coverage, Profile, Rev};

/// The npb source tree this binary was built from, as a GitHub URL: the tag of
/// the release it was cut from, so a report and the binary that produced it name
/// one version. `--version` prints that same version (clap, from
/// `CARGO_PKG_VERSION`) — npc's scheme.
pub const URL: &str = concat!(
    "https://github.com/samestep/",
    env!("CARGO_PKG_NAME"),
    "/tree/v",
    env!("CARGO_PKG_VERSION"),
);

/// The tools npb shells out to, as absolute paths baked in at compile time by
/// the packaging (`GIT_BIN`, `NIX_BIN`, … in `flake.nix`) — npc's scheme, and
/// the reason nothing here is looked up on `PATH`: npb runs the exact tools it
/// was built against, not whatever the caller happens to have installed (§4's
/// disk story needs *that* `nix`, a 2.35, not the user's older one), and the
/// unwrapped binary behaves the same inside a dev shell and out. (macOS'
/// `sysctl`, in [`eval`], stays a bare PATH lookup: it's an OS tool no package
/// provides, and the memory probe that calls it already falls back on failure.)
pub const GIT: &str = env!("GIT_BIN");
pub const NIX: &str = env!("NIX_BIN");
pub const NIX_STORE: &str = env!("NIX_STORE_BIN");
pub const NIX_INSTANTIATE: &str = env!("NIX_INSTANTIATE_BIN");
pub const NIX_EVAL_JOBS: &str = env!("NIX_EVAL_JOBS_BIN");
pub const ROM: &str = env!("ROM_BIN");

#[derive(Parser)]
#[command(name = "npb", version, about = "Nixpkgs build outcome diff CLI")]
struct Cli {
    /// Nixpkgs clone
    #[arg(short = 'C', default_value = ".")]
    path: PathBuf,
    /// Revision before the change
    #[arg(long, value_name = "REV")]
    base: Option<String>,
    /// Revision after the change [default: working tree]
    #[arg(long, value_name = "REV")]
    head: Option<String>,
    /// Set --base's default and --head to a pull request
    #[arg(long, value_name = "NUMBER", conflicts_with_all = ["head", "patch"])]
    pr: Option<u64>,
    /// Apply a diff on top of --head
    #[arg(long, value_name = "PATH|REV...REV")]
    patch: Option<String>,
    /// Compare merge-base to --head, instead of --base to merge
    #[arg(long)]
    no_merge: bool,
    /// Don't add passthru.tests
    #[arg(long)]
    no_tests: bool,
    /// Every non-test package to build [default: all changes]
    #[arg(short = 'p', long, value_name = "ATTR")]
    package: Vec<String>,
    /// Enable allowUnsupportedSystem in Nixpkgs config
    #[arg(long)]
    allow_unsupported: bool,
    /// Enable allowBroken in Nixpkgs config
    #[arg(long)]
    allow_broken: bool,
    /// Set allowInsecurePredicate to true in Nixpkgs config
    #[arg(long)]
    allow_insecure: bool,
    /// Nixpkgs overlay expression
    #[arg(long, value_name = "EXPR")]
    overlay: Vec<String>,
    /// Try to build derivations that have failed before
    #[arg(long)]
    retry: bool,
    /// Every system to evaluate [default: just this system]
    #[arg(short, long)]
    system: Vec<String>,
    /// Delete least recently used cache entries
    #[arg(long, value_name = "SIZE|DATE|DURATION", exclusive = true)]
    clean: Option<String>,
    /// Generate shell completions
    #[arg(long, value_name = "SHELL", exclusive = true)]
    completions: Option<Shell>,
}

/// The host Nix system double, e.g. `aarch64-linux`.
fn host_system() -> String {
    let arch = std::env::consts::ARCH; // e.g. "aarch64", "x86_64"
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other, // "linux"
    };
    format!("{arch}-{os}")
}

/// The nixpkgs clone to operate on: `--nixpkgs` if given, else the current
/// directory (assumed to be the root of a nixpkgs checkout). Canonicalized,
/// because a relative `--nixpkgs` that `git -C` accepts would be embedded
/// verbatim in the eval expression, where `builtins.fetchGit` needs an
/// absolute path.
fn resolve_repo(p: PathBuf) -> Result<PathBuf> {
    p.canonicalize()
        .with_context(|| format!("resolving nixpkgs path {}", p.display()))
}

fn resolve_systems(system: Vec<String>) -> Vec<String> {
    if system.is_empty() {
        vec![host_system()]
    } else {
        system
    }
}

/// The canonical repo to fetch PR refs from: a PR number is a NixOS/nixpkgs
/// identity, and the local clone's `origin` may well be a personal fork, so we
/// never rely on a configured remote.
const UPSTREAM: &str = "https://github.com/NixOS/nixpkgs";

/// Spawn `git -C repo ARGS` and return its completed output — the shared spawn
/// behind [`git`], [`fetch_ref`], and [`resolve_commit`], each of which applies
/// its own exit-code handling to the result.
/// A `git -C <repo>` command with the invoking user's global and system config
/// neutralized (`GIT_CONFIG_GLOBAL`/`GIT_CONFIG_SYSTEM` → `/dev/null`), so npb's
/// merges, `apply`s, and merge-base choices are a pure function of the repository
/// and npb's own git — never the user's `~/.gitconfig` (a custom merge driver,
/// `merge.conflictStyle`, `merge.renormalize`, …). Repository config and
/// `.gitattributes` (e.g. nixpkgs' `nixos/modules/module-list.nix merge=union`)
/// still apply: those are content under review, not the user's environment. This
/// is part of what keeps a review reproducible byte-for-byte on another machine
/// (DESIGN §6): npb *owns* the merge, so the environment it runs git in must not
/// perturb the result.
fn git_command(repo: &std::path::Path) -> Proc {
    let mut cmd = Proc::new(GIT);
    cmd.arg("-C")
        .arg(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null");
    cmd
}

fn git_output(repo: &std::path::Path, args: &[&str]) -> Result<std::process::Output> {
    git_command(repo)
        .args(args)
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))
}

/// Run `git -C repo ARGS`; return trimmed stdout, or an error carrying stderr.
fn git(repo: &std::path::Path, args: &[&str]) -> Result<String> {
    let out = git_output(repo, args)?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_string())
}

/// `git merge-base base head` in `repo`.
fn git_merge_base(repo: &std::path::Path, base: &str, head: &str) -> Result<String> {
    git(repo, &["merge-base", base, head])
}

/// Fetch `ref_name` from `upstream` into `repo`'s ref of the same name,
/// force-updating it (the `+` refspec) so a moved PR ref is picked up. Returns
/// `Ok(true)` if it now exists, `Ok(false)` if `upstream` has no such ref (a
/// merged or closed PR has no `merge` ref — GitHub keeps it only while a PR is
/// open, even when it conflicts), and `Err` on any other failure —
/// including an unreachable network, which a `--pr` run treats as fatal rather
/// than silently reviewing a stale snapshot.
fn fetch_ref(repo: &std::path::Path, upstream: &str, ref_name: &str) -> Result<bool> {
    let refspec = format!("+{ref_name}:{ref_name}");
    let out = git_output(repo, &["fetch", upstream, &refspec])?;
    if out.status.success() {
        return Ok(true);
    }
    let err = String::from_utf8_lossy(&out.stderr);
    if err.contains("couldn't find remote ref") {
        return Ok(false);
    }
    bail!(
        "git fetch {ref_name} from {upstream} failed: {}",
        err.trim()
    );
}

/// Fetch the PR snapshot and return its target tip and head. GitHub's test-merge
/// parents supply both revisions. A review on an explicit base also checks the
/// published head so the patch comes from the PR's current snapshot.
fn fetch_pr_revs(
    repo: &std::path::Path,
    upstream: &str,
    pr: u64,
    no_merge: bool,
    custom_base: bool,
) -> Result<(String, String)> {
    let head_ref = format!("refs/pull/{pr}/head");
    let merge_ref = format!("refs/pull/{pr}/merge");

    let (target, head_tip) = if fetch_ref(repo, upstream, &merge_ref)? {
        // Resolve the moving ref once so both parents come from the same merge.
        let merge = resolve_commit(repo, &merge_ref)?;
        (
            resolve_commit(repo, &format!("{merge}^1"))?,
            resolve_commit(repo, &format!("{merge}^2"))?,
        )
    } else {
        if !fetch_ref(repo, upstream, &head_ref)? {
            bail!("PR #{pr} not found on {upstream}");
        }
        if custom_base {
            bail!(
                "Cannot determine the target and fork point for --base because \
                 PR #{pr} has no test-merge commit ({merge_ref})."
            );
        }
        if !no_merge {
            bail!(
                "PR #{pr} has no test-merge commit ({merge_ref}): GitHub keeps \
                 that ref only while a PR is open — even a conflicting open PR \
                 keeps it — so this almost always means PR #{pr} is already \
                 merged or closed, not that it conflicts with its base.\n\
                 If it really is still open, re-run with `--pr {pr} --no-merge` \
                 to compare the PR head against its fork point with master \
                 instead."
            );
        }
        // For the existing fork-point review, fall back to master.
        (
            resolve_commit(repo, "master")?,
            resolve_commit(repo, &head_ref)?,
        )
    };

    // An unmergeable or recently updated PR can have a stale test merge.
    // Check that the test merge's second parent is still the PR head.
    if custom_base
        && (!fetch_ref(repo, upstream, &head_ref)? || resolve_commit(repo, &head_ref)? != head_tip)
    {
        bail!(
            "PR #{pr}'s head and test-merge commit ({merge_ref}) disagree. \
             Retry once GitHub has refreshed the test merge."
        );
    }
    Ok((target, head_tip))
}

fn resolve_pr(
    repo: &std::path::Path,
    pr: u64,
    target: String,
    head_tip: String,
    no_merge: bool,
) -> Result<(Rev, Rev)> {
    let base_tip = commit_source(repo, target, format!("#{pr} base"))?;
    let head = commit_source(repo, head_tip, format!("#{pr} head"))?;
    apply_merge(repo, base_tip, head, no_merge)
}

/// `git -C repo ARGS` with extra environment set — the spawn behind the
/// working-tree capture (`worktree_source`), which needs a throwaway
/// `GIT_INDEX_FILE` and pinned author/committer identity+dates. Trimmed stdout,
/// or an error carrying stderr (like [`git`]).
fn git_env(repo: &std::path::Path, envs: &[(&str, &str)], args: &[&str]) -> Result<String> {
    let mut cmd = git_command(repo);
    cmd.args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_string())
}

/// `git diff --binary A B` in `repo`, returned *untrimmed* — a patch's exact
/// bytes (including any trailing newline) must survive for `git apply` to read
/// it back. Used to reconstruct the diff a live working-tree review captured,
/// for the report's reproduction command.
fn git_diff_binary(repo: &std::path::Path, a: &str, b: &str) -> Result<String> {
    let out = git_output(repo, &["diff", "--binary", a, b])?;
    if !out.status.success() {
        bail!(
            "git diff {a} {b} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8(out.stdout)?)
}

/// Whether `git diff A B` touches any binary file. `--numstat` prints
/// `added\tdeleted\tpath` per file, with `-\t-` for a binary one — the signal
/// that GitHub's text `.diff` couldn't carry the change, so the reproduction
/// command must embed a `--binary` diff rather than a compare expression.
fn diff_has_binary(repo: &std::path::Path, a: &str, b: &str) -> Result<bool> {
    let out = git(repo, &["diff", "--numstat", a, b])?;
    Ok(out.lines().any(|l| l.starts_with("-\t-\t")))
}

/// The tree object a commit points at — the eval cache key (see [`Rev`]).
fn tree_of(repo: &std::path::Path, commit: &str) -> Result<String> {
    git(repo, &["rev-parse", &format!("{commit}^{{tree}}")])
}

/// Wrap a resolved commit sha as a [`Rev`]: its tree is the eval cache key, the
/// sha is both `fetchGit`'s commit and the [`Rev::label`], and `display` is the
/// human name of this side for the live tree (the ref the user typed, or a
/// default's name — never the resolved sha unless the user typed one).
fn commit_source(repo: &std::path::Path, commit: String, display: String) -> Result<Rev> {
    let tree = tree_of(repo, &commit)?;
    Ok(Rev {
        tree,
        label: commit.clone(),
        commit,
        display,
    })
}

/// The default head: `HEAD`, or — when the working tree has uncommitted changes
/// — the working tree itself, captured as a synthetic content-addressed commit
/// ([`worktree_source`]). This is what lets `npb` review in-progress work;
/// committing that work as-is later is a cache *hit*, since both resolve to the
/// identical tree (see [`Rev`]). Its live-tree `display` is `HEAD` when clean and
/// `HEAD*` when dirty (the same `*` marker the report and `--patch` use).
fn head_source(repo: &std::path::Path) -> Result<Rev> {
    let head = resolve_commit(repo, "HEAD")?;
    match worktree_source(repo, &head)? {
        Some(rev) => Ok(rev),
        None => commit_source(repo, head, "HEAD".into()),
    }
}

/// Capture the working tree's uncommitted changes as a [`Rev`], or `None` when
/// there are none. Uses `git stash create`, which snapshots edits/deletions to
/// tracked files and staged-new files — but **not fully-untracked files** (`git
/// add` them to have npb see them) — into a commit *without* disturbing the
/// branch, index, or working tree, and crucially reuses git's real index stat
/// cache, so a clean tree costs ~`git status` time (tens of ms on nixpkgs)
/// rather than re-hashing every tracked file (~1.3 s). Its *tree* is pure
/// content (no timestamp), so an unchanged working tree yields the same eval key
/// on every run (a warm cache hit); over that tree npb mints its *own*
/// deterministic commit for `fetchGit` — pinned identity + epoch dates + parent
/// `head`, so its sha is stable across runs (the stash commit's own sha is not:
/// it embeds the current time, which is exactly why we don't use it) — pinned
/// under `refs/npb/worktree` so a `git gc` can't drop the dangling object before
/// the eval fetches it. Two commits with one tree fetch to the identical source
/// path, so keying on the tree — not this commit — is what makes it cache
/// correctly (DESIGN §6).
fn worktree_source(repo: &std::path::Path, head: &str) -> Result<Option<Rev>> {
    // `stash create` prints the stash commit's sha, or nothing when the tree is
    // clean — either way it leaves the branch/index/working tree untouched.
    let stash = git(repo, &["stash", "create"])?;
    if stash.is_empty() {
        return Ok(None); // nothing uncommitted to review
    }
    Ok(Some(worktree_commit(
        repo,
        tree_of(repo, &stash)?,
        head,
        dirty_display("HEAD"),
    )?))
}

/// Display name for a synthetic "anchor plus a diff" head: the base's name with
/// npb's `*` dirty-marker appended. Single-sourced so the marker can't drift
/// between the working-tree, `--patch`, and `--compare` heads that all use it.
fn dirty_display(base: &str) -> String {
    format!("{base}*")
}

/// Mint npb's deterministic synthetic head commit over `tree` with parent
/// `parent`. A fixed identity + epoch dates make the sha a pure function of
/// `(tree, parent)`, so the same content reproduces it run to run, and it's
/// pinned under `refs/npb/worktree` so a `git gc` can't drop the dangling object
/// before `fetchGit` reads it. Shared by the live working-tree capture
/// ([`worktree_source`]) and the `--patch` reconstruction ([`patch_source`]):
/// both are "a synthetic head over an anchor", so both yield the identical Rev
/// for identical content (DESIGN §6).
fn worktree_commit(
    repo: &std::path::Path,
    tree: String,
    parent: &str,
    display: String,
) -> Result<Rev> {
    const EPOCH: &str = "1970-01-01T00:00:00Z";
    let ident = [
        ("GIT_AUTHOR_NAME", "npb"),
        ("GIT_AUTHOR_EMAIL", "npb@localhost"),
        ("GIT_AUTHOR_DATE", EPOCH),
        ("GIT_COMMITTER_NAME", "npb"),
        ("GIT_COMMITTER_EMAIL", "npb@localhost"),
        ("GIT_COMMITTER_DATE", EPOCH),
    ];
    let commit = git_env(
        repo,
        &ident,
        &[
            "commit-tree",
            &tree,
            "-p",
            parent,
            "-m",
            "npb: uncommitted working tree",
        ],
    )?;
    git(repo, &["update-ref", "refs/npb/worktree", &commit])?;
    Ok(Rev {
        tree,
        commit,
        label: "worktree".into(),
        display,
    })
}

/// Review a `diff` applied on top of `anchor` (`--patch`): apply it into a
/// throwaway index seeded from `anchor` — never touching the real index or
/// working tree — write that to a tree, and mint the same deterministic
/// synthetic head as the live working-tree capture ([`worktree_commit`]). The
/// tree is pure content, so the eval keys on it regardless of the (ephemeral)
/// commit sha — which is what lets a report's reproduction command rebuild a PR
/// head or a working tree from a diff alone, without the original commit being
/// fetchable (DESIGN §8). The diff must apply cleanly onto `anchor` (npb emits
/// it against exactly that anchor); a failure is fatal rather than a silent
/// mis-review.
fn patch_source(
    repo: &std::path::Path,
    anchor: &str,
    diff: &str,
    anchor_display: &str,
) -> Result<Rev> {
    let anchor = resolve_commit(repo, anchor)?;
    let display = dirty_display(anchor_display);
    // Older reports could emit a blank heredoc for a head with no net diff.
    if diff.trim().is_empty() {
        return worktree_commit(repo, tree_of(repo, &anchor)?, &anchor, display);
    }
    // A throwaway index seeded from the anchor, so `git apply --cached` matches
    // the patch's context against the anchor's blobs without touching anything.
    let dir = tempfile::tempdir().context("creating a temp dir for the --patch index")?;
    let index = dir.path().join("index");
    let patch = dir.path().join("patch.diff");
    std::fs::write(&patch, diff).context("writing the --patch diff to a temp file")?;
    let (index, patch) = (path_str(&index)?, path_str(&patch)?);
    let env = [("GIT_INDEX_FILE", index)];
    git_env(repo, &env, &["read-tree", &anchor])?;
    git_env(repo, &env, &["apply", "--cached", "--binary", patch])
        .context("applying the --patch diff onto the head")?;
    let tree = git_env(repo, &env, &["write-tree"])?;
    // The patched head is `anchor` plus a diff, shown with the same `*` marker
    // the report and the working-tree capture use.
    worktree_commit(repo, tree, &anchor, display)
}

/// A path as a UTF-8 `&str`, or an error (paths npb makes are always UTF-8).
fn path_str(p: &std::path::Path) -> Result<&str> {
    p.to_str()
        .with_context(|| format!("path is not valid UTF-8: {}", p.display()))
}

/// Fetch a GitHub compare diff (`--patch A...B`) for `NixOS/nixpkgs`. The
/// argument is the `A...B` expression, turned into `compare/A...B.diff`; npb
/// downloads it rather than shelling out to `curl`, so the reproduction command
/// depends on no external binary. A non-2xx or transport error is fatal (like
/// `--pr`, npb won't proceed on a diff it couldn't fetch).
fn fetch_compare_diff(expr: &str) -> Result<String> {
    let url = format!("{UPSTREAM}/compare/{expr}.diff");
    // `read_to_string` caps the body at 10 MiB by default, the same cap ureq 2's
    // `into_string` had; a compare diff past that fails loudly either way.
    ureq::get(&url)
        .call()
        .with_context(|| format!("fetching {url}"))?
        .body_mut()
        .read_to_string()
        .with_context(|| format!("reading the diff from {url}"))
}

/// Pin a compare expression `A...B` to `<shaA>...<shaB>` by pinning *both*
/// endpoints to an immutable sha (each [`pin_endpoint`]ed exactly once). The
/// resulting immutable expression is what npb hands GitHub — for this review's
/// download *and* for the reproduction command — so re-fetching it later returns
/// the identical diff no matter how `A`/`B` have moved since. The `...`
/// (merge-base) form is preserved: GitHub still diffs `merge-base(shaA, shaB)`
/// against `shaB`, just against fixed commits.
fn pin_compare(repo: &std::path::Path, expr: &str) -> Result<String> {
    let (a, b) = expr
        .split_once("...")
        .with_context(|| format!("compare expression must be `A...B`; got {expr:?}"))?;
    let a = pin_endpoint(repo, a)?;
    let b = pin_endpoint(repo, b)?;
    Ok(format!("{a}...{b}"))
}

/// True if `rev` is a full-length (40-hex) commit sha. Such a name is already
/// immutable and content-addressed, so it needs no local resolution to be
/// drift-proof — GitHub can resolve it in nixpkgs's fork network even when the
/// endpoint isn't fetchable in the local clone.
fn is_full_sha(rev: &str) -> bool {
    rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Pin one compare endpoint to an immutable sha. A full sha is already immutable
/// (and lives in GitHub's fork network), so it passes through as-is *without*
/// needing to exist in the local clone — this lets a compare name a commit the
/// clone never fetched (a PR head from a fork, say) that GitHub can still diff.
/// Any other name (a branch, a tag, a short sha) is resolved in the local clone,
/// so a name the clone lacks is a hard error here rather than a silently-drifting
/// review later.
fn pin_endpoint(repo: &std::path::Path, rev: &str) -> Result<String> {
    if is_full_sha(rev) {
        Ok(rev.to_ascii_lowercase())
    } else {
        resolve_commit(repo, rev)
    }
}

/// Resolve a revision (ref, short/full sha, tag, `HEAD~1`, …) to a full commit
/// sha, so callers can use friendly names even though `fetchGit` needs a rev.
fn resolve_commit(repo: &std::path::Path, rev: &str) -> Result<String> {
    let rev_arg = format!("{rev}^{{commit}}");
    let out = git_output(
        repo,
        &["rev-parse", "--verify", "--quiet", rev_arg.as_str()],
    )?;
    if !out.status.success() {
        bail!("cannot resolve revision {rev:?} in {}", repo.display());
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_string())
}

/// Resolve the report's `(base, head)` for a local review, with ergonomic
/// defaults: the base-branch tip defaults to `master`, the head to `HEAD` (or
/// the uncommitted working tree, if dirty — see [`head_source`]). An explicit
/// head is always taken literally — the working tree is only ever used on the
/// default path. The shared merge/`--no-merge` rule ([`apply_merge`]) then
/// derives the final pair.
fn resolve_local(
    repo: &std::path::Path,
    base: String,
    head: Option<String>,
    // The human `display` for an explicit `--head <ref>` (the ref the user typed).
    head_display: Option<String>,
    no_merge: bool,
    // For `--patch`, the head already reconstructed from the diff onto the anchor
    // (a synthetic content-addressed commit shown as `<anchor> *`), built by the
    // caller so it can consult the patch-tree cache before any download (§8).
    patch_head: Option<Rev>,
) -> Result<(Rev, Rev)> {
    let head = match (head, patch_head) {
        (_, Some(ph)) => ph,
        // An explicit `--head <ref>` is echoed as the ref the user typed.
        (Some(h), None) => {
            let disp = head_display.unwrap_or_else(|| h.clone());
            commit_source(repo, resolve_commit(repo, &h)?, disp)?
        }
        (None, None) => head_source(repo)?,
    };
    let base_tip = commit_source(repo, resolve_commit(repo, &base)?, base)?;
    apply_merge(repo, base_tip, head, no_merge)
}

/// Resolve a `--patch <A...B>` compare head, using the patch-tree cache so a warm
/// re-run of a reproduction command needs no network (DESIGN §8). The cache
/// (`Store::patch_tree`) maps `(anchor, sha-pinned expr) → the reconstructed head
/// tree`. On a hit npb re-mints the synthetic head over that tree when its git
/// objects survive — they do right after the review that wrote them, since
/// `refs/npb/worktree` held them — skipping the download entirely; on a miss, or
/// once `git gc` has reclaimed the tree, it downloads the compare diff, applies
/// it, and records the resulting tree. It stores only a tree hash, never the diff,
/// and keys on the command's own `(anchor, expr)` — so it needs no knowledge of
/// the original `--pr` run that produced the reproduction command.
fn resolve_compare_head(
    repo: &std::path::Path,
    cache: &mut store::Store,
    anchor: &Rev,
    expr: &str,
    literal: &str,
    tree: &live::Tree,
) -> Result<Rev> {
    let display = dirty_display(&anchor.display);
    // Older PR reports could compare a commit to itself. A full SHA can pass
    // pin_compare even when the object is missing, so verify it locally before
    // skipping the download.
    if expr
        .split_once("...")
        .is_some_and(|(a, b)| a == b && resolve_commit(repo, a).is_ok())
    {
        return worktree_commit(repo, anchor.tree.clone(), &anchor.commit, display);
    }
    if let Some(cached) = cache.patch_tree(&anchor.commit, expr)? {
        // Re-mint the synthetic head over the cached tree — succeeds iff its
        // objects are still in the repo (no network). If `git gc` reclaimed the
        // tree, `worktree_commit`'s `commit-tree` errors and we fall through to a
        // fresh download, which is exactly the intended graceful degradation.
        if let Ok(head) = worktree_commit(repo, cached, &anchor.commit, display.clone()) {
            return Ok(head);
        }
    }
    // Miss (or the tree was reclaimed): download the compare diff and apply it.
    let dl = tree.node("download", 0);
    let child = tree.node(literal.to_string(), 1);
    dl.set_running();
    child.set_running();
    let diff = fetch_compare_diff(expr)?;
    child.set_done();
    dl.set_done();
    let head = patch_source(repo, &anchor.commit, &diff, &anchor.display)?;
    cache.put_patch_tree(&anchor.commit, expr, &head.tree)?;
    Ok(head)
}

/// Turn a `(base-branch tip, head)` pair into the report's `(base, head)`.
///
/// Default (merge) shape: build a synthetic merge of `head` onto `base` (base
/// as first parent) and report `base → merge`, so the report reflects the head
/// applied on the *current* base — base drift included — exactly what a merge
/// would produce (the same shape a PR's test-merge gives). When the head
/// already descends from the base the merge is a fast-forward, so its tree
/// equals the head's and this collapses to a plain `base → head` at no extra
/// cost; a distinct merged tree (and eval) appears only when the base has
/// genuinely drifted.
///
/// `--no-merge` shape: report `merge-base(base, head) → head`, the fork point —
/// cheap and offline, but blind to base drift since then.
fn apply_merge(
    repo: &std::path::Path,
    base_tip: Rev,
    head: Rev,
    no_merge: bool,
) -> Result<(Rev, Rev)> {
    if no_merge {
        let mb = git_merge_base(repo, &base_tip.commit, &head.commit)
            .context("could not merge-base base and head; pass --base explicitly")?;
        // The base side is really the fork point, not the base tip — name it so.
        let display = format!("merge-base({}, {})", base_tip.display, head.display);
        return Ok((commit_source(repo, mb, display)?, head));
    }
    let merge = merge_source(repo, &base_tip, &head)?;
    Ok((base_tip, merge))
}

/// A whole-tree review of identical trees has an empty diff. A package
/// selection still has explicit targets to evaluate, build, and report.
fn ensure_reviewable_trees(base: &Rev, head: &Rev, coverage: &Coverage) -> Result<()> {
    if base.tree == head.tree && coverage.only().is_none() {
        bail!(
            "base and head are the same tree ({}) — nothing to review.\n\
             (A clean checkout, an unmoved --pr, or a --base/--head typo?)",
            base.tree,
        );
    }
    Ok(())
}

/// Mint a deterministic synthetic merge of `head` onto `base` (base as first
/// parent), mirroring [`worktree_source`]: `git merge-tree` produces the merged
/// tree without touching the working tree, and over it we `commit-tree` with a
/// pinned identity + epoch dates so the commit sha is a pure function of
/// `(tree, base, head)` (a repeat run is a cache hit). The commit is pinned
/// under `refs/npb/merge` so `git gc` can't drop it before the eval fetches it.
/// The merge Rev's label is the head's — the report shows `base → the head`,
/// the change under review, with the merge itself implicit. A merge conflict is
/// a hard error pointing at `--no-merge` (a conflicted tree would only miseval).
///
/// The merge uses one **explicit** merge base, not git's default. Left to itself,
/// `merge-tree` on a head that carries real ancestry builds ort's *recursive
/// virtual base* over every merge base of the pair; but a reproduction rebuilds
/// the head as a synthetic commit with a single parent (the fork), so its merge
/// has exactly one base. Pinning that same single base here makes a review and
/// its repro compute the identical merge even across a criss-cross history — and
/// makes npb's merge one well-defined thing across every input mode (DESIGN §6).
fn merge_source(repo: &std::path::Path, base: &Rev, head: &Rev) -> Result<Rev> {
    let merge_base = git_merge_base(repo, &base.commit, &head.commit)
        .context("computing the merge base for the synthetic merge")?;
    let out = git_output(
        repo,
        &[
            "merge-tree",
            "--write-tree",
            &format!("--merge-base={merge_base}"),
            &base.commit,
            &head.commit,
        ],
    )?;
    if !out.status.success() {
        bail!(
            "cannot merge {} onto {}: they conflict.\n\
             Re-run with --no-merge to diff from their merge-base instead.",
            head.label,
            base.label,
        );
    }
    let tree = String::from_utf8(out.stdout)?.trim().to_string();
    const EPOCH: &str = "1970-01-01T00:00:00Z";
    let ident = [
        ("GIT_AUTHOR_NAME", "npb"),
        ("GIT_AUTHOR_EMAIL", "npb@localhost"),
        ("GIT_AUTHOR_DATE", EPOCH),
        ("GIT_COMMITTER_NAME", "npb"),
        ("GIT_COMMITTER_EMAIL", "npb@localhost"),
        ("GIT_COMMITTER_DATE", EPOCH),
    ];
    let commit = git_env(
        repo,
        &ident,
        &[
            "commit-tree",
            &tree,
            "-p",
            &base.commit,
            "-p",
            &head.commit,
            "-m",
            "npb: synthetic merge",
        ],
    )?;
    git(repo, &["update-ref", "refs/npb/merge", &commit])?;
    // The live-tree name describes the tree actually evaluated: when the merge is
    // a fast-forward its tree equals the head's, so it *is* the head (show it as
    // such); only a genuine drift produces a distinct merge, named `merge(a, b)`.
    let display = if tree == head.tree {
        head.display.clone()
    } else {
        format!("merge({}, {})", base.display, head.display)
    };
    Ok(Rev {
        tree,
        commit,
        label: head.label.clone(),
        display,
    })
}

/// Flatten the per-system changed sets into build targets: every side's drv,
/// deduped by drv. A drv path is system-specific (the system is part of its
/// input hash), so deduping on the drv alone already keeps systems apart. A side
/// that threw under the profile has no drv, so it contributes no target — the
/// meta-blocked packages simply never appear here (DESIGN §6).
fn assemble_targets(
    per_system_changed: &[(String, Vec<evalfile::ChangedAttr>)],
) -> Vec<build::Target> {
    let mut targets: Vec<build::Target> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (_sys, changed) in per_system_changed {
        for c in changed {
            for drv in [&c.base_drv, &c.head_drv] {
                let Some(drv) = drv else { continue };
                if seen.insert(drv.clone()) {
                    targets.push(build::Target {
                        drv_path: drv.clone(),
                    });
                }
            }
        }
    }
    targets
}

/// How a report's reproduction command recovers the review's head on another
/// machine (see [`repro_command`]). Which variant applies is decided in [`run`],
/// where the invocation's provenance is known.
enum HeadRepro {
    /// A fetchable commit: `--head <sha>`.
    Commit(String),
    /// Rebuild the head by applying a GitHub compare diff onto `anchor`:
    /// `--head <anchor> --patch <A...B>`. npb downloads `compare/A...B.diff` and
    /// applies it — force-push proof, since GitHub retains commits by sha in its
    /// fork network, so a pinned compare resolves even after a rebase. `expr` is
    /// always sha-pinned (`<shaA>...<shaB>`): `--pr` builds it from the PR's
    /// resolved endpoints, and a `--patch A...B` review pins both endpoints
    /// via `pin_compare` — so re-fetching it can never drift.
    Compare { anchor: String, expr: String },
    /// Rebuild the head by applying an embedded `diff` onto `anchor`:
    /// `--head <anchor> --patch /dev/stdin <<'PATCH' … PATCH`. For a diff with no
    /// durable re-fetchable identity — an uncommitted working tree, or a
    /// `--patch <file>` review — so the exact diff rides along in the report and
    /// reproduces byte-for-byte offline.
    Embed { anchor: String, diff: String },
}

impl HeadRepro {
    /// Heading for the source that the reproduction command would resolve.
    fn head_display(&self) -> String {
        match self {
            Self::Commit(sha) => sha.clone(),
            Self::Compare { anchor, expr } => compare_head_display(anchor, expr),
            Self::Embed { anchor, .. } => format!("{anchor}\\*"),
        }
    }

    fn local_diff(anchor: String, diff: String) -> (String, Self) {
        if diff.is_empty() {
            return (anchor.clone(), Self::Commit(anchor));
        }
        (format!("{anchor}\\*"), Self::Embed { anchor, diff })
    }
}

/// Quote `s` as one POSIX shell word. A word made only of characters no shell
/// treats specially anywhere in a word (letters, digits, `._+-/:@,`) is left
/// bare, so the common `-p hello -s x86_64-linux` reads as typed. Anything
/// else is wrapped in single quotes, inside which nothing is special, with
/// each embedded `'` spelled `'\''` (close, escaped quote, reopen); newlines
/// need no escaping inside single quotes. The bare set is deliberately narrow:
/// `"` would be stripped (so `-p texlivePackages."texlive.infra"` would name a
/// different, three-element path), and `=`/`~` expand at a word's start in zsh.
fn shell_quote(s: &str) -> String {
    let bare = |c: char| c.is_ascii_alphanumeric() || "._+-/:@,".contains(c);
    if !s.is_empty() && s.chars().all(bare) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// A report's reproduction command (see [`repro_command`]), plus which of its
/// flags broke it across lines — what the report says when it folds a
/// multi-line command away (DESIGN §8).
pub struct ReproCommand {
    pub text: String,
    /// Each flag whose value spans lines, once, in command order: `--overlay`
    /// for an overlay with a newline in it, `--patch` for an embedded diff.
    pub multiline_flags: Vec<&'static str>,
}

/// The shell command a report prints (DESIGN §8) so anyone can reproduce its
/// exact changeset — not the ambiguous invocation the author typed (`npb` alone
/// is a different changeset per machine and day), but the resolved identity.
/// Every form runs `npb … --base <sha> --head <…>` on a **pinned base** and a head
/// whose **tree** is pinned: the eval is tree-keyed and the synthetic merge is
/// deterministic (DESIGN §6), so that reproduces the review byte-for-byte. A
/// fetchable head is just `--head <sha>`; otherwise the head is rebuilt with
/// `--patch` (a GitHub compare download, or an embedded diff — see [`HeadRepro`]
/// and the `--patch` flag), so npb does the git plumbing internally and the
/// command calls no external binary. Only flags that change *what the report
/// contains* are echoed (`--no-merge`, the profile's `--allow-*`, `--no-tests`,
/// each `-p` of a selection, the systems); `--retry` and the eval-sizing
/// knobs don't change the changeset, so they're omitted. They come *before*
/// `--base`/`--head`: the report shows a one-line command unfolded, and two
/// full shas would otherwise push an unusual flag like `-p` past the right
/// edge of its code block.
fn repro_command(
    base_sha: &str,
    head: &HeadRepro,
    no_merge: bool,
    profile: &Profile,
    no_tests: bool,
    coverage: &Coverage,
    systems: &[String],
) -> ReproCommand {
    let mut flags = String::new();
    let mut multiline_flags = Vec::new();
    if no_merge {
        flags.push_str(" --no-merge");
    }
    if profile.broken {
        flags.push_str(" --allow-broken");
    }
    if profile.unsupported {
        flags.push_str(" --allow-unsupported");
    }
    if profile.insecure {
        flags.push_str(" --allow-insecure");
    }
    for o in &profile.overlays {
        flags.push_str(&format!(" --overlay {}", shell_quote(o)));
    }
    if profile.overlays.iter().any(|o| o.contains('\n')) {
        multiline_flags.push("--overlay");
    }
    if no_tests {
        flags.push_str(" --no-tests");
    }
    // A selection decides *what* the report covers, so a repro that omitted it
    // would reproduce a different report (DESIGN §8).
    if let Some(attrs) = coverage.only() {
        for a in attrs {
            flags.push_str(&format!(" -p {}", shell_quote(a)));
        }
    }
    for s in systems {
        flags.push_str(&format!(" -s {}", shell_quote(s)));
    }
    let text = match head {
        HeadRepro::Commit(sha) => format!("npb{flags} --base {base_sha} --head {sha}"),
        HeadRepro::Compare { anchor, expr } => {
            format!("npb{flags} --base {base_sha} --head {anchor} --patch {expr}")
        }
        HeadRepro::Embed { anchor, diff } => {
            multiline_flags.push("--patch");
            let diff = if diff.ends_with('\n') {
                diff.clone()
            } else {
                format!("{diff}\n")
            };
            // A heredoc straight into `--patch /dev/stdin` (just a path npb reads,
            // no `-` special case). `<<'PATCH'` blocks interpolation; a diff body
            // line always has a `+`/`-`/space prefix, so a bare `PATCH` can't occur.
            format!(
                "npb{flags} --base {base_sha} --head {anchor} --patch /dev/stdin <<'PATCH'\n{diff}PATCH"
            )
        }
    };
    ReproCommand {
        text,
        multiline_flags,
    }
}

/// The changed set per system: `(system, changed attrs)`, with `tests` rows
/// folded in. Threaded from [`run_phases`] into the build and the report.
type PerSystemChanged = Vec<(String, Vec<evalfile::ChangedAttr>)>;

/// The changed-package names for the `tests` eval, per side: only packages
/// that evaluated to a drv on that side. A package that threw under the profile
/// has no drv, so there's nothing to test for it there. Sorted + deduped.
fn changed_names(changed: &[evalfile::ChangedAttr]) -> (Vec<String>, Vec<String>) {
    let names_on = |has_drv: fn(&evalfile::ChangedAttr) -> bool| -> Vec<String> {
        let mut v: Vec<String> = changed
            .iter()
            .filter(|c| has_drv(c))
            .map(|c| c.attr.clone())
            .collect();
        v.sort();
        v.dedup();
        v
    };
    (
        names_on(|c| c.base_drv.is_some()),
        names_on(|c| c.head_drv.is_some()),
    )
}

/// Flatten both sides' `test_attr → (pkg_attr, drv)` maps to `test_attr → drv`,
/// dropping any test whose derivation *is* the derivation of the package it
/// hangs off — on both sides (DESIGN §6).
///
/// Such a test is that package under a second name: no new fact, since npb keys
/// on drvpath (§2) and the package's own row already carries it, and the report
/// would only print the pair as an alias (`pkg = pkg.tests.x`). It became
/// reachable with `-p`: naming a `tests` attr directly puts a test derivation in
/// the changed set, and the `tests` phase then enumerates *its* `passthru.tests`,
/// which for the `overrideAttrs`-with-`doCheck` idiom resolve straight back to
/// itself (`x.tests.pytest.tests.pytest`). A whole-set walk can't produce that,
/// since it never descends into `passthru.tests`.
///
/// Both sides must match, so a test that shares one side's derivation with its
/// package but not the other's is a real difference and stays — as does a test
/// present on only one side.
fn drop_self_tests(
    bmap: &HashMap<String, (String, String)>,
    hmap: &HashMap<String, (String, String)>,
    changed: &[evalfile::ChangedAttr],
) -> (HashMap<String, String>, HashMap<String, String>) {
    let parents: HashMap<&str, &evalfile::ChangedAttr> =
        changed.iter().map(|c| (c.attr.as_str(), c)).collect();
    let is_alias = |test: &str| -> bool {
        let Some((pkg, _)) = bmap.get(test).or_else(|| hmap.get(test)) else {
            return false;
        };
        let Some(parent) = parents.get(pkg.as_str()) else {
            return false;
        };
        let drv = |m: &HashMap<String, (String, String)>| m.get(test).map(|(_, d)| d.clone());
        drv(bmap) == parent.base_drv && drv(hmap) == parent.head_drv
    };
    let flat = |m: &HashMap<String, (String, String)>| -> HashMap<String, String> {
        m.iter()
            .filter(|(test, _)| !is_alias(test))
            .map(|(test, (_, drv))| (test.clone(), drv.clone()))
            .collect()
    };
    (flat(bmap), flat(hmap))
}

/// Per-system state accumulated as each platform's eval lands (DESIGN §9). Its
/// `Store` lives here rather than being shared by `&` because `rusqlite`'s
/// connection is `!Sync` and this is touched from eval worker threads (behind the
/// mutex in [`run_phases`]).
struct TestsAccum {
    store: store::Store,
    /// Systems whose eval is complete and diff computed (processed once).
    processed: HashSet<String>,
    /// Each system's changed set (pre-`tests`), assembled in system order later.
    changed: HashMap<String, Vec<evalfile::ChangedAttr>>,
    /// The `tests` phase node, created lazily on the first system with misses.
    tests_phase: Option<Arc<live::Node>>,
    /// The test-listing work + its pre-created (blue) leaves, parallel — executed
    /// grouped after all eval.
    requests: Vec<(Rev, String, Vec<String>)>,
    nodes: Vec<Arc<live::Node>>,
    /// First error from a worker-thread callback, re-raised after eval.
    fatal: Option<anyhow::Error>,
}

/// Reveal a ready system's `tests` leaves (blue) in the tree, in fixed system
/// order, and record its test-listing work for the later grouped execution. A
/// side with no cache misses (or none once the package is skipped) contributes
/// nothing; a system with no misses at all never appears.
#[allow(clippy::too_many_arguments)]
fn reveal_system_tests(
    acc: &mut TestsAccum,
    tree: &live::Tree,
    systems: &[String],
    base: &Rev,
    head: &Rev,
    profile: &Profile,
    sys: &str,
    changed: &[evalfile::ChangedAttr],
) -> Result<()> {
    let (base_names, head_names) = changed_names(changed);
    let sys_index = systems.iter().position(|s| s == sys).unwrap() as i64;

    // Sides with cache misses, deduped by tree (a shared base/head tree is one
    // eval key, hence one leaf) — mirroring the old global (tree, system) dedup.
    let mut pending: Vec<(Rev, Vec<String>)> = Vec::new();
    let mut seen_trees = HashSet::new();
    for (rev, names) in [(base, &base_names), (head, &head_names)] {
        if !seen_trees.insert(rev.tree.clone()) {
            continue;
        }
        let cached = acc
            .store
            .tests_cached_pkgs(&rev.tree, &profile.qualify(sys), names)?;
        let misses: Vec<String> = names
            .iter()
            .filter(|p| !cached.contains(*p))
            .cloned()
            .collect();
        if !misses.is_empty() {
            pending.push((rev.clone(), misses));
        }
    }
    if pending.is_empty() {
        return Ok(());
    }

    // Lazily create the `tests` phase node — a plain push lands it after the
    // `evaluate` subtree (instantiate/probe don't exist yet).
    let phase = acc
        .tests_phase
        .get_or_insert_with(|| tree.node("tests", 0))
        .clone();

    // Build this system's subtree (system spine, then its miss leaves) and splice
    // it into fixed system order.
    let depth = 2;
    let mut subtree: Vec<Arc<live::Node>> = Vec::new();
    subtree.push(tree.detached_node(sys.to_string(), 1, sys_index));
    for (rev, misses) in pending {
        // A bare-count leaf: its number is streamed test jobs — a package yields
        // one or more tests — with no total known ahead of time. Not a shard
        // `NN%` like `evaluate`: `tests` is one shard per key (DESIGN §6), so a
        // `%` could only ever read 0/50/100 — exactly what the blue/yellow/green
        // label already says — so we show just the count.
        let node = tree.detached_counter(rev.display.clone(), depth, -1, sys_index);
        subtree.push(node.clone());
        acc.requests.push((rev, sys.to_string(), misses));
        acc.nodes.push(node);
    }
    tree.insert_sorted(&phase, subtree);
    Ok(())
}

/// A selector review's changed set: resolve every `-p` attr on both trees and
/// pair the two sides into rows (DESIGN §6).
///
/// This is the whole difference between a selection and a delta. There is no
/// whole-set eval and no diff — npb evaluates exactly the attrs it was told to
/// review, so a cold selector run costs seconds rather than the minutes two
/// ~114k-attr walks take. Resolutions are cached per `(tree, system, profile)`
/// (`store::sel_drv`), so the re-run of a report's reproduction command resolves
/// nothing and imports nothing, which is the property the eval files buy for a
/// delta review.
///
/// Every named attr becomes a row, including the ones a diff would drop:
/// identical drvs on both sides (the change doesn't affect it — a real answer to
/// "what does this do to `git`?"), and nothing on either side (➖→➖, which is how
/// a typo'd `-p` shows itself). Rows keep the order they were named in, deduped;
/// the report sorts its own output anyway.
#[allow(clippy::too_many_arguments)]
fn selected_changed_sets(
    repo: &std::path::Path,
    base: &Rev,
    head: &Rev,
    systems: &[String],
    profile: &Profile,
    attrs: &[String],
    store: &mut store::Store,
    tree: &live::Tree,
    handle: live::LiveHandle<'_>,
) -> Result<HashMap<String, Vec<evalfile::ChangedAttr>>> {
    // Dedup, first-seen order: `-p git -p git` is one row, not two.
    let mut wanted: Vec<String> = Vec::new();
    for a in attrs {
        if !wanted.contains(a) {
            wanted.push(a.clone());
        }
    }

    // Cache first, per tree and system. A same-tree review resolves one side
    // and uses those results for both columns.
    let revisions: &[&Rev] = if base.tree == head.tree {
        &[base]
    } else {
        &[base, head]
    };
    let sides = systems
        .iter()
        .flat_map(|sys| revisions.iter().map(move |&rev| (rev, sys)));
    let mut cached: Vec<HashMap<String, model::Resolved>> = Vec::new();
    let mut requests: Vec<(Rev, String, Vec<String>)> = Vec::new();
    for (rev, sys) in sides {
        let hits = store.resolved_attrs(&rev.tree, &profile.qualify(sys), &wanted)?;
        let misses: Vec<String> = wanted
            .iter()
            .filter(|a| !hits.contains_key(*a))
            .cloned()
            .collect();
        requests.push((rev.clone(), sys.clone(), misses));
        cached.push(hits);
    }

    // Resolve the misses (nothing to do when every side was cached), then record
    // them — including the ones that resolved to nothing, so a `-p` naming an attr
    // that isn't there costs one evaluation ever, not one per run.
    let fresh = eval::resolve_attrs(repo, &requests, profile, tree, handle)?;
    for ((rev, sys, _), rows) in requests.iter().zip(&fresh) {
        store.cache_resolutions(&rev.tree, &profile.qualify(sys), rows)?;
    }

    // Pair the sides back up per system. With one tree, both sides use the
    // same resolution map.
    let resolved: Vec<_> = cached
        .into_iter()
        .zip(fresh)
        .map(|(mut hits, rows)| {
            hits.extend(rows);
            hits
        })
        .collect();

    let mut out = HashMap::new();
    for (sys, sides) in systems.iter().zip(resolved.chunks_exact(revisions.len())) {
        let (b, h) = (&sides[0], sides.last().unwrap());
        let rows: Vec<evalfile::ChangedAttr> = wanted
            .iter()
            .map(|attr| {
                let get = |m: &HashMap<String, model::Resolved>| {
                    m.get(attr).cloned().unwrap_or_else(model::Resolved::absent)
                };
                let (base, head) = (get(b), get(h));
                evalfile::ChangedAttr {
                    attr: attr.clone(),
                    base_drv: base.drv_path,
                    head_drv: head.drv_path,
                    base_threw: base.threw,
                    head_threw: head.threw,
                }
            })
            .collect();
        out.insert(sys.clone(), rows);
    }
    Ok(out)
}

/// The pre-build phases — everything that runs behind the one live progress tree
/// (DESIGN §6, §9): evaluate both sides, diff to the changed set, expand
/// `tests`, instantiate the `.drv`s the build will touch, and probe the cache.
/// The rom build and the report come after, outside the tree. Returns the
/// per-system changed set (with test rows folded in) and the build targets.
#[allow(clippy::too_many_arguments)]
fn run_phases(
    repo: &std::path::Path,
    base: &Rev,
    head: &Rev,
    systems: &[String],
    profile: &Profile,
    policy: BuildPolicy,
    tests: bool,
    coverage: &Coverage,
    tree: &live::Tree,
    handle: live::LiveHandle<'_>,
) -> Result<(PerSystemChanged, Vec<build::Target>)> {
    // Per-system state, accumulated as each platform's eval lands so its `tests`
    // appear (blue) the moment its diff is computable — while other platforms are
    // still evaluating — in fixed system order (DESIGN §9). The test-listing
    // itself still runs grouped, after all eval; only the appearance is early.
    let accum = Mutex::new(TestsAccum {
        store: store::Store::open(&paths::db_path()?)?,
        processed: HashSet::new(),
        changed: HashMap::new(),
        tests_phase: None,
        requests: Vec::new(),
        nodes: Vec::new(),
        fatal: None,
    });
    // Process a system once BOTH its eval files exist (cached up front, or cold
    // once evaluated): compute its diff, and — when tests are on — reveal its test
    // leaves. Called per eval completion (worker threads), for cached systems once
    // the eval nodes exist (main thread, from `eval_pairs`), and a final sweep
    // (main thread). Idempotent via `processed`; the coarse mutex serializes the
    // brief work (a ~12 ms diff, a quick SQLite read, a tree splice), and
    // `rusqlite` being `!Sync` is why the `Store` lives inside it, not shared by `&`.
    let process = |sys: &str| {
        let mut acc = accum.lock().unwrap();
        if acc.fatal.is_some() || acc.processed.contains(sys) {
            return;
        }
        let result = (|| -> Result<()> {
            // Storage addresses by the profile-qualified system key; the diff and
            // display still group by the bare `sys`.
            let key = profile.qualify(sys);
            if !evalfile::eval_path(&base.tree, &key)?.exists()
                || !evalfile::eval_path(&head.tree, &key)?.exists()
            {
                return Ok(()); // not both sides yet
            }
            acc.processed.insert(sys.to_string());
            let changed = evalfile::changed_set(&base.tree, &head.tree, &key)?;
            if tests {
                reveal_system_tests(&mut acc, tree, systems, base, head, profile, sys, &changed)?;
            }
            acc.changed.insert(sys.to_string(), changed);
            Ok(())
        })();
        if let Err(e) = result {
            acc.fatal = Some(e);
        }
    };

    match coverage.only() {
        // A delta review: evaluate both sides whole and diff them. Cold systems
        // fire `process` as their eval lands; systems already cached when eval
        // starts fire once `eval_two` has created the eval nodes (so `tests` still
        // sorts below `evaluate`). The sweep then catches the fully-cached run,
        // where `eval_two` creates no nodes and fires nothing at all.
        None => {
            eval::eval_two(repo, base, head, systems, profile, tree, handle, &process)?;
            for sys in systems {
                process(sys);
            }
        }
        // A selection: resolve exactly the named attrs on both trees — no
        // whole-set eval, no diff (DESIGN §6) — then reveal each system's `tests`
        // the way the delta path does as its eval lands.
        Some(attrs) => {
            let mut acc = accum.lock().unwrap();
            let changed = selected_changed_sets(
                repo,
                base,
                head,
                systems,
                profile,
                attrs,
                &mut acc.store,
                tree,
                handle,
            )?;
            for sys in systems {
                let rows = changed.get(sys).cloned().unwrap_or_default();
                if tests {
                    reveal_system_tests(&mut acc, tree, systems, base, head, profile, sys, &rows)?;
                }
                acc.changed.insert(sys.clone(), rows);
            }
        }
    }

    // Assemble the diffs in system order; surface any callback error.
    let mut acc = accum.lock().unwrap();
    if let Some(e) = acc.fatal.take() {
        return Err(e);
    }
    let mut per_system_changed: PerSystemChanged = systems
        .iter()
        .map(|s| (s.clone(), acc.changed.remove(s).unwrap_or_default()))
        .collect();
    let requests = std::mem::take(&mut acc.requests);
    let nodes = std::mem::take(&mut acc.nodes);
    drop(acc);

    // tests: run the already-revealed test-listing leaves as one grouped
    // scheduler pass, cache the results, then fold each system's test rows into
    // its changed set — classified (regression / fixed / new / …) like any attr.
    if tests {
        let jobs_per = eval::eval_tests(repo, &requests, nodes, profile, handle)?;
        let mut acc = accum.lock().unwrap();
        for ((rev, sys, misses), jobs) in requests.iter().zip(&jobs_per) {
            acc.store
                .cache_test_eval(&rev.tree, &profile.qualify(sys), misses, jobs)?;
        }
        for (sys, changed) in per_system_changed.iter_mut() {
            let (base_names, head_names) = changed_names(changed);
            let key = profile.qualify(sys);
            let bmap = acc.store.tests_drvs_for(&base.tree, &key, &base_names)?;
            let hmap = acc.store.tests_drvs_for(&head.tree, &key, &head_names)?;
            let (bmap, hmap) = drop_self_tests(&bmap, &hmap, changed);
            // A delta reports changes, so an unchanged test isn't one. A
            // selection reports the attrs it was given, and a named package's
            // tests are given with it — "no regression here" is the answer it was
            // asked for (DESIGN §6).
            changed.extend(if coverage.only().is_some() {
                evalfile::paired_tests(&bmap, &hmap)
            } else {
                evalfile::changed_tests(&bmap, &hmap)
            });
        }
    }

    // Build both sides of the changed set (skipping anything already known or
    // substitutable) so the report has a real state for every row. Meta-blocked
    // packages threw during eval and carry no drv, so they aren't targets at all.
    let targets = assemble_targets(&per_system_changed);

    // The evals ran with --no-instantiate (no `.drv` writes for the ~114k attrs
    // npb never builds), so materialize the changed set's `.drv`s now — but only
    // for drvs the build phase will actually touch (a drv already known
    // built/substitutable/failing is decided from the log alone). When *every*
    // changed drv is already known (the warm-cache iterative loop), this is empty
    // and the instantiation eval is skipped, keeping the run instant (§5–§6).
    // ...and, of those, skip any whose `.drv` already survives on disk from an
    // earlier run: nix can build/probe it in place, so re-instantiating it would
    // only re-pay the nixpkgs import for a recipe already present. This is what
    // makes a re-run of a report with still-to-build rows (e.g. `❔` targets nix
    // couldn't reach) skip the import while still building them (§6).
    let need = build::drvs_needing_instantiation(build::drvs_to_materialize(&targets, policy)?)?;
    let mut inst: Vec<eval::InstRequest> = Vec::new();
    for (sys, changed) in &per_system_changed {
        // Each requested attr rides with its drv, so an aborted pass can be
        // retried against what it actually wrote (§6, `absent_drvs` below).
        let mut base_attrs = Vec::new();
        let mut head_attrs = Vec::new();
        for c in changed {
            let wanted = |drv: &Option<String>| {
                drv.as_ref()
                    .filter(|d| need.contains(*d))
                    .map(|d| (c.attr.clone(), d.clone()))
            };
            base_attrs.extend(wanted(&c.base_drv));
            // The base request already covers all drvs on a shared tree.
            if base.tree != head.tree {
                head_attrs.extend(wanted(&c.head_drv));
            }
        }
        for (rev, attrs) in [(base, base_attrs), (head, head_attrs)] {
            inst.push(eval::InstRequest {
                rev: rev.clone(),
                system: sys.clone(),
                attrs,
            });
        }
    }
    // Reveal both `instantiate` and `probe` as blue nodes up front — the probe
    // candidate set (and thus its total) is known from the log the moment the
    // changed set is, no `.drv` needed — so `probe` no longer waits for
    // `instantiate` to finish before appearing (DESIGN §9). Prepare both (probe's
    // node sorts below instantiate's), then run in order: the probe's HTTP HEADs
    // read each drv's outputs from its `.drv`, so they must follow instantiation.
    let inst = eval::instantiate_prepare(tree, inst);
    let probe = build::probe_prepare(&targets, tree)?;
    if let Some(inst) = inst {
        eval::instantiate_execute(repo, inst, profile, handle, &|drvs| {
            build::absent_drvs(drvs)
        })?;
    }
    if let Some(probe) = probe {
        build::probe_execute(probe)?;
    }

    Ok((per_system_changed, targets))
}

/// The heading label for a `--patch A...B` compare head (DESIGN §8). When the
/// anchor *is* the compare's first endpoint — npb's own `--pr`/compare repro
/// shape, `--head <A> --patch <A>...<B>`, where `A` is the merge-base — applying
/// `A...B` onto `A` reconstructs exactly `tree(B)`, so the side under review is
/// `B` (merged onto the base), just as the original `--pr` run labelled it. Name
/// it `B`: matching that run, and more accurate than `<anchor> *`, since the head
/// is a real commit's content, not a synthetic working-tree edit. A compare
/// applied onto a *different* anchor is genuinely synthetic → `<anchor> *`. This
/// only affects the heading; the reproduction command is identical either way.
fn compare_head_display(anchor: &str, expr: &str) -> String {
    match expr.split_once("...") {
        Some((a, b)) if a == anchor => b.to_string(),
        _ => format!("{anchor}\\*"),
    }
}

/// The PR's fork-point patch, shared by ordinary PR reports and reviews on a
/// custom base. GitHub's compare diff carries text. Binary changes need a patch
/// generated from the Git objects we already fetched.
enum PrPatch {
    Empty,
    Compare(String),
    Binary(String),
}

impl PrPatch {
    fn from_pr(repo: &std::path::Path, fork: &str, head: &str) -> Result<Self> {
        if tree_of(repo, fork)? == tree_of(repo, head)? {
            Ok(Self::Empty)
        } else if diff_has_binary(repo, fork, head)? {
            Ok(Self::Binary(git_diff_binary(repo, fork, head)?))
        } else {
            Ok(Self::Compare(format!("{fork}...{head}")))
        }
    }

    fn apply(
        &self,
        repo: &std::path::Path,
        base: &Rev,
        cache: &mut store::Store,
        literal: &str,
        tree: &live::Tree,
    ) -> Result<Rev> {
        match self {
            Self::Empty => patch_source(repo, &base.commit, "", &base.display),
            Self::Compare(expr) => resolve_compare_head(repo, cache, base, expr, literal, tree),
            Self::Binary(diff) => patch_source(repo, &base.commit, diff, &base.display),
        }
    }

    fn into_repro(self, anchor: String) -> HeadRepro {
        match self {
            Self::Empty => HeadRepro::Commit(anchor),
            Self::Compare(expr) => HeadRepro::Compare { anchor, expr },
            Self::Binary(diff) => HeadRepro::Embed { anchor, diff },
        }
    }
}

fn resolve_pr_on_base(
    repo: &std::path::Path,
    base: Rev,
    pr: u64,
    target: &str,
    head_tip: &str,
    tree: &live::Tree,
    cache: &mut store::Store,
) -> Result<(Rev, Rev, HeadRepro)> {
    let fork = git_merge_base(repo, target, head_tip).context("computing the PR's fork point")?;
    let patch = PrPatch::from_pr(repo, &fork, head_tip)?;
    let patched = patch
        .apply(repo, &base, cache, &format!("#{pr}"), tree)
        .with_context(|| format!("cannot apply PR #{pr} to {}", base.display))?;
    let repro = if patched.tree == base.tree {
        HeadRepro::Commit(base.commit.clone())
    } else {
        patch.into_repro(base.commit.clone())
    };
    let (base, head) = apply_merge(repo, base, patched, false)?;
    Ok((base, head, repro))
}

/// Reconstruct a PR from its fork point, which is reachable from the pinned
/// base. If the PR has the fork's tree, the fork itself reproduces the merge.
fn pr_head_repro(repo: &std::path::Path, base: &str, head: &str) -> Result<(String, HeadRepro)> {
    let fork = git_merge_base(repo, base, head)
        .context("computing the PR's fork point for the reproduction command")?;
    let repro = PrPatch::from_pr(repo, &fork, head)?.into_repro(fork);
    let display = match &repro {
        HeadRepro::Commit(sha) => sha.clone(),
        _ => head.to_string(),
    };
    Ok((display, repro))
}

fn run(cli: Cli) -> Result<()> {
    // `--completions` writes a script to stdout and exits, ahead of everything
    // else: a shell sourcing it on every startup must not touch the cache (the
    // version check below can prompt), and the packaging that generates these
    // scripts at build time runs npb in a sandbox with no writable HOME.
    if let Some(shell) = cli.completions {
        let mut cmd = Cli::command();
        let name = cmd.get_name().to_string();
        clap_complete::generate(shell, &mut cmd, name, &mut std::io::stdout());
        return Ok(());
    }

    let pr_base = cli.base.as_deref().filter(|_| cli.pr.is_some());
    if pr_base.is_some() && cli.no_merge {
        bail!("--no-merge cannot be combined with both --base and --pr");
    }

    // Reconcile the on-disk cache with this npb's eval-cache format version before
    // touching it — a format bump prompts a one-time wipe of the eval cache while
    // keeping the observation log (DESIGN §1, §4). Runs ahead of `--clean` too, so
    // an old cache is brought current whatever the invocation.
    cacheversion::ensure_current()?;

    // `--clean` is a standalone maintenance action (DESIGN.md §4): evict eval
    // files and exit, reviewing nothing — hence `exclusive` on the flag.
    if let Some(spec) = &cli.clean {
        return clean::clean(&clean::CleanSpec::parse(spec)?);
    }

    // Tests run by default; --no-tests opts out.
    let tests = !cli.no_tests;
    // The evaluation profile: strict by default; each --allow-* flag widens it,
    // and each --overlay is appended to the nixpkgs overlays in order.
    let profile = Profile {
        broken: cli.allow_broken,
        unsupported: cli.allow_unsupported,
        insecure: cli.allow_insecure,
        overlays: cli.overlay.clone(),
    };
    let policy = BuildPolicy { retry: cli.retry };
    // What this review covers (DESIGN §6): the whole changed set, or exactly the
    // attrs `-p` named. The report's reproduction command echoes the flag
    // (DESIGN §8), like every other report-shaping flag.
    let coverage = if cli.package.is_empty() {
        Coverage::All
    } else {
        Coverage::Only(cli.package)
    };
    let repo = resolve_repo(cli.path)?;

    let systems = resolve_systems(cli.system);

    // The one persistent progress tree, spanning resolution → probe (the build
    // itself is rom's display). Created BEFORE any network so its clock — and any
    // `fetch`/`download` node — animate live from the first frame: the network can
    // be arbitrarily slow, which is the whole reason to display it. Its number
    // columns start past the widest label the run can produce (DESIGN §6); the
    // base/head `display`s aren't known until resolution finishes, but each phase
    // adds its commit nodes atomically before any shows a count, so the column
    // still never shifts.
    let compare_literal = cli.patch.as_deref().filter(|v| v.contains("..."));
    let tree = live::Tree::new(
        live::plan_label_width(&systems, cli.pr, compare_literal),
        live::colors_enabled(),
    );

    // Resolution and every pre-build phase run inside one `with_live`, so the tree
    // is up for the whole slow stretch (the PR / `--patch` fetch included). The
    // closure yields the resolved pair and any patch-based reproduction.
    let (base, head, patch_repro, per_system_changed, targets) =
        live::with_live(&tree, |handle| {
            // Resolve the --patch anchor first (a mutable ref read twice could
            // move between lookups): an explicit `--head`, else the default head
            // (the working tree if dirty, else HEAD), so `--patch` composes with
            // uncommitted work. Both the patch-tree cache key and `patch_source`
            // need it, so it comes before the diff.
            let patch_anchor: Option<Rev> = match &cli.patch {
                Some(_) => Some(match &cli.head {
                    Some(h) => commit_source(&repo, resolve_commit(&repo, h)?, h.clone())?,
                    None => head_source(&repo)?,
                }),
                None => None,
            };

            // --patch: build the head by applying a diff onto the anchor. A local
            // file is read and applied; a GitHub compare (`A...B`) goes through the
            // patch-tree cache (§8) — re-minted from the cached head tree when its
            // objects survive, downloaded only on a miss — so a warm re-run of a
            // reproduction command needs no network. `pin_compare` pins both
            // endpoints once, and that immutable `<shaA>...<shaB>` drives both the
            // cache/download and the reproduction command. Only the file case keeps
            // the raw diff (its repro embeds it; a compare re-emits the expression).
            let mut patch_compare: Option<String> = None;
            let mut patch_diff: Option<String> = None;
            let patch_head: Option<Rev> = match (&cli.patch, &patch_anchor) {
                (None, _) => None,
                (Some(value), Some(anchor)) if value.contains('/') => {
                    // A relative diff path resolves against the `-C` directory
                    // (like git's `-C`), not npb's cwd; a default run's `repo` is
                    // cwd. A local file, so no network.
                    let p = std::path::Path::new(value);
                    let p = if p.is_absolute() {
                        p.to_path_buf()
                    } else {
                        repo.join(p)
                    };
                    let diff = std::fs::read_to_string(&p)
                        .with_context(|| format!("reading the --patch file {}", p.display()))?;
                    let head = patch_source(&repo, &anchor.commit, &diff, &anchor.display)?;
                    patch_diff = Some(diff);
                    Some(head)
                }
                (Some(value), Some(anchor)) if value.contains("...") => {
                    let expr = pin_compare(&repo, value)?;
                    let mut cache = store::Store::open(&paths::db_path()?)?;
                    let head =
                        resolve_compare_head(&repo, &mut cache, anchor, &expr, value, &tree)?;
                    patch_compare = Some(expr);
                    Some(head)
                }
                (Some(value), _) => bail!(
                    "--patch must be a path (containing a `/`, e.g. `./x.diff`) or a \
                         compare expression `A...B`; got {value:?}"
                ),
            };

            let local_patch_repro =
                if let (Some(anchor), Some(patched)) = (&patch_anchor, &patch_head) {
                    Some(if anchor.label == "worktree" {
                        // Use the captured anchor's parent and the applied patch's
                        // commit to fold both changes into a single diff.
                        let hsha = resolve_commit(&repo, &format!("{}^", anchor.commit))?;
                        let diff = git_diff_binary(&repo, &hsha, &patched.commit)?;
                        HeadRepro::local_diff(hsha, diff)
                    } else if patched.tree == anchor.tree {
                        (
                            anchor.commit.clone(),
                            HeadRepro::Commit(anchor.commit.clone()),
                        )
                    } else if let Some(expr) = patch_compare {
                        (
                            compare_head_display(&anchor.commit, &expr),
                            HeadRepro::Compare {
                                anchor: anchor.commit.clone(),
                                expr,
                            },
                        )
                    } else {
                        HeadRepro::local_diff(anchor.commit.clone(), patch_diff.unwrap_or_default())
                    })
                } else {
                    None
                };

            let (base, head, patch_repro) = match cli.pr {
                Some(pr) => {
                    let selected_base = pr_base
                        .map(|rev| {
                            commit_source(&repo, resolve_commit(&repo, rev)?, rev.to_string())
                        })
                        .transpose()?;
                    // The PR ref fetch is a network node — a moving pointer npb
                    // re-fetches every run (DESIGN §6).
                    let f = tree.node("fetch", 0);
                    let refs = if pr_base.is_some() {
                        format!("PR #{pr} refs")
                    } else {
                        format!("refs/pull/{pr}/merge")
                    };
                    let m = tree.node(refs, 1);
                    f.set_running();
                    m.set_running();
                    let revs =
                        fetch_pr_revs(&repo, UPSTREAM, pr, cli.no_merge, selected_base.is_some());
                    m.set_done();
                    f.set_done();
                    let (target, head_tip) = revs?;
                    if let Some(base) = selected_base {
                        let mut cache = store::Store::open(&paths::db_path()?)?;
                        let (base, head, repro) = resolve_pr_on_base(
                            &repo, base, pr, &target, &head_tip, &tree, &mut cache,
                        )?;
                        (base, head, Some((repro.head_display(), repro)))
                    } else {
                        let (base, head) = resolve_pr(&repo, pr, target, head_tip, cli.no_merge)?;
                        (base, head, None)
                    }
                }
                None => {
                    let (base, head) = resolve_local(
                        &repo,
                        cli.base.as_deref().unwrap_or("master").to_owned(),
                        cli.head.clone(),
                        patch_anchor.as_ref().map(|r| r.display.clone()),
                        cli.no_merge,
                        patch_head,
                    )?;
                    (base, head, local_patch_repro)
                }
            };

            ensure_reviewable_trees(&base, &head, &coverage)?;

            let (per_system_changed, targets) = run_phases(
                &repo, &base, &head, &systems, &profile, policy, tests, &coverage, &tree, handle,
            )?;
            Ok((base, head, patch_repro, per_system_changed, targets))
        })?;
    // `with_live` already froze the tree as scrollback (interactive) or flushed
    // its append-only log (non-interactive); fence it off from what follows
    // (rom's build, or the report) with the one separator.
    if !tree.is_empty() {
        live::separator();
    }

    // rom's build runs after the tree freezes; a trailing separator fences its
    // output off from the report — but only when the build actually produced
    // output. An all-cached changed set (targets present, nothing to build) is
    // silent, so fencing it would print two separators back-to-back.
    if !targets.is_empty() && build::build_targets(&targets, policy)? {
        live::separator();
    }

    // Render from the (now-populated) log: reduce each side to a state.
    let store = store::Store::open(&paths::db_path()?)?;
    let mut per_system = Vec::new();
    for (sys, changed) in &per_system_changed {
        let mut entries = Vec::new();
        for c in changed {
            let base_obs = match &c.base_drv {
                Some(d) => store.load_observations(d)?,
                None => Vec::new(),
            };
            let head_obs = match &c.head_drv {
                Some(d) => store.load_observations(d)?,
                None => Vec::new(),
            };
            // A side with no drv either threw under the profile (⏩) or is absent
            // (➖); the threw bit is a pure eval fact, so the report never depends
            // on build history (DESIGN §5, §6).
            entries.push(report::Entry {
                attr: c.attr.clone(),
                base_drv: c.base_drv.clone(),
                head_drv: c.head_drv.clone(),
                base: report::side_state(&c.base_drv, c.base_threw, &base_obs),
                head: report::side_state(&c.head_drv, c.head_threw, &head_obs),
            });
        }
        per_system.push((sys.clone(), entries));
    }
    // The head's heading label, and how the reproduction command recovers it
    // elsewhere (DESIGN §8). A head built by applying a diff on top of a commit
    // (a working tree, or `--patch`) is shown as that anchor commit with a
    // trailing `\*` — "this commit, plus a diff" — rather than a bare sha that
    // would read as a plain review of it; a real commit (committed head, or a
    // PR's tip) is shown as-is.
    let (head_display, head_repro) = if let Some(repro) = patch_repro {
        repro
    } else if cli.pr.is_some() {
        pr_head_repro(&repo, &base.commit, &head.label)?
    } else if head.label == "worktree" {
        // The merge's second parent is the captured working-tree commit.
        let worktree = if cli.no_merge {
            head.commit.clone()
        } else {
            format!("{}^2", head.commit)
        };
        let anchor = resolve_commit(&repo, &format!("{worktree}^"))?;
        let diff = git_diff_binary(&repo, &anchor, &worktree)?;
        HeadRepro::local_diff(anchor, diff)
    } else {
        (head.label.clone(), HeadRepro::Commit(head.label.clone()))
    };
    let command = repro_command(
        &base.commit,
        &head_repro,
        cli.no_merge,
        &profile,
        !tests,
        &coverage,
        &systems,
    );
    print!(
        "{}",
        report::render(&base.label, &head_display, &command, &per_system)
    );
    Ok(())
}

fn main() -> Result<()> {
    run(Cli::parse())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ca(
        attr: &str,
        base_drv: Option<&str>,
        head_drv: Option<&str>,
        base_threw: bool,
        head_threw: bool,
    ) -> evalfile::ChangedAttr {
        evalfile::ChangedAttr {
            attr: attr.into(),
            base_drv: base_drv.map(str::to_string),
            head_drv: head_drv.map(str::to_string),
            base_threw,
            head_threw,
        }
    }

    #[test]
    fn assemble_targets_dedups_by_drv() {
        let changed = vec![
            // Same drv on both sides ⇒ one target.
            ca("same", Some("/d/x"), Some("/d/x"), false, false),
            // Distinct base/head drvs ⇒ two targets.
            ca("bumped", Some("/d/b0"), Some("/d/b1"), false, false),
            // Aliases sharing one head drv ⇒ that drv appears once.
            ca("tool", Some("/d/t0"), Some("/d/shared"), false, false),
            ca("tool-cuda", None, Some("/d/shared"), false, false),
            // A side that threw carries no drv, so it contributes no target; the
            // built head side still does.
            ca("threw-base", None, Some("/d/only-head"), true, false),
            // ⏩→➖ (threw, then gone): no drv on either side, so no target at all.
            ca("threw-gone", None, None, true, false),
        ];
        let targets = assemble_targets(&[("sys".into(), changed)]);
        let drvs: HashSet<&str> = targets.iter().map(|t| t.drv_path.as_str()).collect();
        // Each distinct drv once: x, b0, b1, t0, shared, only-head.
        assert_eq!(targets.len(), 6);
        assert_eq!(
            drvs,
            [
                "/d/x",
                "/d/b0",
                "/d/b1",
                "/d/t0",
                "/d/shared",
                "/d/only-head"
            ]
            .into_iter()
            .collect()
        );
    }

    #[test]
    fn same_tree_requires_explicit_packages() {
        // A repo with two commits that actually differ in content, so their
        // trees differ (empty commits would share the one empty tree).
        let repo = tempfile::tempdir().unwrap();
        let d = repo.path();
        g(d, &["-c", "init.defaultBranch=master", "init", "."]);
        g(d, &["config", "user.email", "t@t"]);
        g(d, &["config", "user.name", "t"]);
        std::fs::write(d.join("x"), "1\n").unwrap();
        g(d, &["add", "x"]);
        g(d, &["commit", "-m", "A"]);
        std::fs::write(d.join("x"), "2\n").unwrap();
        g(d, &["commit", "-am", "B"]);

        // A bare `npb` on a clean master checkout: base = master, head = HEAD,
        // fast-forward merge ⇒ one tree. That's the wasted no-op we reject.
        let (base, head) = resolve_local(d, "master".into(), None, None, false, None).unwrap();
        assert_eq!(base.tree, head.tree);
        let err = ensure_reviewable_trees(&base, &head, &Coverage::All)
            .unwrap_err()
            .to_string();
        assert!(err.contains("same tree"), "{err}");
        assert!(err.contains("nothing to review"), "{err}");
        ensure_reviewable_trees(&base, &head, &Coverage::Only(vec!["x".into()])).unwrap();

        // An explicit base a commit back has a genuinely different tree, so the
        // review proceeds.
        let (base, head) = resolve_local(d, "HEAD~1".into(), None, None, false, None).unwrap();
        assert_ne!(base.tree, head.tree);
        ensure_reviewable_trees(&base, &head, &Coverage::All).unwrap();
    }

    /// Run git in `dir`, returning trimmed stdout; panics on failure.
    fn g(dir: &std::path::Path, args: &[&str]) -> String {
        let out = Proc::new(GIT)
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// Build an "upstream" repo with a mergeable PR #1 (a real `merge` ref whose
    /// first parent is the master tip) and a non-mergeable PR #2 (a `head` ref
    /// only). Returns (upstream_dir, a-map-of-labels→sha).
    fn pr_fixture() -> (tempfile::TempDir, HashMap<&'static str, String>) {
        let up = tempfile::tempdir().unwrap();
        let d = up.path();
        g(d, &["-c", "init.defaultBranch=master", "init", "."]);
        g(d, &["config", "user.email", "t@t"]);
        g(d, &["config", "user.name", "t"]);
        g(d, &["commit", "--allow-empty", "-m", "A"]);
        let a = g(d, &["rev-parse", "HEAD"]);
        g(d, &["commit", "--allow-empty", "-m", "B"]);
        let b = g(d, &["rev-parse", "HEAD"]); // master tip
        // PR #1: a clean feature branch off A, merged back with --no-ff.
        g(d, &["checkout", "-b", "pr1", &a]);
        g(d, &["commit", "--allow-empty", "-m", "C"]);
        let c = g(d, &["rev-parse", "HEAD"]);
        g(d, &["checkout", "master"]);
        g(d, &["merge", "--no-ff", "-m", "M", "pr1"]);
        let m = g(d, &["rev-parse", "HEAD"]);
        g(d, &["update-ref", "refs/pull/1/head", &c]);
        g(d, &["update-ref", "refs/pull/1/merge", &m]);
        // PR #2: a head ref with no merge ref (models a merged/closed PR).
        g(d, &["checkout", "-b", "pr2", &a]);
        g(d, &["commit", "--allow-empty", "-m", "D"]);
        let dsha = g(d, &["rev-parse", "HEAD"]);
        g(d, &["update-ref", "refs/pull/2/head", &dsha]);
        g(d, &["checkout", "master"]);
        let shas = HashMap::from([("a", a), ("b", b), ("c", c), ("m", m), ("d", dsha)]);
        (up, shas)
    }

    fn review_fixture_pr(
        repo: &std::path::Path,
        upstream: &str,
        pr: u64,
        no_merge: bool,
    ) -> Result<(Rev, Rev)> {
        let (target, head) = fetch_pr_revs(repo, upstream, pr, no_merge, false)?;
        resolve_pr(repo, pr, target, head, no_merge)
    }

    #[test]
    fn resolve_pr_mergeable_uses_merge_and_its_first_parent() {
        let (up, s) = pr_fixture();
        let local = tempfile::tempdir().unwrap();
        assert!(
            Proc::new(GIT)
                .args(["clone", "-q"])
                .arg(up.path())
                .arg(local.path())
                .status()
                .unwrap()
                .success()
        );
        let upstream = up.path().to_str().unwrap();
        // Merge shape (default): base = merge^1 (master tip B), head = npb's OWN
        // merge of (B, PR tip C) — *not* GitHub's merge commit M — labelled with
        // the PR tip C. The merge is npb's synthetic (pinned under refs/npb/merge,
        // ≠ M), though for this clean fixture its tree equals M's.
        let (base, head) = review_fixture_pr(local.path(), upstream, 1, false).unwrap();
        assert_eq!(base.commit, s["b"]);
        assert_eq!(head.label, s["c"]);
        assert_ne!(
            head.commit, s["m"],
            "npb reviews its own merge, not GitHub's"
        );
        assert_eq!(
            head.commit,
            g(local.path(), &["rev-parse", "refs/npb/merge"])
        );
        assert_eq!(
            head.tree,
            g(
                local.path(),
                &["rev-parse", &format!("{}^{{tree}}", s["m"])]
            ),
            "a clean merge still matches GitHub's tree",
        );
        // --no-merge shape: fork point on the PR's real base branch —
        // merge-base(merge^1 = B, PR tip = C) = A, and head = the PR tip C.
        let (nb, nh) = review_fixture_pr(local.path(), upstream, 1, true).unwrap();
        assert_eq!(nb.commit, s["a"]);
        assert_eq!(nh.commit, s["c"]);
        // --pr re-fetches the merge ref every run — even a repeat, and even
        // though it's already cached — so an unreachable upstream is a hard
        // error, never a silent fall back to a possibly-stale local snapshot.
        fetch_pr_revs(local.path(), "file:///does/not/exist", 1, false, false)
            .expect_err("--pr must re-fetch, so an unreachable upstream errors");
    }

    #[test]
    fn pr_with_the_forks_tree_reproduces_from_the_fork() {
        let (repo, commits) = pr_fixture();
        let repo = repo.path();
        let base = &commits["b"];
        let tip = &commits["c"];
        let fork = &commits["a"];

        for (base, tip, expected) in [(base, tip, fork), (tip, tip, tip)] {
            let (display, repro) = pr_head_repro(repo, base, tip).unwrap();
            assert_eq!(&display, expected);
            assert!(matches!(repro, HeadRepro::Commit(sha) if &sha == expected));
        }

        let selected = commit_source(repo, base.clone(), base.clone()).unwrap();
        let tree = live::Tree::new(0, false);
        let mut cache = store::Store::open(&repo.join("npb.sqlite")).unwrap();
        let (_, head, repro) =
            resolve_pr_on_base(repo, selected.clone(), 1, base, tip, &tree, &mut cache).unwrap();
        assert_eq!(head.tree, selected.tree);
        assert_eq!(&repro.head_display(), base);
        assert!(matches!(repro, HeadRepro::Commit(sha) if &sha == base));
    }

    #[test]
    fn resolve_pr_missing_merge_ref_errors_and_suggests_no_merge() {
        let (up, s) = pr_fixture();
        let local = tempfile::tempdir().unwrap();
        Proc::new(GIT)
            .args(["clone", "-q"])
            .arg(up.path())
            .arg(local.path())
            .status()
            .unwrap();
        let upstream = up.path().to_str().unwrap();
        // No merge ref (a merged/closed PR) → the merge shape can't apply; a
        // clear error → --no-merge.
        let err = fetch_pr_revs(local.path(), upstream, 2, false, false).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("no test-merge commit"), "{msg}");
        assert!(msg.contains("--no-merge"), "{msg}");
        // --no-merge falls back to the fork point with master: head = PR head
        // (D), base = merge-base(master = B, D) = A.
        let (base, head) = review_fixture_pr(local.path(), upstream, 2, true).unwrap();
        assert_eq!(head.commit, s["d"]);
        assert_eq!(base.commit, s["a"]);

        // An explicit transplant needs the PR's actual target to find its fork.
        let err = fetch_pr_revs(local.path(), upstream, 2, false, true).unwrap_err();
        assert!(err.to_string().contains("target and fork point"), "{err}");
    }

    #[test]
    fn explicit_pr_base_applies_and_reproduces_the_pr_patch() {
        let up = tempfile::tempdir().unwrap();
        let d = up.path();
        g(d, &["init", "-b", "master"]);
        g(d, &["config", "user.email", "t@t"]);
        g(d, &["config", "user.name", "t"]);
        std::fs::write(d.join("shared"), "original\n").unwrap();
        g(d, &["add", "."]);
        g(d, &["commit", "-m", "Cached base"]);
        let cached_base = g(d, &["rev-parse", "HEAD"]);
        g(d, &["checkout", "-b", "staging"]);
        std::fs::write(d.join("staging-only"), "staging work\n").unwrap();
        g(d, &["add", "."]);
        g(d, &["commit", "-m", "PR fork point"]);
        let fork = g(d, &["rev-parse", "HEAD"]);
        g(d, &["checkout", "-b", "pr"]);
        std::fs::write(d.join("shared"), "PR change\n").unwrap();
        g(d, &["commit", "-am", "Text PR"]);
        let text_head = g(d, &["rev-parse", "HEAD"]);
        std::fs::write(d.join("pr-binary"), [0_u8, 1, 2, 3]).unwrap();
        g(d, &["add", "."]);
        g(d, &["commit", "-m", "PR head"]);
        let pr_head = g(d, &["rev-parse", "HEAD"]);
        g(d, &["checkout", "staging"]);
        std::fs::write(d.join("target-only"), "merged into staging later\n").unwrap();
        g(d, &["add", "."]);
        g(d, &["commit", "-m", "PR target drift"]);
        g(d, &["merge", "--no-ff", "-m", "GitHub test merge", "pr"]);
        g(d, &["update-ref", "refs/pull/1/merge", "HEAD"]);
        g(d, &["update-ref", "refs/pull/1/head", &pr_head]);

        let local = tempfile::tempdir().unwrap();
        g(d, &["clone", "-q", ".", local.path().to_str().unwrap()]);
        let repo = local.path();
        let upstream = d.to_str().unwrap();
        let (target, head_tip) = fetch_pr_revs(repo, upstream, 1, false, true).unwrap();
        let live_tree = live::Tree::new(0, false);
        let mut cache = store::Store::open(&repo.join("npb.sqlite")).unwrap();
        let base = commit_source(repo, cached_base.clone(), "origin/master".into()).unwrap();

        // Seed the compare cache with the tree the pinned patch creates on B.
        // This exercises the shared compare path without a real HTTP request.
        let expr = format!("{fork}...{text_head}");
        let text_diff = git_diff_binary(repo, &fork, &text_head).unwrap();
        let text_patched = patch_source(repo, &base.commit, &text_diff, &base.display).unwrap();
        cache
            .put_patch_tree(&base.commit, &expr, &text_patched.tree)
            .unwrap();
        let (_, text_reviewed, repro) = resolve_pr_on_base(
            repo,
            base.clone(),
            1,
            &target,
            &text_head,
            &live_tree,
            &mut cache,
        )
        .unwrap();
        assert_eq!(text_reviewed.tree, text_patched.tree);
        assert_eq!(repro.head_display(), format!("{cached_base}\\*"));
        let HeadRepro::Compare {
            anchor,
            expr: repro_expr,
        } = repro
        else {
            panic!("text PR must use the pinned compare");
        };
        assert_eq!(anchor, cached_base);
        assert_eq!(repro_expr, expr);

        let (base, head, repro) =
            resolve_pr_on_base(repo, base, 1, &target, &head_tip, &live_tree, &mut cache).unwrap();
        assert_eq!(base.commit, cached_base);
        assert_eq!(
            g(repo, &["ls-tree", "--name-only", &head.commit]),
            "pr-binary\nshared"
        );
        assert_eq!(
            g(repo, &["show", &format!("{}:shared", head.commit)]),
            "PR change"
        );

        assert_eq!(repro.head_display(), format!("{cached_base}\\*"));
        let HeadRepro::Embed { anchor, diff } = repro else {
            panic!("binary PR must embed its fork-point diff");
        };
        assert_eq!(anchor, base.commit);
        assert_eq!(diff, git_diff_binary(repo, &fork, &pr_head).unwrap());
        let patch = patch_source(repo, &anchor, &diff, &anchor).unwrap();
        let (_, replayed) =
            resolve_local(repo, base.commit, None, None, false, Some(patch)).unwrap();
        assert_eq!(replayed.tree, head.tree);

        // An ordinary merge can follow this rename. Applying the PR's patch
        // uses its original path and fails, just like an explicit --patch.
        g(d, &["checkout", "-b", "conflicting-base", &cached_base]);
        g(d, &["mv", "shared", "renamed"]);
        g(d, &["commit", "-m", "Rename on the selected base"]);
        g(
            repo,
            &[
                "fetch",
                "origin",
                "conflicting-base:refs/heads/conflicting-base",
            ],
        );
        let rev = resolve_commit(repo, "conflicting-base").unwrap();
        let base = commit_source(repo, rev, "conflicting-base".into()).unwrap();
        let result = resolve_pr_on_base(repo, base, 1, &target, &pr_head, &live_tree, &mut cache);
        let Err(err) = result else {
            panic!("the patch must fail when its path has been renamed");
        };
        assert!(err.to_string().contains("cannot apply PR #1"), "{err:#}");
        assert!(
            format!("{err:#}").contains("applying the --patch diff"),
            "{err:#}"
        );
    }

    #[test]
    fn explicit_pr_base_rejects_a_stale_test_merge() {
        let (up, shas) = pr_fixture();
        let d = up.path();
        g(d, &["update-ref", "refs/pull/1/head", &shas["d"]]);
        let local = tempfile::tempdir().unwrap();
        g(d, &["clone", "-q", ".", local.path().to_str().unwrap()]);
        let err = fetch_pr_revs(local.path(), d.to_str().unwrap(), 1, false, true).unwrap_err();
        assert!(
            err.to_string().contains("head and test-merge commit"),
            "{err}"
        );
    }

    #[test]
    fn cli_accepts_an_explicit_pr_base_but_rejects_no_merge_with_it() {
        let cli = Cli::try_parse_from(["npb", "--base", "master", "--pr", "1"]).unwrap();
        assert_eq!(cli.base.as_deref(), Some("master"));
        assert_eq!(cli.pr, Some(1));
        let cli = Cli::try_parse_from(["npb", "--pr", "1"]).unwrap();
        assert!(cli.base.is_none());
        let cli =
            Cli::try_parse_from(["npb", "--base", "master", "--pr", "1", "--no-merge"]).unwrap();
        assert!(
            run(cli)
                .unwrap_err()
                .to_string()
                .contains("--no-merge cannot be combined")
        );
    }

    /// The soundness fix (DESIGN §6): a `--pr` review and the reproduction command
    /// it prints must evaluate the *same* head tree. npb must therefore review its
    /// own re-mergeable merge, never GitHub's test-merge — whose tree a diff-based
    /// repro cannot reconstruct when it disagrees with a fresh merge (a stale-git
    /// resolution, a criss-cross virtual base; nixpkgs#21303 in the wild). Modelled
    /// with an "evil" merge ref whose tree is *not* the clean 3-way result.
    #[test]
    fn pr_reviews_own_merge_so_repro_matches() {
        let up = tempfile::tempdir().unwrap();
        let d = up.path();
        g(d, &["-c", "init.defaultBranch=master", "init", "."]);
        g(d, &["config", "user.email", "t@t"]);
        g(d, &["config", "user.name", "t"]);
        // fork A (file `base`); base tip B adds `m`; PR head C (off A) adds `p`.
        std::fs::write(d.join("base"), "base\n").unwrap();
        g(d, &["add", "."]);
        g(d, &["commit", "-m", "A"]);
        let fork = g(d, &["rev-parse", "HEAD"]);
        std::fs::write(d.join("m"), "m\n").unwrap();
        g(d, &["add", "."]);
        g(d, &["commit", "-m", "B"]);
        let base_tip = g(d, &["rev-parse", "HEAD"]);
        g(d, &["checkout", "-q", "-b", "pr", &fork]);
        std::fs::write(d.join("p"), "p\n").unwrap();
        g(d, &["add", "."]);
        g(d, &["commit", "-m", "C"]);
        let pr_head = g(d, &["rev-parse", "HEAD"]);
        g(d, &["checkout", "-q", "master"]);
        // GitHub's "evil" test-merge: parents (base_tip, pr_head) but a tree that
        // drops the PR's `p` — i.e. it resolved differently from a clean merge.
        let evil_tree = g(d, &["rev-parse", &format!("{base_tip}^{{tree}}")]);
        let m = g(
            d,
            &[
                "commit-tree",
                &evil_tree,
                "-p",
                &base_tip,
                "-p",
                &pr_head,
                "-m",
                "M",
            ],
        );
        g(d, &["update-ref", "refs/pull/9/head", &pr_head]);
        g(d, &["update-ref", "refs/pull/9/merge", &m]);

        let local = tempfile::tempdir().unwrap();
        Proc::new(GIT)
            .args(["clone", "-q"])
            .arg(up.path())
            .arg(local.path())
            .status()
            .unwrap();
        let upstream = up.path().to_str().unwrap();
        let (_, head) = review_fixture_pr(local.path(), upstream, 9, false).unwrap();

        // npb reviewed its OWN merge, not GitHub's evil one.
        assert_ne!(
            head.tree, evil_tree,
            "npb must not adopt GitHub's merge tree"
        );
        // And that tree is exactly what the reproduction rebuilds: apply the
        // fork→head diff onto the fork (as `--patch` does), then re-merge.
        let diff = git_diff_binary(local.path(), &fork, &pr_head).unwrap();
        let repro_head = patch_source(local.path(), &fork, &diff, "fork").unwrap();
        let base_rev = commit_source(local.path(), base_tip.clone(), "base".into()).unwrap();
        let repro_merge = merge_source(local.path(), &base_rev, &repro_head).unwrap();
        assert_eq!(
            head.tree, repro_merge.tree,
            "the --pr review and its repro must evaluate the same tree",
        );
    }

    /// A populated patch-tree cache resolves a `--patch <A...B>` compare head with
    /// **no network** — npb re-mints the synthetic head over the cached tree
    /// (DESIGN §8). This is what makes a warm re-run of a reproduction command
    /// offline, keyed only on `(anchor, expr)` from the command itself.
    #[test]
    fn compare_head_cache_hits_offline() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        g(d, &["-c", "init.defaultBranch=master", "init", "."]);
        g(d, &["config", "user.email", "t@t"]);
        g(d, &["config", "user.name", "t"]);
        std::fs::write(d.join("a"), "x\n").unwrap();
        g(d, &["add", "."]);
        g(d, &["commit", "-m", "anchor"]);
        let anchor = commit_source(d, resolve_commit(d, "HEAD").unwrap(), "HEAD".into()).unwrap();
        // A distinct head tree that already exists as an object in the repo.
        std::fs::write(d.join("a"), "y\n").unwrap();
        g(d, &["commit", "-am", "head"]);
        let head_tree = tree_of(d, "HEAD").unwrap();
        assert_ne!(head_tree, anchor.tree);

        let mut cache = store::Store::open(&d.join("npb.sqlite")).unwrap();
        let expr = "1111111111111111111111111111111111111111\
                    ...2222222222222222222222222222222222222222";
        cache
            .put_patch_tree(&anchor.commit, expr, &head_tree)
            .unwrap();

        // The compare URL is never reached (a download would fail): the cache hit
        // re-mints the synthetic head over the local tree object.
        let live_tree = live::Tree::new(0, false);
        let head = resolve_compare_head(d, &mut cache, &anchor, expr, "a...b", &live_tree).unwrap();
        assert_eq!(head.tree, head_tree);
        assert_eq!(head.label, "worktree");
        assert_eq!(tree_of(d, &head.commit).unwrap(), head_tree);
    }

    #[test]
    fn compare_head_display_names_the_reviewed_side() {
        // npb's --pr repro shape (`--head <A> --patch <A>...<B>`): the head is B's
        // content, so the heading names B — matching the original --pr run.
        assert_eq!(compare_head_display("aaa", "aaa...bbb"), "bbb");
        // A compare applied onto a *different* anchor is a genuine synthetic edit.
        assert_eq!(compare_head_display("ccc", "aaa...bbb"), "ccc\\*");
        // Malformed (no `...`) falls back to the synthetic form, never panics.
        assert_eq!(compare_head_display("ccc", "aaa"), "ccc\\*");
    }

    #[test]
    fn merge_source_fast_forwards_when_head_descends_base() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        g(d, &["-c", "init.defaultBranch=master", "init", "."]);
        g(d, &["config", "user.email", "t@t"]);
        g(d, &["config", "user.name", "t"]);
        std::fs::write(d.join("base.txt"), "base\n").unwrap();
        g(d, &["add", "."]);
        g(d, &["commit", "-m", "A"]);
        let a = commit_source(d, resolve_commit(d, "HEAD").unwrap(), "HEAD".into()).unwrap();
        // A feature commit descending from A.
        std::fs::write(d.join("feat.txt"), "feat\n").unwrap();
        g(d, &["add", "."]);
        g(d, &["commit", "-m", "F"]);
        let f = commit_source(d, resolve_commit(d, "HEAD").unwrap(), "HEAD".into()).unwrap();

        // F already descends A, so the merge fast-forwards: its tree equals F's
        // (base → merge collapses to A → F, no extra eval). Deterministic sha,
        // pinned for GC-safety, and labelled with the head under review.
        let m = merge_source(d, &a, &f).unwrap();
        let m2 = merge_source(d, &a, &f).unwrap();
        assert_eq!(m.tree, f.tree);
        assert_eq!(m.commit, m2.commit);
        assert_eq!(m.label, f.label);
        assert_eq!(resolve_commit(d, "refs/npb/merge").unwrap(), m.commit);
    }

    #[test]
    fn merge_source_diverges_on_base_drift_and_errors_on_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        g(d, &["-c", "init.defaultBranch=master", "init", "."]);
        g(d, &["config", "user.email", "t@t"]);
        g(d, &["config", "user.name", "t"]);
        std::fs::write(d.join("shared.txt"), "base\n").unwrap();
        g(d, &["add", "."]);
        g(d, &["commit", "-m", "A"]);
        let a = commit_source(d, resolve_commit(d, "HEAD").unwrap(), "HEAD".into()).unwrap();

        // Head: add a new file (no overlap with the base's drift).
        g(d, &["checkout", "-b", "head", &a.commit]);
        std::fs::write(d.join("head.txt"), "head\n").unwrap();
        g(d, &["add", "."]);
        g(d, &["commit", "-m", "H"]);
        let head = commit_source(d, resolve_commit(d, "HEAD").unwrap(), "HEAD".into()).unwrap();

        // Base drifts on a *different* file: a real 3-way merge, whose tree
        // carries both changes and so differs from either side.
        g(d, &["checkout", "-b", "drift", &a.commit]);
        std::fs::write(d.join("drift.txt"), "drift\n").unwrap();
        g(d, &["add", "."]);
        g(d, &["commit", "-m", "B"]);
        let base = commit_source(d, resolve_commit(d, "HEAD").unwrap(), "HEAD".into()).unwrap();
        let m = merge_source(d, &base, &head).unwrap();
        assert_ne!(m.tree, base.tree);
        assert_ne!(m.tree, head.tree);

        // A base that edits the *same* file the head does conflicts → hard error
        // pointing at --no-merge (a conflicted tree would only miseval).
        g(d, &["checkout", "-b", "clash", &a.commit]);
        std::fs::write(d.join("shared.txt"), "clash\n").unwrap();
        g(d, &["add", "."]);
        g(d, &["commit", "-m", "C"]);
        let clash = commit_source(d, resolve_commit(d, "HEAD").unwrap(), "HEAD".into()).unwrap();
        // Head must also touch shared.txt to actually conflict.
        g(d, &["checkout", "head"]);
        std::fs::write(d.join("shared.txt"), "head\n").unwrap();
        g(d, &["commit", "-am", "H2"]);
        let head2 = commit_source(d, resolve_commit(d, "HEAD").unwrap(), "HEAD".into()).unwrap();
        let err = merge_source(d, &clash, &head2).unwrap_err();
        assert!(format!("{err}").contains("--no-merge"), "{err}");
    }

    #[test]
    fn worktree_source_is_deterministic_and_tree_keyed() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        g(d, &["-c", "init.defaultBranch=master", "init", "."]);
        g(d, &["config", "user.email", "t@t"]);
        g(d, &["config", "user.name", "t"]);
        std::fs::write(d.join("f.txt"), "one\n").unwrap();
        g(d, &["add", "f.txt"]);
        g(d, &["commit", "-m", "init"]);
        let head = resolve_commit(d, "HEAD").unwrap();

        // A clean tree yields no working-tree source.
        assert!(worktree_source(d, &head).unwrap().is_none());

        // Edit a tracked file: now it's captured.
        std::fs::write(d.join("f.txt"), "two\n").unwrap();
        let a = worktree_source(d, &head)
            .unwrap()
            .expect("dirty tree captured");
        let b = worktree_source(d, &head).unwrap().unwrap();
        // Deterministic across runs: same tree key AND same synthetic commit
        // (the whole point — an unchanged working tree is a warm cache hit).
        assert_eq!(a.tree, b.tree);
        assert_eq!(a.commit, b.commit);
        assert_eq!(a.label, "worktree");
        // The synthetic tree differs from HEAD's, and is pinned for GC-safety.
        assert_ne!(a.tree, tree_of(d, &head).unwrap());
        assert_eq!(resolve_commit(d, "refs/npb/worktree").unwrap(), a.commit);

        // The cache-hit scenario: committing the working tree as-is gives a real
        // commit whose *tree* equals the synthetic one, so the eval key matches
        // and no re-eval is needed.
        g(d, &["commit", "-am", "commit it"]);
        let committed =
            commit_source(d, resolve_commit(d, "HEAD").unwrap(), "HEAD".into()).unwrap();
        assert_eq!(committed.tree, a.tree);
        assert_ne!(committed.commit, a.commit); // different commit, same tree

        // Tree is clean again; a fully-untracked file is NOT captured (documented
        // limitation — `git stash create` excludes untracked files).
        let now = resolve_commit(d, "HEAD").unwrap();
        assert!(worktree_source(d, &now).unwrap().is_none());
        std::fs::write(d.join("untracked.txt"), "x\n").unwrap();
        assert!(worktree_source(d, &now).unwrap().is_none());
    }

    #[test]
    fn resolve_pr_missing_pr_errors() {
        let (up, _s) = pr_fixture();
        let local = tempfile::tempdir().unwrap();
        Proc::new(GIT)
            .args(["clone", "-q"])
            .arg(up.path())
            .arg(local.path())
            .status()
            .unwrap();
        let err =
            fetch_pr_revs(local.path(), up.path().to_str().unwrap(), 99, false, false).unwrap_err();
        assert!(format!("{err}").contains("not found"), "{err}");
    }

    #[test]
    fn assemble_targets_dedups_a_shared_drv_across_systems() {
        // A drv path is system-specific, so a real drv never recurs across
        // systems; but were the same drv to appear on both, it's one recipe and
        // dedups to a single target.
        let a = vec![ca("x", None, Some("/d/x"), false, false)];
        let b = vec![ca("x", None, Some("/d/x"), false, false)];
        let targets = assemble_targets(&[("sysA".into(), a), ("sysB".into(), b)]);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].drv_path, "/d/x");
    }

    #[test]
    fn repro_command_forms() {
        let strict = Profile {
            broken: false,
            unsupported: false,
            insecure: false,
            overlays: vec![],
        };
        let all = Profile {
            broken: true,
            unsupported: true,
            insecure: true,
            overlays: vec![],
        };
        // Committed head: plain --base/--head, only report-shaping flags echoed.
        let cmd = repro_command(
            "aaa",
            &HeadRepro::Commit("bbb".into()),
            false,
            &strict,
            false,
            &Coverage::All,
            &["x86_64-linux".into()],
        );
        assert_eq!(cmd.text, "npb -s x86_64-linux --base aaa --head bbb");
        assert!(cmd.multiline_flags.is_empty());
        // Every widening flag echoed, in token order (u, b, i → the flags below).
        let cmd = repro_command(
            "aaa",
            &HeadRepro::Commit("bbb".into()),
            true,
            &all,
            true,
            &Coverage::All,
            &["a".into(), "b".into()],
        );
        assert_eq!(
            cmd.text,
            "npb --no-merge --allow-broken --allow-unsupported --allow-insecure \
             --no-tests -s a -s b --base aaa --head bbb"
        );

        // Compare (PR): --patch is the compare expression, applied onto --head.
        let cmd = repro_command(
            "m1",
            &HeadRepro::Compare {
                anchor: "fork".into(),
                expr: "fork...m2".into(),
            },
            false,
            &strict,
            false,
            &Coverage::All,
            &["sys".into()],
        );
        assert_eq!(
            cmd.text,
            "npb -s sys --base m1 --head fork --patch fork...m2"
        );
        assert!(cmd.multiline_flags.is_empty());

        // Embed (working tree): a heredoc straight into `--patch /dev/stdin`.
        let cmd = repro_command(
            "b",
            &HeadRepro::Embed {
                anchor: "h".into(),
                diff: "--- a\n+++ b\n".into(),
            },
            false,
            &strict,
            false,
            &Coverage::All,
            &["sys".into()],
        );
        assert_eq!(
            cmd.text,
            "npb -s sys --base b --head h --patch /dev/stdin <<'PATCH'\n--- a\n+++ b\nPATCH"
        );
        assert_eq!(cmd.multiline_flags, ["--patch"]);

        // A working-tree snapshot with no net diff replays from its anchor.
        let (display, head) = HeadRepro::local_diff("h".into(), String::new());
        assert_eq!(display, "h");
        let cmd = repro_command(
            "b",
            &head,
            false,
            &strict,
            false,
            &Coverage::All,
            &["sys".into()],
        );
        assert_eq!(cmd.text, "npb -s sys --base b --head h");
        assert!(cmd.multiline_flags.is_empty());

        // A selection decides what the report covers, so it's echoed — one token
        // per attr, in the order they were named.
        let cmd = repro_command(
            "aaa",
            &HeadRepro::Commit("bbb".into()),
            false,
            &strict,
            false,
            &Coverage::Only(vec!["git".into(), "hello".into()]),
            &["sys".into()],
        );
        assert_eq!(cmd.text, "npb -p git -p hello -s sys --base aaa --head bbb");

        // An attr path with a quoted element is quoted whole, or the shell would
        // strip the `"`s and the repro would select a different path.
        let cmd = repro_command(
            "aaa",
            &HeadRepro::Commit("bbb".into()),
            false,
            &strict,
            false,
            &Coverage::Only(vec!["texlivePackages.\"texlive.infra\"".into()]),
            &["x86_64-linux".into()],
        );
        assert_eq!(
            cmd.text,
            "npb -p 'texlivePackages.\"texlive.infra\"' -s x86_64-linux --base aaa --head bbb"
        );

        // Overlays change what evaluates, so each is echoed, in order, as one
        // shell word each.
        let overlays = Profile {
            overlays: vec!["final: prev: { }".into(), "_: p: {\n  x = p.y;\n}".into()],
            ..strict
        };
        let cmd = repro_command(
            "aaa",
            &HeadRepro::Commit("bbb".into()),
            false,
            &overlays,
            false,
            &Coverage::All,
            &["sys".into()],
        );
        assert_eq!(
            cmd.text,
            "npb --overlay 'final: prev: { }' --overlay '_: p: {\n  x = p.y;\n}' \
             -s sys --base aaa --head bbb"
        );
        // That second overlay's newlines make the command multi-line; the report
        // says so when it folds it (DESIGN §8). Named once, however many overlays.
        assert_eq!(cmd.multiline_flags, ["--overlay"]);
    }

    #[test]
    fn shell_quote_round_trips_through_sh() {
        for s in [
            "",
            "plain",
            "it's",
            "''",
            "a\nb",
            "$HOME `x` \"q\" \\ !",
            "texlivePackages.\"texlive.infra\"",
            "python3Packages.foo-bar",
            "gtk+3",
            "x86_64-linux",
            "a,b:c@d/e",
            "=x",
            "~",
            "*",
            "a b",
        ] {
            let out = std::process::Command::new("sh")
                .args(["-c", &format!("printf %s {}", shell_quote(s))])
                .output()
                .unwrap();
            assert_eq!(String::from_utf8(out.stdout).unwrap(), s);
        }
        // Only words that need it are quoted.
        assert_eq!(
            shell_quote("python3Packages.foo-bar"),
            "python3Packages.foo-bar"
        );
        assert_eq!(shell_quote("x86_64-linux"), "x86_64-linux");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("=x"), "'=x'");
        assert_eq!(shell_quote("~"), "'~'");
    }

    #[test]
    fn drop_self_tests_removes_a_test_that_is_its_own_package() {
        let m = |rows: &[(&str, &str, &str)]| {
            rows.iter()
                .map(|(t, p, d)| (t.to_string(), (p.to_string(), d.to_string())))
                .collect::<HashMap<String, (String, String)>>()
        };
        // The `-p <a test attr>` case: the named row is a test derivation, and
        // the `tests` phase enumerates its own `passthru.tests` right back to it.
        let changed = vec![ca(
            "p.tests.pytest",
            Some("/d/b"),
            Some("/d/h"),
            false,
            false,
        )];
        let bmap = m(&[
            ("p.tests.pytest.tests.pytest", "p.tests.pytest", "/d/b"),
            ("p.tests.pytest.tests.other", "p.tests.pytest", "/d/other-b"),
        ]);
        let hmap = m(&[
            ("p.tests.pytest.tests.pytest", "p.tests.pytest", "/d/h"),
            ("p.tests.pytest.tests.other", "p.tests.pytest", "/d/other-h"),
        ]);
        let (b, h) = drop_self_tests(&bmap, &hmap, &changed);
        // The self-alias goes; a genuinely different test of the same attr stays.
        let keys = |m: &HashMap<String, String>| m.keys().cloned().collect::<Vec<_>>();
        assert_eq!(keys(&b), ["p.tests.pytest.tests.other"]);
        assert_eq!(keys(&h), ["p.tests.pytest.tests.other"]);

        // Matching on only one side is a real difference, so it stays.
        let one_sided = m(&[("p.tests.pytest.tests.pytest", "p.tests.pytest", "/d/b")]);
        let (b, _) = drop_self_tests(&one_sided, &HashMap::new(), &changed);
        assert!(b.contains_key("p.tests.pytest.tests.pytest"));

        // An ordinary package's tests are untouched, even when another changed
        // attr happens to share the derivation (that's an alias worth printing).
        let changed = vec![
            ca("pkg", Some("/d/p0"), Some("/d/p1"), false, false),
            ca("other", Some("/d/t0"), Some("/d/t1"), false, false),
        ];
        let bmap = m(&[("pkg.tests.x", "pkg", "/d/t0")]);
        let hmap = m(&[("pkg.tests.x", "pkg", "/d/t1")]);
        let (b, h) = drop_self_tests(&bmap, &hmap, &changed);
        assert!(b.contains_key("pkg.tests.x") && h.contains_key("pkg.tests.x"));
    }

    #[test]
    fn patch_source_reconstructs_worktree_tree() {
        // The working-tree reproduction path: capture a dirty tree, take the diff
        // npb would embed, and rebuild it with `patch_source` (what --patch does
        // internally) — the tree must match, from nothing but the diff + HEAD.
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        g(d, &["-c", "init.defaultBranch=master", "init", "."]);
        g(d, &["config", "user.email", "t@t"]);
        g(d, &["config", "user.name", "t"]);
        std::fs::write(d.join("f.txt"), "one\n").unwrap();
        std::fs::write(d.join("gone.txt"), "bye\n").unwrap();
        g(d, &["add", "."]);
        g(d, &["commit", "-m", "init"]);
        let head = resolve_commit(d, "HEAD").unwrap();

        // An edit, a staged-new file, and a deletion — the shapes stash captures.
        std::fs::write(d.join("f.txt"), "two\n").unwrap();
        std::fs::write(d.join("added.txt"), "new\n").unwrap();
        g(d, &["add", "added.txt"]);
        std::fs::remove_file(d.join("gone.txt")).unwrap();
        let wt = worktree_source(d, &head)
            .unwrap()
            .expect("dirty tree captured");
        let diff = git_diff_binary(d, &head, "refs/npb/worktree").unwrap();

        // Pristine tree again; patch_source must rebuild the same tree (and the
        // same deterministic commit worktree_source minted) from the diff alone.
        g(d, &["reset", "--hard", &head]);
        g(d, &["update-ref", "-d", "refs/npb/worktree"]);
        let rebuilt = patch_source(d, &head, &diff, "HEAD").unwrap();
        assert_eq!(rebuilt.tree, wt.tree);
        assert_eq!(rebuilt.commit, wt.commit);
        assert_eq!(rebuilt.label, "worktree");

        // Existing reports may contain a blank heredoc. Replaying it keeps
        // the anchor's tree, while a malformed nonempty patch still errors.
        let blank = patch_source(d, &head, "\n", "HEAD").unwrap();
        assert_eq!(blank.tree, tree_of(d, &head).unwrap());
        assert!(patch_source(d, &head, "not a patch\n", "HEAD").is_err());
    }

    #[test]
    fn patch_source_reconstructs_pr_head_and_merge() {
        // A PR shape: a fork point, base drift on a *different* file (a genuine
        // 3-way merge), and a two-commit PR head. Applying the fork→tip compare
        // diff (what GitHub serves) via patch_source must rebuild the tip's tree
        // and reproduce the same test-merge onto merge^1 — offline.
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        g(d, &["-c", "init.defaultBranch=master", "init", "."]);
        g(d, &["config", "user.email", "t@t"]);
        g(d, &["config", "user.name", "t"]);
        std::fs::write(d.join("pkg.txt"), "v1\n").unwrap();
        std::fs::write(d.join("other.txt"), "base\n").unwrap();
        g(d, &["add", "."]);
        g(d, &["commit", "-m", "fork"]);
        let fork = resolve_commit(d, "HEAD").unwrap();
        std::fs::write(d.join("other.txt"), "base2\n").unwrap();
        g(d, &["commit", "-am", "drift"]);
        let m1 = resolve_commit(d, "HEAD").unwrap();
        g(d, &["checkout", "-q", &fork]);
        std::fs::write(d.join("pkg.txt"), "v2\n").unwrap();
        g(d, &["commit", "-am", "pr1"]);
        std::fs::write(d.join("pkg.txt"), "v3\n").unwrap();
        g(d, &["commit", "-am", "pr2"]);
        let m2 = resolve_commit(d, "HEAD").unwrap();

        // The diff GitHub's compare/fork...m2.diff serves, applied onto the fork.
        let diff = git_diff_binary(d, &fork, &m2).unwrap();
        g(d, &["checkout", "-q", &m1]);
        let rebuilt = patch_source(d, &fork, &diff, "HEAD").unwrap();
        assert_eq!(
            tree_of(d, &rebuilt.commit).unwrap(),
            tree_of(d, &m2).unwrap()
        );
        let real_merge = g(d, &["merge-tree", "--write-tree", &m1, &m2]);
        let repro_merge = g(d, &["merge-tree", "--write-tree", &m1, &rebuilt.commit]);
        assert_eq!(real_merge, repro_merge);
    }

    #[test]
    fn pin_compare_pins_both_endpoints() {
        // A compare `A...B` must be pinned to `<shaA>...<shaB>`, so the expression
        // handed to GitHub — for the download *and* the repro — is immutable and
        // can't drift when `A`/`B` later move.
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        g(d, &["-c", "init.defaultBranch=master", "init", "."]);
        g(d, &["config", "user.email", "t@t"]);
        g(d, &["config", "user.name", "t"]);
        std::fs::write(d.join("f.txt"), "one\n").unwrap();
        g(d, &["add", "."]);
        g(d, &["commit", "-m", "a"]);
        let a = resolve_commit(d, "HEAD").unwrap();
        std::fs::write(d.join("f.txt"), "two\n").unwrap();
        g(d, &["commit", "-am", "b"]);
        let b = resolve_commit(d, "HEAD").unwrap();

        // A branch endpoint pins to the sha it currently names; a sha endpoint
        // passes through (pinning a full sha is idempotent).
        assert_eq!(
            pin_compare(d, &format!("{a}...master")).unwrap(),
            format!("{a}...{b}")
        );
        assert_eq!(
            pin_compare(d, &format!("{a}...{b}")).unwrap(),
            format!("{a}...{b}")
        );
        // A full sha the clone never fetched still pins (GitHub resolves it in the
        // fork network) — this is the whole point of `pin_endpoint`: it needn't be
        // a local object, only immutable. An uppercase sha normalizes to lowercase.
        let absent = "5f96e8fa57f8703504fe54b642bfcb4264aa9d4d";
        assert!(resolve_commit(d, absent).is_err());
        assert_eq!(
            pin_compare(d, &format!("{a}...{absent}")).unwrap(),
            format!("{a}...{absent}")
        );
        assert_eq!(
            pin_compare(d, &format!("{a}...{}", absent.to_ascii_uppercase())).unwrap(),
            format!("{a}...{absent}")
        );
        // A malformed expression and an unresolvable *non-sha* endpoint are hard
        // errors, not a silently-mispinned compare.
        assert!(pin_compare(d, "only-one-side").is_err());
        assert!(pin_compare(d, &format!("{a}...no-such-ref")).is_err());
    }

    #[test]
    fn diff_has_binary_flags_only_binary_changes() {
        // A binary change (which GitHub's text `.diff` can't carry) must be
        // detected so the PR repro embeds a `--binary` diff instead of a compare;
        // a text-only change must not trip it.
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        g(d, &["-c", "init.defaultBranch=master", "init", "."]);
        g(d, &["config", "user.email", "t@t"]);
        g(d, &["config", "user.name", "t"]);
        std::fs::write(d.join("f.txt"), "one\n").unwrap();
        g(d, &["add", "."]);
        g(d, &["commit", "-m", "base"]);
        let base = resolve_commit(d, "HEAD").unwrap();

        // A text-only change: not binary.
        std::fs::write(d.join("f.txt"), "two\n").unwrap();
        g(d, &["commit", "-am", "text"]);
        let text = resolve_commit(d, "HEAD").unwrap();
        assert!(!diff_has_binary(d, &base, &text).unwrap());

        // Add a NUL-containing file: git treats it as binary.
        std::fs::write(d.join("blob.bin"), [0u8, 159, 146, 150, 0, 1, 2]).unwrap();
        g(d, &["add", "blob.bin"]);
        g(d, &["commit", "-m", "binary"]);
        let bin = resolve_commit(d, "HEAD").unwrap();
        assert!(diff_has_binary(d, &text, &bin).unwrap());
        // The span still counts as binary when text changes are mixed in.
        assert!(diff_has_binary(d, &base, &bin).unwrap());
    }
}
