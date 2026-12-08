# npb design

## 1. Purpose and scope

`npb` supports a **durable, iterative** nixpkgs workflow on a fixed set of
long-lived build machines with plenty of disk. It exists to make these cheap:

- evaluate a revision → the set of `attr → derivation` on each platform;
- diff two revisions to a set of changed attrs;
- learn whether a derivation is already substitutable from `cache.nixos.org`;
- build derivations locally, remembering the outcome (Nix keeps the log itself);
- render human-readable Markdown reports from all of the above;

…while **never repeating expensive work whose answer is already known**, and
while making it ergonomic to _deliberately_ ignore the cache (build locally
instead of substituting; rebuild a success you suspect is flaky; skip a failure
you expect to just repeat).

### What `npb` is not

- A `nixpkgs-review` **alternative**, not a clone. It does the same core job —
  evaluate a PR's `base → head`, build the changed set, render a delta report —
  and on the pre-build eval path it is competitive-to-faster (measured across
  62/31/16 GiB machines; §6). What distinguishes it is _what it keeps_: the
  durable, `drvpath`-keyed fact store (§2–§5) that makes an _iterative_ loop of
  related reviews cheap — never repeating work whose answer it already knows —
  where nixpkgs-review is one-shot and throws the workspace away.
- Not a re-implementation of Nix's primitives. Evaluation goes through
  `nix-eval-jobs`; building goes through `nix build` + the existing remote
  builders. `npb` owns the **memory** and the **orchestration**, not the plumbing.

### No breaking changes, and still no migration code

`npb` is public, with users beyond its author. We are **committed to the
formats and interfaces we have already chosen.** Two constraints now hold at
once, and it is their _combination_ that dictates the discipline:

- We can no longer just change a format when it's convenient. `~/.cache/nix-npb`
  (the SQLite schema, the eval-file format) lives on other people's machines,
  holding history re-derivable only at the cost of re-running every build and
  probe behind it, and a current `npb` must read a store an older `npb` wrote.
- **And we still write no migration code** — no SQLite schema upgrades or `ALTER
  TABLE`/purge steps for data an older version wrote, no readers or fallbacks
  for previous file formats, no "this column may linger on old databases"
  tolerance. That rule has not relaxed; what's gone is the escape hatch that
  paired with it (changing the format in place, then hand-migrating the single
  local store).

With neither "just change it" nor "migrate it" available, the only move left is
**restraint**: don't make a format change that would need a migration. Evolve a
stored format only in ways an old and new `npb` both tolerate — a purely
additive column or file — or leave it alone; never delete or invalidate the
store to sidestep the problem. The CLI (flags, subcommands) and the report
format are interfaces people script against and share: keep them stable and grow
them additively, never breaking an existing flag, subcommand, or output shape.

When a feature is removed, still remove **all** of its dead code in the same
change — enum variants, struct fields, table columns, parsing, tests, doc
references — but a removal that changes a stored format or a user-facing
interface is itself a breaking change, and is held to the rule above.

**One sanctioned exception: the eval-cache format version.** The re-derivable
_eval cache_ — the eval files and the eval-derived DB tables (`eval_key`,
`test_pkg`, `test_drv`) — is versioned out of band by a `format-version` marker
at the cache root (`src/cacheversion.rs`). When a change to that format can't be
made additively — e.g. the 2026-07 switch to profile-qualified eval keys
(`<token>/<system>`), which also dropped the eval-file meta bit and the
`transitive_block` table (§6) — the version is bumped and the old eval cache is
wiped once, after a Y/n prompt, on the next run. This is deliberately _not_ a
general escape hatch: the **observation log stays sacrosanct** — drvpath-keyed
and format-stable, it (and the `patch_tree` cache) is never touched by a bump,
and it remains the one thing whose loss the no-migration rule exists to prevent.
The move is still restraint everywhere else; the marker only sanctions
discarding the cheap, re-derivable evaluations, never the expensive history.

(Design _rationale_ for dropped approaches — e.g. why Hydra isn't consulted,
§7 — is worth keeping in this document. Code paths for them are not.)

## 2. The one load-bearing decision: key facts on `drvpath`

A **derivation path** (`/nix/store/<hash>-name.drv`) is the identity of a build
_recipe_ — a hash of its inputs. An **output path** (`/nix/store/<hash>-name`) is
the identity of a produced _artifact_. They differ, and the difference dictates
the schema:

- A **failed** build has no output but always has a drvpath. Keying on drvpath
  lets us remember failures; keying on output path can only remember successes
  (that's all a binary cache stores).
- The same drvpath recurring in two different commits/PRs is automatically **one**
  cache entry — cross-review sharing falls out for free.
- Output paths are many-to-one with drvs for fixed-output/CA derivations (one
  source path, countless fetch drvs), so they're a poor primary key anyway.

Therefore: **build facts are keyed on `drvpath`.** Output paths are used only
where they are the right key (narinfo / substituter presence).

## 3. Two kinds of facts

There are only two, and collapsing everything else into the second is a
deliberate simplification (it dropped out of the design discussion):

| fact                                    | key                                    | discipline                                 | storage               |
| --------------------------------------- | -------------------------------------- | ------------------------------------------ | --------------------- |
| **eval** — attr→drv map                 | `(tree, system, config)`               | **pure** → cache forever, never invalidate | one flat file per key |
| **observation** — one build/probe event | `drvpath` (or output path for `Cache`) | **append-only log** — never overwrite      | SQLite                |

An eval at a fixed `(tree, system, config)` is deterministic, so its result is
valid forever. The key is the git **tree** (the source content), not the commit
that carries it — the evaluation can't observe a commit's parents, author,
message, or timestamps (`fetchGit`'s checkout has no `.git`, and npb forwards
only the path into `import`), so two commits with one tree share an eval (§6). Everything else is an **observation**: a single event — an outcome we
watched a local build produce, or narinfo presence on a substituter, recorded
as the same plain `Built` fact (§7; a success is a success, wherever the bits
came from). We append and never discard, which is what
makes flakiness representable (multiple observations of one drv with differing
outcomes); rows carry no timestamp — the log is append-only, so insertion
order _is_ the history.

**A cache probe is an observation too** — "is output H in the cache right now"
is just something we observed, recorded so a later run needn't
re-probe. There is no eviction and no TTL, which keeps full history (a drv that
went green → red → green is visible) under one log.

> **History:** `npb` once also consulted Hydra (a `HydraJob` source + an `npb
hydra` command). That was dropped: the public Hydra API has no reverse
> drvpath→build lookup, so its forward-job answers _drift_ (a different drv than
> ours) and are unreliable to key facts on. `npb` now consults only
> `cache.nixos.org` (drv-precise) and local builds (ground truth).

## 4. Storage

Everything `npb` stores is re-derivable, so it lives under
`dirs::cache_dir()/nix-npb` (i.e. `~/.cache/nix-npb`), like `npc`. The records are
all cache: losing them costs re-evaluation / re-building, not correctness. `npb`
keeps **no gcroots** — a built output may be GC'd, but the _observation_ that it
built survives, and that's the fact we actually need; if the output is wanted
again, Nix rebuilds or substitutes it.

**npb requires Nix ≥2.35, and this is load-bearing for the disk story.** 2.35
copies sources to the store lazily: since `build_expr`'s `fetchGit` tree (§6) is
only ever _read_ — imported and walked, never forced to a store path — Nix hashes
it in place instead of materializing a ~400 MB `/nix/store/…-source` object per
reviewed tree, which older Nix wrote eagerly (and which npb, keeping no gcroots,
left for `nix-collect-garbage` to reclaim). Both eval binaries must be 2.35 for
this to hold — `nix-instantiate` enumerates the attr names and `nix-eval-jobs`
evaluates the shards, and either one forcing the tree would copy it. nixpkgs'
default `nix` is still the 2.34 series, so the flake can't use it; instead it
takes Nix _from_ `nix-eval-jobs` (`nix-eval-jobs.nix`, the `passthru` nixpkgs
provides for exactly this), which makes "same series" structural rather than two
version pins that have to be kept in step by hand.

The two fact kinds have opposite access patterns, so they get different backends.

**Evals → one flat file per `(tree, system)`** under `<system>/`, sorted
`attr\tdrv` lines (empty drv = no derivation; a third field `!` marks the few
attrs npb skips — meta broken/unsupported/insecure; `src/eval.rs`). The drv is stored
stripped of its constant `/nix/store/…​.drv` prefix/suffix, and the whole file is
zstd-compressed (default level) — together ~3× smaller (~11 MB → ~3.4 MB). An eval is bulk,
write-once, read-as-a-whole data whose _only_ use is to be diffed against another
eval, so a file beats SQLite on every axis that matters here:

- **smaller** — ~3.4 MB compressed (vs ~11 MB raw, ~22 MB in SQLite: no per-row
  overhead, no `(run_id, attr)` index duplicating the data);
- **faster to diff** — both files are sorted by attr, so the changed set is a
  linear two-pointer merge over two line streams, each decompressed on its own
  thread (~12 ms, never materializing a whole file) rather than ~114k
  primary-key point-lookups (~94 ms). The cross-cutting SQL queries that would
  have justified a table never materialised (we only ever diff);
- **evictable** — `npb --clean <SIZE|DATE|DURATION>` (`src/clean.rs`) deletes
  whole eval files least-recently-used-first until the corpus fits a byte budget
  (`4GiB`), or drops everything older than a date (`2026-07-15`) or unused for a
  duration (`2mo`); no `VACUUM` of a monolith. It's a destructive maintenance
  action, so it first prints how much it would remove (file count + bytes, not
  the individual files — there may be very many) and waits for a `y` on stdin,
  deleting nothing without it (a closed stdin reads as _no_). "Least-recently-_used_" is the
  file's mtime, which a cache **hit** re-stamps (`evalfile::touch_eval`, called
  from `eval::eval_pairs`) — a read alone wouldn't, so a shared base eval reused
  across many reviews would otherwise look as old as its first write. Evicting an
  eval also purges that key's `tests` rows (below, §6), keyed on the same
  profile-qualified `(tree, system)`, so they stay in lockstep. (The "millions of
  tiny files" failure mode is about a file _per attr_; one file per _eval_ is
  ~two files per review.)

Writes are atomic — a uniquely-named temp file in the same directory (rename is
only atomic within one filesystem), then `rename` into place — so a crash can't
leave a truncated file that would poison the cache, and concurrent writers of
the same eval can't collide.

**Observations → SQLite** (`npb.sqlite`), where the append-only log actually
wants an engine: indexed lookup by `drvpath`, transactional appends, no torn
writes. The log itself stays tiny (KBs — a few hundred rows); the database
file's bulk is the `tests` cache below, which scales with the number of
distinct trees reviewed (like the eval files, but ~two orders of magnitude
smaller per review). Build logs are stored nowhere: Nix keeps them under
`/nix/var/log/nix/drvs` (`nix log <drv>`, success or failure).

**The `tests` cache → SQLite too** (`test_pkg` / `test_drv` tables, §6). Same
reasoning inverted from evals: it's a _keyed, incremental, partial_ fact (look up
a package, append new ones), not a bulk write-once map to diff — so it wants the
engine, not a file. Two space measures keep it lean, since it dominates the
database file: the `(tree, system)` a row belongs to is **interned** into an
`eval_key` table and referenced by a small integer id rather than repeated as a
40-char tree hash on every row (the bulk of the
win — a handful of keys back thousands of rows); and drv paths are stored
**stripped** of their constant `/nix/store/…​.drv` affixes, exactly like the eval
files (`evalfile::strip_drv`), restored on read. Every query is already scoped to
one constant `(tree, system)`, so interning adds no per-row join — just one
indexed point-lookup per operation to resolve the id. It's evictable by
`(tree, system)` in lockstep with the eval files (`Store::purge_tests`, driven by
`--clean`), then `VACUUM`ed to return the pages. The observation log strips its
paths the same way — `drv_path` of the `/nix/store/`+`.drv` affixes, and each
`blocker` output path of the `/nix/store/` prefix (an output has no `.drv`, so
it uses a prefix-only `strip_out` rather than `strip_drv`) — and stores its
`source`/`outcome` as small integer enum codes rather than English labels. This
matters more there than anywhere else: it's the one append-only, never-evicted
table, so its per-row bytes are what compound over time (~15% off it, measured).

**Selector resolutions → SQLite too** (`sel_drv`, §6). A `-p` review evaluates
only the attrs it was named, so it writes no eval file — a partial eval cached
under a `(tree, system, profile)` key is the one thing that poisons every later
diff. But its _re-run_ has to stay instant like any other report's, so the
resolutions land in the same engine the `tests` cache uses, and for the same
reason: a keyed, incremental, partial fact, looked up by exact attr rather than
diffed as a whole. Unlike `test_pkg` it needs no completeness marker — nothing
ever asks for "all attrs at this key" — so a partial table is a partial cache
rather than a truncated fact. One consequence for `--clean` (below): a selector
key has no eval file, so it is not part of the corpus `--clean` measures or
evicts. That is the honest reading of `--clean`'s contract rather than an
oversight; the rows are tiny, keyed, and re-derivable in seconds, and a dated
eviction can be added additively if that ever stops being true.

```
~/.cache/nix-npb/
  format-version                # eval-cache format version (§1); a bump wipes the eval cache, keeps the log
  npb.sqlite                    # observation log (tiny) + test cache (the bulk) + selector resolutions + patch-tree cache (§8)
  <token>/<sys>/<tree>.tsv.zst  # attr→drv maps (zstd), one file per (profile, system, eval) — evicted by --clean;
                                # <token> is the SHA-256 of the profile's nixpkgs args (§6)
```

`nix-eval-jobs` stderr (a full Nix traceback per errored attr — megabytes over a
package set) is _not_ persisted: we drain it into a small in-memory ring buffer
and surface only its tail if the eval aborts fatally.

## 5. The observation log and the build-policy predicate

Every local build appends an `Observation` (outcome, plus a failure's
`blocker` outputs). The ergonomics the workflow needs are then a **pure
predicate** over that log (substituter presence is already _in_ the log — a
probe hit is recorded as a plain `Built`, §7):

- never observed, or forced → **build**
- a recorded success exists — built here, or substitutable (§7) → **skip (ok)**
- only failures observed, `--retry` off → **skip (fail)**
- otherwise → **build**

Meta-blocked packages never reach this predicate: they **threw** during eval
under the profile (§6), so they carry no drv and produce no build target at all.
That's what makes the masking invariant trivial — the ⏩ ("threw") state is a
pure eval fact, so it can't disagree with what an earlier build learned, because
a threw side has no drv and thus no build history. (The cache-skips above —
`skip (ok)`/`skip (fail)` — are not a state of their own: they still render as
the real built/failed outcome. A _missing_ attr is ➖ absent; a _threw_ attr is
⏩ — see §8.)

So the one cache-bypass knob is a field on the policy: `retry` (re-attempt a
known failure). See `BuildPolicy::decide` in `src/model.rs`. (Tests run by
default; `--no-tests` opts out. The evaluation profile — strict by default,
widened by `--allow-broken`/`--allow-unsupported`/`--allow-insecure` — is §6's
concern, not the build policy's.)

**Staying instant when cached.** The driver loads every target's history in one
SQLite query, and only _probes the cache_ for drvs the log has no fact about
at all; those probes
run concurrently (`cache::in_cache_many`). So a changed set whose facts are all
known costs one query and no network — the whole build set is decided in
milliseconds. (Builds stay strictly behind the eval phase: they are the memory
heavyweights, and co-scheduling them with eval workers risks an OOM-killed
build being recorded as a false `Failed` fact.)
The actual build is a single batched `nix build`. npb parses its
`internal-json` stream to recover each drv's outcome (built / direct failure /
dependency cascade) and forwards the same stream to `rom` for the live tree.
Rom consumes the `@nix`-prefixed records in its default input mode.

**Surviving ^C.** Each outcome is recorded (and committed — every observation is
its own SQLite autocommit) the moment that drv's build activity stops, not after
the batch: nix registers a successful build's outputs _before_ emitting the
activity's stop event, so output validity at stop time is the build's own
result — **ground truth, never an exit-status guess**. (A build on a remote
builder surfaces _two_ `actBuild` activities for its drv: the local hook goal's,
and the remote daemon's own, which nix re-creates locally from the forwarded log.
The remote's stops as soon as the remote build ends, _before_ `build-remote`
copies the outputs back, so a drv counts as stopped only when its _last_
activity does — the hook goal's, after the copy; `BuildActivities`.) This
fires for **every** drv nix builds, not just the requested set — a transitive
**dependency** that fails is recorded too (keyed on its own drvpath; a
dependency _success_ normally needs no row, since nix's store validity already
remembers it — except one with a recorded failure, which gets its `Built` so it
stops being a failure candidate; see below). Interrupting the batch therefore
keeps every fact observed so far — including the failures nix itself forgets —
and a re-run only re-pays for the in-flight and never-started builds. Requested targets with
no build activity (blocked by a failed dep, or already valid) are attributed in
a post-batch step that records only what it can ground in the store: `Built`
(outputs valid) or a `DepFailed` naming a _verified still-failing_ culprit —
never a bare failure inferred from nix's ambiguous exit code.
The same step re-checks every drv recorded `Failed` at its stop, because Lix
2.96 surfaces a remote build as a single `actBuild` that stops before
`build-remote` copies the outputs back. A drv whose outputs are valid once the
batch ends gets a `Built` row (`landed_after_stop`).

**Forward-propagating failures, and self-healing them.** Recording a
dependency's failure is only half the recovery. The changed-set _target_ a
failed dependency blocks never gets its own build activity, so before building,
the driver drops any target whose **build closure** contains a still-failing
dependency, recording a `DepFailed` immediately (committed, so a ^C keeps it and
the next run skips the dependent without re-pulling the failing dependency). The
blocked set is attributed from the _culprit's_ side (`blocked_by_failing`): one
union `nix-store --query --requisites` over all the targets says which failing
candidates any of them reaches at all, and each verified culprit's
`--referrers-closure` is then intersected with the targets — one `nix-store`
call per culprit, normally a handful, rather than one per target. (The
per-target forward walk it replaced spent hours on a staging-next changed set,
~115k uncached targets, to attribute a single block.) Two properties make this
both sound and _self-correcting_:

- **Verified, not assumed.** `Store::failing_drvs` (drvs whose _latest_ direct
  outcome in the log — of their `Built`/`Failed` rows — is a `Failed`) is only a
  **candidate** set; each candidate
  reachable from a target's closure is re-checked against the store
  (`verify_failing`: are its outputs actually still invalid?) before it may
  block anything. A dependency that has since built or been substituted — a
  flaky failure, a since-fixed one — drops out, and never blocks a dependent on
  stale news; it is also recorded `Built` there and then (`record_healed`), as
  is a candidate that builds successfully in the batch. Without that row it
  would stay a candidate for good — a dependency's success is otherwise never
  recorded — and the moment its outputs were garbage-collected (npb keeps no GC
  roots) it would "verify" as failing again and falsely block every dependent.
  The _latest_ outcome decides, not "ever built": a flaky dependency that fails
  again after a success is a candidate again, so its dependents are blocked
  (`🚫`) rather than left with no culprit — unrecorded `❔`, re-attempted and the
  dependency rebuilt every run. (A target's own state keeps "any success wins",
  `flaky_success_wins`: that asks whether it can build at all.)
  (A target is never its own culprit: both closure queries list a
  drv itself, and a re-opened target still carries its old failure, so without
  the exclusion a target would block _itself_.) A `DepFailed`-only drv is never
  a candidate: it was never attempted, so its outputs are invalid _because_ it
  never built, and "verifying" it would let a re-opened target block its own
  dependents in the same batch — re-opening a blocked chain one level per run.
  Whatever actually failed beneath it is a candidate in its own right, and sits
  in those dependents' closures too.
- **Self-healing via the culprit `blocker`.** A recorded `DepFailed` stores the
  culprit dependency's output paths (`Observation::blocker`). A later run
  re-checks those paths' validity **offline** — one `nix-store
--check-validity`, no `.drv`, no closure walk, so a fully-cached run stays
  instant (§6) — and the moment the culprit is valid, the block is _stale_: the
  dependent is re-attempted with **no `--retry` needed**, and its success (or a
  fresh block on whatever is still broken) supersedes the stale row. This is the
  dependency-side of `flaky_success_wins`: a later success outranks an earlier
  failure, read from the store rather than from a recorded `Built`. The store
  alone isn't enough, though: once a healed culprit's outputs are
  garbage-collected they're invalid again, and nothing would ever rebuild it
  while its dependents stay skipped. So a block is also stale when the _log_
  says its culprit healed — a drv whose `Failed` row recorded those same outputs
  (a direct failure records its own) has a later `Built`
  (`Store::healed_failure_outputs`), still offline. The dependent is then
  re-attempted, and nix rebuilds (or substitutes) the culprit for it.

A **direct** failure (a drv's own build failed) is stickier by contrast —
presumed to recur, `--retry` to re-attempt — because it _is_ a fact about that
drv, not a second-order inference about a dependency. It still self-heals on the
same store-validity signal, though (`recheck_direct_failures`): a `Failed`
records the drv's _own_ output paths in its `blocker` (the direct-failure
analogue of a `DepFailed`'s culprit blocker), and a later run re-checks them —
the moment they are valid, the drv built out of band (a plain `nix build`, an
unrelated realisation) and the sticky `Failed` becomes a `Built`, no `--retry`
needed. A failure that recorded its outputs is checked **offline** (no `.drv`,
one `nix-store --check-validity`), so a warm run whose failures are all recorded
stays instant. A failure with _no_ recorded outputs — nothing to validate
against — isn't a dead end: it's simply a materialize candidate
(`needs_selfheal_instantiate`), so `drvs_to_materialize` (§6) pulls it into the
one instantiate pass, its outputs are resolved from the freshly-written `.drv`,
and the same check runs. If it's still invalid it records those outputs, so the
next run re-checks it offline instead of re-materializing — self-limiting. The
only sticky residue is a failure whose outputs can't be resolved at all (no
`blocker`, `.drv` GC'd), overridden as before by `--retry` or a later `Built`.
`--retry` disables propagation of failures recorded _before_ the run; the check
is gated behind a non-empty failing set and a union-closure query, so a run with
nothing failing pays nothing. A failure nix watches happen _in_ a `--retry`
batch still blocks its dependents in the post-batch sweep — it's as grounded as
any fact — so they show `🚫`, not an unrecorded `❔`.

**Soundness caveats (known, accepted).** Every recorded fact is now grounded in
store validity: `Built` from valid outputs, `Failed` from a drv's own stop event
with invalid outputs, `DepFailed` only when a culprit dependency is _verified_
still-invalid. Nothing is inferred from nix's exit status, so the old gap — a
batch aborting with a normal error code mis-attributing never-started drvs as
`DepFailed` — is closed: a target nix simply never reached, with nothing
verifiably failing in its closure, is left unrecorded and re-attempted next run.
What remains, deliberately: a `Failed`/`DepFailed` row is only re-examined
against the store _lazily_, when the policy is about to act on it (skip a build,
propagate a block), so a since-healed failure lingers in the log until then —
harmlessly, since it is overridden at use (a direct failure by `--retry`, a
later `Built`, or its own recorded outputs going valid; a dependency block
automatically, via the `blocker` re-check).
And a probe-recorded `Built` fact records substitutability _at probe time_ —
the remote cache
deleting a path later doesn't invalidate the fact (by design, §3), it just means
nix substitutes from source instead.

## 6. Evaluation, its cache key, and the diff

**The cache key is `(tree, system, profile)`, and it is not a can of worms —
provided `npb` owns the config and the eval is pure.** What determines the
attr→drv map is the nixpkgs source _tree_, the platform, and the arguments
nixpkgs is imported with: its _config_ (allowlists like
`allowBroken`/`allowUnfree`/`allowUnsupportedSystem`, `allowInsecurePredicate`,
…) and its _overlays_. The config comes from a **bounded profile**: three
boolean axes (`--allow-broken` / `--allow-unsupported` / `--allow-insecure`),
with `allowUnfree` always on and `allowAliases` always off (both matching
nixpkgs-review; `allowAliases = false` drops redundant alias attrs like
`claude-code-bin`, which resolve to the same drv as their target, so ofborg /
nixpkgs-review / npb all see the same package set).

Overlays (`--overlay`, repeatable) are the one place a user hands npb arbitrary
Nix, and what makes that hashable is **pure evaluation** (below): every
evaluator call runs with `pure-eval`, so an overlay can't reach a local file, a
`<…>` lookup path, an unhashed fetch, or the environment — anything it tries
is an evaluation error, never a silently different result. Overlays are lazy,
so where that error lands depends on what forces it: one that breaks the
package set's shape fails the attr-name enumeration and with it the run, while
one confined to an attr makes that attr throw (⏩), same as any other throw.
npb never parses an overlay: each is spliced verbatim (parenthesized, on lines
of its own) into the `overlays` list, in order, after the flags have built the
config. The list is passed empty rather than omitted when there are none, so
nixpkgs never goes looking for overlays of its own (see **Eval purity**,
below).

**On disk, the profile is the SHA-256 of its Nix text.** The config and the
overlays together are one string, `model::Profile::nix_args` (`config = { … };
overlays = [ … ];`), and it is the only part of the eval expression that
varies besides the tree and the system. So the eval key is
`<sha256(nix_args)>/<system>`, 64 lowercase hex digits, with the tree naming
the file below it: under pure eval that covers everything an eval can see.
Hashing the exact text, rather than naming the profile's parts, means any
change to how npb spells the args (a new default, a new flag) lands in a new
directory instead of serving a stale eval, with no format-version bump; an
overlay that differs only in whitespace is merely a cache miss. The previous
three-character tokens (`---`, `ubi`, …) named impure evals and are never read
again; they age out under `--clean` like any other unused eval.

Drv paths are content-addressed, so the durable observation log (§3) stays
sound across every profile: the allow-flags only gate **throws**, and an
overlay that changes a package changes its drv, which is then simply a
different key in the log. Only the cheap, re-derivable eval files multiply.
The file format and _how_ `nix-eval-jobs` is invoked are also part of the
stored-format surface, versioned out of band by a `format-version` marker (§1,
§4).

**Evaluate under the profile you mean; the throw is the signal.** `npb`
evaluates under the profile the user asked for — **strict by default**. A
package that is broken/unsupported/insecure under that profile simply **throws**
during evaluation and falls out — and so does anything that _forces_ such a
package, for free: a clean package with a meta-blocked _dependency_ throws too.
Example: a `matrix-synapse` plugin (a plain `buildPythonPackage`, supported
everywhere) lists Linux-only `matrix-synapse-unwrapped` in its
`nativeCheckInputs`; on `aarch64-darwin` forcing the plugin forces that
unsupported dependency, so under the strict default it throws and never enters
the changed set — matching `nix-env`/`nixpkgs-review`/ofborg exactly, with no
phantom Darwin rebuild. `--allow-unsupported` widens the profile and the plugin
evaluates again.

This is why there is **no `--meta`, no separate "skipped" bit, and no second
availability eval**. An earlier design evaluated under a fixed allow-everything
config (so meta-blocked packages still produced a drv), carried a per-attr meta
bit via `nix-eval-jobs --meta`, and then reconstructed — with a targeted strict
re-eval and a `transitive_block` cache — the very throws it had suppressed.
Evaluating under the intended profile dissolves all of it: the evaluator does
the work once, precisely, including the transitive case (whether forcing a
derivation throws depends on _which attr's_ `meta` is forced — genuinely
per-attr, which the evaluator gets right and a drv-closure proxy cannot). It's
also ~15% faster (no `meta` attrset to force and emit per attr).

**`nix-eval-jobs` distinguishes threw from absent, so the report keeps both.** A
job line with an `error` and no `drvPath` is a **threw** attr; no line at all is
a **missing** attr. The eval file records the first as a bare `attr` (no drv)
and the second as no row, so the diff renders ⏩ (present, didn't evaluate under
this profile) distinct from ➖ (absent) — see §8. A threw side is a pure eval
fact, independent of build history, so §5's masking invariant holds trivially:
the skip state can't disagree with what an earlier build learned, because there
is no build history to disagree with.

**Why the git _tree_, not the commit.** The eval is a pure function of the
checked-out file content — a commit merely wraps a tree with parents, an author,
a message, and timestamps, none of which the evaluation can see: `fetchGit`'s
checkout carries no `.git`, and npb passes only the resulting _path_ into
`import` (never the fetchGit attrset's `rev`/`lastModified`/`revCount`). So
keying on the commit was strictly _over_-specific — two commits with the same
tree evaluate identically, and even fetch to the byte-identical store path.
Keying on `tree` (`git rev-parse <commit>^{tree}`) collapses them into one cache
entry: a rebase that leaves the changed files alone, a message-only `--amend`, a
cherry-pick landing identical content, and — the payoff — committing an as-is
working tree all become cache _hits_. npb resolves each requested revision to a
`Rev { tree, commit, label }` (`src/model.rs`): `tree` is the eval/`tests`
cache key, `commit` is what `fetchGit` fetches (a commit is still needed — there
is no fetch-a-bare-tree), and `label` identifies the side (a sha, or `worktree`
for a synthetic working-tree/patch head — the report heading shows the latter as
its anchor commit + `\*`, §8). The soundness rests on npb never forwarding
`rev`/`lastModified`
into the eval; if it ever did (to stamp `lib.version`/`config.revision`,
flake-style), the eval would regain a commit dependency and tree-keying would
serve a stale eval — so `build_expr` (`src/eval.rs`) deliberately interpolates
only the path.

**Reviewing the uncommitted working tree.** Because the key is a tree, an
uncommitted working tree is reviewable like any revision: on the default head
path (no explicit `head`), when the working tree has uncommitted changes, npb
captures them with `git stash create` — which snapshots edits/deletions to
tracked files and staged-new files (but _not_ fully-untracked files, a
documented limitation) into a commit without disturbing the branch/index/working
tree, and reuses git's real index stat cache so a clean tree costs ~`git status`
time rather than re-hashing every tracked file. Over that stash's _tree_ npb
mints its own **deterministic** synthetic commit (pinned identity + epoch dates,
parent `HEAD` — the stash commit's own sha is timestamped, hence unstable, so it
is not used), pinned under `refs/npb/worktree` so a `git gc` can't drop the
dangling object before `fetchGit` reads it (`worktree_source` in `src/main.rs`).
The tree hash is pure content, so an unchanged working tree re-runs against the
same cache entry, and committing it as-is hits that same entry (the real commit's
tree equals the synthetic one). An explicit `head` is always taken literally —
the working tree is used only on the default path.

Caching is sound because nixpkgs evaluation is deterministic given those inputs
(drv paths are content-addressed by their inputs, stable across time and
machines); IFD is still deterministic, and impurities like `currentSystem` are
fixed by the `system` key. So "should we cache evals?" — yes, unreservedly, once
`npb` owns the config.

**Scheduling — one queue of shards.** The scheduling and failure atom is not a
whole-set eval but a **shard**: a ~1024-name slice of one eval's top-level attr
names — enumerated by one cheap `builtins.attrNames` call per pair, itself run
through this same scheduler as a single-shard group so a multi-system run's
enumerations overlap behind the shared display — evaluated by its own one-worker `nix-eval-jobs` over the same
import narrowed via `listToAttrs` — validated byte-for-byte to reproduce the
monolithic walk (thunks force per-attr in the worker, so error isolation is
identical). Bigger shards amortize the per-shard nixpkgs re-import; ~800–1600 is
a flat measured best across 62/31/16 GiB machines (400 left 20–30% on the
table), with peak memory bounded by the RAM ceiling since it scales as
shard-size × slots. All shards of all pending evals share **one global queue**
and one knob: the number of slots (concurrent shard jobs), started at
`min(cores, total RAM / ~2 GiB)` — where the ~2 GiB per-slot budget is the
_typical_ worker footprint, kept distinct from the 4 GiB per-worker restart cap
(only the few giant subtrees approach the cap, so counting slots at it
under-parallelizes). Invariants only (total RAM further capped by any cgroup
memory limit the
process runs under: a container's ceiling is as much a configured promise as
the DIMMs). The dynamic part of RAM is handled by feedback, TCP-style
(AIMD), instead of measurement: a shard that aborts (a worker died — commonly an
OOM kill — caught by the integrity gate) is **requeued** while the slot count
halves; sustained success creeps it back up. What happens when halving is not
enough, and when requeueing the whole atom is the wrong response at all, is the
next two subsections' concern. The requeue is in-memory —
the aborted shard goes back on the queue and completed shards' rows are held in
memory until assembly — so an in-run worker OOM is transparent, but a
whole-process interruption (^C, crash) discards the in-flight eval, which
re-runs from scratch next time rather than resuming. (Nothing transient is
written to disk: an eval is either fully cached as its one file or not at all.
Shard partials were persisted for cross-run resume once, but the resilience
that matters — the OOM requeue above — never needed them, and they left
uncompressed files to garbage-collect for a resume that only helped the narrow
case of re-running an interrupted _first_ eval of the same commit.) When an
eval's last shard lands, its rows are assembled into the one cached file. Small
atoms are what make everything cheap: an abort re-pays seconds (not a whole eval),
idle slots drain any eval's remaining shards (no straggler eval), and the
degenerate case — a machine that fits only one worker — is just the queue at
one slot, not a special phase. The costs: each shard job re-imports the
nixpkgs spine (a few seconds; single-digit percent of a shard's runtime at
this size), and a giant single subtree (`haskellPackages`, `linuxKernel`, the
python package sets, ~20k attrs each) is **one name** — it rides inside a
1024-name shard alongside ~1023 others, and `nix-eval-jobs` fans it out
internally, so it is an indivisible ~minute job that no re-slicing of the _name_
list can break up (splitting _within_ such a set was measured and backed out,
below). Whichever shard carries it bounds the makespan once slots ≥
total-work/max-shard (measured 1.39× over the perfect-packing bound at 15
slots).

> Recursive splitting of those subtrees was tried and **backed out** after
> measurement: selecting attrs inside a giant package set forces that set's
> _fixpoint construction_ (~15 s for `haskellPackages`) in **every** child
> shard — and once more to enumerate its names — so splitting a ~60 s subtree
> into k shards costs ~k×15 s of new work for a tail floor that can never drop
> below the construction cost. Net effect, measured on identical work: one
> fresh eval went 122 s → 191 s on a 7-slot machine, and the projected ~19 s
> tail win at 15 slots is eaten by the same overhead. Splitting only makes
> sense with a time model that knows each subtree's construction cost, or
> upstream support for sharing a constructed set across workers — revisit
> there, not with attr-count heuristics.

> Two earlier schemes are recorded for context. A _planner_ divided measured
> available RAM into per-eval worker slots — but that snapshot lies (free RAM
> moves during a minutes-long eval, with no recovery when it did) and the
> arithmetic idled cores. A _width ladder_ then retried a whole aborted eval
> at halving worker counts, with a final serialize-alone rung — it worked, but
> every rung re-paid minutes because the retry atom was the whole eval, and
> cross-eval balance was still fixed at spawn. Both dissolved into the queue:
> the ladder _is_ the slot count backing off, the rung _is_ the queue draining
> to one slot, and rebalancing is what a shared queue does natively.

**One scheduler, three work shapes.** Four fan-outs go through `run_shards` —
`enumerate`, the full-set `evaluate`, `tests`, and `instantiate` — and sharing
it is deliberate: one concurrency implementation, exercised and kept correct by
every memory-heavy `nix-eval-jobs` fan-out rather than re-implemented per phase
(below, under `tests`). But they do not share a **work shape**, and
the shared scheduler's feedback loop was designed around exactly one of them.
The distinction that matters: AIMD over the slot count has authority only when
the _failure atom_ and the _memory-bearing unit_ are the same object.

- In `evaluate` they are. The atom is a shard, peak memory scales as shard-size ×
  slots, npb chooses **both** factors, there are hundreds of atoms so the slot
  count has a wide dynamic range, and losing one atom re-pays seconds.
- In `tests` and `instantiate` they come apart. The atom is a whole
  `(tree, system)` key — never sub-sliced, because the per-key nixpkgs import
  dominates and, for `tests`, sub-slicing multiplied the concurrent heavy
  workers (below) — while the memory-bearing unit is **one job**: a `nixosTest`
  is a whole NixOS system. So npb controls only the slot count, and with ~2 keys
  per system that count is usually pinned by the **atom count**, not by the RAM
  budget it was computed from (a 3-system review gives `instantiate` 4–6 shards,
  hence 4–6 slots, whichever per-slot figure it counts at). Halving it bottoms
  out after ~2 steps and there is nothing left to give.

So `evaluate` is a _throughput_ problem — pack many cheap uniform atoms into RAM
— while `tests` and `instantiate` are _peak-footprint_ problems, where a single
job may not fit and no amount of concurrency control changes that. A slot's
ceiling is `nixpkgs spine + garbage accumulated since the last worker recycle +
the current job's own demand`. Note what `--max-memory-size` is in that formula:
`nix-eval-jobs` compares it against `getrusage`'s `ru_maxrss` — a **high-water
mark** — after each job, and retires the worker (fresh fork, fresh spine import)
when it is exceeded. It is a **recycle threshold, not a quota**: it bounds the
middle term and never the demand of one job. Measured: a lone instantiate worker
over 37 changed `nixosTests.installer.*` peaked at **5.3 GB against a 4 GiB cap**
— so a heavy phase's honest per-slot figure is ~1.3× the cap, and both heavy
phases count slots at the heavy-worker figure (`TESTS_SLOT_MEM_MB`) rather than
the full-set eval's _typical_ 2 GiB.

**What an abort may back off.** A shard that aborts (a worker died — commonly an
OOM kill, but see below) walks a **finite** ladder, in order:

1. **Halve the slot count** (the AIMD above), while it is > 1.
2. **Halve the atom** instead, once slots are at 1. The anti-sub-slicing argument
   is about the _happy path_ — re-paid imports, multiplied heavy workers — and
   neither applies to one serial worker responding to a failure, where splitting
   can only _lower_ the peak. This is the rung with real range: keep halving and
   the work either fits or narrows to one item.
3. **Fail, naming the item**, when a single item still aborts, with
   `nix-eval-jobs`' own diagnostic — its exit status and stderr tail, which
   `stream_jobs` already builds. "This one attr does not fit on this machine" is
   a real answer; a machine that cannot evaluate it will not evaluate it on the
   fourth attempt either.

The rung list being finite is the point: the loop **terminates by construction**,
with no retry counter, and every rung makes the retry _different work_ — the bar
a retry has to clear to be worth attempting. Deliberately **not** a rung:
lowering the worker's recycle cap. It shrinks only the accumulation term, its
floor is the largest single job, and it buys that with one extra spine import per
recycle — while halving the atom shrinks the same term _and_ isolates the
culprit.

**And a retry re-derives its work list from the phase's durable record.** A
requeue that re-runs the whole atom re-does work already finished, which is how
one aborted pass became two full passes over the same 36 items (below). What is
salvageable differs per phase, because what a partial pass _leaves behind_ does:

| phase         | durable product of a partial pass                           | a retry therefore                                                                 |
| ------------- | ---------------------------------------------------------- | --------------------------------------------------------------------------------- |
| `instantiate` | the `.drv` files, in the store                             | re-queries validity and runs only what is still absent (the ladder above when that set stops shrinking) |
| `tests`     | `test_drv`/`test_pkg` rows — poisonable (below)             | discards the key and re-runs it, with the split bounding the loss                 |
| `evaluate`    | none — rows live in memory until the file is written whole  | discards the shard and requeues it (as today)                                     |

`instantiate` is the phase that can salvage, and it needs no new bookkeeping to
do it: its streamed rows are _discarded_ already (the `.drv` write is the whole
point), and a `.drv` path is content-addressed — a valid `.drv` at `H` **is** the
recipe hashing to `H`, the same fact that lets the phase skip recipes surviving
from an earlier run (below). So a non-zero exit elsewhere in the pass cannot make
a written recipe wrong, and "what is left to do" is a `nix-store
--check-validity` away rather than an inference about a truncated stream. When the
remaining set is empty the phase is simply **done**, abort or no abort; when it
shrank but is non-empty the retry is strictly smaller; and when it did not shrink
at all, re-running it unchanged is pointless — which is exactly when the ladder
above takes over, down to the single item it can name. Progress, not a counter, is
the stopping rule.

`tests` deliberately does _not_ salvage, though it looks like it could. Its
rows are individually true, but `test_pkg` marks a package **fully** evaluated,
so inserting that marker for a package whose test list was only half streamed
would cache a permanently truncated test set at that `(tree, system, pkg)` — the
one hazard the integrity gate exists to prevent. Knowing which packages are
complete means leaning on `nix-eval-jobs`' single-worker dispatch order (all of a
package's jobs preceding the next package's), an upstream implementation detail;
the salvage is worth less than the coupling, so the key is re-run whole. The same
holds for `evaluate`, where one top-level name fans out into an unknown number of
rows, so a truncated stream cannot be attributed per item at all — and where a
cached partial would poison every future diff with phantom "removed" packages.

Two display consequences fall out. A count that outruns its total is _the_
symptom of a retry redoing finished work (`instantiate` shows `count / total`, so
`72 / 36` is visible; `tests` streams a bare count and could hide the same
thing), and with the work list re-derived each item is streamed once. And the
note printed above the tree names its phase and reports what actually died,
rather than asserting an OOM on every non-zero exit — `nix-eval-jobs` also exits
non-zero on a fatal eval error (a `StackOverflowError` job is emitted _and_ then
kills the run), so the guess is sometimes simply wrong.

> **The failure this rule was written for (2026-07).** A three-system `--pr`
> review of nixpkgs#523494 sat for 25 minutes showing `probe 0 / 84` — a
> _waiting_ node, since the ` / total` column shows for a node's whole life (§11)
> — behind an `instantiate` phase that could not finish. The x86_64-linux changed
> set was 5 ordinary attrs plus 37 changed `nixos-install-tools`
> `passthru.tests`, every one an `installer.*` `nixosTest`: 36 of them on the base
> side, in one indivisible shard, one `nix-eval-jobs` worker, ~7.5 minutes and
> ~5.3 GB per pass. Its 4 sides started at 4 slots, two aborts took that to 1
> (the only phase whose slot count starts at 4, which is how the notes were
> traced to it), and **each aborted pass had already streamed all 36 items and
> written their `.drv` files** — so the phase re-derived 36 NixOS-system
> evaluations for recipes that were already valid in the store, and would have
> kept doing so unboundedly. The `^C` lost nothing: the next run found
> every recipe present, skipped the phase entirely, and went straight to `probe`.
> No OOM kill appears in the journal for that run, so the two "likely out of
> memory" notes — the only output the phase produced, the real diagnostic having
> been discarded on requeue — were also unfounded.

**Eval purity.** Every evaluator call (`nix-eval-jobs`, and the
`nix-instantiate` that enumerates attr names) runs with `pure-eval = true`
(`eval::pure_eval`), so the cache key — tree, system, profile — really is
everything an eval can see. Without it, nixpkgs reads ambient state: overlays
from `~/.config/nixpkgs/overlays` or `<nixpkgs-overlays>` (applied silently,
under a key that didn't account for them), and the environment via
`builtins.getEnv` (drbd bakes `$SHELL` into a Makefile patch). Pure mode makes
`getEnv` return `""`, rejects lookup paths, paths outside the store, and
unhashed fetches, and still allows npb's own `fetchGit`, which is pinned by
`rev`. It is also what makes `--overlay` text hashable (above). Measured on a
full eval of three systems (2026-10, ~113k attrs each), the only drv that
differs from an impure eval is `tests.fetchPypiLegacy.fetchSimple`, which sets
`NETRC` only when `!inPureEvalMode`. Switching to pure eval needed no
format-version bump: it came with the hashed profile directories (above), so
no impure eval is ever read again.

One consequence: pure mode won't read a local file, not even as
`nix-eval-jobs`' root expression or once added to the store. npb writes its
expressions to a temp file (a big `tests` expression overflows ARG_MAX as an
argument) and passes a small `--expr` that imports it through a `fetchurl`
locked to the file's SHA-256 — a locked fetch is the one way pure mode reads a
local path.

`eval(commit, system, profile)` → `{attr: AttrEval}` via `nix-eval-jobs`
(cached, pure). Each attr carries its drv, or _no_ drv when it **threw** under
the profile ("the throw is the signal", above); the eval file writes the latter
as a bare `attr` line, distinct from a missing attr (no line at all). The diff
is a set-diff on `(attr, drv_path)`, where a `None` drv means "threw": a package
that starts or stops evaluating under the profile shows as a changed row
(⏩↔build), while one that throws on _both_ sides is `None == None` — no change,
not shown, so ⏩→⏩ never appears in a delta report (§8). A row present on only _one_ side is a
change whether or not it has a drv there, so a package that threw and then
vanished (or appeared already throwing) still reports — ⏩→➖ and ➖→⏩ (§8). An
earlier version dropped those two, reasoning that an attr nixpkgs-review could
never build either side isn't a review event; but "this broken package is gone
now" is a real delta, and suppressing it made the report silently narrower than
its own state model. (An earlier design also sketched a
_three-way_ diff against the merge base, classifying each changed attr as
changed-by-this-side / by-the-other / by-both; it turned out not to matter in
practice and was dropped. The merge base survives only as the `--no-merge` base
of a report.)

**Reviewing less than the whole changed set: `-p`.** A change deep in the
dependency chain — a `gitMinimal` or `python3Packages.setuptools` bump — can put
tens of thousands of attrs in the changed set, which is more than a review
machine can build and more than a report can usefully say. So a review need not
cover the whole set: `-p`/`--package` reviews exactly the attrs it names
(`model::Coverage`, prompted by
[#2](https://github.com/samestep/npb/issues/2)). The question shifts from "what
did this change break?" — answered from the diff of two whole-set evals — to
"what does this change do to _these_ attrs?", which needs no whole-set eval at
all: npb evaluates the named attrs on both trees and diffs those. Its real value
is **reach** — it can review attrs a whole-set walk never enumerates — not a
different reporting rule.

> **`-P`/`--skip-package` was implemented alongside it and then dropped**, before
> either shipped. The issue asked for both, for parity with nixpkgs-review, on
> the guess that one would come free with the other; it doesn't, and asked
> [directly](https://github.com/samestep/npb/issues/2#issuecomment-5385779137)
> the requester had never used `-P` there and couldn't construct a case for it
> that `-p` wouldn't cover. A flag nobody wants is a flag npb is committed to
> keeping working forever (§1), so it went.

**Why a selection is not a filter — the feedback that forced this.** The first
implementation made `-p` a filter over the changed set, matched by attr name.
[The first person to try
it](https://github.com/samestep/npb/pull/3#issuecomment-5381463255) ran 18 `-p`
attrs against [nixpkgs#545428](https://github.com/NixOS/nixpkgs/pull/545428) and
got rows for two of them. Nothing was broken; the changed set genuinely
contained no `python3Packages.dirty-equals`, because a whole-set walk only
descends into attrsets marked `recurseForDerivations` and nixpkgs marks exactly
two of the python sets ([`all-packages.nix`](https://github.com/NixOS/nixpkgs/blob/4905842092e96ae11254a905ef9d46f1b0e29437/pkgs/top-level/all-packages.nix#L4485):
`python3Packages = dontRecurseIntoAttrs python314Packages`, with
`recurseIntoAttrs` on only `python313Packages`/`python314Packages`). Measured on
one cached eval: 11305 rows under `python313Packages`, 11304 under
`python314Packages`, **zero** under `python3Packages`, `python311Packages`,
`python312Packages`, `python315Packages`, or any of the pypy sets — while
`python311Packages.dirty-equals` evaluates perfectly well and is a real rebuild
of that PR. A name-matching filter can never reach those attrs, and neither can
any tool keyed on a recursing walk (ofborg and Hydra included).

nixpkgs-review had already solved the near half of this: with `-p` it
**evaluates** the named attrs and intersects the changed set on **`drv_path`**
(`_join_packages_for_system`, whose own comment says so), dying when a named attr
resolves outside it — and on its local path it skips computing rebuilds
altogether and just builds what you named. Since drvpath keying is npb's founding
decision (§2), matching a filter on attr _names_ was keying on the wrong thing.
Evaluating the named attrs directly goes one better than intersecting: it reviews
attrs no changed set contains.

**What a selection does.** For each named attr, npb resolves it on both trees —
one targeted `nix-eval-jobs` run per `(tree, system)` over a `lib.attrByPath`
selector (`eval::resolve_attrs`, the same `select_expr` the `instantiate` phase
uses) — and pairs the two sides into a row. The selector hands `nix-eval-jobs`
each attr path as a **list of elements** under a synthetic, dot-free job name
(`_0`, `_1`, …), never as the attr string itself, and the caller maps a streamed
job back to what it asked for by that name. Both halves are forced by
`nix-eval-jobs`: it re-selects every top-level job _by name_ in its worker, and
its `attrPathJoin` re-quotes an element containing a dot without escaping the
quotes already inside it, so a name like `texlivePackages."texlive.infra"` comes
back as `"texlivePackages."texlive.infra""`, is parsed as
`texlivePackages.texlive`, and errors "attribute not found" in band — with exit
code 0
([worker.cc](https://github.com/nix-community/nix-eval-jobs/blob/11f75b4/src/worker.cc#L102)).
(An earlier selector named the job after the attr string and split it on the
Nix side with `lib.splitString "."`, which mis-split the same quoted element a
second time; a rust mass-rebuild that changed `texlivePackages."texlive.infra"`
left that `.drv` unwritten and surfaced only in the build phase as an opaque
`nix-store` "path is not valid". Upstream's since-landed `--select` flag is a
root-transform function, not per-path selection, so it does not replace this.)
The walk along those elements (`eval::SELECT_NIX`) also mirrors how
`nix-eval-jobs` reaches a job — `findAlongAttrPath` **auto-calls** a function it
meets on the way, applying a lambda whose formals all have defaults to `{ }` —
because the full-set eval lists attrs that exist only on the far side of such a
call (`androidenv.composeAndroidPackages.emulator`; `composeAndroidPackages` is a
function), where a plain `lib.attrByPath` sees `null`, streams no job, and
leaves the drv unwritten. Same rule at the leaf; a missing element still
resolves to `null`, which is the `➖ absent` signal below. Four consequences:

- **No whole-set eval at all.** A cold selector run costs seconds (a lazy
  top-level lookup per side) where a delta review costs minutes for two
  ~114k-attr walks. This is the difference between npb being usable on a
  setuptools-class rebuild and not.
- **It replaces one step, not the pipeline.** npb picks the attrs to review, adds
  their `passthru.tests` unless `--no-tests`, builds, and reports. `-p` replaces
  the *first* step and nothing else — the way `--head` replaces the working-tree
  guess without changing what happens to the revision it names. So a named
  package's tests come along exactly as a changed package's would, and
  `--no-tests` means the same thing it always did: skip the step that adds them.
- **Every named attr is reported**, whether or not the change touches it. That is
  the point of naming it: "I think this might have moved, tell me it didn't" is a
  question a diff can't answer, and the person who asked for the flag
  [said so](https://github.com/samestep/npb/pull/3#issuecomment-5386738586) after
  trying the other way. So `⏩→⏩` and `➖→➖` are reachable in a selection (§8) —
  the latter being how a misspelled attr shows itself, which is why naming an
  attr that resolves nowhere is a row and not an error. (Making it an error was
  tried and backed out for a second reason: the condition can't be stated per
  system, since a Linux-only package reviewed on Darwin legitimately resolves to
  nothing there, so it needs a quantifier over every side of every `--system` —
  and a rule that awkward to state is a rule about the wrong thing.)
- **A named attr must be a derivation, not a subtree.** `nix-eval-jobs` recurses
  into a `recurseForDerivations` attrset, so `-p python313Packages` would quietly
  become ~11k rows. Such a row arrives with a multi-element `attrPath` whose first
  element is the attr that was asked for, so it is detected without parsing
  anything and refused. Naming a whole set is a plausible want, but it is a
  different feature with different costs, and it stays additive.

**And the resolutions are cached, which is the whole reason this is affordable.**
A selection writes no eval file — it evaluated a handful of attrs, and caching
that under a `(tree, system, profile)` key would be a _partial_ eval, the one
thing that poisons every later diff with phantom "removed" packages (§4). But
npb's other stated guarantee is that a report's reproduction command re-runs
near-instantly, and a targeted eval with nowhere to live would re-import nixpkgs
on every run — exactly the cost `drvs_needing_instantiation` exists to avoid
elsewhere in this section. So a resolution is cached where a keyed, incremental,
partial fact belongs: SQLite (`sel_drv`, §4), holding the same trichotomy the
eval-file format carries — a drv, no drv but it threw (⏩), or absent (➖). A warm
selector re-run resolves nothing, imports nothing, and answers from the log.

**Attrs are matched exactly.** No subtrees, no globs, no prefixes: an attr path
is an opaque key everywhere in npb's Rust but one place — `eval::attr_path_elements`,
the quote-aware split the two selectors use to build their element lists. The
eval file keeps `nix-eval-jobs`' quoting, so a dotted _name_
(`rubyPackages."http_parser.rb"` — 34 such attrs in one aarch64-linux eval) is
told from a dotted _path_ by its quotes, and that split reads them; nothing else
looks inside the string, and nothing matches on it.

**Tests follow the attrs a review covers, for free.** The `tests` phase expands
whatever the changed set holds (`changed_names`), so a selection expands every
attr it named and a delta expands the packages that changed — neither needs the
flag, or the diff, to know what a test row is called. The two modes then differ
only in how their test rows are filtered, which is the same difference as for
their packages: a delta reports changes, so an unchanged test is not a row
(`changed_tests`); a selection reports what it was given, and a named package's
tests were given with it (`paired_tests`).

The delta's blind spot rides along: a change to a package's `passthru.tests` that
leaves the package itself untouched is invisible, since tests are only ever
enumerated from a package that is already being reviewed. A selection is the way
out, since it can name the test — `-p python313Packages.pydantic-core.tests.pytest`
reviews a test whose package didn't move (§6's `pydantic-core` case). Enumerating
`passthru.tests` for *every* package would close the hole and was measured at
roughly an order of magnitude on the whole-set eval, which is not a trade npb
makes by default; as an opt-in flag it stays a separate feature.

One wrinkle *is* a selection's own. `-p` can name a `tests` attr directly, which
puts a test derivation in the changed set, and the phase then enumerates *that*
derivation's `passthru.tests` — which, for the `overrideAttrs`-with-`doCheck`
idiom, resolve straight back to itself (`x.tests.pytest.tests.pytest`). A
whole-set walk can never produce such a row, since it doesn't descend into
`passthru.tests`. npb drops it (`main::drop_self_tests`): a test whose derivation
*is* its package's, on both sides, is that package under a second name — no new
fact, facts being keyed on drvpath (§2) — and the report would only print the
pair as an alias. The redundant enumeration still happens; recognising the named
attr as a test up front would mean reading structure out of an attr path, which
npb doesn't do.

**Leaving an attr out removes a target, not a dependency.** An unnamed package
that a named target needs is still built by nix inside that target's closure —
matching nixpkgs-review — and the observation it produces is keyed on its
drvpath (§2) like any other, so it lands in the log all the same. A later run
without the flag finds it already decided, for free. The visible consequence is a
one-sided `🚫` whose culprit isn't in the report; that is unavoidable and mild,
since `🚫` already means "something in the closure broke" (§8). Narrowing a
review narrows a report; it never discards knowledge — which is the difference
between doing this over a durable fact store and doing it one-shot.

**Eval does not instantiate; the changed set is materialized before building.**
`nix-eval-jobs` runs with `--no-instantiate`: npb needs only the `drvPath` and
`outputs` (both emitted regardless), so it skips writing the `.drv` files — ~40%
faster (measured, all platforms), and it stops instantiating the ~114k attrs it
never builds (only the changed set of a few dozen is). The two consumers that
_do_ need the `.drv` present in the store — the narinfo probe (§7, which reads a
drv's output paths) and the local build (`nix build <drv>^*`, §5) — get it from
a just-in-time `eval::instantiate` step: one `nix-eval-jobs` run per
`(commit, system)`, instantiation on, over exactly the changed attr paths
(nested, quoted, and function-reached paths included, via the element-list
selector above), run right before building —
_minus_ the changed set's `passthru.tests` rows, whose recipes the `tests` eval
already wrote while it was evaluating them (below). Those are the heaviest
evaluations in the whole run, and evaluating a `nixosTest` **twice** — once to
learn its `drvPath`, again to write the `.drv` that path already names — was the
single largest piece of duplicated work npb did. These
per-pair runs go through the **same shard scheduler** as the two eval paths
(`run_shards`), so a fresh multi-system run instantiates all pairs concurrently
(up to the same slot count) behind the identical live display, instead of
silently re-importing nixpkgs once per pair in series. Each pair is _one_ shard
— the cost here is the per-run nixpkgs import, so sub-slicing a pair's handful
of changed attrs would only re-pay that import — so this trims the phase's
wall-time from the _sum_ of the imports toward the _slowest single_ one at no
extra total work. Crucially, it instantiates _only the drvs the build phase
will actually touch_.
A drv already decided from the observation log alone — built, substitutable, or
a failure with its outputs recorded (checked offline, §5) — buys nothing from a
`.drv`; the driver asks the log which drvs still need probing, building, **or a
self-heal-check** (`build::drvs_to_materialize`, the pre-probe form of the
build-policy predicate — one SQLite query, no `.drv` required) and instantiates
just those. That last case is a failure with _no_ recorded outputs: it can't be
re-checked offline, so its `.drv` is materialized here to resolve them and the
build phase re-checks store validity (§5) — folding the self-heal's cache-miss
into this one pass rather than a bespoke query. In the warm-cache iterative loop
npb is built for, _every_ changed drv is already decided from the log — successes
and recorded failures alike — that set is empty, and the instantiation eval is
skipped entirely — without this, a fully-cached run still paid a couple of
seconds re-importing nixpkgs to write `.drv` files nothing would read. On a RAM-constrained machine
the lean `--no-instantiate` workers are also what let npb parallelize at all —
instantiating workers hit the memory ceiling and thrash (measured on 16 GiB).

**And of what the log says to materialize, npb skips the recipes already on
disk.** A drv the log can't decide still buys nothing from _re_-writing a `.drv`
that already exists: nix builds and probes it in place. So a second filter
(`build::drvs_needing_instantiation`) drops from that set every drv whose `.drv`
is already a valid store path — one `nix-store --check-validity`, run only when
the log-derived set is non-empty (a warm run never reaches it). This is what
makes _re_-running a report cheap even when it still has un-decided rows — most
sharply an `❔` (a target nix couldn't reach, §5/§8): its outputs never built and
never probed to a hit, so it stays log-undecided and would re-instantiate every
run — but its `.drv`, a cheap store object, typically _survives_ from the first
run (npb keeps no gcroots, §4, yet nothing collects until `nix-collect-garbage`),
so the re-run reuses it and **still builds the target**, just without the import.
The goal there is to drop the redundant instantiate, _not_ the build — which a
present `.drv` lets nix do directly. It stays sound because a drv path is
content-addressed (a valid `.drv` at `H` _is_ the recipe hashing to `H`) and the
store closure invariant makes its input `.drv`s present too; if GC did reclaim it,
it is simply re-materialized, no worse than before. The import is per
`(commit, system)` (one shard, above), so a side is skipped whole only when _all_
its recipes are present — one absent drv still pays that side's import, with
instantiation trimmed to the absent attrs.

**And the pass is gated on the store, not on nix-eval-jobs' exit code.** A
per-attr eval error is reported in band and leaves the exit code 0, so a pass
whose jobs all "completed" can still have left a requested `.drv` unwritten —
and the next thing to touch that drv would be the build phase, an hour later,
failing with an opaque `nix-store` "path is not valid". So once the pass ends,
`instantiate_execute` re-asks the store (`absent_drvs`, the same durable record
the retry below consults) whether every drv it was asked for is now valid, and
one that is not fails the run right there, naming the attr, its drv, and the
in-band error nix-eval-jobs streamed for it (kept from the rows for exactly this;
everything else about a row is discarded). Never asserting what wasn't observed
(§5) cuts both ways: a recipe the store doesn't hold is not "instantiated".

**Which makes an aborted pass cheap: the same filter _is_ the retry.** This phase
is the one that salvages partial work (above), and it needs nothing new to do it —
`drvs_needing_instantiation` already answers "what is still absent" from store
validity, so a side that aborted re-runs through exactly the filter that decides
whether it needs to run at all. An abort that had already written every recipe
leaves an empty set and the side is **done** (a written recipe cannot be wrong:
content-addressing again); a partial one leaves a strictly smaller set; a set that
does not shrink means retrying is pointless and the ladder's last rung fires,
naming the attr that would not evaluate. Since the phase's streamed rows are
discarded anyway, there is no partial _result_ to distrust here — which is why
`tests` and `evaluate`, whose rows are the product, must still discard and
re-run whole. Slots are counted at the heavy-worker budget, since a residual pass
(a package whose tests were cached at that tree by an earlier review, its `.drv`
since collected) still faces `nixosTest` attrs; in practice the atom count (≤2
shards per system) binds first either way.

**Choosing `base` and `head`.** Every input mode resolves to one shape: a
_base-branch tip_ and a _head_ to review against it (`resolve_local`/`resolve_pr`
in `src/main.rs`), onto which a single merge rule (`apply_merge`) then applies.
The pair comes from the working tree, explicit revisions, or a pull request:

- _Default_ — no arguments: base-branch tip = `master`, head = `HEAD`. When the
  working tree has uncommitted edits to tracked files, `head` becomes the working
  tree itself (a synthetic tree-keyed revision, §6) so in-progress work is
  reviewable. An explicit `--head` opts out. `--patch` (below) applies its diff
  _on top of_ this same default head — so with a dirty tree it stacks on the
  working tree rather than silently dropping it; `--head HEAD` anchors it on the
  committed tree instead.
- _Explicit_ — `--base <rev>` / `--head <rev>` override either end with any
  revision (ref, sha, tag, `HEAD~1`, …), resolved with `git rev-parse`.
- _PR_ — `npb --pr N` is shorthand for a `(base, head)` pair drawn from GitHub's
  published refs. GitHub publishes, on the **base repo** (so cross-fork PRs need
  no fork URL), `refs/pull/N/head` (the PR tip) and — when the PR merges cleanly
  — `refs/pull/N/merge`, a merge commit whose **first parent is the base-branch
  tip** and second parent is the PR head. So `--pr` sets base-branch tip =
  `merge^1` (the PR's _actual_ target branch — `staging`, `haskell-updates`, a
  release branch — whatever it is) and head = `merge^2` (the PR tip). This needs
  **no GitHub API and no token**: the refs come over anonymous git, unlike
  `nixpkgs-review`, which calls the REST API to learn the merge sha (and nags for
  `GITHUB_TOKEN`/`gh`). `--pr` is a deliberate exception to "no network when
  cached" (§1) — as is a `--patch <A...B>` compare download on a _cache miss_
  (§8); every other path, and a warm compare re-run, is offline. The merge ref is
  a _moving pointer_ GitHub regenerates on a
  rebase or base move, so npb re-fetches it every run and resolves the fresh
  pointer — a repeat `--pr` always reflects the current PR, never a stale
  snapshot. This doesn't defeat the caches that matter: an unchanged PR is a
  near-free "up to date" fetch, and eval/build stay keyed on the git
  tree/drvpath, so a genuinely-unchanged PR still hits them; only a PR that
  _actually_ moved (new tree) re-evaluates, which is exactly right. An
  unreachable upstream is fatal (npb won't review a stale snapshot), so `--pr`
  needs the network where every other path is offline.
- _PR on an explicit base_ — `npb --base B --pr N` pins the user-selected
  revision `B` and derives the PR's fork point from the test-merge parents
  (`F = merge-base(merge^1, merge^2)`). It fetches the PR head ref as well and
  checks it against the test merge's second parent. A missing merge ref or
  mismatched head stops the review. With PR head `H`, a text-only PR uses
  `--base B --head B --patch F...H`. It uses the same compare download,
  patch-tree cache, and patch application as an explicit `--patch` review.
  A binary PR applies a local binary-capable diff from `F` to `H` to the same
  anchor. This carries the PR's net changes even when `B` predates `F`, as
  when testing a staging PR on a revision with more binary substitutes. The
  patch must apply cleanly to `B`. If `B` contains a later revert of the PR,
  applying the patch can reintroduce the PR's changes. This form is
  incompatible with `--no-merge`.

**The merge rule (`apply_merge`), and `--no-merge`.** Given the `(base-branch
tip, head)` pair, npb reports one of two deltas:

- _Merge (default)_ — a **synthetic merge** of the head onto the base (base as
  first parent), reported as `base → merge`. This reflects the head applied on
  the _current_ base — base drift included — exactly what a merge would produce,
  the same shape ofborg/Hydra and `nixpkgs-review pr` evaluate. npb **always
  mints the merge itself** with `git merge-tree --write-tree` + `commit-tree` — a
  deterministic, content-addressed commit (pinned identity + epoch dates, pinned
  under `refs/npb/merge` against `git gc`), exactly like the working-tree capture
  (§6) — _including under `--pr`_, where GitHub already publishes a test-merge at
  `refs/pull/N/merge`. npb deliberately does **not** adopt GitHub's merge, and
  this is a **soundness** requirement, not a preference. A report's reproduction
  command can only _re-merge_: it rebuilds the head from a diff, which carries no
  ancestry (§8). GitHub's test-merge, by contrast, was computed by whatever git
  ran when the PR last changed — for an idle PR, an old git whose 3-way
  resolution can differ from a fresh one. So reviewing GitHub's merge while the
  repro re-merges would break the invariant that _the repro evaluates the same
  trees or fails loudly_ — it could silently evaluate a different tree.
  (Confirmed in the wild: nixpkgs#21303's 2017 test-merge swaps two option
  defaults vs. a current `git merge-tree` — one of 1 in ~525 sampled mergeable
  PRs.) Running both the review and its repro through `merge_source` makes them
  identical by construction.

  **The merge uses one _explicit_ merge base.** `git merge-tree` on a head that
  carries real ancestry builds ort's recursive _virtual_ base over every merge
  base of the pair; a repro rebuilds the head as a single-parent synthetic
  commit, so its merge has exactly one base. `merge_source` pins that single base
  (`--merge-base=<merge-base>`), so review and repro agree even across a
  criss-cross history — empirically vanishing in nixpkgs (0 of ~1100 sampled PRs;
  the contribution workflow discourages merge commits), but real. npb also runs
  git with the user's global/system config neutralized (`git_command`), so a
  stray `~/.gitconfig` merge driver or `merge.conflictStyle` can't perturb the
  result; `.gitattributes` drivers (nixpkgs' `module-list.nix merge=union`) still
  apply, since they are content under review, not environment (`git merge-tree`
  honors them). What remains — and is accepted, the same class as "eval
  reproducibility assumes a pinned Nix" (§4) — is a _git-version_ dependence: two
  machines on incompatible git could resolve the same 3-way differently.

  When the head already descends from the base the merge is a
  fast-forward, so its tree equals the head's and this collapses to a plain
  `base → head` at no extra eval; a distinct merged tree appears only under
  genuine base drift — precisely when you want to see it. A bonus: every review
  against the same base-branch tip shares its base eval (per-PR fork points never
  did). A PR with no `merge` ref — GitHub keeps that ref only while a PR is open,
  even when it conflicts, so its absence means the PR is merged or closed — or a
  conflicting local merge can't take this path, so it fails with a message
  pointing at `--no-merge`.

  > **Alternative considered, equally reasonable.** Keep reviewing GitHub's exact
  > test-merge (byte-identical to what CI built) and make the _repro_ reconstruct
  > it by pinning a compare to the merge commit itself (`--patch merge^1...merge`)
  > rather than to the PR head. That preserves CI fidelity but rides on GitHub
  > still serving a _superseded_ merge commit's sha after the PR moves — a
  > base-repo synthesis, orphaned on update, unlike the fork-network-durable PR
  > head — which we could not confirm (the durability question is inherently
  > longitudinal; only the live-merge happy path is observable). npb-owns-the-
  > merge needs no such guarantee, keeps the compact PR-head compare in the repro
  > (§8, unchanged), and the fidelity it gives up is exactly the stale-git quirks
  > (nixpkgs#21303) we would rather shed than faithfully reproduce.

  When the resolved `base` and `head` land on the **same tree**, the whole-set
  diff is empty, so an invocation without `--package` errors before evaluating.
  With `--package`, npb resolves the named attrs once per system, uses the
  shared results for both sides, and builds and reports the selected targets.

- _`--no-merge`_ — the older, cheaper shape: `merge-base(base, head) → head`,
  the fork point. Offline and instant (no merge to build), but blind to base
  drift since the fork point, and — in the default mode — it assumes `master`
  even for a change branched off a non-`master` base. For a PR it lands on the
  fork point with the PR's real target branch (`merge-base(merge^1, head)`), or,
  if the PR has no `merge` ref (it is merged or closed), the fork point with
  `master`.

**Tests — the changed set's `passthru.tests`.** Ported from
[nixpkgs-review#397](https://github.com/Mic92/nixpkgs-review/pull/397): for each
changed package, also build its `passthru.tests` (building a test derivation _is_
running it). On by default; `--no-tests` opts out. The full-set eval never
reaches these — a package's `tests` is a plain attrset without
`recurseForDerivations`, so `nix-eval-jobs` doesn't descend into it — so this
runs a **targeted second eval** over just the changed set: a job tree `<pkg>.tests.<name>` whose per-package `tests` node is a thunk
`nix-eval-jobs` forces in a worker (so a package that fails to evaluate errors
only its own subtree, never the whole run — the same per-attr isolation the
full-set walk relies on). The tests eval runs under the run's profile like the
full-set eval, so a meta-blocked _package_ throws when forced and drops all its
tests for free. But a `passthru.tests` entry is usually a `nixosTest`/`vm-test-run`
derivation that bypasses `check-meta`'s `commonMeta`, so evaluating it under the
profile does _not_ make an unsupported/insecure _test_ throw. The tests
expression reintroduces that check per test (platform support via
`lib.meta.availableOn`, insecurity via `knownVulnerabilities`; `build_tests_expr`
in `src/eval.rs`) and, when the profile disallows it, **drops** the test —
replacing it with `{ }` so `nix-eval-jobs` emits no job and it renders ➖ absent
rather than a phantom build. `--allow-unsupported`/`--allow-insecure` keep it.
npb evaluates the tests on **both** sides and keeps a test only where its drv
actually differs base→head, so the resulting rows classify (regression / fixed /
new / …) exactly like any other attr — a delta view, a superset of #397's
one-shot head-only build.

This eval **is cached**, but _per package_ rather than as a whole-set file. A
test's drv is a pure function of `(tree, system, package-attr)` — it
does not depend on the base/head pairing — so the cache keys on the package, not
the changed set, which means a package evaluated in one review is reused in any
other at that tree (§6's tree-keying: the same reuse a rebase/amend or a
committed working tree gets on the full eval). Each run looks up which changed packages are already
cached and evaluates only the misses through the **same shard scheduler as the
full-set eval** (`run_shards` in `src/eval.rs`). The misses across _every_
`(commit, system)` in the review are gathered and evaluated in **one** scheduler
run — a group per key, all shown and load-balanced together (just as the full
eval hands all its `(commit, system)` pairs to one queue), rather than one
key at a time. But — like the instantiate phase and _unlike_ the full-set eval —
**the scheduling atom is the whole `(commit, system)` key: one shard per key,
never sub-sliced.** Both phases share the full eval's _machinery_ but not its
work shape: their dominant cost is the per-key nixpkgs-spine re-import over a
changed set of a handful of packages, so slicing a key's packages across shards
would only re-pay that import per shard for no gain. For `tests` there is a
second, sharper reason: a `nixosTest` worker ≈ a whole NixOS system, so it is the
_heaviest_ fan-out npb runs, and sub-slicing multiplied the concurrent heavy
workers — the earlier `total/(2·slots)` split started `2·slots` of them and
cascaded into OOM, then requeued one fat shard forever once the slot count
bottomed out at 1, because the shard (not the concurrency) was the
memory-bearing unit AIMD could never shrink. With the key as the atom, backing
off the slot count backs off concurrent heavy workers directly, and the starting
count is budgeted at the heavy-worker footprint (`TESTS_SLOT_MEM_MB`, the worker
restart cap, not the full-set eval's lighter per-slot figure), with each key's
single worker recycling its heap once it crosses that cap (a recycle threshold,
not a quota — above). That is real memory control, but only as far as it goes:
with ~2 keys per system the slot count is usually pinned by the atom count
itself, so the lever with actual range is splitting the atom on abort (above) —
which the earlier sub-slicing got wrong not by splitting, but by splitting _up
front_, where it multiplies heavy workers instead of following a failure.

**This eval instantiates as it goes, and salvages nothing on abort.** Unlike the
full-set walk, the tests eval runs _with_ instantiation: the drvs it evaluates are
exactly the ones the changed test rows will need materialized, and writing the
`.drv` costs the store I/O on a `nixosTest` evaluation that has just been
performed anyway, where deferring it to the `instantiate` phase costs the whole
evaluation a second time (above). It writes recipes for tests that turn out
unchanged or already-decided — a superset of what will be built — which is cheap
next to a re-evaluation, and unlike the full-set eval's ~114k attrs it is a
superset of a few dozen. Nothing cached changes: `--no-instantiate` never altered
a `drvPath` (the same derivation, computed either way), so the `test_drv` rows and
the observation log are byte-identical and no format version moves (§1). What this
phase does _not_ do is salvage a partial pass: its product is the cached rows, and
`test_pkg` marking a package fully evaluated when only some of its tests streamed
would poison that key permanently (above), so an aborted key is re-run whole. It
gets the same live scheduler display as
every other phase, minus the shard `NN%`: `tests` is one shard per key (above),
so a shard-progress percentage could only ever read 0/50/100 — exactly what the
blue → yellow → green label color already says — so a `tests` leaf shows just its
bare streamed test-job count (a package yields one or more tests, so no total is
known ahead of time). Sharing the scheduler means its
concurrency logic is exercised — and kept correct — by **every** memory-heavy
`nix-eval-jobs` fan-out (enumeration, the full-set eval, `tests`, and
instantiation, §6) rather than each re-implementing it. And every live readout in
npb shares **one persistent progress tree** (`live::Tree`/`live::with_live` in
`src/live.rs`) spanning the whole pre-build run — a refresher thread redraws it at
a steady 100 ms off lock-free per-node atomics that the workers bump. It is a
tree: each piece of network or nontrivial work (`fetch`/`download`, `enumerate`,
`evaluate`, `tests`, `instantiate`, `check`, `probe`) is a top-level node the moment npb
learns it needs it — nesting a system level (always, one system or many) and
the per-side commit _display_ (`Rev::display`, §6: the friendly name of the tree
actually evaluated — `master`, `HEAD`, `merge(a, b)`, `#431 merge` — never a
resolved sha unless the user typed one) — and cached/no-op work never appears at
all, so a fully-cached run shows nothing. Nodes only change: blue _waiting_ →
yellow _running_ → green _done_ (state colors, on the label; a plain middle
count where one applies, with a dim ` / total` or shard-`NN%` column alongside it
while running — `enumerate` carries just a color, `evaluate` the `NN%` since its
true drv total is unknowable), never disappearing. Each line is truncated to the terminal width (one line, one
row) and the live frame is windowed to the terminal _height_ — when the tree
outgrows the screen the last rows are kept (the running frontier and the phases
ahead of it, since earlier phases finish first) and the folded head collapses to
a dim `⋯ N more`, so the relative-cursor redraw never desyncs; the frozen reprint
is plain scrollback and not windowed. When the tree finishes it freezes
into scrollback, a dim separator fences it from what follows (rom's build display,
then the report — the same separator between each), and the build proceeds
(§5, rom's own display, not this tree). Persistence stays path-specific (§4): the full eval assembles a flat
file, `tests` returns rows for the per-package SQLite cache. A fully-cached
re-run touches no `nix-eval-jobs` at all. Caching matters here because evaluating a test's drv
means evaluating its whole derivation graph, and a `nixosTest` in `passthru.tests`
pulls in an entire NixOS system — seconds and hundreds of MB _per test_ — so a
changed set with a few dozen server/library packages is a minute of evaluation
that would otherwise repeat on every run, defeating "instant when cached". It
lives in SQLite, not a flat eval file, because the access pattern is
keyed/incremental (§4).

## 7. Cache facts — the one remote signal

The only remote fact `npb` gathers is **narinfo presence** on `cache.nixos.org`:
`HEAD /<out-hash>.narinfo` for **every output** of the drv → is this exact drv
fully substitutable? (All outputs, because the recorded fact stands for the
whole drv; substitution is per-output, so one missing output would still force
a local build.) It is drv-precise and drift-free, but **success-only** (a
404 conflates never-built / failed / GC-evicted — it can never assert a
failure). A hit is recorded as a plain `Built` observation — deliberately
indistinguishable from a local success, so the one flakiness rule (a success
outranks failures) covers both — and a later run
skips the probe; a miss records nothing (re-probing is cheap, and cache state
can change under us). Hits are **committed in batches as they land** — not one
autocommit per hit (fsync-bound in WAL at ~200 rows/s, so a mass rebuild's tens
of thousands of hits would cost minutes of pure sync), and not one batch at the
very end (a ^C would lose it all). The probe pipeline resolves outputs and HEADs
concurrently across workers, but the verdicts stream back to a single consumer
thread that owns the store; it coalesces whatever has buffered into one
transaction per burst, self-tuning to the write rate. So a ^C keeps every
committed batch and a restart re-probes only the rest — the probe analogue of
§5's per-outcome commit, minus the sync cost. Ground truth for anything a
narinfo can't answer is a **local build** (§5).

> Why not Hydra? The public hydra.nixos.org API has **no reverse index** from a
> store path to a build (search is name-keyed, 500s on paths; no `/store-path`
> endpoint). Its forward job endpoint (`/job/.../latest`) returns the _latest_
> build's drv, which routinely **drifts** from ours — so it can't be keyed on
> without inventing false regressions. `npb` dropped it.
>
> Upstream opportunity (separate): Hydra already indexes `BuildOutputs.path` and
> `Builds.drvpath`; a small PR adding an exact `drvpath`/`path` lookup would give
> a real reverse endpoint (surfacing failures + cached flags), which `npb` could
> then consult in place of a local build for drvs Hydra actually built.

## 8. Reports

Markdown, grouped by the **delta** each attr underwent. Each side reduces to one
of six states — `✅` built, `❌` failed (direct), `🚫` blocked (a dependency
failed — the transitive/cascade case, kept distinct from a direct failure), `⏩`
threw (present in the eval but broken/unsupported/insecure under the profile, or
forcing such a dependency, so it didn't evaluate to a drv — §6; a pure eval fact,
never dependent on build history, and distinct from `➖` absent), `➖`
absent (no such attr on that side — a _known_ fact, never a `?`), `❔` unbuilt
(has a drv but no fact yet — since builds always run, only the build phase's
accepted gap of §5: a target nix never reached with nothing verifiably failing
in its closure). A section is one `(base, head)`
state pair, and its header **is** a composable `before → after` token (one emoji
per side) — no per-row glyphs; the section a row lands in carries all the meaning.
Of the 6 × 6 = 36 pairs, **34** can appear in a _delta_ report: every combination
except the two the diff can't see at all — ⏩→⏩ (a `None` drv on both sides is no
change, §6) and ➖→➖ (an attr in neither eval is never a row). Every other pair,
including ⏩→➖ and ➖→⏩, is reachable. A **selection** (`-p`, §6) reaches all
**36**, because it reports every attr it was named rather than every attr that
changed: an attr that throws on both sides is still the answer to a question
someone asked, and ➖→➖ is how a `-p` that resolved to nothing — a typo, or a path
that isn't on either tree — shows itself.
Sections are ordered **worst-delta-first**: each state has a goodness on the
build-outcome axis (`✅` > `⏩` > `🚫` > `❌`, with `➖` absent slotted just under
`✅` as _new_/_gone_), and a section sorts by the signed delta
`goodness(head) − goodness(base)` ascending — so the steepest regression
(`✅→❌`) leads, unchanged pairs sit in the middle, and every improvement trails;
equal deltas break by a worse current state. `❔` unbuilt has no fact to compare,
so any side still `❔` sinks to a final tier. This is a linear extension of the
product order on `(base, head)` — the whole `worst→best` ordering is _computed_
from state goodness (`priority` in `src/report.rs`), not a hand-kept table.
Each section is folded in a `<details>` (an earlier draft opened changed-state
sections by default; all-collapsed read better). Attrs that share a derivation
are collapsed onto one line (`a = b = c`, shortest attr first), like
`nixpkgs-review`'s aliases — npb gets this for free from its drvpath keying.

An `npb` run is not merely read-only: with defaults (`head` = `HEAD` merged onto
the `master` tip; or the PR merged onto its base branch under `--pr`; or the
merge-base under `--no-merge` — §6) it **builds both sides of the changed
set** (skipping anything already known or substitutable), so a fresh report has
a real state for every row rather than a wall of `❔`.

The heading links `npb` to the source tree the binary was built from —
`https://github.com/samestep/npb/tree/v<version>`, from the `URL` const in
`src/main.rs`, whose `<version>` is the crate's own (`CARGO_PKG_VERSION`), i.e.
the release tag. `--version` prints that version and nothing else (plain clap
`version`), so a report and the binary that produced it name one release. This is
npc's `--version` scheme: released versions are the granularity npb is
identified at, and no build-time revision is baked in — the packaging stays a
pure function of the source tree, and a report's provenance is a tag anyone can
fetch rather than a commit that may only exist in one clone.

**Every report carries a copy-pasteable reproduction command** (a `sh`
block under the heading, `repro_command` in `src/main.rs`), followed by a
`<details>` glossing every glyph, so anyone
can re-run `npb` on the _exact same changeset_ — not the ambiguous invocation the
author happened to type (`npb` alone means a different changeset per machine and
day), but the resolved identity. A one-line command is shown **unfolded**, so a
reviewer sees at a glance whether the run was narrowed or reshaped (a `-p`
selection, an `--overlay`, an `--allow-*`) without having to think to expand
anything; only a multi-line command — an embedded `--patch` diff, or an overlay
containing a newline — is folded in a `<details>` whose summary names the
flag(s) responsible. For the same reason the echoed flags come **before**
`--base`/`--head`: two full shas would otherwise push them past the right edge
of the code block. Every form runs `npb … --base <sha> --head <…>`
on a **pinned base** and a head whose **tree** is pinned: because the eval is
tree-keyed and the synthetic merge is deterministic (§6), that reproduces the
review byte-for-byte, and npb re-mints the merge itself — the command never names
a synthetic (local-only) commit. Only report-shaping flags are echoed
(`--no-merge`, the profile's `--allow-broken`/`--allow-unsupported`/`--allow-insecure`
and each `--overlay` in order, `--no-tests`, each `-p` of a selection (§6), and an
explicit `-s` per system, since the default system is host-specific); `--retry`
and the eval-sizing knobs don't change the changeset, so they're omitted. Every
user-supplied value among them (an overlay, a `-p` attr path, a system) is one
shell word, single-quoted unless it is made only of characters no shell treats
specially (`shell_quote`) — so `-p 'texlivePackages."texlive.infra"'` keeps its
quoted element, while `-p hello -s x86_64-linux` reads as typed. What varies is only how the
_head_'s tree is recovered on another machine:

- a committed / explicit head is already a fetchable commit → `--head <sha>`;
- otherwise (a `--pr` head or an uncommitted working tree) the head has no
  durably-fetchable commit, so it is **rebuilt** by `--patch`: npb applies a diff
  onto the resolved head (`--head`, else `HEAD`) in a throwaway index and
  `git commit-tree`s the result — the same reconstruction the live working-tree
  capture does internally (§6). The rebuilt commit's _sha_ differs from the
  original, but its _tree_ is identical, which is all a tree-keyed eval needs, so
  we never depend on an ephemeral sha. `--patch` takes one of two diff sources
  (disambiguated by Nix path syntax — a `/` means a path, else a compare
  expression):
  - **`--pr` with an explicit base** → `--base <B> --head <B> --patch <fork>...<head>`
    for text, or `--patch /dev/stdin` with the embedded fork-to-head diff for
    binary changes. The live review and the reproduction use the same pinned
    patch and anchor. Both use the same heading label as an explicit
    `--patch` review. A warm replay can reuse the patch-tree cache populated by
    the review.
  - **`--pr` without a base override** → `--head <fork> --patch <fork>...<head>`,
    a GitHub compare expression npb downloads (via its own `ureq`, no `curl`) as
    `compare/<fork>...<head>.diff` and applies onto the fork. `fork` is the PR's
    merge-base, a durable base-branch commit. This is **force-push proof**, which
    matters because nixpkgs PRs rebase constantly: GitHub retains a PR's commits
    by sha in its fork network, so the pinned compare resolves even after the
    branch has moved. It is why we _don't_ `git fetch refs/pull/N/head` (that ref
    tracks the _current_ tip, so the reviewed sha vanishes on a force-push) and
    why we don't try to recreate the exact commit from a `*.patch` (`git am`
    can't — a patch carries no committer identity/date or parent, so the sha
    differs anyway; the tree is what we need). One download covers a multi-commit
    PR (a net diff, not per-commit patches). A fetch failure at reproduction —
    an unreachable sha — is fatal, rather than a silent mis-review. (npb re-mints
    the merge from `--base merge^1` and the rebuilt head, so base drift is still
    reflected exactly as in the review.) **Heading label:** because the anchor
    `<fork>` _is_ the compare's first endpoint and the merge-base, applying
    `<fork>...<head>` onto it reconstructs exactly `tree(head)` — so the reviewed
    side is `head`, and the report names it `head` (not `<fork> \*`), byte-for-byte
    matching what the original `--pr` run's heading showed (`compare_head_display`
    in `src/main.rs`). The `\*` synthetic-head marker is kept only for a compare
    applied onto a _different_ anchor (a user's `--patch A...B` onto `HEAD`), where
    the head really is a rebased edit rather than a real commit's content. The
    reproduction _command_ is identical either way — only the heading text differs.
    **Exception — binary changes:** GitHub's
    text `.diff` can't carry a binary blob, so a PR that touches binary files
    would emit a repro that fails at `git apply`. npb detects this (`git diff
--numstat` shows `-\t-` for a binary file) and falls back to an embedded
    `git diff --binary <fork> <head>` — it has the PR head locally (`merge^2`), so
    it builds a binary-capable diff that reproduces offline (see the embed bullet).
    The compare form is kept for the common text-only PR, where it stays compact.
  - **a compare `--patch A...B`** → `--head <sha> --patch <shaA>...<shaB>`, the
    same compare form, but with both endpoints pinned to immutable shas
    (`pin_compare`) before either the review's download or the repro is formed. A
    raw `A...B` echoed into the repro would name whatever `A`/`B` are (e.g.
    `<sha>...master`), and re-fetching `compare/A...B.diff` later resolves them
    against the _current_ tips — a different diff, applied onto the same pinned
    anchor, silently reviewing a different tree while still exiting zero. Pinning
    both sides keeps the compare compact and re-fetchable yet immutable. An
    endpoint that is already a full 40-hex sha is content-addressed and immutable
    on its own, so it passes through as-is _without_ needing to exist in the local
    clone (`pin_endpoint`) — a compare can thus name a commit the clone never
    fetched (a fork's PR head, say) that GitHub still resolves in its fork
    network. Any other name (a branch, tag, short sha) is resolved in the local
    clone, so a name the clone lacks is a hard error, not a drift.
  - **working tree, or a file `--patch <path>`** → `--head <sha> --patch /dev/stdin`,
    where the diff has no durable re-fetchable identity (a local, unpushable
    working tree, or a diff file that won't exist elsewhere), so it rides along in
    the report as a heredoc piped straight in (`/dev/stdin` is just a path npb
    reads — no `-` special case). (For the working tree, fully-untracked files are
    excluded, the same `git stash create` limitation the live capture has — §6.)

When a patch or working-tree snapshot has the same tree as its committed
anchor, the report pins the anchor with `--head <sha>`. If a PR's tip has the
same tree as its fork point, an ordinary PR report pins the fork point, which
is reachable from the pinned base. A report with an explicit base pins the
selected base as its head. Older reproduction commands containing a blank
patch or a compare of a local commit with itself also apply an empty diff.

**The compare download is cached, so a warm re-run is offline.** The scenario
that matters: person A posts a `--pr` report; person B pastes its repro command
(`… --head <fork> --patch <fork>...<head>`), runs it, then runs it _again_ — the
second run should touch no network. The `patch_tree` table (`src/store.rs`) maps
`(anchor, sha-pinned expr) → the head tree` npb reconstructed by applying that
compare onto the anchor. On a re-run npb looks it up (`resolve_compare_head`) and
**re-mints the synthetic head over the cached tree** instead of downloading — the
tree's git objects are still in the clone, held by the `refs/npb/worktree` the
first run wrote. Everything downstream (the merge, the tree-keyed eval, the
drvpath-keyed facts) is already cached, so the re-run is fully offline. Three
properties make this the right shape: it keys only on `(anchor, expr)`, both of
which are _in the reproduction command itself_, so it needs **no knowledge of the
original `--pr` run**; it stores **only a tree hash, never the diff** (no patches
in `~/.cache/nix-npb`, mirroring the no-patch-in-the-command choice above); and it
is re-derivable — if `git gc` has meanwhile reclaimed the tree, `commit-tree`
fails and npb simply downloads again (`--clean`/eviction likewise just costs a
re-download). It does _not_ cover a re-run that must **build** a drv it doesn't
yet know: building `fetchGit`s the head, which needs the tree _objects_, and a
hash isn't the objects — that path reconstructs from the diff (a download). But
that is new work, not re-running a finished review, and needs the network anyway.
(An embedded-diff repro would make even that offline, and a fresh machine's _first_
run too, but at the cost of a long diff in every `--pr` report — deliberately not
chosen.)

**Resolve mutable refs once.** A branch or `HEAD` can move mid-run, so npb
resolves each such ref to an immutable sha exactly once and thereafter passes only
that sha: the `--patch` anchor is resolved a single time, up front, then reused
for both the head it builds and the anchor it prints, and a compare's two
endpoints are pinned once (above) and reused for both the download and the repro.
Re-resolving the _same_ ref a second time would reintroduce this class of bug: the
head reviewed and the identity printed could disagree. A full sha re-checked
downstream is harmless — it is content-addressed and cannot resolve to anything
else.

Making `--patch` a real flag (rather than emitting the throwaway-index/`apply`/
`commit-tree` dance as shell) keeps the commands to a single `npb` call with no
external binary, and `--patch` is independently useful — "review a diff, or a
GitHub compare range, on top of a base." Its compare form is a deliberate
network fetch — but a _cached_ one (above): npb's network use is now narinfo
probes (§7), the `--pr` ref fetch, and a `--patch <A...B>` download _on a cache
miss_ — all explicit; the path form, a warm compare re-run, and every other flag
stay offline.

## 9. Build order (spine first; resist features until the spine carries weight)

The spine is implemented (✓).

1. ✓ cached `eval(commit, system)` → attr→drv map (`nix-eval-jobs`), evals run
   in parallel with an OOM-recovery ladder (§6).
2. ✓ the two-way diff: a base-branch tip vs the head merged onto it (a synthetic
   merge npb always mints locally — even under `--pr`, so a review and its repro
   compute the identical merge; §6), or the merge-base under `--no-merge` (§6).
3. ✓ the drvpath-keyed observation store + `BuildPolicy` + a local build driver
   that consults/appends it: one batched `nix build` monitored by rom, parallel cache probing,
   `DepFailed`/cascade detection.
4. ✓ `Cache` facts (narinfo), recorded as observations.
5. ✓ Markdown report classifying the changed set, building both sides first so
   there are no `?`.

All of the above is driven by a single `npb [base] [head]` command (the
eval/diff/build/report primitives are internal modules, not subcommands).

Open refinements: remote-builder fan-out; a `Local`-vs-`Cache` fidelity probe
(from-source build vs. substitution).

**Considered direction — a per-system pipeline over the whole pre-build graph.**
Today the phases up to the build run as global barriers: _all_ pairs enumerate →
_all_ eval → _all_ diffs → _all_ `tests` → _all_ instantiate → probe → build. But
the real dependency graph is a fixed pipeline replicated per system and side —
`enumerate(c,s) → eval(c,s)`, then `diff(s) → tests(s) → instantiate(s) →
probe(s)` — with systems independent until the report. So a straggler (one slow
system, or a giant `haskellPackages` shard) stalls every _other_ system's
downstream phases behind it, even though they are data-independent. A pipeline
executor (à la a per-item `pipeline()` with no barrier between stages) would let a
fast system flow all the way to the build while a slow one is still evaluating —
the same "small atoms, drain idle slots, no straggler phase" argument as §6,
lifted from _within_ eval to _across_ phases. Two constraints shape it, and are
why this is **not** one universal worker pool:

- **Resource dimensions don't share a limit.** Eval/instantiate/enumerate are
  RAM-bound (the `slots`/AIMD queue above); the narinfo probe is network-bound
  (64 reused connections, no OOM notion). One pool can't serve both — the executor
  needs _typed_ resource pools, with the eval scheduler being the RAM pool.
- **The build barrier is a soundness constraint, not a nicety** (§5): a build
  co-scheduled with eval workers risks an OOM-killed build recorded as a false
  `Failed`. So "everything up to builds, concurrently" is exactly the right cut —
  the probe (network) may overlap freely, but no build starts until the RAM-heavy
  eval-class work has drained.

The prize is concentrated in the **cold-cache, multi-system** case; in the
warm-cache iterative loop npb is built for (§1) eval is instant and little
cross-phase slack remains, so this is gated on cold multi-system runs actually
hurting in practice — it is _not_ a general task-graph engine for what is really a
regular pipeline. The near-term, unconditionally-worthwhile piece of it — one
shared persistent progress tree (`live::Tree`, driven through `live::with_live`)
that every phase feeds nodes into — is already done (§6); the executor is the part
deferred until the cold-run wall-time justifies it.

One **display** slice of the pipeline is implemented ahead of the executor: the
`tests` phase's nodes appear per system _as each system's eval lands_, not after
a whole-set barrier. The instant a system has both its base and head eval files
(cached up front, or cold once evaluated), `run_phases` computes that system's
diff and — while the other systems are still evaluating — reveals its `tests`
leaves as blue/waiting nodes, spliced into the tree in fixed system order (a
later-ready system that sorts earlier is inserted _above_ an already-present one,
via `live::Tree::insert_sorted`; a system with no test-misses never appears). The
signal is a per-`(commit, system)` callback (`eval_two`'s `on_eval_done`) fired as
each eval file is written, plus an up-front firing for systems already cached;
the work runs off a coarse mutex on the eval worker threads (its `Store` lives
inside because `rusqlite` is `!Sync`). Crucially this is _display only_ — the
test-listing jobs themselves still run as **one grouped scheduler pass after all
eval finishes** (`eval::eval_tests` over the pre-created leaves), so nothing is
co-scheduled with eval; only the tree's appearance is early.

**Resolved gotcha (root-caused) — `nix-eval-jobs` restarted its worker after
every job on macOS.** The ~100× darwin slowdown (measured ~1.5 attrs/s on an
`aarch64-darwin` VM vs ~155 attrs/s on `aarch64-linux`, same hardware) was a
units bug in `nix-eval-jobs`' worker-restart check (`shouldRestart`,
`src/worker.cc`): it compared `getrusage`'s `ru_maxrss` against
`--max-memory-size` (MiB) × 1024, which is correct on Linux (`ru_maxrss` in
KiB) but off by 1024× on macOS (`ru_maxrss` in **bytes**). The effective cap
became `--max-memory-size` _KiB_, every worker tripped it after its first job,
and each job paid a fork + full nixpkgs re-import (~0.6 s each; also why "huge"
MB values didn't help — 999999 MB still read as ~1 GB). It was never a GC or
eval-engine problem: with the cap compensated ×1024, the same darwin VM
evaluated _faster_ than the Linux VM (7671 vs 5134 attrs/30 s, one worker).
Reported as [nix-eval-jobs#425](https://github.com/NixOS/nix-eval-jobs/issues/425)
and fixed by [nix-eval-jobs#426](https://github.com/NixOS/nix-eval-jobs/pull/426).
nixpkgs' `nix-eval-jobs` has included the fix since 2.35.0 (§4), so `stream_jobs`
(`src/eval.rs`) now passes `--max-memory-size` unscaled on every platform — the
former ×1024 macOS workaround is gone.

## 10. Resolved questions

Recorded for context:

- _Eval cache key_ → `(tree, system)`, on the git _tree_ not the commit (the
  eval depends only on source content), so a rebase/amend or a committed
  working tree is a cache hit and the uncommitted working tree is reviewable
  (§6); not a can of worms because `npb` owns the fixed config. No version tag —
  the format is held fixed rather than versioned, evolving only in ways an old
  and new npb both tolerate (§1); never a delete-and-regenerate, never a
  migration.
- _Concurrency_ → not handled. One machine is the driver and keeps its store
  local; multiple drivers keep independent stores, exactly as the Nix store
  already works. The append-only design stays friendly to revisiting this.
- _Cache facts lifetime_ → append-only observations, no eviction/TTL. A probe's
  `Built` observation records the drvpath, so staleness can't affect correctness (§3).
- _Remote facts_ → narinfo on `cache.nixos.org` only; Hydra was dropped (§7).
- _Storage_ → SQLite (`npb.sqlite`) under `dirs::cache_dir()/nix-npb`; all re-derivable cache (§4).

## 11. Progress display: color, interactivity, and the build monitor

The pre-build progress tree (§6, `live::Tree`/`with_live`) and the build monitor
(§5, `rom`) key off **one** predicate, resolved once through the `console` crate:
`live::colors_enabled` (→ `console::colors_enabled_stderr`, honoring `NO_COLOR`,
`CLICOLOR`, `CLICOLOR_FORCE`, and the TTY). It gates **both** color _and_
interactivity — the two are deliberately fused: rather than a third
monochrome-redraw mode, `NO_COLOR` takes the exact same plain path as a pipe.
(The informal `NO_COLOR` standard is strictly _color only_, so treating it as
"non-interactive" is a small deliberate over-reach for simplicity — one fewer
mode to carry, and a `NO_COLOR` user on a TTY still gets clean, readable output.)

So the pre-build tree has two modes, rendering the same node lines:

| stderr                                | mode                                                                                                                                                                                  |
| ------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| a color TTY                           | **interactive** — redraw in place, colored, windowed to the terminal height (overflow folds to a dim `⋯ N more`, §6); frozen to scrollback at the end                                 |
| piped, CI, an AI agent, or `NO_COLOR` | **plain** — no color, no cursor moves; each node's line printed once the moment it completes (a leaf on green, its parent headers lazily just before it), a resting footer at the end |

The plain append log (`Tree::emit_completed`) exists so a non-interactive run
gets _incremental_ output — and survives a mid-phase `^C` — where the redraw
would be silent until a final dump. It reads like the final interactive frame
minus color and animation, in completion order (the phases finish in order, so
the sections don't interleave).

The **build monitor** follows the same color axis. When colorizing,
`batch_build` feeds Nix's `@nix`-prefixed `internal-json` stream to `rom` in its
default input mode. In plain mode, it renders a `building`/`built`/`failed`
append log with two columns, the event kind then the full `.drv` store path.
Both modes parse the same events to record each drv's outcome incrementally
and preserve the ^C-safety of §5.

The flake uses `pkgs.rom` from its locked Nixpkgs. This includes the
live-redraw fix for tmux and GNU Screen.
Rom handles large build plans without the graph-ingestion slowdown tracked in
[nix-output-monitor#303](https://github.com/maralorn/nix-output-monitor/issues/303).

**Shell completions are generated by the binary, not maintained beside it.**
`--completions <shell>` (`clap_complete`) prints a script for `bash`, `elvish`,
`fish`, `powershell`, or `zsh` on stdout, so a completion can never drift from
the parser the way a checked-in script would; the Nix build runs it at install
time (`installShellCompletion` in `flake.nix`) and any other packaging can do the
same. It is `exclusive`, like `--clean` (§4) and for the same reason — both are
standalone actions that review nothing, so a review knob alongside either is a
mistake rather than a combination, and one attribute per flag can't be forgotten
by a knob added later. It returns before `cacheversion::ensure_current`, so a shell
sourcing it at every startup does no I/O, and generating it inside a build
sandbox (no writable `HOME`, no `nix` on `PATH`) works.

**The tools npb shells out to are absolute paths baked in at compile time**, not
names resolved on `PATH`: `GIT_BIN`, `NIX_BIN`, `NIX_STORE_BIN`,
`NIX_INSTANTIATE_BIN`, `NIX_EVAL_JOBS_BIN`, and `ROM_BIN` come from `flake.nix`
(`binEnv`) into the consts at the top of `src/main.rs`, and every `Command::new`
names one of those — npc's scheme, and the reason npb needs no wrapper script
around its binary. Three things follow. A run uses the Nix it was *packaged*
against, so the ≥2.35 requirement §4's disk story rests on is a property of the
build rather than a hope about the caller's `PATH` (a user's 2.34 `nix` in front
can't quietly reintroduce the ~400 MB source copy). npb adds nothing to the
user's environment: `nix shell github:samestep/npb` puts `npb` there and not a
second `nix`, `git`, or `rom`. And the store paths in the binary's own strings
are what keeps the closure alive, so packaging is one `buildPackage` with no
`wrapProgram` and nothing to keep in sync.

A packaging is free to set those variables to **bare names** instead and provide
them on `PATH` with a wrapper — npb calls whatever string it was given, so this
works and is sometimes the better trade: `env!` resolves at compile time, so an
absolute path means one whole npb build per variant of a tool (nixpkgs builds npb
against C++ Nix and each `lixPackageSets` lix, where a wrapper would otherwise
rebuild nothing). The only code that inspects the strings is `rom_path` below,
which leaves a non-absolute one alone.

Two deliberate exceptions. `rom` is handed a `PATH` with npb's `nix` directory
prefixed (`rom_path` in `src/build.rs`) so its `nix path-info` output checks and
dynamic-derivation lookups use the same Nix client as the build. The prefix
also lets rom find Nix when the caller has none on `PATH`. Other tools reach
their helpers through paths fixed at their own build time (nix's own closure,
git's `GIT_EXEC_PATH` libexec, nix-eval-jobs re-execing itself for workers).
And macOS' `sysctl` (the memory probe in `src/eval.rs`, §6) stays a bare name.
It is an OS tool, and the probe already falls back when it fails.
