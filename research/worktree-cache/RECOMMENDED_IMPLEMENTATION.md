# Shippable changes and storage contract

**Pre-implementation proposal at `e04d0673`.** For what shipped and how it is
configured, see [cache controls](../../docs/CACHE.md) and
[implementation checks](VALIDATION.md#implementation-checks).

Proposed sequence, not a release commitment. Each numbered item is an issue
with an observable exit condition. Paths below `crates/polint/src/` unless
noted. No new workspace crate, daemon, remote cache, parallel analysis engine
or raw AST API. Keep using `CacheAnalysisCache` → adapters → `AnalysisDb` →
the existing typed SDK views. A cache miss can cost time, never weaken a
precision tier, suppress a setup diagnostic, change evidence or invent facts.

## 1. Measure the live format and fix independent races

**First vertical slice, local default.** Add separate counters for layer hit,
file hit, new objects/bytes, orphan/legacy bytes and refusal reason in the
existing benchmark/diagnostic plumbing. Report bytes by family in `cache
status` without reading every payload (metadata-only fast path, deeper
inventory on request). Distinguish logical, charged, pinned, temporary and
reclaimable bytes, including currently invisible `calls`/`sidecar`; label
scopes, do not add them to CI by accident. Keep pathful debug output out of
rule diagnostics and stored facts.

- In `ts/types/client.rs::run_cached`, bound reads and publish decoded bytes
  by private same-directory temp + atomic persist. Bound Go reads too; stop
  deleting files on transient errors. Use the existing `repo_fs` protections.
- In `cli/mod.rs::write_review_changeset`, hold a private unique tempfile
  through the last child, delete on drop, no concurrent hash-path overwrite.
- Fix `CacheLayout::prune_category` union accounting. For legacy roots, offer
  explicit quiescent cleanup of obsolete formats, not eager recursive
  migration. No cross-version deletion based solely on a decode error.
- Tests: two simultaneous identical reviews, TS writer interrupted at every
  step, combined age/size selection, same SDK diagnostics for bypass and hit.
  Compare actual 0.6.0 cold/second-run/one-edit footprint before setting gates.

## 2. Split routing and prove portable identities

**Before any shared writes.** Replace `Cache`'s basename/sibling inference
with resolved handles: local workspace layout, fact store (explicit allowlist),
and independent host store. Keep `CacheLayout` the composition point.
Resolve once at the CLI/runner boundary, pass the **resolved mode** explicitly
to spawned hosts (`apply_local_rule_host_env` sets the legacy variable even
when unset upstream). Thin and direct runners must agree. Keep the existing
local path and benchmark constructor valid; `--no-cache` does no fact-store
discovery, I/O, touch, cleanup or locking.

| Proposed precedence, highest first | Behavior |
|---|---|
| `--no-cache` | Bypass analysis, not Cargo or required review transport. |
| CI (`CI`/`GITHUB_ACTIONS`, explicit Action mode) | Checkout-local, never import into or save from a user store. Preserve explicit legacy root, with current Action warning/skip. |
| User-supplied nonempty `POLINT_CACHE_DIR` | Preserve legacy all-local layout rooted there, including relative semantics. No automatic external sharing. Warn if combined with a conflicting new mode. |
| `POLINT_FACT_CACHE=local` or pilot not enabled | Checkout-local. Invalid values never widen scope. |
| `POLINT_FACT_CACHE=auto` (later default for local Git) | Verified user cache on local storage, scoped below. Unsupported layout, missing Git/home, failed owner/ACL checks or unreliable locks: local fallback, never a global anonymous namespace. |

Keep budget/mode out of semantic keys. Use process/user settings, not
repository-controlled paths or budget overrides for a machine-wide resource.
Reuse the platform resolver and lock primitives from `cache/rules_store.rs`,
`cache/rules_budget.rs` and private-directory checks from
`subprocess/embedded_cache.rs` without mingling data with executables.

```text
<user-cache>/polint/
  store/                         existing trusted rule-host binaries
  facts/                         private owner, version-independent budget
    control/                     stable lock files, accounting, last sweep
    v1/<family-id>/
      analysis/ab/<record-id>    parser objects only
      layers/manifests/ab/<id>   one immutable generation per full key
      layers/blobs/ab/<id>       immutable payloads within family
<checkout>/.polint/cache/        existing local-only data, or full fallback
```

- Resolve `git -C <root> rev-parse --path-format=absolute --git-common-dir`
  and `--show-toplevel` with bounded invocation/output; reject mismatched
  environment overrides, bare or ambiguous roots. Require analysis root under
  that worktree. Canonicalize both; hash platform-tagged, length-framed native
  common-dir bytes + relative project subdirectory + namespace version.
  Use the digest as a directory name, never write into Git metadata. Include
  the primary checkout; **not** branch, commit, transient worktree root,
  `.git` indirection file or remote URL. Reclone-in-place is not a trust
  transition detector: strong keys still apply; isolate untrusted jobs/users.
- Owner-private parents, directory handles, no-follow/reparse checks down to
  leaves, fixed hex names, no user-controlled joins, private same-filesystem
  temps. Reject invalid path encoding, `..`, rooted/drive/UNC paths, symlink
  escapes, duplicate normalized names and case/Unicode ambiguities; don't
  case-fold distinct source identities. Use normalized repo-relative logical
  location fields. Rehydrate at consumption only where the API needs an
  absolute path, from the **current** root. Do not rewrite literal program
  strings, external module specifiers or diagnostic text by substring.
  Unclassifiable machine-generated paths/messages → local-only or recompute.
- Precompute and compare the full expected key; no sibling substitution.
  Use domain-separated length-framed SHA-256 (already an engine dependency)
  over the **source bytes**, not SHA-256 of the existing short hash. Reuse the
  discovery read; no extra file reads or source clones. Include language,
  relative path, source type/parser options, parser/grammar/schema, producer
  identity (engine version + cache ABI, build/features, dev revision or local
  fallback). Initially retain current config/rule/plan salts on file keys and
  full current layer inputs plus a strong sorted file-set digest. Use original
  canonical inputs, not merely widened weak fingerprints. No reliance on a
  name hash as proof of the content.
- Versioned envelope: kind, key, format, codec, encoded/decoded lengths,
  independent digest of canonical uncompressed bytes, then payload. Validate
  lengths before allocation, checksum, schema, row IDs, spans, expected file
  set, diagnostics and provider output identity **before mutating the DB**.
  Preserve logical provider digests used downstream; physical storage or
  compression must not change them. Keep 16/256 MiB or tighter decoded limits
  on both write and read, clamp counts/nesting/window, reject trailing data,
  oversized declarations and truncated frames. Integrity is not authenticity.
- Admit Go and TS syntax only after validating their paths, including nested
  fields in `internal_core/diagnostic.rs::Diagnostic`. Use representative
  `Imports<'_>` and `Functions<'_>` consumers and real parser errors for
  cross-root equivalence. Keep other JSON memos, sidecar replies, `calls`,
  SQLite, extension-dependent outputs and targets local. Don't double-write a
  full local syntax copy on a shared hit or a temporary admission failure.

## 3. Replace sibling eviction with bounded generations

**Ship together for a given store.** A switch that only removes
`evict_stale_manifests_for_key` trades thrash for unbounded growth. Implement
the following first in an isolated versioned store. Reuse the same protocol
for local mode where possible. Do not place new files under directories that
old versions enumerate and delete as unreadable. Keep CI's versioned local
subtrees under the paths it already archives. Replace the tests asserting
destructive sibling removal with A/B/A co-residency and explicit trim tests.

### Data plane

1. Lookup by full key in a two-hex-prefix directory. A missing file is a miss,
   **no directory scan**. Validate a manifest and referenced blobs under a
   short shared store lease through reading bytes, not through execution of
   rules. Batch loose reads in bounded groups. Decode out of lock using owned
   bytes. Missing, unsupported or corrupt data → recompute. Queue bad object
   identities for revalidation, never unlink the observed pathname later
   without an exclusive lock and recheck. Don't mutate a partially restored DB.
2. Compute outside locks. Publish under shared lease, file/pack objects first,
   manifest last. Atomic no-clobber publication or equivalent per-object
   serialization. Concurrent same-key writers verify the winner. Different
   answers for one semantic key → quarantine, counter and recompute, not
   last-writer-wins. Validate/republish referenced existing objects during
   this lease; GC may have run since computation. Do not admit negative
   results for missing setup, partial failures, timeouts or unknown versions.
3. Don't touch thousands of files on a layer hit. Give each verified root an
   approximate last-use timestamp; update at most hourly via a validated open
   handle, coalesce per batch. For loose hits touch only files actually read
   and only if stale. Prefer compact per-shard touch summaries if measured
   overhead is high. A layer blob is protected by **all** referring manifests;
   the duplicate per-file fallback is independently evictable. A pack used by
   a manifest instead of a self-contained blob is a strong reference.

### Control plane: bounded even under continuous use

Proposed knobs, to tune in the pilot: **2,048 MiB per user for the aggregate
shared fact store**, 80% low water, hourly touches, 14 days idle + touch grace,
daily age sweep, immediate pressure signal. Evaluate 1,024 MiB too. Include
all families and understood format generations, not 2 GiB per checkout or
per category. Budget is charged disk bytes (allocation units rounded up,
minimum per object, include manifests, metadata and staging); not a guarantee
on APFS physical ownership. Reserve control overhead and cap object count as
well as bytes. Executables, private local state, unrecognized formats and
other tools are **not** invisibly covered by this number. Report them
separately. No automatic unbounded mode. Zero disables admission.

```text
lookup or publish: try shared data lease; on contention bypass that batch
publish:           reserve batch bytes/count under short accounting mutex
                   if insufficient credit: flag pressure; skip or trim + retry once
                   stage only reserved bytes, atomically publish, settle credit
maintenance:       elect one collector; try exclusive data lease, never wait on rules
                   reconcile if dirty; trim under pressure or when age sweep due
```

- Stable control locks live **outside** cleanable trees and are never renamed
  or unlinked. Fixed order: maintenance election (collector only) → data lease
  → accounting mutex. No upgrades: release a shared lease before trying trim.
  No locks across subprocesses, parsing, compression or rule execution. A
  pending maintenance flag prevents starvation: new batches temporarily
  bypass while an elected collector drains short leases. Bound this interval;
  if a process dies, OS locks release and the next elected process repairs
  the flag. Readers that lose a race before acquiring a lease just miss.
- Avoid one durable write per hit or file. Reserve conservatively **before**
  writing bounded batches, including temporary copies. Charge reservations
  until unused bytes are returned. Use serialized atomic accounting updates
  with dirty/in-flight markers and checked arithmetic. A killed publisher
  leaves overcharge, not reusable credit. On missing/corrupt counters,
  unclean recovery or inconsistent files, block admission until exclusive
  reconciliation; run periodic physical reconciliation as a backstop.
  If hard crash persistence is claimed, require durable reservations before
  publish or reconcile on restart, including power-loss ordering. No advisory
  protocol can cap arbitrary external writes. Repeated contention, full disk,
  oversized objects, lowered caps or failed deletion must not cause check
  failure, unbounded retries or unlimited staging. Skip persistence, report
  debt and retry on subsequent invocations, including read-only hits when due.
- One collector checks a small last-sweep stamp on entry/exit. Under exclusive
  lease, remove abandoned managed temps and invalid roots; enumerate valid
  manifests and compact reference lists, not decoded facts. Track actual
  live counts per blob. Unreadable/unknown roots never authorize sweeping
  foreign formats. Remove zero-ref orphans, then expired or least recently
  used roots and independent loose entries ordered by `(last_use, stable_id)`.
  Remove manifest first, decrement refs **only after successful unlink**,
  then delete last-reference blobs. Count actual releases once. Never break
  a live reference to satisfy the target. Clamp clock jumps; age is secondary
  to pressure. Reconcile under lock after interruption. Unknown files or
  unremovable data → report and suspend writes if over budget.
- Bound pause time. Start with one infrequent O(objects + references) mark
  and O(roots log roots) ordering, O(objects + references) metadata, no
  payload decoding. At high counts use bounded passes across independent
  family namespaces with resumable cursors and re-mark before deletion; never
  carry stale refcounts across unlocks. Limit discovery work per normal check
  to the stamp/counters plus its own lookups. Skip admissions if pressure
  outruns GC rather than holding all readers during an unbounded sweep.
- `cache status`, `clean` and `prune` must show local vs shared scope and
  take the same locks for changes. Preserve legacy local default destructive
  scope; require explicit family or all-shared intent, dry run and busy/skip
  reporting for shared operations. Prune roots and reachability, not arbitrary
  files. Keep SQLite, build directories and scratch under their own lifecycle
  locks, not this collector. Give **local** sidecar/call stores independent
  byte/age limits, aggregate status and atomic cleanup; the existing two-call
  count isn't a machine-wide bound. Surface checkout-local totals explicitly.

**Exit:** A/B/A under budget hits; 4/8 writers plus GC, reader and interrupted
publisher cannot leave live dangling roots, change answers or exceed admission
credits. Quiescent recovery reclaims orphan debt. See [tests](VALIDATION.md).

## 4. Pilot and cut file amplification

Enable auto for consenting trusted local checkouts only. Preserve layer and
file validation. Once provider dependency tests pass, remove blanket rule,
scope and plan salts **only from pure syntax records**; keep every parser mode
and real syntax option. Allow equivalent file reuse across selected scopes;
still key the layer by exact sorted source membership. Keep rule/options,
profile, capability, ignore, lifecycle, model and extension digests wherever
they affect results. No cached final rule findings. `FileMetrics<'_>`,
`FunctionMetrics<'_>` and `ComplexityMetrics<'_>` can follow after the memo
and ID audit. For `Symbols<'_>`, `References<'_>`, `ModuleGraphFacts<'_>` and
`Calls<'_>` require full dependency/environment and nested diagnostic tests before
admission; continue serving the current local path for these families.

Require each new adapter to declare its portable input set, canonical wire
locations and rehydration test. For example, Python import environments, JVM
classpaths and Rust target/features and generated outputs are candidates for
explicit semantic inputs, not reasons to put checkout paths in syntax keys.
Keep agent-authored extensions local unless their inputs, tool effects,
provenance and validation are captured. A hit cannot bypass an extension
validation or an unsupported-capability diagnostic.

If the [measured gates](VALIDATION.md) fail, compare uncompressed PLFC + loose
records against a **replacement**, not a third permanent copy: immutable
packs selected by stable path hash (trial 256 buckets/language, split oversize
buckets by extra bits). Keep sorted full path, source digest, record offset,
length, codec and checksum; manifest maps ordered file IDs to packs. A bounded
index from full file key to pack/offset enables fallback after edits or changed
scopes; treat as rebuildable hints, verify on every use. On a bucket miss,
reuse unchanged verified rows and parse only new ones. Files not in the same
scope must neither leak into nor disappear from the result. Unchanged packs
share bytes. Ensure no avalanche from shifting dense file IDs. Limit random
read amplification with independent frames. Recompute provider identities
from canonical uncompressed records, not storage order or compressor version.

Benchmark zstd 1 on large independent frames with pooled buffers, 1 vs 3 on
cold packs, no compression on hot path as control. If adding a dependency,
keep it engine-only, upstream crates.io, check build time, MSRV and cross-target
support. Don't compress in place while readers run. Drop an experiment if the
speed/space trade fails; don't expose codec selection as a public burden.

## 5. Migration, CI and default promotion

- Fresh namespace, no symlink migration, no wholesale copy or fallback read
  from arbitrary checkout data. Seed by running the new engine once on main;
  linked worktrees fill only gaps. Old/new binaries can coexist because old
  miss scans cannot see new objects. Offer one-time local legacy cleanup with
  inventory and confirmation only after old writers stop. Roll back via local
  mode; shared data stays removable and never needed for correctness.
- Preserve `action.yml:170–235,240–287`, `scripts/action/resolve-cache-inputs.sh:96–124,250–271`,
  `prepare-build-cache-save.sh`, `crates/polint/tests/github_action_cache.rs:113–312`
  and `cache/mod.rs::cache_layout_matches_the_github_action_contract`.
  Force the proposed local mode in the **run step**, even if action cache
  restore/save is disabled. Preserve explicit legacy-root skip behavior.
  Restore/save `analysis`, `layers`, `derived`, `semantic-store` under the
  checkout, never user stores, locks, scratch, `sidecar` or `calls`. Keep
  `rules-target`/`extensions-target` separate, keyed on OS/arch, environment
  and deps, pruned before save, respecting build-size and run outcome checks.
- The analysis archive key today is OS + installed version + config/rules
  digest under a prefix, **not all analyzed source**, with a version prefix
  fallback and save-on-non-exact-hit even after failure. The archive is a
  seed, not validation. Bump analysis layout salt on incompatible changes;
  verify every restored object. Do not export local results to a user store
  from untrusted PRs or reuse an executable store across trust domains. If
  changing the four paths later, update action, scripts, parity tests and
  `docs/{CACHE,CONSUMER-SETUP,GITHUB-ACTION}.md` together.
- **Promotion decision:** require correctness, bounds and warm latency on real
  workloads first. Only then change the default for trusted local Git and
  document the opt-out. Open owner decisions: 1 vs 2 GiB, trust policy for
  shared developer accounts and self-hosted CI, and whether warm speed merits
  retaining both file and layer copies. No new SDK shape required to consume
  restored facts; the existing typed views must see identical results.
