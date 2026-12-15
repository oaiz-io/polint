# Can two worktrees share `POLINT_CACHE_DIR` now?

**No as a supported all-purpose configuration.** Some syntax results do
relocate. This is not a finding that every cache hit is wrong. It is a
finding that one switch combines engines with different identity, trust,
locking and deletion rules. [Controlled results](MEASUREMENTS.md) reproduce
the hit and eviction cases. The following is a source audit, not a claim that
every possible failure was observed. Paths below are relative to
`crates/polint/src/` at `e04d0673` unless qualified. Symbols are the primary
anchors. See [revision ledger](REPO-INDEX.md).

## First separate three versions

| Evidence | File syntax | Layer storage | On a missing manifest |
|---|---|---|---|
| Measured population, manifests 0.5.0 | JSON (`v0.5.0:go/adapter.rs::analyze_go_source_file`, TS counterpart) | JSON | Same-provider stale manifest removal can leave orphan blobs (`v0.5.0:analysis_kernel/incremental/layer_cache.rs::evict_stale_manifests_for_key`). |
| Reported `2e7b57e9` | JSON | JSON | Confirmed `layer_cache.rs:308` and `:600`: scans and removes invalidated siblings, not their payloads. |
| Checkout 0.6.0 after `dde45f23` | `PLF1` + optional `PLB1` diagnostics | Manifest schema 3 `PLB1`, syntax `PLFC`, other typed payloads binary | Still scans and evicts, now also tries to collect unreferenced evicted blobs and legacy JSON. Does **not** solve coexistence. |

Names such as `read_layer_json`, `write_json`, `payload_digest_for_json_bytes`,
the 100 MB comment at `layer_cache.rs:34`, and `docs/CACHE.md` can mislead.
Follow the actual codecs (`bin_codec.rs:21,118,167,191,264`; `layer_cache.rs:384,462`).
PLFC already parallelizes up to eight chunks for ≥64 rows **inside one file**;
it is not cross-generation chunk reuse. A change to a positional type requires
a schema bump (both `adapter.rs` headers); don't equate equal schema strings
across formats with compatibility.

## Roots, trust and API boundaries

- `cache/mod.rs:115–145,170–206,549–633,799–818`: `CacheLayout::for_repo`
  accepts a nonempty `POLINT_CACHE_DIR` (absolute or relative to the repo);
  `Cache::root` internally means the **analysis child**, not the layout root.
  Sibling derivation by testing for a final `analysis` component would
  accidentally move `layers`, `sidecar`, `calls` and SQLite when relocating
  just the file cache. `POLINT_RULES_TARGET_DIR` overrides **only** the rule
  host, relative to the cache root if relative, not extensions.
- `Cache::default_for_repo` sets `repo_root = Some(repo)` only without the
  override. `cli/mod.rs:4808` (`apply_local_rule_host_env`) **sets the env var
  for the host even on default paths**. Don't infer a user choice from its
  presence in a child. Resolve policy once for `cli/thin_host.rs:148`,
  `runner/mod.rs:1009`, other CLI roots and spawned hosts. `--no-cache` is
  analysis bypass, not a promise of no builds or review transport.
- Loss of the repo anchor does **not** mean all safety checks disappear.
  `cache/mod.rs:389–439`, `layer_cache.rs:513–601` and `repo_fs.rs:1191,1216,1283,1343`
  distinguish repo-relative operations from no-symlink external operations.
  `VerifiedDir` batches descriptor-relative operations on Unix. This does not
  establish owner-only access, trust a CI archive, or cover ad hoc `std::fs`
  I/O elsewhere. User-writable cache data is not authenticated by a digest
  stored with it. Never share across mutually untrusted writers.
- Inputs: `cache/keys.rs:18,56,86` serializes loaded config including missing
  and gitignore state, settings and paths, not `LoadedConfig.root` itself.
  `analysis_plan.rs:661,985` hashes selected metadata/options, capabilities and
  setup, **not all rule source bytes**. `runner/mod.rs:1010–1028` and
  `cli/thin_host.rs:149–174` pass these, not simply `cache/keys.rs::rule_hash`.
  Configured path strings can themselves be absolute. `analysis_kernel/incremental/input_snapshot.rs:18,82,136,215,284,494`
  sorts relative sources and provider schemas, includes lifecycle file digests,
  config, rule/plan and extension details. Errors can include free text;
  tool invocation placeholders are not toolchain identities, `models` is an
  absent component. `analysis/extensions/discovery.rs:53,180` relativizes paths.

## Inventory: every `CacheManagedCategory::ALL` member

The role in `cache/mod.rs:857–900` determines CI grouping, not portability.
The **proposed** disposition is deliberately narrower.

| Category | Key, stored state and relocation finding | Publication, contention, retention → disposition |
|---|---|---|
| `analysis` | Mixed: Go/TS file syntax plus four other memo families below. No baked-in checkout root in normal syntax keys; opaque incoming strings still matter. | Binary batch or atomic JSON; no auto budget for loose files; invalid readers may unlink. Share **only** validated parser records initially. |
| `layers` | Key-indexed manifests → payload digest, provider-specific facts, dependencies, diagnostics; not just syntax. See below. | Blob then manifest, individually atomic, no transaction across both or sibling scan. Share syntax after fixing eviction; evaluate other providers separately. |
| `derived` | `CacheLayout::derived_dir` and category/CI plumbing; no live artifact producer found. `LayerKey` constructors alone do not write files. | Generic status/clean/prune only; reserve, don't assume shareable. |
| `semantic-store` | `store.sqlite3`. Disabled in shipped builds at both inspected revisions (`cache/mod.rs:123,165`, `analysis_kernel/store/mod.rs:1–35,179`, `crates/polint/Cargo.toml` dev-only `rusqlite`). Test `analysis_kernel/incremental/run_manifest.rs:110,258,320` **hashes canonical absolute root bytes** plus config and sorted relative sources; path not stored as plaintext root. | Test backend `analysis_kernel/store/connection.rs:16,43–96`, `generation.rs:195,228,385`: WAL, NORMAL, 250 ms busy timeout, writer lease/transactions and active generation, mirrored Go syntax/metrics. A different root misses and `publish_transaction` rejects an existing different owner (`WorkspaceOwnershipMismatch`). Not today's production bottleneck. Isolate by checkout if enabled. Never unlink live DB/WAL/SHM independently. |
| `rules-target` | `cli/mod.rs:4448–4540,4668,4808`: Cargo outputs, target-local stamp and executable; pathful dep-info, profile and external dependency state possible. `binary_recorded_by_stamp` checks stamp and binary **before** cross-checkout store eligibility; local reuse is premised on a local target. | `TargetLock::acquire` when a store/stamp plan exists, Cargo's own build coordination, `HostLease` shared for use vs exclusive for eviction; no universal cross-worktree run lock. `rules_budget.rs:21–59,80,152` defaults to 4,096 MiB per target, removes only eligible host artifacts, not every dependency. Keep per checkout. |
| `extensions-target` | `analysis/extensions/host.rs:143–157` sets `CARGO_TARGET_DIR` from `CacheLayout`. Native code, path/config-sensitive builds. | No parallel `POLINT_RULES_TARGET_DIR` split for extensions or host-store lease found here. Generic prune can race build/use. Keep per checkout. |
| `review` | `git/mod.rs:39,107,200`, `cli/mod.rs:4219,4335`: normalized diff paths, statuses/ranges in JSON, `changeset-<stable_hash(json)>.json`; **absolute transport filename** passed to child, not a source fact. | `create_dir_all` + direct `fs::write`; identical concurrent reviews can truncate each other's input, leftovers accumulate. Use private uniquely named run scratch held through all children, then unlink. |

### File facts and neighboring JSON records

`cache/mod.rs:21–84` uses `stable_hash([relative_path, content_hash])`, then
config, rule, plan, cache/engine version, schema, parser. `internal_core/diagnostic.rs:1259`
is a 64-bit FNV-style hash with separators, not an integrity boundary.
`core/db.rs:851` accepts both physical and relative paths. `go/frontend.rs:70`
and `ts/frontend.rs:69` pass salts. `cache/analysis_cache_adapter.rs:72,159,182`
selects the binary batch. `cache/mod.rs:458–546` checks 16 MiB and magic; the
adapter checks decoding, schema and facts, **not an embedded path/content/key
binding**. A valid but misplaced same-schema record is not detected by these
checks. `VerifiedDir` atomic replacement prevents a torn normal write, not
that logical substitution or deletion of a replacement after a bad read.

`go/adapter.rs:367,584,680`, `ts/adapter.rs:589,679,703` encode parser facts
and diagnostics. `analysis_api/syntax_facts.rs:238` includes imports, string
literals, tests, spans, etc.; no serialized `SourceFile.path` field. Local
DBs allocate fresh IDs and `path_for` returns relative paths (`go/local_db.rs:76,122`,
`ts/local_db.rs:94,140`). `ts/adapter.rs:399,783` uses physical path for parser
mode, but pinned Oxc `SourceType::from_path` uses filename/extension including
declarations. Go uses source and language-specific syntax. A user-authored
absolute import or string must stay literal. Parser messages are strings,
not proven path-free for every malformed input. Cache-write warnings can
contain system details: file writers append them **after** encoding and set
`output_digest = None`, preventing a syntax layer write (`go/adapter.rs:523,732`,
TS counterpart). They are not normal cached parser findings.

Other `analysis/*.json` all use the same atomic JSON helpers
(`cache/mod.rs:235–358,421`); invalid-path cleanup is not CAS. Keep these out
of the initial file-sharing policy even though they are siblings:

| Record | Key / value | Risk |
|---|---|---|
| `cache/rule_timings.rs:23–88` | `<rule-timings>`, config, rule digest, version/schema, no file/plan; rule ID → microseconds. | Last writer wins; observed differing bytes. Dispatch hint only, no source path or verdict. Keep local. |
| `analysis_kernel/go_syntax_projection.rs:307–380` | Native output digest → canonical provider digest, schema and native ID. `analysis_kernel/mod.rs:436` bypasses canonicalization on syntax-level rule checks. | No path field in memo; relies on native digest and parser projection. Candidate after syntax. |
| `metrics.rs:185–329` | Ordered source/function identity incl. IDs, relative paths, content, spans, complexity, name and parameters → layer key + output/payload digests. | Hit compares memo digests and schema, bypasses full projection; must bind memo and layer atomically or tolerate missing partner. |
| `analysis/summaries/provider.rs:138,236` | Constant pseudo-file, config/rule/plan, parser/schema → SCC member key strings and prior output digests, no snapshot key. | Backdating after recomputation (`analysis_neutral/summaries/closure.rs:85,1027`), not stored answers for arbitrary sources. Mutable history; opaque stable keys. |

### Layer identity, payloads and races

`analysis_kernel/incremental/layer_cache.rs:41,302–383,424–511,742,782`
names manifests by `stable_hash(JSON(LayerKey))`, blobs by domain-separated
`fast_hash_128_hex` over **uncompressed binary**. Manifest carries key,
provider output, dependency index/schema, precision, validation and warnings.
Read checks metadata, dependency order/shape, key equality **or** all-reuse
invalidation, payload digest and provider validator. Both limits are 256 MiB;
the writer does not enforce the same ceiling. A warm exact miss does not
retrieve the closest sibling. Active persistent writers found:

| Provider | Inputs beyond provider/version/schema | Payload and residual relocation risk |
|---|---|---|
| Go and TS/JS syntax | `go/adapter.rs:336–405`, `ts/adapter.rs:358–409`, `cache/analysis_cache_adapter.rs:106,199`, `incremental/keys.rs:221`: sorted relative path/content signatures, parser mode/toolchain, config, absent lifecycle/extension marker. No separate rule or plan salt here. | PLFC rows (path, hash, diagnostics, facts). Validator compares full expected file list and embedded output digest; `restore_syntax_layer_payload` maps to current IDs. Ordered by path. One changed input misses **that language's** layer and consults all selected per-file entries. Strongest candidates. |
| Metrics | `metrics.rs:320,430` and `incremental/keys.rs:721`: combined source/function digests, parameters, fine-grained dependency edges. | File/function/complexity rows; canonical projection validates path/IDs and output (`analysis_kernel/metrics_projection.rs:323,492`), plus memo shortcut above. Prove dense-ID stability under file-set changes. |
| Module graph and topology | `module_graph/mod.rs:104,127`; `incremental/keys.rs:264,380,836`: import shapes, packages, topology files, workspace members/config chains, lifecycles, config, upstream syntax or module + symbol digests. | `module_graph/model.rs:13,30`: diagnostics, capability support, imports, graph, overlays, stable text. `mod.rs:1449` validates schema, reinterning/uniqueness and output, not every string. TS resolver uses absolute paths internally; refusal details strip root **or fall back to original** (`ts/module_graph/mod.rs:180–227`). Audit outside-root inputs, installed dependencies and failures before sharing. |
| Symbols | `symbol_graph/mod.rs:83,159,571–639`: function/package/import shapes, selection, config/lifecycles and module/syntax digests. | `model.rs:15`: diagnostics, support, symbols, definitions, references and semantic index. `mod.rs:736,817–924` rejects absolute-like paths in selected fields, not every diagnostic/evidence string. Setup-missing recompute test at `:1927`. Keep local pending proof. |

The miss scan (`layer_cache.rs:318,606–691,1028`) treats equal layer kind +
provider ID as siblings. It deletes incompatible generations and collects
evicted blob IDs minus retained IDs **from that scan**, skips non-`.bin`/`.json`
temporaries, and can delete all old JSON blobs after an unreadable manifest.
It is proportional to directory and parsed dependency volume per miss; it is
neither LRU nor a general orphan collector. A publishes X, B misses and removes
A, A misses again. Or a publisher finishes blob X while a scan drops its old
last reference, then publishes a manifest naming a missing X. A reader
observing an old corrupt record can delete a freshly replaced pathname.
The code has defensive misses; it has no linearizable multi-file snapshot.
Tests deliberately encode old behavior at `:1453,1509,1764`.

## Outside the category list

- **Go `sidecar/<key>.ndjson`** (`go/semantic/{client.rs:106–172,cache_key.rs:32–123,process.rs:164}`):
  schema/provider, binary bytes or relative frontend tree, Go version, upstream
  syntax, roots, patterns, tags, tests, routes/models, scope, offline, RTA,
  flow and timeout. No direct full module/workspace/dependency contents or
  complete build environment in that raw-output key. `provider.rs:165` passes
  a syntax digest, not the full input snapshot. Recheck `go.mod`, `go.work`,
  local replaces and GOOS changes even with unchanged syntax. Wire contains
  `err.Msg` and embeds it in stable keys; `filepath.Rel` can return `..` or
  fall back to original filenames (`go-sidecar/polint-go-frontend/internal/semantic/emit.go:524,1511`).
  `fs::read`, decode, remove on failure; temp stdout + decode before persist,
  fallback temp elsewhere may fail to persist. No GC. Stay local.
- **TS `sidecar/<key>.ndjson`** (`ts/types/{client.rs:82–151,cache_key.rs:45–114,lifecycle.rs:117–147,process.rs:347}`):
  script/schema/TS version, upstream syntax, configured TS path (possibly
  absolute), scope, projects/config chains, timeout. Node version participates
  in later `ts_types_input_digest`, not raw lookup. Not a digest of every
  installed declaration/compiler byte. `ts-sidecar/polint-ts-types/index.js:312,614,1173,1191`
  emits relative positions and flattened compiler messages that can contain
  absolute paths. **Direct `fs::write`** may expose partial bytes to a reader
  that then removes the path. Both clients read entire cache files before
  decoding; split domains and bound I/O, fix publication even locally.
- **`calls/<key>.json`**, not `derived` (`analysis_kernel/call_cache.rs:44–185,226–266,279,374–413`;
  `analysis_kernel/mod.rs:545,617–640`): restricted Go-only plans; schema,
  engine, serialized `InputSnapshot`, Go syntax, sidecar identity, model
  filenames/contents and digest mode. Successful providers only. Stable-key
  table, provider diagnostics, calls/targets, framework, reachability and
  refined edges; schema/key, 256 MiB, index remap and root-ID counts checked.
  Strings and sidecar provenance aren't globally purified. Temp + persist;
  failed restore removes pathname, writer keeps **two most recently written**
  across that directory, racing other writers. Both `calls` and `sidecar`
  follow the root but escape category status, generic clean/prune and CI.
- **Shared rule-host store** is separate and already defaults to user cache
  `polint/store` (`cache/rules_store.rs:177,602–653`); `POLINT_CACHE_STORE`
  absolute override or off. SHA-256 build fingerprint includes package-relative
  inputs, Cargo config/ancestors, toolchain, profiles, flags, locks, OS/arch
  (`:811–973`); external labels/settings can contain paths. Shareability
  rejects unsafe manifest paths, cargo config and detected checkout-sensitive
  sources (`:1224`). `:347,384,455,509` validate relative target, size/hash,
  copy via temp, publish blob then entry. `cache/rules_budget.rs:251–318`
  uses shared publish/exclusive eviction, touch on restore, reference counting,
  2,048 MiB default **for executables only**. A disappearing restore can miss.
  This is a useful local precedent, not a sandbox or portable build cache.
- **Embedded tools** (`subprocess/embedded_cache.rs:26,40,106,163,317`,
  `go/embedded_cache.rs:19`, `go/semantic/process.rs:449–565,683`): distinct
  private user cache, content-based sources, staging/verification, Go binary
  toolchain/environment key and receipt/locking. Not raw sidecar replies or
  part of the fact budget. Don't collect executable files as fact objects.
- **`go/test_cache.rs` and `ts/test_cache.rs`**: `FsAnalysisCache`, test-only
  (`go/mod.rs`, `ts/mod.rs`). `:33–102,203–298` use relative file keys with
  test `v1`, file `.json` name for opaque bytes via fallback batch, serialized
  layer-key hash and `.bin` manifest/blob, atomic no-symlink writes, invalid
  removals. No production sibling scan, leases or GC. Not evidence of production
  safety. The `analysis_neutral/**/cache_key.rs` digest helpers are not in
  themselves additional disk stores.

## Current maintenance

`cache/mod.rs:634–798,986–1075`: recursive status and clean; manual prune
collects files and sorts `(mtime,path)` separately per selected category
(default all), not access time or one combined cap. No live-run lease. Can
split an entry, delete a temp/lock or race a traversal. Combining age and size
can over-delete: `projected` starts at the full size and already age-selected
bytes are not deducted when `selected.insert` returns false. Neither manual
command implements the automatic rules-store protocol. This is why a shell
loop around `prune` is not the proposed solution.
