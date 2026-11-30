//! The observation-backed build driver (DESIGN.md §5): decide per target
//! (build / skip-known-ok / skip-cached / skip-known-failure), then build the
//! whole build set in ONE `nom build` invocation. Each drv's outcome is
//! recorded the moment its build activity stops — so an interrupted (^C) batch
//! keeps every fact observed so far — and drvs nix never attempted are
//! attributed from a post-batch output-validity check that records only
//! ground-truth outcomes (`Built`, or a `DepFailed` naming a verified culprit),
//! never an inference gated on nix's ambiguous exit status.
//!
//! The observation log exists because Nix remembers successful builds (the
//! store) but *forgets failures* — without it, a known-failing derivation
//! gets retried on every run. We record a failure for *any* drv we watch fail,
//! a transitive dependency included; a target whose build closure contains a
//! *still-failing* dependency is then skipped before building (it would only
//! cascade to `DepFailed`), which is how a re-run recovers a dependency failure
//! that a ^C dropped before the post-batch step could attribute its dependents.
//! A recorded failure is never trusted blindly, though: it is re-verified
//! against the store before it can block anything (`verify_failing`), and a
//! `DepFailed` carries its culprit's outputs (`Observation::blocker`) so a
//! since-healed dependency un-blocks its dependents automatically, no `--retry`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::cache;
use crate::live;
use crate::model::{BuildPolicy, Decision, Observation, Outcome};
use crate::store::Store;

/// Store paths per `nix-store` invocation — keeps the argv well under `ARG_MAX`
/// on a huge changed set (a staging-next mass rebuild would otherwise fail with
/// `Argument list too long`), while still collapsing thousands of paths into a
/// handful of subprocess spawns. Mirrors `cache::DERIVATION_SHOW_CHUNK`.
const NIX_STORE_ARG_CHUNK: usize = 4096;

/// One derivation to consider building. Produced from either an explicit eval
/// or a diff's changed set. A meta-blocked package never becomes a target: it
/// threw during eval under the profile, so it has no drv (DESIGN §6).
pub struct Target {
    pub drv_path: String,
}

/// nix internal-json log event (only the fields we use).
#[derive(Deserialize)]
struct NixEvent {
    action: String,
    id: Option<u64>,
    #[serde(rename = "type")]
    typ: Option<i64>,
    #[serde(default)]
    fields: Vec<serde_json::Value>,
}

/// The `actBuild` activity type in nix's internal-json log.
const ACT_BUILD: i64 = 105;

/// The open `actBuild` activities of a batch, counted per drv, so a drv's build
/// is reported finished only when its *last* one stops.
///
/// One drv can have two at once. A build sent to a remote builder opens the
/// local hook goal's activity (`fields[1]` names the machine), and nix also
/// re-creates every activity the remote daemon forwards — including the
/// remote's own `actBuild` for the same drv, under a fresh id (nix 2.35
/// `handleJSONLogMessage`). That forwarded one stops as soon as the remote
/// build finishes, *before* `build-remote` copies the outputs back, so output
/// validity at its stop is not the build's result. The local hook activity
/// stops last — after the copy and the goal's own validity check — so it is
/// the one whose stop counts.
#[derive(Default)]
struct BuildActivities {
    drv_of: HashMap<u64, String>,
    open: HashMap<String, usize>,
}

impl BuildActivities {
    /// An `actBuild` started; whether it is the drv's first open one.
    fn start(&mut self, id: u64, drv: &str) -> bool {
        self.drv_of.insert(id, drv.to_string());
        let n = self.open.entry(drv.to_string()).or_default();
        *n += 1;
        *n == 1
    }

    /// Some activity stopped; the drv whose build just finished, if it was that
    /// drv's last open `actBuild`.
    fn stop(&mut self, id: u64) -> Option<String> {
        let drv = self.drv_of.remove(&id)?;
        let n = self.open.get_mut(&drv).expect("a started drv is open");
        *n -= 1;
        if *n > 0 {
            return None;
        }
        self.open.remove(&drv);
        Some(drv)
    }
}

/// Width the plain build log's event-kind column is left-padded to, so the store
/// paths that follow line up. The verbs are a fixed set — `building` (8, the
/// widest), `built`, `failed` — so a constant suffices; the log streams events
/// one at a time and can't compute a width from the batch.
const VERB_W: usize = 8;

/// `PATH` for the `nom` child: the directory of `nix` ahead of the inherited PATH
/// (see the call site). Left untouched when `nix` isn't an absolute path — a
/// packaging may set [`crate::NIX`] to a bare name and provide it on PATH
/// instead, and a bare name's "parent" is the empty path, which as a PATH entry
/// would mean the cwd (the nixpkgs clone under review).
fn nom_path(nix: &str) -> OsString {
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    let Some(dir) = Path::new(nix).parent().filter(|d| d.is_absolute()) else {
        return inherited;
    };
    if inherited.is_empty() {
        // Not `<dir>:`, whose empty second entry would mean the cwd.
        return dir.as_os_str().to_os_string();
    }
    // Split and rejoin: `join_paths` takes one *entry* per item and rejects any
    // that contains the separator, so the inherited PATH goes in as its entries
    // rather than as one string.
    let entries = std::iter::once(dir.to_path_buf()).chain(std::env::split_paths(&inherited));
    let joined = std::env::join_paths(entries);
    joined.unwrap_or(inherited)
}

/// Build all of `drvs` (all outputs) in ONE nix invocation — nix schedules them
/// together with its own parallelism — while acting as a middleman: nix emits
/// `--log-format internal-json`, which we always parse for build (`type:105`)
/// start/stop events, and — when colorizing (a TTY, `NO_COLOR` unset) — also
/// forward to `nom --json` for the live tree. Off a TTY or under `NO_COLOR`
/// (nom honors neither), nom is skipped and we render a plain append-only
/// `building`/`built`/`failed` log ourselves from the same events — two columns,
/// the event kind then the full `.drv` store path. `--keep-going` so every drv
/// is attempted.
///
/// `on_finish(drv)` fires as *every* drv's build stops — the requested drvs
/// and their transitive dependencies alike (the caller records a dependency
/// only when it failed; DESIGN.md §5). Nix registers a successful build's
/// outputs *before* emitting the stop event (both the local and build-hook
/// goals have their outputs valid before destroying the `actBuild` Activity —
/// nix 2.34 `derivation-building-goal.cc`), so the callback can attribute the
/// outcome from output validity right away. A remote build also surfaces the
/// remote daemon's own `actBuild`, which stops before the outputs are copied
/// back, so a drv counts as stopped only when its last activity does
/// ([`BuildActivities`]). (Nix keeps the build
/// log itself under `/nix/var/log/nix/drvs`; `nix log <drv>` retrieves it, so
/// npb doesn't duplicate it.)
///
/// nix's exit status is deliberately *not* returned: npb records only outcomes
/// it can ground in store validity — a drv's own stop event (here) or, for the
/// drvs that got no build activity, the post-batch output-validity check in
/// [`build_targets_at`] — never an inference gated on the ambiguous exit code
/// (DESIGN.md §5).
fn batch_build(drvs: &[&str], mut on_finish: impl FnMut(&str) -> Result<()>) -> Result<()> {
    let installables: Vec<String> = drvs.iter().map(|d| format!("{d}^*")).collect();
    let mut nix = Command::new(crate::NIX);
    nix.arg("build").args([
        // Installables come over stdin (`--stdin`, one per line, written below),
        // not argv: a mass-rebuild changed set is tens of thousands of `<drv>^*`
        // and would blow past `ARG_MAX` ("Argument list too long") on the command
        // line. Still ONE `nix build` — nix schedules the whole set together.
        "--stdin",
        "--keep-going",
        // No ./result* out-links: they'd litter the cwd (the user's nixpkgs
        // checkout) and pin every built output as a GC root — npb keeps no
        // gcroots by design (DESIGN §4); the *observation* is the durable fact.
        "--no-link",
        "--log-format",
        "internal-json",
        "-v",
        "--extra-experimental-features",
        "nix-command",
    ]);
    let mut nix = nix
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawning nix build")?;
    // Feed the installables to nix's stdin from a separate thread: nix reads the
    // whole list (to EOF) before building, and the list can be megabytes, so
    // writing it inline while we're not yet draining stderr could deadlock (both
    // pipes full). The thread writes each `<drv>^*` line then drops the handle,
    // whose close is the EOF nix waits for.
    let writer = {
        let mut stdin = nix.stdin.take().expect("stdin is piped");
        thread::spawn(move || -> std::io::Result<()> {
            for inst in &installables {
                stdin.write_all(inst.as_bytes())?;
                stdin.write_all(b"\n")?;
            }
            Ok(())
        })
    };
    // nom renders the colored, redrawn build tree — but only when we'd colorize
    // at all (it honors neither NO_COLOR (#129) nor a non-TTY). Otherwise we parse
    // the same internal-json stream (unchanged — that's what records outcomes and
    // keeps ^C-safety) and render a plain append-only log ourselves.
    let mut nom = if live::colors_enabled() {
        Some(
            Command::new(crate::NOM)
                .arg("--json")
                // nom runs `nix eval … builtins.currentSystem` to label the build
                // platform and finds it on PATH — the one thing npb's tools need
                // from the environment rather than an absolute path. Prefix ours,
                // so the packaged binary doesn't make nom print `Command 'nix'
                // not available from $PATH` on a machine without nix on PATH.
                .env("PATH", nom_path(crate::NIX))
                .stdin(Stdio::piped())
                .spawn()
                .context("spawning nom --json (nix-output-monitor)")?,
        )
    } else {
        None
    };
    let mut nom_in = nom
        .as_mut()
        .map(|n| n.stdin.take().expect("stdin is piped"));

    let log = BufReader::new(nix.stderr.take().expect("stderr is piped"));
    let mut activities = BuildActivities::default();

    let streamed = (|| -> Result<()> {
        for line in log.lines() {
            let line = line.context("reading nix build log")?;
            if let Some(nom_in) = nom_in.as_mut() {
                // Forward the raw internal-json line to nom, which renders the tree.
                let _ = writeln!(nom_in, "{line}");
            }
            let Some(rest) = line.strip_prefix("@nix ") else {
                continue;
            };
            let Ok(ev) = serde_json::from_str::<NixEvent>(rest) else {
                continue;
            };
            match ev.action.as_str() {
                "start" if ev.typ == Some(ACT_BUILD) => {
                    if let (Some(id), Some(drv)) =
                        (ev.id, ev.fields.first().and_then(|v| v.as_str()))
                    {
                        let first = activities.start(id, drv);
                        if first && nom_in.is_none() {
                            eprintln!("{:<VERB_W$}  {drv}", "building");
                        }
                    }
                }
                "stop" => {
                    if let Some(id) = ev.id
                        && let Some(drv) = activities.stop(id)
                    {
                        if nom_in.is_none() {
                            // Nix registers a success's outputs *before* this stop
                            // event, so output validity right now is the build's
                            // own result — the same signal `on_finish` records.
                            let verb = if drv_built(&drv).unwrap_or(false) {
                                "built"
                            } else {
                                "failed"
                            };
                            eprintln!("{verb:<VERB_W$}  {drv}");
                        }
                        on_finish(&drv)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    })();
    drop(nom_in); // EOF -> nom (if any) finishes rendering and exits
    if streamed.is_err() {
        // An on_finish (store) error abandons the stream mid-batch; a Child is
        // not killed on drop, so without this nix keeps building into a closed
        // pipe until its next stderr write EPIPEs it — potentially minutes.
        let _ = nix.kill();
    }
    // Reap nix (and nom) regardless. A build failing is normal (npb records the
    // per-drv outcome above), so the exit status is intentionally discarded.
    let _ = nix.wait().context("waiting for nix build")?;
    if let Some(mut nom) = nom {
        let _ = nom.wait();
    }
    // Join the stdin feeder. A BrokenPipe is expected when nix exited early or we
    // killed it above — it stopped reading, and the outcomes recorded from its
    // stderr are authoritative regardless. Surface any *other* write failure, but
    // only when the stream itself was clean (else that error is the real one).
    match writer.join() {
        Ok(Err(e)) if e.kind() != std::io::ErrorKind::BrokenPipe && streamed.is_ok() => {
            return Err(e).context("feeding installables to nix build");
        }
        _ => {}
    }
    streamed?;
    Ok(())
}

/// How many `nix-store --check-validity` chunks to run at once. These are
/// independent daemon queries; the daemon parallelizes validity lookups and
/// plateaus around here (measured ~2.7x over sequential on a mass rebuild's
/// checks, flat past ~8), while the cap keeps npb from spawning a hundred
/// `nix-store` processes on a huge changed set.
const CHECK_VALIDITY_CONCURRENCY: usize = 8;

/// Which of `paths` are NOT valid in the local store (i.e. weren't built).
///
/// An error fails the whole call rather than reading as "nothing invalid":
/// every caller takes an absent path as *not built*, so a query that silently
/// printed nothing — a daemon it couldn't reach, say — would otherwise pass for
/// every output being valid, and the build driver would record a permanent
/// `Built` for a failure (at a stop event, in a self-heal, or in the post-batch
/// sweep).
fn invalid_paths(paths: &[String]) -> Result<HashSet<String>> {
    if paths.is_empty() {
        return Ok(HashSet::new());
    }
    // `--print-invalid` prints the invalid subset and still exits 0 — a non-zero
    // exit means the query itself failed (it can't reach the daemon, or a path
    // is malformed), so that's an error, not an answer. Chunked to stay under
    // ARG_MAX, and the chunks run concurrently: validity is per-path independent,
    // so the invalid set is the union over the chunks, and on a mass-rebuild
    // changed set (~400k drvs, ~100 chunks) the serial spawns were ~16s of the
    // pre-probe wait — the daemon happily serves them in parallel.
    let chunks: Vec<&[String]> = paths.chunks(NIX_STORE_ARG_CHUNK).collect();
    let cursor = AtomicUsize::new(0);
    let invalid = Mutex::new(HashSet::new());
    let err: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let workers = CHECK_VALIDITY_CONCURRENCY.min(chunks.len());
    thread::scope(|s| {
        for _ in 0..workers {
            let (cursor, chunks, invalid, err) = (&cursor, &chunks, &invalid, &err);
            s.spawn(move || {
                loop {
                    let i = cursor.fetch_add(1, Ordering::Relaxed);
                    let Some(chunk) = chunks.get(i) else { break };
                    match Command::new(crate::NIX_STORE)
                        .args(["--check-validity", "--print-invalid"])
                        .args(*chunk)
                        .output()
                    {
                        Ok(out) if out.status.success() => {
                            invalid.lock().unwrap().extend(cache::lines(&out.stdout))
                        }
                        Ok(out) => {
                            *err.lock().unwrap() = Some(anyhow::anyhow!(
                                "nix-store --check-validity failed ({}): {}",
                                out.status,
                                String::from_utf8_lossy(&out.stderr).trim()
                            ));
                            break;
                        }
                        Err(e) => {
                            *err.lock().unwrap() = Some(
                                anyhow::Error::from(e)
                                    .context("running nix-store --check-validity"),
                            );
                            break;
                        }
                    }
                }
            });
        }
    });
    if let Some(e) = err.into_inner().unwrap() {
        return Err(e);
    }
    Ok(invalid.into_inner().unwrap())
}

/// One `nix-store --query <op>` over `paths`, as the set of paths it prints.
/// Chunked to stay under ARG_MAX; both closure directions distribute over set
/// union (the closure of a set is the union of its members' closures), so
/// unioning the per-chunk output is exact.
fn store_query(op: &str, paths: &[&str]) -> Result<HashSet<String>> {
    let mut acc = HashSet::new();
    for chunk in paths.chunks(NIX_STORE_ARG_CHUNK) {
        let out = Command::new(crate::NIX_STORE)
            .args(["--query", op])
            .args(chunk)
            .output()
            .with_context(|| format!("running nix-store --query {op}"))?;
        if !out.status.success() {
            anyhow::bail!(
                "nix-store --query {op} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        acc.extend(cache::lines(&out.stdout));
    }
    Ok(acc)
}

/// The build closure of `drvs` as a set of store paths — every input `.drv`
/// (and source) nix would need to realise them, transitively (`nix-store
/// --query --requisites`), the drvs themselves included. Used to propagate a
/// known failure forward (DESIGN.md §5): if a target's closure contains a drv
/// recorded as failing, building the target would only `DepFail`, so it can
/// be skipped.
fn drv_closure(drvs: &[&str]) -> Result<HashSet<String>> {
    store_query("--requisites", drvs)
}

/// The exact reverse of [`drv_closure`]: every store path whose build closure
/// contains `drv` — the drvs that would pull it in as an input, transitively
/// (`nix-store --query --referrers-closure`), `drv` itself included. Answered
/// from the store's own reference table, so it costs about the same as a
/// forward closure query regardless of how many dependents there are.
fn drv_dependents(drv: &str) -> Result<HashSet<String>> {
    store_query("--referrers-closure", &[drv])
}

/// Did this drv's build succeed — are all its outputs valid in the local
/// store? Sound at stop-event time; see `batch_build`.
fn drv_built(drv: &str) -> Result<bool> {
    let outs = cache::drv_outputs(drv)?;
    Ok(!outs.is_empty() && invalid_paths(&outs)?.is_empty())
}

/// Map each built drv to whether all its outputs are now valid (i.e. it built).
fn build_outcomes(drvs: &[&str]) -> Result<HashMap<String, bool>> {
    let mut per_drv: Vec<(String, Vec<String>)> = Vec::new();
    let mut all = Vec::new();
    for &d in drvs {
        let outs = cache::drv_outputs(d)?;
        all.extend(outs.iter().cloned());
        per_drv.push((d.to_string(), outs));
    }
    let invalid = invalid_paths(&all)?;
    Ok(per_drv
        .into_iter()
        .map(|(d, outs)| {
            let built = !outs.is_empty() && outs.iter().all(|o| !invalid.contains(o));
            (d, built)
        })
        .collect())
}

/// Which drvs in `failed` (each with its own outputs) have every output valid
/// now, so their stop-time failure was a success whose outputs arrived after
/// the stop event. Lix (2.96) reports a remote build as a single `actBuild`
/// that stops before `build-remote` copies the outputs back, unlike the two
/// activities [`BuildActivities`] waits out on Nix.
fn landed_after_stop(failed: &HashMap<String, Vec<String>>) -> Result<HashSet<String>> {
    let all: Vec<String> = failed.values().flatten().cloned().collect();
    let invalid = invalid_paths(&all)?;

    Ok(failed
        .iter()
        .filter(|(_, outs)| !outs.is_empty() && outs.iter().all(|o| !invalid.contains(o)))
        .map(|(drv, _)| drv.clone())
        .collect())
}

/// For each target with a `DepFailed`-only history, whether its recorded block is
/// now **stale** — its culprit dependency has built or been substituted since,
/// so the target is re-attempted (DESIGN.md §5). Two signals, both **offline**
/// (no `.drv`, no closure walk), so a fully-cached run stays instant:
///
/// - the culprit's outputs (`Observation::blocker`) are all valid in the store —
///   one `nix-store --check-validity` over the stored blocker paths; or
/// - the log says the culprit healed: a drv whose `Failed` row recorded exactly
///   those outputs has a later `Built` ([`Store::healed_failure_outputs`]). This
///   is what keeps a block from outliving its culprit once the culprit's outputs
///   are garbage-collected — npb keeps no GC roots, and nothing would ever
///   rebuild the culprit while its dependents stay skipped. Consulted only when
///   some block isn't already stale by the first signal.
///
/// A `DepFailed` with no recorded blocker (its culprit unknown) is treated
/// conservatively as *not* stale — it keeps blocking until `--retry`; so is one
/// whose culprit's `Failed` row recorded no outputs (nothing to match). The
/// store-validity signal mirrors, for a dependency, what a recorded `Built`
/// already does for a target (`flaky_success_wins`): a later success outranks an
/// earlier failure.
fn stale_dep_blocks(
    store: &Store,
    targets: &[Target],
    obs_by_drv: &HashMap<String, Vec<Observation>>,
) -> Result<HashMap<String, bool>> {
    let mut all_paths: Vec<String> = Vec::new();
    let mut per_target: Vec<(String, Vec<String>)> = Vec::new();
    for t in targets {
        let obs = obs_by_drv
            .get(&t.drv_path)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        // The most recent dep-block that recorded a culprit is the one in force.
        if let Some(blocker) = obs
            .iter()
            .rev()
            .find(|o| o.outcome == Outcome::DepFailed && !o.blocker.is_empty())
            .map(|o| o.blocker.clone())
        {
            all_paths.extend(blocker.iter().cloned());
            per_target.push((t.drv_path.clone(), blocker));
        }
    }
    if all_paths.is_empty() {
        return Ok(HashMap::new());
    }
    let invalid = invalid_paths(&all_paths)?;
    let valid = |blocker: &[String]| blocker.iter().all(|p| !invalid.contains(p));
    // Compared as sets: the same outputs, however they were ordered when recorded.
    let healed: HashSet<BTreeSet<String>> = if per_target.iter().all(|(_, b)| valid(b)) {
        HashSet::new()
    } else {
        store
            .healed_failure_outputs()?
            .into_iter()
            .map(|outs| outs.into_iter().collect())
            .collect()
    };
    Ok(per_target
        .into_iter()
        .map(|(drv, blocker)| {
            let stale = valid(&blocker)
                || healed.contains(&blocker.iter().cloned().collect::<BTreeSet<_>>());
            (drv, stale)
        })
        .collect())
}

/// What re-checking direct failures against the store turned up (DESIGN §5),
/// both keyed on drvpath.
struct FailureRecheck {
    /// Failures whose outputs are now all valid — record a `Built`, so `decide`
    /// → `SkipOk` and the report shows a success.
    heal: HashSet<String>,
    /// Still-invalid failures whose outputs were freshly resolved from a `.drv`
    /// (they had none recorded): the resolved outputs, to record so the next run
    /// re-checks them offline rather than materializing again (self-limiting).
    record_outputs: Vec<(String, Vec<String>)>,
}

/// The direct-failure analogue of [`stale_dep_blocks`] (DESIGN §5): re-check
/// every direct failure's outputs against the store, so one that built out of
/// band since (a plain `nix build`, an unrelated realisation) heals instead of
/// staying sticky. Each failure's outputs come from its recorded `blocker`
/// (offline, no `.drv`) or — for one [`drvs_to_materialize`] pulled in because
/// it had none recorded — its now-present `.drv` via [`cache::drv_outputs`]. A
/// target with a recorded `Built` is already decided; a failure whose outputs
/// can't be resolved at all (no `blocker`, `.drv` absent) stays sticky,
/// overridden only by `--retry` or a later `Built`.
fn recheck_direct_failures(
    targets: &[Target],
    obs_by_drv: &HashMap<String, Vec<Observation>>,
) -> Result<FailureRecheck> {
    // (drvpath, outputs, from_record): whether the outputs came from the log.
    let mut items: Vec<(String, Vec<String>, bool)> = Vec::new();
    let mut all_paths: Vec<String> = Vec::new();
    for t in targets {
        let obs = obs_by_drv
            .get(&t.drv_path)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        // A recorded success already decides it; don't second-guess the log.
        if obs.iter().any(|o| o.outcome == Outcome::Built) {
            continue;
        }
        if !obs.iter().any(|o| o.outcome == Outcome::Failed) {
            continue;
        }
        let recorded = obs
            .iter()
            .rev()
            .find(|o| o.outcome == Outcome::Failed && !o.blocker.is_empty())
            .map(|o| o.blocker.clone());
        let (outs, from_record) = match recorded {
            Some(b) => (b, true),
            // No recorded outputs: resolve from the `.drv` `drvs_to_materialize`
            // instantiated for exactly this. If it's absent anyway (never
            // materialized, GC'd), `drv_outputs` yields none and we leave it sticky.
            None => (cache::drv_outputs(&t.drv_path).unwrap_or_default(), false),
        };
        if outs.is_empty() {
            continue;
        }
        all_paths.extend(outs.iter().cloned());
        items.push((t.drv_path.clone(), outs, from_record));
    }
    if all_paths.is_empty() {
        return Ok(FailureRecheck {
            heal: HashSet::new(),
            record_outputs: Vec::new(),
        });
    }
    let invalid = invalid_paths(&all_paths)?;
    let mut heal = HashSet::new();
    let mut record_outputs = Vec::new();
    for (drv, outs, from_record) in items {
        if outs.iter().all(|p| !invalid.contains(p)) {
            heal.insert(drv);
        } else if !from_record {
            record_outputs.push((drv, outs));
        }
    }
    Ok(FailureRecheck {
        heal,
        record_outputs,
    })
}

/// What re-checking candidate failing drvs against the store turned up
/// ([`verify_failing`]).
#[derive(Default)]
struct FailingCheck {
    /// Candidates **actually still failing** — some output invalid in the store —
    /// mapped to their output paths (the `blocker` if one culprits a dependent).
    failing: HashMap<String, Vec<String>>,
    /// Candidates whose outputs are now all valid: they built or were
    /// substituted since their failure, so record a `Built` (DESIGN §5).
    healed: HashSet<String>,
}

/// Split a set of candidate failing drvs (drawn from the observation log) into
/// those **actually still failing** and those that have **healed** — all
/// outputs now valid, because a rebuild or an unrelated build realized them
/// since. A healed candidate never blocks, and the caller records its `Built`
/// ([`record_healed`]): without that row it would stay a candidate, and once
/// its outputs were garbage-collected it would "verify" as failing again and
/// falsely block every dependent. (A dependency's *success* is otherwise never
/// recorded, so this is how a failed dependency's later success reaches the
/// log.) Callers pass candidates drawn from an instantiated target's closure,
/// so each candidate's `.drv` is present and `drv_outputs` resolves.
fn verify_failing(candidates: &HashSet<String>) -> Result<FailingCheck> {
    if candidates.is_empty() {
        return Ok(FailingCheck::default());
    }
    let mut per_drv: Vec<(String, Vec<String>)> = Vec::new();
    let mut all = Vec::new();
    for d in candidates {
        let outs = cache::drv_outputs(d)?;
        all.extend(outs.iter().cloned());
        per_drv.push((d.clone(), outs));
    }
    let invalid = invalid_paths(&all)?;
    let mut check = FailingCheck::default();
    for (drv, outs) in per_drv {
        if outs.is_empty() || outs.iter().any(|o| invalid.contains(o)) {
            check.failing.insert(drv, outs);
        } else {
            check.healed.insert(drv);
        }
    }
    Ok(check)
}

/// Record a `Built` for each drv [`verify_failing`] found healed, in path order
/// so the log reads the same way run to run.
fn record_healed(store: &mut Store, healed: &HashSet<String>) -> Result<()> {
    let mut drvs: Vec<&String> = healed.iter().collect();
    drvs.sort();
    for drv in drvs {
        store.add_observation(&Observation {
            drv_path: drv.clone(),
            outcome: Outcome::Built,
            blocker: Vec::new(),
        })?;
    }
    Ok(())
}

/// Which of `targets` are blocked by a **verified** still-failing drv drawn from
/// `failing` (the log's candidates, `Store::failing_drvs`), each mapped to its
/// culprit's output paths — the `blocker` of the `DepFailed` to record, which is
/// what lets the block self-heal offline later (DESIGN.md §5). Shared by pass
/// 1b (before the batch) and the post-batch leftover sweep.
///
/// Attributed from the *culprit's* side. One union closure query over all the
/// targets says which candidates any of them can reach at all; those are
/// verified against the store; then each verified culprit is walked
/// *backwards* (`drv_dependents`) and its dependents intersected with the
/// targets. That is one `nix-store` call per culprit — normally a handful —
/// where a per-target forward walk is one call per target, which on a
/// staging-next changed set (~115k uncached targets) took hours to attribute a
/// single block. Culprits are visited in path order, so a target reachable from
/// several gets the same one every run (any verified culprit is a valid
/// blocker), and the walk stops once every target has one. A target is never
/// its own culprit: both closure queries list a drv itself, and a re-opened
/// target still carries its own failure in the log, so without the exclusion a
/// target would block *itself* forever.
///
/// Also returns the reachable candidates that turned out healed, for the caller
/// to record ([`record_healed`]).
fn blocked_by_failing(targets: &[&str], failing: &HashSet<String>) -> Result<Blocks> {
    let mut blocked: HashMap<String, Vec<String>> = HashMap::new();
    if targets.is_empty() || failing.is_empty() {
        return Ok(Blocks {
            blocked,
            healed: HashSet::new(),
        });
    }
    let reachable: HashSet<String> = drv_closure(targets)?
        .into_iter()
        .filter(|d| failing.contains(d))
        .collect();
    let FailingCheck { failing, healed } = verify_failing(&reachable)?;
    let mut culprits: Vec<(String, Vec<String>)> = failing.into_iter().collect();
    culprits.sort();
    let target_set: HashSet<&str> = targets.iter().copied().collect();
    for (culprit, outs) in culprits {
        if blocked.len() == target_set.len() {
            break;
        }
        for d in drv_dependents(&culprit)? {
            if d != culprit && target_set.contains(d.as_str()) && !blocked.contains_key(&d) {
                blocked.insert(d, outs.clone());
            }
        }
    }
    Ok(Blocks { blocked, healed })
}

/// What [`blocked_by_failing`] found, both keyed on drvpath.
struct Blocks {
    /// Each blocked target, mapped to its culprit's output paths.
    blocked: HashMap<String, Vec<String>>,
    /// Reachable candidates that verified as healed.
    healed: HashSet<String>,
}

/// Record one `DepFailed` per blocked drv, in path order so the log reads the
/// same way run to run.
fn record_dep_blocks(store: &mut Store, blocked: &HashMap<String, Vec<String>>) -> Result<()> {
    let mut drvs: Vec<&String> = blocked.keys().collect();
    drvs.sort();
    for drv in drvs {
        store.add_observation(&Observation {
            drv_path: drv.clone(),
            outcome: Outcome::DepFailed,
            blocker: blocked[drv].clone(),
        })?;
    }
    Ok(())
}

/// For each target, consult `policy` against the observation log; then build the
/// whole build set at once.
/// Build the changed set (skipping anything already known / substitutable /
/// meta-blocked). Returns whether it actually ran a build — i.e. produced stderr
/// output — so the caller only fences it with a separator when there's something
/// to fence (an all-cached set is silent).
pub fn build_targets(targets: &[Target], policy: BuildPolicy) -> Result<bool> {
    build_targets_at(&crate::paths::db_path()?, targets, policy)
}

/// The subset of `targets` whose `.drv` the build phase will actually need in
/// the store — the ones it will probe or build — decided from the observation
/// log alone (one query, no `.drv` required). Everything else is already
/// resolved from facts, so materializing it is pure waste; when this is empty (a
/// fully-cached changed set) the caller skips the instantiation eval entirely,
/// which is what keeps a warm re-run instant (DESIGN.md §5–§6).
///
/// This is the *pre-probe* build set: a drv with no fact is a probe candidate,
/// and probing (`nix derivation show`) needs the `.drv` present just as a build
/// does — and a never-observed drv already decides `Build` — so both fold into
/// one predicate here. A drv already known built / substitutable / failing
/// decides `Skip*` and is omitted. Kept in lockstep with `build_targets_at`'s
/// pass 1 by going through the same [`BuildPolicy::decide`].
pub fn drvs_to_materialize(targets: &[Target], policy: BuildPolicy) -> Result<HashSet<String>> {
    drvs_to_materialize_at(&crate::paths::db_path()?, targets, policy)
}

fn drvs_to_materialize_at(
    db: &std::path::Path,
    targets: &[Target],
    policy: BuildPolicy,
) -> Result<HashSet<String>> {
    let store = Store::open(db)?;
    let drv_refs: Vec<&str> = targets.iter().map(|t| t.drv_path.as_str()).collect();
    let obs_by_drv = store.load_observations_many(&drv_refs)?;
    // A stale dep-block re-opens its target (it will be re-attempted), so its
    // `.drv` is needed again — compute staleness the same offline way the build
    // driver does, keeping the two decisions in lockstep.
    let stale = stale_dep_blocks(&store, targets, &obs_by_drv)?;
    let mut need = HashSet::new();
    for t in targets {
        let obs = obs_by_drv
            .get(&t.drv_path)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let dep_stale = stale.get(&t.drv_path).copied().unwrap_or(false);
        let decision = policy.decide(obs, dep_stale);
        if decision == Decision::Build {
            need.insert(t.drv_path.clone());
        } else if decision == Decision::SkipFail && needs_selfheal_instantiate(obs) {
            // A direct failure that recorded no outputs can't be self-heal-checked
            // offline (DESIGN §5), so materialize its `.drv` here and let the build
            // driver resolve the outputs and re-check store validity — the
            // cache-miss half of the self-heal, folded into the one instantiate
            // pass rather than a bespoke query. A failure that *did* record its
            // outputs is checked offline and stays out of the set, which is what
            // keeps a warm run whose failures are all recorded instant.
            need.insert(t.drv_path.clone());
        }
    }
    Ok(need)
}

/// A **direct** failure with no recorded outputs: it can't be self-heal-checked
/// offline (nothing to validate against the store), so its `.drv` must be
/// materialized to resolve them (DESIGN §5). Excludes a `DepFailed` (its block
/// self-heals via [`stale_dep_blocks`]) and a direct failure that already
/// recorded its outputs (checked offline, no `.drv` needed).
fn needs_selfheal_instantiate(obs: &[Observation]) -> bool {
    let direct_failed = obs.iter().any(|o| o.outcome == Outcome::Failed);
    let has_recorded_outputs = obs
        .iter()
        .any(|o| o.outcome == Outcome::Failed && !o.blocker.is_empty());
    direct_failed && !has_recorded_outputs
}

/// Narrow [`drvs_to_materialize`]'s set to the drvs whose `.drv` is **not** already
/// a valid store path — the recipes instantiation must still write. A `.drv` that
/// survived on disk from an earlier run needs no re-materialization: `nix build
/// <drv>^*` and the narinfo probe read it in place, so instantiating it again only
/// re-pays the nixpkgs import for a file already present. This is what lets a
/// re-run of a report with still-to-build rows — an `❔` unbuilt target nix
/// couldn't reach, a never-probed drv — skip that import while **still building**
/// the target: the goal is to drop the instantiate step, not the build (which a
/// present `.drv` lets nix do directly). Since the phase re-imports nixpkgs once
/// per `(commit, system)` (DESIGN §6), a side is skipped entirely only when *all*
/// its recipes are present; one absent drv still pays that side's import, but
/// instantiation is trimmed to just the absent attrs.
///
/// Sound because a drv path is content-addressed: a valid `.drv` at path `H` *is*
/// the recipe hashing to `H`, and the store's closure invariant (a valid path's
/// references are valid) guarantees its input `.drv`s are present too, so the
/// build and probe can walk it. npb keeps no gcroots (DESIGN §4), so a `.drv` may
/// have been reclaimed by `nix-collect-garbage` since — then it is simply
/// re-materialized here, no worse than before. Only called with a non-empty `need`
/// (a fully-cached run skips instantiation from the log alone, never reaching
/// here), so the one extra `nix-store --check-validity` never burdens a warm run.
pub fn drvs_needing_instantiation(need: HashSet<String>) -> Result<HashSet<String>> {
    if need.is_empty() {
        return Ok(need);
    }
    let paths: Vec<String> = need.iter().cloned().collect();
    let absent = absent_drvs(&paths)?;
    Ok(retain_absent(need, &absent))
}

/// Which of these `.drv`s are **not** yet valid store paths — the recipes still
/// to write. One `nix-store --check-validity`, no evaluation. Besides deciding
/// what [`drvs_needing_instantiation`] hands the instantiate phase up front, this
/// is that phase's **retry** rule: an aborted `nix-eval-jobs` still wrote every
/// recipe it got to, and a written recipe is content-addressed, so re-asking the
/// store is how a retry owes only what a dead worker actually left behind rather
/// than re-evaluating the lot (DESIGN §6).
pub fn absent_drvs(paths: &[String]) -> Result<HashSet<String>> {
    // `--print-invalid` prints the invalid subset — for a `.drv`, exactly the
    // recipes still absent.
    invalid_paths(paths)
}

/// Keep only the drvs whose `.drv` is absent (present in `absent`) — the recipes
/// still needing instantiation. Split out from [`drvs_needing_instantiation`] so
/// the keep-the-*absent* polarity is unit-testable without a Nix store.
fn retain_absent(need: HashSet<String>, absent: &HashSet<String>) -> HashSet<String> {
    need.into_iter().filter(|d| absent.contains(d)).collect()
}

/// [`build_targets`] against an explicit observation DB (separable for tests).
/// Probe the substituter for every target the log knows nothing about and
/// record a `Built` observation per hit (DESIGN §7) — the fact-gathering half
/// of the decision phase.
///
/// We only probe drvs with *no fact*: a probe can only change the decision
/// there. A drv with any observation is already decided (a success — its own
/// build or a prior probe's hit — → skip; failed/blocked → skip-fail). This is
/// what keeps a re-run of an unchanged report near-instant: we don't re-probe
/// (HTTP + `nix-store`) the failures every time. Probes run concurrently
/// (`cache::in_cache_many`). Idempotent: recorded facts make the next call a
/// no-op.
fn probe_candidates(store: &Store, targets: &[Target]) -> Result<Vec<String>> {
    let drv_refs: Vec<&str> = targets.iter().map(|t| t.drv_path.as_str()).collect();
    let obs_by_drv = store.load_observations_many(&drv_refs)?;
    let has_fact = |drv: &str| obs_by_drv.get(drv).is_some_and(|obs| !obs.is_empty());
    let mut to_probe: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for t in targets {
        if !has_fact(&t.drv_path) && seen.insert(t.drv_path.clone()) {
            to_probe.push(t.drv_path.clone());
        }
    }
    Ok(to_probe)
}

/// Record one coalesced batch of probe verdicts: its hits become `Built`
/// observations in a single transaction (cache presence and a local build are
/// the same success fact, DESIGN §7); misses record nothing (re-probing is cheap
/// and cache state can change). One transaction per batch — not one autocommit
/// per hit, which is fsync-bound at ~200 rows/s (`Store::record_cache_hits`) —
/// so the probe stays network-bound; and committed batch by batch as verdicts
/// land, not once at the end, so a ^C keeps every committed batch and a restart
/// re-probes only the rest (the probe analogue of the build phase's per-outcome
/// commit, §5). The first write error is captured into `result` because the
/// probe drain is a `FnMut` that can't return one; later batches are then skipped
/// and the error surfaces after the drain.
fn record_hit_batch(store: &mut Store, batch: &[(String, bool)], result: &mut Result<()>) {
    if result.is_err() {
        return;
    }
    let hits: Vec<&str> = batch
        .iter()
        .filter(|(_, hit)| *hit)
        .map(|(drv, _)| drv.as_str())
        .collect();
    if !hits.is_empty() {
        *result = store.record_cache_hits(&hits);
    }
}

/// Gather any missing cache facts for `targets`, reporting each probed drv via
/// `progress` and recording its hits as they land. Idempotent: a fully-known set
/// probes nothing. The display-less form used by [`build_targets_at`] (facts are
/// normally already probed by the tree phase below, so this is a no-op there).
fn probe_and_record(store: &mut Store, targets: &[Target], progress: &dyn Fn(usize)) -> Result<()> {
    let to_probe = probe_candidates(store, targets)?;
    if to_probe.is_empty() {
        return Ok(());
    }
    let mut result = Ok(());
    cache::in_cache_many(&to_probe, |batch| {
        progress(batch.len());
        record_hit_batch(store, batch, &mut result);
    });
    result
}

/// A prepared narinfo probe: its (blue) tree node, the drvs to probe, and the
/// store to record hits into — from [`probe_prepare`], run by [`probe_execute`].
pub struct Probe {
    store: Store,
    to_probe: Vec<String>,
    node: std::sync::Arc<live::Node>,
}

/// Reveal the narinfo `probe` leaf (DESIGN §7) — a cross-cutting phase whose
/// count climbs over the union of drvs with no fact yet — as a blue node, with
/// its total, *before* it runs. The candidate set comes from the observation log
/// alone (no `.drv` needed), so this can appear alongside `instantiate` while
/// both are still blue; the actual HTTP HEADs ([`probe_execute`]) read each
/// drv's output paths from its `.drv`, so they run only after `instantiate` has
/// written them. A fully-known build set adds no node and returns `None` — which
/// is what keeps a re-run of an unchanged report near-instant (no HTTP).
pub fn probe_prepare(targets: &[Target], tree: &live::Tree) -> Result<Option<Probe>> {
    let store = Store::open(&crate::paths::db_path()?)?;
    let to_probe = probe_candidates(&store, targets)?;
    if to_probe.is_empty() {
        return Ok(None);
    }
    let node = tree.counter("probe", 0, to_probe.len() as i64);
    Ok(Some(Probe {
        store,
        to_probe,
        node,
    }))
}

/// Run a prepared probe: HEAD each drv's outputs on `cache.nixos.org` and record
/// the hits, driving its node (blue → yellow → green).
pub fn probe_execute(probe: Probe) -> Result<()> {
    let Probe {
        mut store,
        to_probe,
        node,
    } = probe;
    node.set_running();
    // Record each batch of hits as it lands, so a ^C keeps the hits probed so far
    // and a restart skips them (DESIGN §5, §7); the node climbs over every verdict
    // in the batch, hit or miss.
    let mut result = Ok(());
    cache::in_cache_many(&to_probe, |batch| {
        node.add_count(batch.len() as i64);
        record_hit_batch(&mut store, batch, &mut result);
    });
    result?;
    node.set_done();
    Ok(())
}

fn build_targets_at(db: &std::path::Path, targets: &[Target], policy: BuildPolicy) -> Result<bool> {
    let mut store = Store::open(db)?;

    // Gather any missing cache facts, then load every target's history in one
    // SQLite round-trip — an all-known set costs a single query, no network.
    // (The tree's probe phase normally recorded these already, so this is a
    // no-op; it stays for the test path that drives the build directly.)
    probe_and_record(&mut store, targets, &|_| {})?;
    let drv_refs: Vec<&str> = targets.iter().map(|t| t.drv_path.as_str()).collect();
    let mut obs_by_drv = store.load_observations_many(&drv_refs)?;

    // Self-heal direct failures that built out of band (§5): re-check each
    // failure's outputs against the store — from its recorded `blocker`
    // (offline) or the `.drv` `drvs_to_materialize` just instantiated for a
    // failure that had none — and a failure whose outputs are now valid becomes
    // a `Built`, so `decide()` returns `SkipOk` and the report shows a success
    // with no `--retry`. This is the direct-failure analogue of the
    // dependency-block self-heal (`stale_dep_blocks`): a later success read from
    // the store outranks an earlier recorded failure (`flaky_success_wins`). A
    // failure resolved from its `.drv` that is still invalid gets its outputs
    // recorded, so the next run re-checks it offline instead of materializing
    // again — keeping a warm run whose failures are all recorded instant (§6).
    let FailureRecheck {
        heal: healed,
        record_outputs,
    } = recheck_direct_failures(targets, &obs_by_drv)?;
    if !healed.is_empty() || !record_outputs.is_empty() {
        for drv in &healed {
            let ob = Observation {
                drv_path: drv.clone(),
                outcome: Outcome::Built,
                blocker: Vec::new(),
            };
            store.add_observation(&ob)?;
            obs_by_drv.entry(drv.clone()).or_default().push(ob);
        }
        for (drv, outs) in record_outputs {
            store.add_observation(&Observation {
                drv_path: drv,
                outcome: Outcome::Failed,
                blocker: outs,
            })?;
        }
    }

    let obs_of = |drv: &str| obs_by_drv.get(drv).map(Vec::as_slice).unwrap_or(&[]);

    // Pass 1: decide per target, purely from the (just-refreshed) log, plus the
    // one store-backed input the pure predicate can't compute — whether a
    // recorded dependency-block has gone stale (its culprit built or was
    // substituted since; `stale_dep_blocks`, offline). Skips are silent — a
    // fully-cached run must print nothing.
    let stale = stale_dep_blocks(&store, targets, &obs_by_drv)?;
    let dep_stale = |drv: &str| stale.get(drv).copied().unwrap_or(false);
    let mut to_build: Vec<usize> = Vec::new();
    for (i, t) in targets.iter().enumerate() {
        let observations = obs_of(&t.drv_path);
        let decision = policy.decide(observations, dep_stale(&t.drv_path));
        if decision == Decision::Build {
            to_build.push(i);
        }
    }

    // Pass 1b: forward-propagate *still-failing* dependencies (DESIGN.md §5). A
    // target whose build closure contains a dependency that only-fails locally
    // would just cascade to `DepFailed`, so drop it from the build set and record
    // that block now (committed immediately, so ^C-safe; the next run then skips
    // it from its own history). Two guards keep it sound and self-healing: the
    // log's failing candidates are re-verified against the store
    // (`verify_failing`), so a since-rebuilt/substituted dependency no longer
    // blocks; and the recorded `DepFailed` carries the culprit's output paths as
    // its `blocker`, so a later run can re-check the block offline and re-attempt
    // the dependent the moment the culprit heals. A candidate that verifies as
    // healed is recorded `Built` (`record_healed`), so it stops being a
    // candidate. `--retry` disables propagation.
    //
    // The candidates are loaded even under `--retry`: pass 2 consults them to
    // record a failed dependency's later success.
    let candidates = store.failing_drvs()?;
    if !policy.retry && !candidates.is_empty() && !to_build.is_empty() {
        let cand: Vec<&str> = to_build
            .iter()
            .map(|&i| targets[i].drv_path.as_str())
            .collect();
        let Blocks { blocked, healed } = blocked_by_failing(&cand, &candidates)?;
        record_healed(&mut store, &healed)?;
        if !blocked.is_empty() {
            // Keyed by drv, so aliased attrs sharing one record the block once.
            record_dep_blocks(&mut store, &blocked)?;
            to_build.retain(|&i| !blocked.contains_key(&targets[i].drv_path));
        }
    }

    // Pass 2: one nom build for the whole set, recording each drv's outcome the
    // moment its build activity stops — its outputs' validity at that instant is
    // the build's own result (see `batch_build`). Both requested targets and
    // their transitive dependencies fire the callback; a target records its
    // outcome either way, a dependency only when it *failed* (that failure fact
    // is what pass 1b propagates forward on a later run). Recording incrementally
    // is what makes ^C mid-batch safe: every fact observed so far is already
    // committed, so only in-flight and never-started builds cost anything on
    // the next run. (Nix keeps the build log itself; `nix log <drv>` gets it.)
    // Whether we run the nom build below — i.e. whether this call produces any
    // stderr output. The caller uses it to fence the build off with a separator
    // only when there's actually a build to fence (an all-cached set is silent).
    let ran = !to_build.is_empty();
    if ran {
        let drvs: Vec<&str> = to_build
            .iter()
            .map(|&i| targets[i].drv_path.as_str())
            .collect();
        // Several targets can share a drv (aliased attrs); record it once.
        let requested: HashSet<&str> = drvs.iter().copied().collect();
        let mut recorded: HashMap<String, Outcome> = HashMap::new();
        // Every drv that failed in this batch, target or dependency — the only
        // culprits the post-batch sweep may name under `--retry`.
        let mut failed_now: HashSet<String> = HashSet::new();
        // Their outputs, for the re-check after the batch.
        let mut failed_outputs: HashMap<String, Vec<String>> = HashMap::new();
        batch_build(&drvs, |drv| {
            let built = drv_built(drv)?;
            if requested.contains(drv) {
                // A requested target: record its own outcome, success or failure.
                // A direct failure records the drv's *own* output paths as its
                // `blocker` (the .drv is present here, having just been built),
                // so a later run can re-check their validity offline and
                // self-heal if it built out of band since — the direct-failure
                // analogue of a DepFailed's culprit blocker (DESIGN §5).
                let (outcome, blocker) = if built {
                    (Outcome::Built, Vec::new())
                } else {
                    (Outcome::Failed, cache::drv_outputs(drv).unwrap_or_default())
                };
                store.add_observation(&Observation {
                    drv_path: drv.to_string(),
                    outcome,
                    blocker: blocker.clone(),
                })?;
                recorded.insert(drv.to_string(), outcome);
                if !built {
                    failed_now.insert(drv.to_string());
                    failed_outputs.insert(drv.to_string(), blocker);
                }
            } else if built {
                // A transitive dependency that built. Nix's store validity
                // remembers a success, so it normally needs no row — but one
                // with a recorded failure (a `--retry`, or a flaky dependency)
                // gets its `Built`, or it would stay a candidate and falsely
                // block its dependents once its outputs are garbage-collected.
                if candidates.contains(drv) {
                    store.add_observation(&Observation {
                        drv_path: drv.to_string(),
                        outcome: Outcome::Built,
                        blocker: Vec::new(),
                    })?;
                }
            } else {
                // A transitive *dependency* that failed on its own. Record it
                // (keyed on its drvpath, like every fact) so a later run
                // propagates the failure forward — skipping any target that would
                // re-pull it (pass 1b) — and so ^C keeps it. Its own outputs
                // are recorded as the `blocker` too, so a dependency that later
                // builds out of band self-heals (`verify_failing`; DESIGN §5).
                let outputs = cache::drv_outputs(drv).unwrap_or_default();
                store.add_observation(&Observation {
                    drv_path: drv.to_string(),
                    outcome: Outcome::Failed,
                    blocker: outputs.clone(),
                })?;
                failed_now.insert(drv.to_string());
                failed_outputs.insert(drv.to_string(), outputs);
            }
            Ok(())
        })?;

        // Record a failure whose outputs are valid now as built, so this run
        // reports it and nothing below treats it as a culprit.
        for drv in landed_after_stop(&failed_outputs)? {
            store.add_observation(&Observation {
                drv_path: drv.clone(),
                outcome: Outcome::Built,
                blocker: Vec::new(),
            })?;
            failed_now.remove(&drv);
        }

        // Post-batch attribution of requested targets that got *no* build
        // activity (blocked by a failed dependency, or already valid). Only two
        // outcomes are recorded here, and both are ground truth — never an
        // inference gated on nix's ambiguous exit status (the old "Pass 3", which
        // could mis-attribute never-started drvs as failures when a batch aborted
        // with a normal error code; DESIGN §5):
        //   - outputs valid -> `Built` (another target realized it as a
        //     dependency, or it was already valid);
        //   - a still-failing dependency in its closure -> `DepFailed`, tagged
        //     with that culprit's outputs so the block self-heals next run.
        // A leftover with neither (nix never reached it, and nothing in its
        // closure is actually failing) is left unrecorded and re-attempted next
        // run — sound, since we never assert a failure we didn't observe.
        let leftover: Vec<&str> = drvs
            .iter()
            .copied()
            .filter(|d| !recorded.contains_key(*d))
            .collect::<HashSet<&str>>()
            .into_iter()
            .collect();
        if !leftover.is_empty() {
            let built_map = build_outcomes(&leftover)?;
            let mut unresolved: Vec<&str> = Vec::new();
            for &drv in &leftover {
                if built_map.get(drv).copied().unwrap_or(false) {
                    store.add_observation(&Observation {
                        drv_path: drv.to_string(),
                        outcome: Outcome::Built,
                        blocker: Vec::new(),
                    })?;
                } else {
                    unresolved.push(drv);
                }
            }
            // Pass 2 may have just added this batch's own dependency failures.
            // Under `--retry`, *only* those: the flag sets aside failures recorded
            // before this run, but one nix just watched happen is as grounded as
            // any fact — without it, a target blocked by a dependency that failed
            // in this very batch would be left unrecorded (❔) until a later
            // default run attributed it.
            let failing_now = if unresolved.is_empty() {
                HashSet::new()
            } else if policy.retry {
                failed_now
            } else {
                store.failing_drvs()?
            };
            let Blocks { blocked, healed } = blocked_by_failing(&unresolved, &failing_now)?;
            record_healed(&mut store, &healed)?;
            record_dep_blocks(&mut store, &blocked)?;
        }
    }

    Ok(ran)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    /// The `nom` child must find npb's own `nix` first, whatever the caller's
    /// PATH holds — that's the whole point of the prefix.
    #[test]
    fn nom_path_leads_with_our_nix_dir() {
        let path = nom_path(crate::NIX);
        let mut entries = std::env::split_paths(&path);
        assert_eq!(
            entries.next().expect("a first entry"),
            Path::new(crate::NIX).parent().unwrap()
        );
        // …and the caller's own PATH stays behind it, entry for entry: the
        // inherited PATH is one string of many entries, so a naive `join_paths`
        // of `[dir, PATH]` errors out and silently drops the prefix.
        let inherited = std::env::var_os("PATH").expect("cargo runs tests with a PATH");
        assert_eq!(
            entries.collect::<Vec<_>>(),
            std::env::split_paths(&inherited).collect::<Vec<_>>()
        );
    }

    /// A packaging that points `NIX_BIN` at a bare name, leaving the lookup to a
    /// PATH wrapper (nixpkgs has a reason to: `env!` is compile-time, so absolute
    /// paths mean one npb build per lix variant), must not get the empty "parent"
    /// of that name prefixed — as a PATH entry it means the cwd.
    #[test]
    fn nom_path_leaves_a_relative_nix_alone() {
        let inherited = std::env::var_os("PATH").expect("cargo runs tests with a PATH");
        assert_eq!(nom_path("nix"), inherited);
        assert_eq!(nom_path("bin/nix"), inherited);
    }

    /// A local build: one `actBuild`, whose stop finishes the drv.
    #[test]
    fn build_activities_local_build_finishes_on_its_stop() {
        let mut acts = BuildActivities::default();
        assert!(acts.start(1, "/nix/store/a.drv"));
        assert_eq!(acts.stop(1).as_deref(), Some("/nix/store/a.drv"));
        // Non-build activities (and repeated stops) were never started here.
        assert_eq!(acts.stop(1), None);
        assert_eq!(acts.stop(99), None);
    }

    /// A remote build, in the order nix 2.35 emits it (captured from an
    /// `ssh-ng://` builder with a 200 MB output): the local hook goal's
    /// `actBuild`, then the remote's forwarded one for the same drv. The
    /// forwarded one stops first — before the outputs are copied back — and
    /// must not finish the drv; only the hook activity's later stop does.
    #[test]
    fn build_activities_remote_build_finishes_on_the_last_stop() {
        let drv = "/nix/store/2g1gp0h5kyx76c4z4jfs4ix1631cx7d8-npb-race-probe-big.drv";
        let mut acts = BuildActivities::default();
        assert!(
            acts.start(280031867699207, drv),
            "the hook activity opens the drv"
        );
        assert!(
            !acts.start(280031867699217, drv),
            "the forwarded remote activity is not a second build"
        );
        assert_eq!(
            acts.stop(280031867699217),
            None,
            "the remote's stop precedes the copy-back"
        );
        assert_eq!(acts.stop(280031867699207).as_deref(), Some(drv));
    }

    /// Distinct drvs are counted independently, whatever the interleaving.
    #[test]
    fn build_activities_count_each_drv_separately() {
        let mut acts = BuildActivities::default();
        assert!(acts.start(1, "/nix/store/a.drv"));
        assert!(acts.start(2, "/nix/store/b.drv"));
        assert!(!acts.start(3, "/nix/store/a.drv"));
        assert_eq!(acts.stop(1), None);
        assert_eq!(acts.stop(2).as_deref(), Some("/nix/store/b.drv"));
        assert_eq!(acts.stop(3).as_deref(), Some("/nix/store/a.drv"));
    }

    fn target(drv: &str) -> Target {
        Target {
            drv_path: drv.into(),
        }
    }

    fn planted(drv: &str, outcome: Outcome) -> Observation {
        Observation {
            drv_path: drv.into(),
            outcome,
            blocker: Vec::new(),
        }
    }

    /// Like `planted`, but for a `DepFailed` whose culprit outputs are recorded —
    /// used to exercise the offline staleness re-check (`stale_dep_blocks`).
    fn planted_block(drv: &str, blocker: &[&str]) -> Observation {
        Observation {
            drv_path: drv.into(),
            outcome: Outcome::DepFailed,
            blocker: blocker.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// A batch of probe verdicts records only its hits (as `Built`), skips its
    /// misses, and surfaces no error — so a ^C mid-probe keeps every committed
    /// batch, and a restart no longer re-probes the hits (they drop out of
    /// `probe_candidates`).
    #[test]
    fn record_hit_batch_commits_hits_so_a_restart_skips_them() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("npb.sqlite");
        let mut s = Store::open(&db).unwrap();
        let mut result = Ok(());

        record_hit_batch(
            &mut s,
            &[
                ("/nix/store/hit.drv".to_string(), true),
                ("/nix/store/miss.drv".to_string(), false),
            ],
            &mut result,
        );
        result.unwrap();

        // The hit is a durable `Built` fact; the miss recorded nothing.
        let hit = s.load_observations("/nix/store/hit.drv").unwrap();
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].outcome, Outcome::Built);
        assert!(
            s.load_observations("/nix/store/miss.drv")
                .unwrap()
                .is_empty()
        );

        // A drv with a recorded hit is no longer a probe candidate — exactly the
        // restart-skip this fix is about; the miss still is.
        let cands = probe_candidates(
            &s,
            &[target("/nix/store/hit.drv"), target("/nix/store/miss.drv")],
        )
        .unwrap();
        assert_eq!(cands, vec!["/nix/store/miss.drv".to_string()]);
    }

    /// `drvs_to_materialize` must mirror pass 1's `Decision::Build`, from the log
    /// alone: only drvs the build phase will still probe or build get a `.drv`.
    /// This is what lets a fully-cached run skip instantiation (DESIGN §5–§6).
    #[test]
    fn drvs_to_materialize_matches_the_build_decision() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("npb.sqlite");
        {
            let mut s = Store::open(&db).unwrap();
            // Built locally, and a recorded cache hit (the same plain `Built`
            // fact, §7): decided as successes.
            s.add_observation(&planted("/nix/store/built.drv", Outcome::Built))
                .unwrap();
            s.add_observation(&planted("/nix/store/cached.drv", Outcome::Built))
                .unwrap();
            // A direct failure with NO recorded outputs: can't be self-heal-checked
            // offline, so it must be materialized to resolve them (§5).
            s.add_observation(&planted("/nix/store/failed.drv", Outcome::Failed))
                .unwrap();
            // A direct failure that DID record its outputs: re-checked offline,
            // needs no `.drv`.
            s.add_observation(&Observation {
                drv_path: "/nix/store/failed-recorded.drv".into(),
                outcome: Outcome::Failed,
                blocker: vec!["/nix/store/out-of-failed-recorded".into()],
            })
            .unwrap();
        }
        // "/nix/store/new.drv" has no fact.
        let targets = vec![
            target("/nix/store/built.drv"),
            target("/nix/store/cached.drv"),
            target("/nix/store/failed.drv"),
            target("/nix/store/failed-recorded.drv"),
            target("/nix/store/new.drv"),
        ];

        // Default policy: the never-observed drv needs a `.drv` to build, and the
        // failure with no recorded outputs needs one to self-heal-check (§5). The
        // failure that recorded its outputs is checked offline and stays out.
        let need = drvs_to_materialize_at(&db, &targets, BuildPolicy::default()).unwrap();
        assert_eq!(
            need,
            HashSet::from([
                "/nix/store/new.drv".to_string(),
                "/nix/store/failed.drv".to_string(),
            ])
        );

        // A set that's fully decided offline (successes plus a failure that
        // recorded its outputs) needs nothing — instantiation is skipped entirely.
        let cached_only = vec![
            target("/nix/store/built.drv"),
            target("/nix/store/cached.drv"),
            target("/nix/store/failed-recorded.drv"),
        ];
        assert!(
            drvs_to_materialize_at(&db, &cached_only, BuildPolicy::default())
                .unwrap()
                .is_empty()
        );

        // --retry re-opens a failed target, so it needs its `.drv` again.
        let retry = BuildPolicy { retry: true };
        assert!(
            drvs_to_materialize_at(&db, &targets, retry)
                .unwrap()
                .contains("/nix/store/failed.drv")
        );
    }

    /// `drvs_needing_instantiation` keeps the recipes still **absent** from the
    /// store and drops those already present — a present `.drv` needs no
    /// re-materialization (§6). This pins the keep-the-absent polarity (the easy
    /// bug: keeping the *valid* ones would re-instantiate exactly what's on disk).
    #[test]
    fn drvs_needing_instantiation_keeps_only_the_absent() {
        let need = HashSet::from([
            "/nix/store/present.drv".to_string(),
            "/nix/store/absent.drv".to_string(),
        ]);
        // `invalid_paths` would return the absent subset; simulate it here so the
        // filter is exercised without a Nix store.
        let absent = HashSet::from(["/nix/store/absent.drv".to_string()]);
        assert_eq!(
            retain_absent(need, &absent),
            HashSet::from(["/nix/store/absent.drv".to_string()])
        );
    }

    /// An empty set short-circuits (no `nix-store` call on a warm run, which never
    /// reaches here anyway since instantiation is skipped from the log alone, §6).
    #[test]
    fn drvs_needing_instantiation_empty_is_noop() {
        assert!(
            drvs_needing_instantiation(HashSet::new())
                .unwrap()
                .is_empty()
        );
    }

    /// Instantiate a nix expression, returning its .drv path.
    fn instantiate(expr: &str, attr: &str) -> String {
        let out = Command::new(crate::NIX_INSTANTIATE)
            .args(["--expr", expr, "-A", attr])
            .output()
            .expect("running nix-instantiate");
        assert!(
            out.status.success(),
            "nix-instantiate -A {attr} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// End-to-end against real nix (hence ignored; `cargo test -- --ignored`):
    /// build a set with a fast failure, a slow success, and a drv blocked by the
    /// failure. Asserts the attribution of all three outcomes AND the property
    /// that makes ^C safe: the failure's observation is committed to SQLite
    /// while the batch is still building, not after it finishes.
    #[test]
    #[ignore = "builds real derivations via nix; needs nix, nom, and ~10s"]
    fn records_outcomes_while_batch_still_building() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("npb-build-test-{nonce}"));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("npb.sqlite");

        // Nonce'd names so nothing is valid in the store from a previous run.
        let expr = format!(
            r#"let
                 mk = name: cmd: derivation {{
                   name = name; system = builtins.currentSystem;
                   builder = "/bin/sh"; args = ["-c" cmd];
                 }};
                 fail = mk "npb-test-fail-{nonce}" "exit 1";
                 # Spin on shell builtins (~10s): the sandbox has no `sleep`
                 # (PATH is /path-not-set), and the delay must outlast the poll
                 # below that watches for the failure's row.
                 slow = mk "npb-test-slow-{nonce}"
                   "i=0; while [ $i -lt 15000000 ]; do i=$((i+1)); done; echo ok > $out";
                 blocked = mk "npb-test-blocked-{nonce}" "cat ${{fail}} > $out";
               in {{ inherit fail slow blocked; }}"#
        );
        let fail = instantiate(&expr, "fail");
        let slow = instantiate(&expr, "slow");
        let blocked = instantiate(&expr, "blocked");

        let targets: Vec<Target> = [&fail, &slow, &blocked]
            .into_iter()
            .map(|drv| Target {
                drv_path: drv.clone(),
            })
            .collect();
        let db2 = db.clone();
        let builder =
            std::thread::spawn(move || build_targets_at(&db2, &targets, BuildPolicy::default()));

        // The failure is near-instant, the success sleeps 8s; its Failed row
        // must land while the batch (and the thread driving it) still runs.
        let mut seen_mid_batch = false;
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline && !builder.is_finished() {
            // Concurrent open can transiently fail (writer holds the lock).
            if let Ok(s) = Store::open(&db)
                && let Ok(obs) = s.load_observations(&fail)
                && obs.iter().any(|o| o.outcome == Outcome::Failed)
            {
                seen_mid_batch = !builder.is_finished();
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        assert!(
            seen_mid_batch,
            "failure was not recorded while the batch was still building"
        );

        builder.join().unwrap().unwrap();

        // Every outcome is recovered from the observation log — the same ground
        // truth the production path renders from. Each drv is observed exactly
        // once: the failure and the slow success from their own build activity,
        // the blocked drv from the post-batch output-validity sweep.
        let s = Store::open(&db).unwrap();
        let obs_of = |drv: &str| {
            let obs = s.load_observations(drv).unwrap();
            assert_eq!(obs.len(), 1, "exactly one local observation per drv");
            obs.into_iter().next().unwrap()
        };
        assert_eq!(obs_of(&fail).outcome, Outcome::Failed);
        assert_eq!(obs_of(&slow).outcome, Outcome::Built);
        assert_eq!(obs_of(&blocked).outcome, Outcome::DepFailed);

        let _ = fs::remove_dir_all(&dir);
    }

    /// A dependency that fails is recorded even though it was never a requested
    /// target, and its dependent is swept to `DepFailed` — the raw material pass
    /// 1b later propagates forward (DESIGN.md §5).
    #[test]
    #[ignore = "builds real derivations via nix; needs nix, nom"]
    fn dependency_failure_is_recorded() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("npb-depfail-test-{nonce}"));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("npb.sqlite");

        // `top` depends on `dep`, which fails. Only `top` is a requested target.
        let expr = format!(
            r#"let
                 mk = name: args: derivation ({{
                   name = name; system = builtins.currentSystem;
                   builder = "/bin/sh";
                 }} // args);
                 dep = mk "npb-dep-fail-{nonce}" {{ args = ["-c" "exit 1"]; }};
                 top = mk "npb-top-{nonce}" {{ args = ["-c" "cat ${{dep}} > $out"]; }};
               in {{ inherit dep top; }}"#
        );
        let dep = instantiate(&expr, "dep");
        let top = instantiate(&expr, "top");

        let targets = [Target {
            drv_path: top.clone(),
        }];
        build_targets_at(&db, &targets, BuildPolicy::default()).unwrap();

        let s = Store::open(&db).unwrap();
        // The dependency's failure is recorded even though it was never a target
        // — keyed on its own drvpath, from the incremental (dep-branch) record.
        let dep_obs = s.load_observations(&dep).unwrap();
        assert_eq!(dep_obs.len(), 1, "the failing dependency is recorded once");
        assert_eq!(dep_obs[0].outcome, Outcome::Failed);
        // The requested target is blocked by that dependency.
        let top_obs = s.load_observations(&top).unwrap();
        assert_eq!(top_obs.len(), 1);
        assert_eq!(top_obs[0].outcome, Outcome::DepFailed);

        let _ = fs::remove_dir_all(&dir);
    }

    /// The ^C-recovery path (DESIGN.md §5): with a dependency's failure already
    /// on record (as an interrupted run would have left it) but the dependent
    /// *un*recorded (its post-batch sweep was skipped by the ^C), a re-run skips
    /// the dependent from its closure — recording it `DepFailed` — and never
    /// re-attempts the failing dependency.
    #[test]
    #[ignore = "instantiates real derivations via nix; needs nix"]
    fn known_dependency_failure_skips_dependent_without_rebuilding() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("npb-propagate-test-{nonce}"));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("npb.sqlite");

        let expr = format!(
            r#"let
                 mk = name: args: derivation ({{
                   name = name; system = builtins.currentSystem;
                   builder = "/bin/sh";
                 }} // args);
                 dep = mk "npb-pdep-fail-{nonce}" {{ args = ["-c" "exit 1"]; }};
                 top = mk "npb-ptop-{nonce}" {{ args = ["-c" "cat ${{dep}} > $out"]; }};
               in {{ inherit dep top; }}"#
        );
        let dep = instantiate(&expr, "dep");
        let top = instantiate(&expr, "top");

        // Simulate the state a ^C leaves: the dependency's failure is recorded,
        // but the dependent has no observation at all.
        {
            let mut s = Store::open(&db).unwrap();
            s.add_observation(&Observation {
                drv_path: dep.clone(),
                outcome: Outcome::Failed,
                blocker: Vec::new(),
            })
            .unwrap();
        }

        let targets = [Target {
            drv_path: top.clone(),
        }];
        build_targets_at(&db, &targets, BuildPolicy::default()).unwrap();

        let s = Store::open(&db).unwrap();
        // The dependent was skipped without building and recorded blocked, tagged
        // with the culprit dependency's outputs (the self-healing `blocker`).
        let top_obs = s.load_observations(&top).unwrap();
        assert_eq!(top_obs.len(), 1);
        assert_eq!(top_obs[0].outcome, Outcome::DepFailed);
        assert!(
            !top_obs[0].blocker.is_empty(),
            "a propagated block records its culprit's outputs"
        );
        // The failing dependency was NOT re-attempted: still exactly the one
        // planted observation (a rebuild would have appended a second).
        assert_eq!(
            s.load_observations(&dep).unwrap().len(),
            1,
            "the known-failing dependency must not be rebuilt"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// A failed validity query is an error, never "nothing invalid" — which every
    /// caller would read as "all built". `--print-invalid` exits 0 for absent
    /// paths, so only a real failure (here a malformed path) is non-zero.
    #[test]
    #[ignore = "queries the real store via nix-store; needs nix"]
    fn invalid_paths_fails_rather_than_reading_an_error_as_valid() {
        let absent =
            "/nix/store/00000000000000000000000000000000-npb-invalid-paths-absent".to_string();
        assert_eq!(
            invalid_paths(std::slice::from_ref(&absent)).unwrap(),
            HashSet::from([absent.clone()]),
            "an absent path is reported invalid, with no error"
        );
        assert!(
            invalid_paths(&[absent, "/nix/store/not-a-store-path".to_string()]).is_err(),
            "a failed query must be an error"
        );
    }

    /// The direct-failure analogue of the dependency self-heal (DESIGN.md §5): a
    /// `Failed` records the drv's own outputs, and if they are valid in the store
    /// on a later run — the drv built out of band — the sticky failure is stale
    /// and heals. Uses `nix-store --add` for a guaranteed-valid path (cheap, no
    /// build); a bogus path stands in for a still-missing output.
    #[test]
    #[ignore = "queries the real store via nix-store; needs nix"]
    fn direct_failure_self_heals_when_own_outputs_are_valid() {
        let valid = String::from_utf8(
            Command::new(crate::NIX_STORE)
                .args(["--add", "/etc/hostname"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        let invalid =
            "/nix/store/00000000000000000000000000000000-npb-self-heal-absent".to_string();

        let failed = |drv: &str, blocker: Vec<String>| Observation {
            drv_path: drv.into(),
            outcome: Outcome::Failed,
            blocker,
        };
        let mut obs: HashMap<String, Vec<Observation>> = HashMap::new();
        // Failed, own outputs now valid -> heals.
        obs.insert("/a.drv".into(), vec![failed("/a.drv", vec![valid.clone()])]);
        // Failed, own outputs still missing -> stays sticky.
        obs.insert(
            "/b.drv".into(),
            vec![failed("/b.drv", vec![invalid.clone()])],
        );
        // Failed with no recorded outputs -> can't re-check, stays sticky.
        obs.insert("/c.drv".into(), vec![failed("/c.drv", vec![])]);
        // A recorded success already decides it -> not re-derived from the store.
        obs.insert(
            "/d.drv".into(),
            vec![
                failed("/d.drv", vec![valid.clone()]),
                planted("/d.drv", Outcome::Built),
            ],
        );

        let targets: Vec<Target> = ["/a.drv", "/b.drv", "/c.drv", "/d.drv"]
            .iter()
            .map(|d| target(d))
            .collect();
        let FailureRecheck {
            heal,
            record_outputs,
        } = recheck_direct_failures(&targets, &obs).unwrap();

        assert!(heal.contains("/a.drv"), "valid own outputs must heal");
        assert!(!heal.contains("/b.drv"), "missing outputs stay sticky");
        assert!(!heal.contains("/c.drv"), "no recorded outputs -> no heal");
        assert!(
            !heal.contains("/d.drv"),
            "a recorded Built already decides it"
        );
        // `/b` was resolved from the log (recorded blocker), so a still-invalid
        // check doesn't re-record it; only outputs freshly resolved from a `.drv`
        // are backfilled, and none here came from a `.drv`.
        assert!(
            record_outputs.is_empty(),
            "already-recorded failures aren't re-recorded"
        );
    }

    /// Only a failed drv whose outputs are all valid counts as landed.
    #[test]
    #[ignore = "queries the real store via nix-store; needs nix"]
    fn stop_time_failure_with_outputs_landed_since_counts_as_built() {
        let valid = String::from_utf8(
            Command::new(crate::NIX_STORE)
                .args(["--add", "/etc/hostname"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        let invalid = "/nix/store/00000000000000000000000000000000-npb-landed-absent".to_string();

        let failed: HashMap<String, Vec<String>> = [
            // Outputs arrived after the stop event -> built.
            ("/landed.drv".to_string(), vec![valid.clone()]),
            // Outputs still missing -> a real failure.
            ("/missing.drv".to_string(), vec![invalid.clone()]),
            // Only some outputs valid -> still a failure.
            ("/partial.drv".to_string(), vec![valid.clone(), invalid]),
            // No known outputs -> nothing to re-check, still a failure.
            ("/unknown.drv".to_string(), vec![]),
        ]
        .into_iter()
        .collect();

        let landed = landed_after_stop(&failed).unwrap();

        assert_eq!(landed, HashSet::from(["/landed.drv".to_string()]));
    }

    /// The self-healing path (DESIGN.md §5): a dependent recorded `DepFailed`,
    /// whose culprit dependency has since built, is re-attempted on the next run
    /// *without* `--retry` — because the block's recorded `blocker` outputs are
    /// now valid in the store, so `stale_dep_blocks` reports it stale. The
    /// dependent then builds and its success outranks the stale block.
    #[test]
    #[ignore = "builds real derivations via nix; needs nix, nom"]
    fn stale_dependency_block_reattempts_dependent() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("npb-heal-test-{nonce}"));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("npb.sqlite");

        // `dep` *succeeds* here (a flaky dependency that has since been fixed);
        // `top` depends on it. Only `top` is a requested target.
        let expr = format!(
            r#"let
                 mk = name: args: derivation ({{
                   name = name; system = builtins.currentSystem;
                   builder = "/bin/sh";
                 }} // args);
                 dep = mk "npb-heal-dep-{nonce}" {{ args = ["-c" "echo ok > $out"]; }};
                 # `: ${{dep}}` references dep (making it a build input) without
                 # any external command — the sandbox PATH is empty, so `cat` &c.
                 # aren't available; only shell builtins (`:`, `echo`, `>`) are.
                 top = mk "npb-heal-top-{nonce}" {{ args = ["-c" ": ${{dep}}; echo ok > $out"]; }};
               in {{ inherit dep top; }}"#
        );
        let dep = instantiate(&expr, "dep");
        let top = instantiate(&expr, "top");
        let dep_outs = cache::drv_outputs(&dep).unwrap();

        // Realize `dep` so its outputs are valid in the store — the culprit has
        // healed. (Build it directly; it isn't a requested target of this run.)
        let ok = Command::new(crate::NIX)
            .args(["build", "--no-link", &format!("{dep}^*")])
            .args(["--extra-experimental-features", "nix-command"])
            .status()
            .expect("building the dependency");
        assert!(ok.success(), "the healed dependency should build");

        // Plant the state a prior run left: `dep` failed once, and `top` was
        // blocked by it — tagged with `dep`'s (now-valid) outputs.
        {
            let mut s = Store::open(&db).unwrap();
            s.add_observation(&planted(&dep, Outcome::Failed)).unwrap();
            let blocker: Vec<&str> = dep_outs.iter().map(String::as_str).collect();
            s.add_observation(&planted_block(&top, &blocker)).unwrap();
        }

        let targets = [Target {
            drv_path: top.clone(),
        }];
        // Default policy — no --retry. The stale block alone must re-open `top`.
        build_targets_at(&db, &targets, BuildPolicy::default()).unwrap();

        let s = Store::open(&db).unwrap();
        let top_obs = s.load_observations(&top).unwrap();
        assert!(
            top_obs.iter().any(|o| o.outcome == Outcome::Built),
            "a stale dep-block must re-attempt the dependent, which then builds: {top_obs:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// The self-heal must re-open a whole blocked chain in ONE run, not one level
    /// per run. `dep` failed (and has since built); `mid` and `top` were both
    /// blocked by it, and `top` depends on `mid`. Both blocks are stale, so both
    /// are re-attempted — and `mid`'s own `DepFailed`-only history must not make
    /// it a culprit for `top`: unbuilt, its outputs are invalid, so
    /// `verify_failing` would "verify" it, and pass 1b would drop `top` from the
    /// very batch that builds `mid`, re-blocking it until the next run.
    #[test]
    #[ignore = "builds real derivations via nix; needs nix, nom"]
    fn stale_dependency_blocks_reopen_a_chain_in_one_run() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("npb-chain-test-{nonce}"));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("npb.sqlite");

        let expr = format!(
            r#"let
                 mk = name: args: derivation ({{
                   name = name; system = builtins.currentSystem;
                   builder = "/bin/sh";
                 }} // args);
                 dep = mk "npb-chain-dep-{nonce}" {{ args = ["-c" "echo ok > $out"]; }};
                 mid = mk "npb-chain-mid-{nonce}" {{ args = ["-c" ": ${{dep}}; echo ok > $out"]; }};
                 top = mk "npb-chain-top-{nonce}" {{ args = ["-c" ": ${{mid}}; echo ok > $out"]; }};
               in {{ inherit dep mid top; }}"#
        );
        let dep = instantiate(&expr, "dep");
        let mid = instantiate(&expr, "mid");
        let top = instantiate(&expr, "top");
        let dep_outs = cache::drv_outputs(&dep).unwrap();

        // The culprit has healed: realize `dep` so its outputs are valid.
        let ok = Command::new(crate::NIX)
            .args(["build", "--no-link", &format!("{dep}^*")])
            .args(["--extra-experimental-features", "nix-command"])
            .status()
            .expect("building the dependency");
        assert!(ok.success(), "the healed dependency should build");

        // Plant what a prior run left: `dep` failed, and blocked both targets.
        {
            let mut s = Store::open(&db).unwrap();
            s.add_observation(&planted(&dep, Outcome::Failed)).unwrap();
            let blocker: Vec<&str> = dep_outs.iter().map(String::as_str).collect();
            s.add_observation(&planted_block(&mid, &blocker)).unwrap();
            s.add_observation(&planted_block(&top, &blocker)).unwrap();
        }

        let targets = [&mid, &top].map(|d| Target {
            drv_path: d.clone(),
        });
        build_targets_at(&db, &targets, BuildPolicy::default()).unwrap();

        let s = Store::open(&db).unwrap();
        for drv in [&mid, &top] {
            let obs = s.load_observations(drv).unwrap();
            assert!(
                obs.iter().any(|o| o.outcome == Outcome::Built),
                "both stale blocks must re-open and build in one run: {drv} {obs:?}"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// A failed dependency that has since healed must be recorded `Built`, or it
    /// stays a failure candidate forever: once its outputs are garbage-collected
    /// it "verifies" as failing again and falsely blocks every dependent. Here
    /// `dep` has a recorded failure but valid outputs; reviewing `top` heals it.
    /// Then `dep`'s output is deleted (a GC) and a fresh dependent `top2` must
    /// still build — nix rebuilds `dep` — rather than be skipped as `DepFailed`.
    #[test]
    #[ignore = "builds and deletes real derivations via nix; needs nix, nom"]
    fn healed_dependency_failure_does_not_reblock_after_gc() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("npb-regc-test-{nonce}"));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("npb.sqlite");

        let expr = format!(
            r#"let
                 mk = name: args: derivation ({{
                   name = name; system = builtins.currentSystem;
                   builder = "/bin/sh";
                 }} // args);
                 dep = mk "npb-regc-dep-{nonce}" {{ args = ["-c" "echo ok > $out"]; }};
                 top = mk "npb-regc-top-{nonce}" {{ args = ["-c" ": ${{dep}}; echo ok > $out"]; }};
                 top2 = mk "npb-regc-top2-{nonce}" {{ args = ["-c" ": ${{dep}}; echo ok2 > $out"]; }};
               in {{ inherit dep top top2; }}"#
        );
        let dep = instantiate(&expr, "dep");
        let top = instantiate(&expr, "top");
        let top2 = instantiate(&expr, "top2");
        let dep_outs = cache::drv_outputs(&dep).unwrap();

        // `dep` failed once (a flaky dependency), and has since built.
        {
            let mut s = Store::open(&db).unwrap();
            s.add_observation(&Observation {
                drv_path: dep.clone(),
                outcome: Outcome::Failed,
                blocker: dep_outs.clone(),
            })
            .unwrap();
        }
        let ok = Command::new(crate::NIX)
            .args(["build", "--no-link", &format!("{dep}^*")])
            .args(["--extra-experimental-features", "nix-command"])
            .status()
            .expect("building the dependency");
        assert!(ok.success(), "the healed dependency should build");

        build_targets_at(&db, &[target(&top)], BuildPolicy::default()).unwrap();
        {
            let s = Store::open(&db).unwrap();
            assert!(
                s.load_observations(&dep)
                    .unwrap()
                    .iter()
                    .any(|o| o.outcome == Outcome::Built),
                "a verified-healed dependency is recorded Built"
            );
        }

        // Garbage-collect `dep`'s output; a new dependent must not be blocked.
        let deleted = Command::new(crate::NIX_STORE)
            .arg("--delete")
            .args(&dep_outs)
            .status()
            .expect("deleting the dependency's output");
        assert!(
            deleted.success(),
            "the dependency's output should be deletable"
        );

        build_targets_at(&db, &[target(&top2)], BuildPolicy::default()).unwrap();
        let s = Store::open(&db).unwrap();
        let obs = s.load_observations(&top2).unwrap();
        assert!(
            obs.iter().any(|o| o.outcome == Outcome::Built),
            "a GC'd healed dependency must not re-block its dependents: {obs:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// A dependency with a recorded failure that builds in the batch — here under
    /// `--retry` — gets its success recorded too, so it stops being a candidate.
    #[test]
    #[ignore = "builds real derivations via nix; needs nix, nom"]
    fn dependency_success_after_failure_is_recorded() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("npb-depok-test-{nonce}"));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("npb.sqlite");

        let expr = format!(
            r#"let
                 mk = name: args: derivation ({{
                   name = name; system = builtins.currentSystem;
                   builder = "/bin/sh";
                 }} // args);
                 dep = mk "npb-depok-dep-{nonce}" {{ args = ["-c" "echo ok > $out"]; }};
                 top = mk "npb-depok-top-{nonce}" {{ args = ["-c" ": ${{dep}}; echo ok > $out"]; }};
               in {{ inherit dep top; }}"#
        );
        let dep = instantiate(&expr, "dep");
        let top = instantiate(&expr, "top");
        {
            let mut s = Store::open(&db).unwrap();
            s.add_observation(&planted(&dep, Outcome::Failed)).unwrap();
        }

        build_targets_at(&db, &[target(&top)], BuildPolicy { retry: true }).unwrap();

        let s = Store::open(&db).unwrap();
        let obs = s.load_observations(&dep).unwrap();
        assert_eq!(
            obs.last().map(|o| o.outcome),
            Some(Outcome::Built),
            "the dependency's success after a recorded failure is recorded: {obs:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// A flaky dependency that built once and fails again is a culprit again: its
    /// *latest* direct outcome decides. Otherwise its dependent has no culprit to
    /// name — left unrecorded (❔) and re-attempted, rebuilding the dependency,
    /// every run — instead of `DepFailed` (🚫).
    #[test]
    #[ignore = "builds real derivations via nix; needs nix, nom"]
    fn dependency_failing_again_after_a_success_blocks_its_dependent() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("npb-refail-test-{nonce}"));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("npb.sqlite");

        let expr = format!(
            r#"let
                 mk = name: args: derivation ({{
                   name = name; system = builtins.currentSystem;
                   builder = "/bin/sh";
                 }} // args);
                 dep = mk "npb-refail-dep-{nonce}" {{ args = ["-c" "exit 1"]; }};
                 top = mk "npb-refail-top-{nonce}" {{ args = ["-c" ": ${{dep}}; echo ok > $out"]; }};
               in {{ inherit dep top; }}"#
        );
        let dep = instantiate(&expr, "dep");
        let top = instantiate(&expr, "top");
        // `dep` failed once and then built (its output since garbage-collected).
        {
            let mut s = Store::open(&db).unwrap();
            s.add_observation(&planted(&dep, Outcome::Failed)).unwrap();
            s.add_observation(&planted(&dep, Outcome::Built)).unwrap();
        }

        // Now it fails again, as a dependency of `top`.
        build_targets_at(&db, &[target(&top)], BuildPolicy::default()).unwrap();

        let s = Store::open(&db).unwrap();
        let dep_outs = cache::drv_outputs(&dep).unwrap();
        let top_obs = s.load_observations(&top).unwrap();
        assert_eq!(
            top_obs.iter().map(|o| o.outcome).collect::<Vec<_>>(),
            vec![Outcome::DepFailed],
            "the re-failed dependency must block its dependent: {top_obs:?}"
        );
        assert_eq!(top_obs[0].blocker, dep_outs, "blocked by `dep`");

        let _ = fs::remove_dir_all(&dir);
    }

    /// A dep-block must not outlive its culprit's recovery just because the
    /// culprit's outputs were garbage-collected since. `dep` failed (blocking
    /// `top`), later built — its `Built` is on record — and was then GC'd: its
    /// outputs are invalid, so the store alone can't show the block is stale, but
    /// the log can. `top` is re-attempted, and nix rebuilds `dep` for it.
    #[test]
    #[ignore = "builds real derivations via nix; needs nix, nom"]
    fn dep_block_lifts_when_its_culprit_healed_even_after_gc() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("npb-blockgc-test-{nonce}"));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("npb.sqlite");

        let expr = format!(
            r#"let
                 mk = name: args: derivation ({{
                   name = name; system = builtins.currentSystem;
                   builder = "/bin/sh";
                 }} // args);
                 dep = mk "npb-blockgc-dep-{nonce}" {{ args = ["-c" "echo ok > $out"]; }};
                 top = mk "npb-blockgc-top-{nonce}" {{ args = ["-c" ": ${{dep}}; echo ok > $out"]; }};
               in {{ inherit dep top; }}"#
        );
        let dep = instantiate(&expr, "dep");
        let top = instantiate(&expr, "top");
        let dep_outs = cache::drv_outputs(&dep).unwrap();
        // Never built here, so `dep`'s outputs are invalid — as after a GC.
        {
            let mut s = Store::open(&db).unwrap();
            s.add_observation(&Observation {
                drv_path: dep.clone(),
                outcome: Outcome::Failed,
                blocker: dep_outs.clone(),
            })
            .unwrap();
            let blocker: Vec<&str> = dep_outs.iter().map(String::as_str).collect();
            s.add_observation(&planted_block(&top, &blocker)).unwrap();
            s.add_observation(&planted(&dep, Outcome::Built)).unwrap();
        }

        build_targets_at(&db, &[target(&top)], BuildPolicy::default()).unwrap();

        let obs = Store::open(&db).unwrap().load_observations(&top).unwrap();
        assert!(
            obs.iter().any(|o| o.outcome == Outcome::Built),
            "a block whose culprit healed must lift, even after a GC: {obs:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// `--retry` sets aside failures recorded *before* the run, not ones that
    /// happen in it: a target blocked by a dependency that fails in the same
    /// `--retry` batch is attributed `DepFailed` (🚫), not left unrecorded (❔).
    #[test]
    #[ignore = "builds real derivations via nix; needs nix, nom"]
    fn retry_attributes_blocks_from_this_batchs_failures() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("npb-retryblock-test-{nonce}"));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("npb.sqlite");

        let expr = format!(
            r#"let
                 mk = name: args: derivation ({{
                   name = name; system = builtins.currentSystem;
                   builder = "/bin/sh";
                 }} // args);
                 dep = mk "npb-retryblock-dep-{nonce}" {{ args = ["-c" "exit 1"]; }};
                 top = mk "npb-retryblock-top-{nonce}" {{ args = ["-c" ": ${{dep}}; echo ok > $out"]; }};
               in {{ inherit dep top; }}"#
        );
        let dep = instantiate(&expr, "dep");
        let top = instantiate(&expr, "top");

        build_targets_at(&db, &[target(&top)], BuildPolicy { retry: true }).unwrap();

        let s = Store::open(&db).unwrap();
        let top_obs = s.load_observations(&top).unwrap();
        assert_eq!(
            top_obs.iter().map(|o| o.outcome).collect::<Vec<_>>(),
            vec![Outcome::DepFailed],
            "a dependency failing in a --retry batch blocks its dependent: {top_obs:?}"
        );
        assert_eq!(top_obs[0].blocker, cache::drv_outputs(&dep).unwrap());

        let _ = fs::remove_dir_all(&dir);
    }
}
