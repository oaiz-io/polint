# Cache


polint shares syntax between trusted local Git worktrees and keeps other
analysis state and build directories in the checkout. The checkout layout is:

```text
.polint/cache/
  analysis/           local parser records and JSON memos    [source-validated]
  layers/             local layer manifests and blobs        [source-validated]
  derived/            reserved for project-level derived facts [source-validated]
  semantic-store/     durable semantic store, when enabled   [source-validated]
  sidecar/            bounded Go/TS sidecar wire outputs     [source-validated]
  rules-target/       Cargo target dir for repo-local rule hosts [compiler-output]
  extensions-target/  Cargo target dir for repo-local extensions [compiler-output]
  review/             ephemeral `polint review` changesets   [scratch]
```

Source-validated analysis data is re-validated against current sources on every
read (the rule-timing records kept alongside memos in `analysis/` are scheduling
hints with their own key contract, not source-validated analysis outputs);
compiler output is Cargo's to judge; scratch is rebuilt from the current inputs.
CI has to key those roles differently: see the
[GitHub Action guide](GITHUB-ACTION.md).

`--no-cache` disables analysis/fact cache reads and writes for that run. It does
not disable the `rules-target` Cargo cache, because rebuilding the local rule
host on every run is usually wasted work. If any cache artifact cannot be
decoded, polint treats it as a miss.

Cache keys depend on what each entry actually computes:

- **Go and TS/JS per-file syntax:** normalized relative source path, source
  content identity, language and parser identity, entry schema, and cache/engine
  version. The configuration, rule, and analysis-plan slots use fixed
  syntax-only absence sentinels, so unrelated configuration changes, profile
  switches, rule or option changes, rule-implementation edits, and
  capability-plan changes do not invalidate pure syntax entries while the source
  inputs remain unchanged.
- **Sharded syntax layers:** each language partitions its selected source files
  into up to 32 deterministic path-based shards keyed by normalized relative
  path (empty buckets are skipped). Each shard key covers that bucket's file
  set and content identities, shard layout and bucket identity, parser and
  language parameters (including inferred TS/JS source types), provider and
  schema identity, and engine/parser identity. Editing, adding, or deleting a
  file invalidates only the affected bucket while untouched sibling shards stay
  warm. Unrelated configuration, rule, and plan changes do not invalidate
  syntax shards directly, though a configuration or scope change that alters
  which files belong to a bucket changes that bucket's key. In checkout-local
  `layers/`, replacement is scoped per `(provider, layer kind, shard)`, so
  updating one shard keeps sibling shards on disk; if deleting or excluding the
  last file in a bucket leaves it empty, its previous local manifest and blob
  remain until `polint cache prune` or a later write to that bucket. Syntax
  layer cache telemetry (`hits`, `misses`, `writes`, `verified_reuse`) counts
  per populated shard (up to 32 per language).
- **Downstream analysis entries and layers:** the inputs actually consumed by
  the producing provider, alongside provider, schema, and engine identity.
  Depending on the provider, those inputs may include upstream output digests,
  loaded configuration, resolved rules and options, the requested analysis-plan
  digest (for example, summary closure memos), language lifecycle settings, or
  tool/resolver inputs; narrower providers such as metrics key only on their
  consumed source/function inputs and parameters rather than unrelated
  configuration or rule digests.
- **Rule timings (`analysis/`):** configuration and scope digest, selected rules
  and options digest, timing schema, and cache/engine version. Timing entries do
  **not** hash source bytes, rule implementation bytes, or the requested
  capability-plan digest.

`analysis/` records how long each rule took on the previous run of the same
rules, options, and scope, so the next run starts the slowest rules first. Those
times only decide which rules start first: results and their order never depend
on them, and without a readable record rules are split across the worker threads
in the order they are registered.

Useful commands:

```bash
polint cache status
polint cache status --format json
polint cache prune --max-size-mb 512
polint cache prune --max-age-days 14 --dry-run
polint cache clean --category analysis
polint cache clean
```

### Sidecar output cache and review scratch

Language sidecar wire outputs are stored under `.polint/cache/sidecar/` (or
`$POLINT_CACHE_DIR/sidecar/`) in separate per-language family subdirectories:
`sidecar/go/<digest>.ndjson` for the Go semantic sidecar and
`sidecar/ts/<digest>.ndjson` for the TypeScript type sidecar. Each response is
decoded and validated before it is published atomically via a temporary `.part`
file in its family directory, so failed, timed-out, corrupt, or truncated
sidecar runs never publish an entry or evict valid ones. After a successful
publication, each family independently retains at most **2** finalized entries
shared across all scan scopes and profiles using the same cache root, evicting
the oldest recognized entries beyond 2 while leaving temporary, unrecognized,
and other-family files untouched. Concurrent reads, writes, and evictions are
coordinated per family. Concurrent races, unreadable entries, or unavailable or
unwritable storage degrade softly to uncached execution. Sidecar cache reads and
publication also fall back to uncached execution when path safety checks fail,
which can include a symlinked cache root; a symlinked `sidecar/` directory or
language-family directory is rejected. `--no-cache` disables sidecar cache reads
and writes. `sidecar/` is self-bounded rather than part of the managed category
list, so `polint cache prune`, plain `polint cache clean`, and
`polint cache clean --category all` all leave `sidecar/` untouched.
`polint cache status` reports `sidecar/` (including its `go` and `ts` families)
as a separate read-only informational section (`sidecar` in JSON) without adding
it to managed `categories`, `total_bytes`, or `total_files`. Any legacy root
`sidecar/<key>.ndjson` files from older versions or abandoned `.part` files left
by forcefully killed runs are not automatically reclaimed and require manual
removal while no `polint` process is active.

`review/` is a managed cache category (`scratch` role) covered by
`polint cache status`, `clean`, and `prune`. `polint review` serializes the diff
changeset into a unique temporary file under `review/` that remains readable
across every configured local rule host in the run and is automatically unlinked
on success and handled errors (a forcefully killed process can leave a temporary
file behind in `review/`). `polint review` accepts a symlinked cache root by
canonicalizing it, while refusing a symlinked `review/` child directory.

### Shared syntax in Git worktrees

On Unix, the primary checkout and linked worktrees of one Git repository
automatically reuse Go and TypeScript/JavaScript syntax. The namespace hashes
the canonical common Git directory and the project's path within the checkout.
Separate clones and different project subdirectories do not share entries.
The store lives under `~/Library/Caches/polint/facts/v1` on macOS and
`${XDG_CACHE_HOME:-$HOME/.cache}/polint/facts/v1` on other Unix systems.
Nothing is written to Git's metadata. Use a private, local filesystem with
working file locks. Checksums guard against corruption, not other writers
running as the same user. Do not share an account across trust boundaries.

`CI`, `GITHUB_ACTIONS`, a nonempty `POLINT_CACHE_DIR`, unrecognized Git
layouts, unavailable private storage and unsupported platforms keep the
checkout-local layout. A Git environment overriding the worktree or Git
directory also disables automatic sharing. The GitHub Action paths are
unchanged. To opt out or tune the shared store for the current user:

```bash
POLINT_FACT_CACHE=local polint check
POLINT_FACT_CACHE_MAX_MB=1024 polint check
```

`POLINT_FACT_CACHE` defaults to `auto`; other nonempty values select local
storage. The size setting is a positive integer in MiB; zero or invalid input
selects local storage. Neither setting moves rule timings, sidecar replies,
derived layers, semantic state, review files, or Cargo output. `--no-cache`
bypasses both syntax locations, including shared maintenance.

Shared entries are binary; both shared and checkout-local syntax caches key
entries by syntax-relevant inputs: source bytes, normalized relative paths,
shard layout and bucket identity for syntax shards, language and parser
parameters, schema, and parser/engine identity. Unrelated repository
configuration, rule selections, rule options, and capability plans do not
directly invalidate pure syntax entries. In the shared store, each populated
syntax shard occupies one flat `.bin` record (up to 32 per language). Different
branches can coexist; a miss on one branch or bucket does not delete another
branch's or sibling bucket's shard. If a shard record is gone, polint rebuilds
only that shard from per-file entries and reparses only missing files.

The shared store has a **soft** target of 2,048 MiB across all projects, not
per worktree. No space is preallocated. Usage is estimated in 4 KiB units
per data file, not exact filesystem allocation. Runs track new writes and
check for cleanup on exit. At most hourly per read entry, polint refreshes
its modification time. A daily sweep on use removes abandoned temporary files
and entries idle for 14 days plus one hour of grace. Size pressure requests
an earlier sweep. Above the target, the sweep trims toward 80%, oldest syntax
shard records first, then oldest individual files. Readers and writers hold
shared leases; a sweep needs a nonblocking exclusive lease. A busy sweep defers
maintenance or causes cache misses, never a wait for an eviction. Syntax shard
records and per-file entries are published independently, so either can require
reconstruction after contention or eviction. Usage can temporarily exceed the
target. An oversized entry is not stored.

`polint cache status` reports the shared syntax target, total charged bytes, and
this project's share (`shared_syntax` in JSON), the checkout's self-bounded
sidecar cache (`sidecar` in JSON), and the machine-global rule-host store
(`shared_store` in JSON) as separate read-only informational sections. The usual
managed category totals, `cache clean`, and `cache prune` still describe
**checkout-local managed categories** only.
Old local caches are not imported. After upgrading, with no checks running,
`polint cache clean --category analysis` and `polint cache clean --category layers`
can reclaim obsolete local copies. Do not point multiple active worktrees at
one `POLINT_CACHE_DIR`: it also contains mutable checkout-specific state.

### Checkout location and rule builds

Set `POLINT_CACHE_DIR` to select an all-local cache root, or
`POLINT_RULES_TARGET_DIR` to move only the repo-local rule-host Cargo target
directory. Repo-local rule hosts run with Cargo's `release` profile by default;
set `POLINT_RULES_PROFILE=dev` for faster unoptimized local rule development, or
to another Cargo profile name to build with `--profile <name>`.

Default `release` rule-host builds (when `POLINT_RULES_PROFILE` is unset or
`release`) receive release incremental defaults as a pair via Cargo `--config`
flags:

```toml
[profile.release]
incremental = true

[profile.release.package."*"]
incremental = false
```

Enabling incremental compilation for the local rule package while keeping `"*"`
dependencies non-incremental speeds up repeated edits to local rules without
retaining incremental state for dependencies or rebuilding third-party crates
compiled under plain `--release`. Note that Cargo's `"*"` wildcard excludes
workspace members, so in a multi-member workspace other workspace crates also
inherit `profile.release.incremental = true`.

Newly scaffolded standalone packs (`polint new-rule`) emit the same
`[profile.release]` and `[profile.release.package."*"]` tables into
`.polint/rules/Cargo.toml` so direct `cargo build --release` and
`cargo test --release` invocations benefit without manual `--config` flags,
unless conflicting release incremental settings are already present in Cargo
configuration or `CARGO_PROFILE_RELEASE_INCREMENTAL` /
`CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_INCREMENTAL`. Existing rule packs are
never rewritten automatically; direct `cargo build --release` or
`cargo test --release` runs on an existing pack need those manifest tables or
command-line `--config` overrides to reproduce the same incremental behavior.

Both `dev` rule hosts (when `POLINT_RULES_PROFILE=dev`) and Cargo-built
extensions receive size-focused `dev` profile defaults via Cargo `--config`
flags (rule hosts still default to `release`, and extensions pass these flags
before `--` to `cargo run`):

```toml
[profile.dev]
debug = "line-tables-only"

[profile.dev.package."*"]
debug = 0
incremental = false
```

The root package keeps line tables (so a panicking rule or extension still
reports its file and line and `RUST_BACKTRACE=1` still names every frame) and
leaves root-package incremental compilation available, while dependencies,
polint among them, carry no debug info and no incremental state. That makes a
host roughly a fifth of the size of Cargo's stock `dev` profile and builds it
faster. Custom Cargo profiles (`POLINT_RULES_PROFILE=<name>`) receive neither
`dev` nor `release` defaults.

User settings suppress the corresponding defaults:

- For `release` rule hosts, choosing `incremental` anywhere relevant skips the
  entire injected pair: setting `CARGO_INCREMENTAL`, `CARGO_BUILD_INCREMENTAL`,
  `CARGO_PROFILE_RELEASE_INCREMENTAL`, or
  `CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_INCREMENTAL`; setting `[build].incremental`
  in any applicable Cargo config; or setting `incremental` under
  `[profile.release]` (including `[profile.release.package."*"]`, any specific
  package override, or `[profile.release.build-override]`) in an applicable
  Cargo config or governing manifest. Unrelated `[profile.release]` keys such as
  `debug`, `lto`, `opt-level`, `debug-assertions`, or `overflow-checks` still
  allow injecting the pair. Generated manifest `[profile.release]` tables are
  explicit Cargo profile choices on subsequent runs.
- For `dev` rule hosts and extensions, choosing `debug` for `[profile.dev]` or
  `[profile.dev.package."*"]` in a discovered manifest or Cargo config, or
  setting `CARGO_PROFILE_DEV_DEBUG`, suppresses both injected debug defaults;
  choosing `incremental` for `[profile.dev]` or `[profile.dev.package."*"]`, or
  setting `CARGO_PROFILE_DEV_INCREMENTAL`, suppresses the injected incremental
  default.
- Manifest inspection walks upward from the rule or extension package and stops
  at the nearest `[workspace]`, or follows an explicit `package.workspace`. A
  standalone `[workspace]` in the package isolates it from an unrelated outer
  workspace manifest's profile settings.
- Cargo configuration discovery (`.cargo/config.toml` and `.cargo/config` in
  the package directory, from Cargo's working directory through ancestors, and
  in `$CARGO_HOME` or `~/.cargo`) is separate from manifest workspace discovery.
  `polint check`, `polint review`, `polint inspect rule`, and `polint test`
  share the same checked rule-host resolver anchored at the repository root
  (`polint test` resolves or builds each compatible rule pack once, holds its
  lease across every fixture, and starts a fresh host process in each fixture's
  temporary working directory, falling back to `cargo run` when Cargo runtime
  configuration or build diagnostics require it).
- If an existing discovered manifest or Cargo configuration file cannot be read
  or parsed, or if a Cargo configuration file uses `include` (whose referenced
  configs are not resolved), polint conservatively omits all injected `dev` and
  `release` defaults and refuses to reuse a cached rule-host fingerprint.
- The actual defaults polint injects, along with `CARGO_INCREMENTAL`,
  `CARGO_BUILD_INCREMENTAL`, and `CARGO_PROFILE_*` environment overrides, are
  part of the rule host's build fingerprint.

For incremental compilation of eligible path packages, Cargo applies settings in
this order: `CARGO_INCREMENTAL=0` or `1`, then `CARGO_BUILD_INCREMENTAL`, then
`[build] incremental` in applicable Cargo configuration, and finally
profile-specific incremental settings. Rule-host Cargo subprocesses inherit the
invoking environment (including `CARGO_BUILD_INCREMENTAL`), whereas extension
subprocesses clear the environment and pass only an explicit allowlist that
forwards `CARGO_INCREMENTAL`, `CARGO_PROFILE_DEV_DEBUG`, and
`CARGO_PROFILE_DEV_INCREMENTAL` (and does not forward
`CARGO_BUILD_INCREMENTAL`).

### Disk budget

The rules target directory and the shared rule-host store below each keep
themselves within a size budget, evicting least recently used rule hosts:

```bash
POLINT_RULES_TARGET_MAX_MB=4096 polint check   # rules target directory (default 4096 MiB)
POLINT_CACHE_STORE_MAX_MB=2048 polint check    # shared rule-host store (default 2048 MiB)
POLINT_RULES_TARGET_MAX_MB=off polint check    # no automatic eviction
```

A value is a size in MiB; `off`, `disabled`, or `none` turns eviction off, and
any other value that is not a number keeps the default. After a check, review,
inspect, or fixture test run finishes with its rule host, polint removes the
least recently used other rule hosts from the rules target directory until it
fits: their binaries, fingerprints, build-script output, and incremental state.
Libraries every host shares, polint among them, are kept. Every polint process
that builds or runs a rule host holds a shared lease on it, so a host in use by
any process is never evicted, and eviction only runs after the host finishes.
To avoid walking the entire rules target directory on clean, unchanged stamp
hits within a positive budget, polint tracks a per-target mutation generation,
verified budget, reconciliation timestamp, and pending-retry flag in
`rules-target/polint-budget-state.json`, synchronized with
`rules-target/polint-budget-state.lock` and a shared mutation lock
`rules-target/polint-budget-mutating.lock`. Every build, store restore, or Cargo
fallback holds `polint-budget-mutating.lock` shared across the mutation and
advances the dirty generation both before and after mutating (removing
`polint-budget-state.json` if marking dirty fails so a stale clean certificate
cannot survive). An eviction scan certifies the target clean only when the
generation did not change during the scan and an exclusive non-blocking lock on
`polint-budget-mutating.lock` succeeds; zero budget, budget changes, concurrent
writes, failed measurements or deletions, leased excess, missing or corrupt
state, and periodic reconciliation all force a full scan and recheck actual disk
usage after removals. An evicted host is rebuilt the next time it is needed. Publishing a host to the store evicts the store's least recently
restored entries and the blobs no remaining entry names. A store entry or blob
removed while another process is about to restore it is a miss that builds
locally, so eviction changes only where a host comes from, never which host a
check runs or what it reports. For the same reason the budgets are not part of
any cache key.

### Shared rule-host store

`.polint/cache` is per checkout, so every git worktree of a repository would
otherwise recompile the same rule host from the same bytes. polint shares the
compiled **rule-host binaries**, nothing else, through one machine-global
store:

```bash
POLINT_CACHE_STORE=/path/to/store polint check   # a store you name
POLINT_CACHE_STORE=off polint check              # no sharing this run
```

Unset, the store lives in the platform user cache directory:
`$XDG_CACHE_HOME/polint/store` (else `~/.cache/polint/store`) on Linux,
`~/Library/Caches/polint/store` on macOS, and `%LOCALAPPDATA%\polint\store` on
Windows. `off`, `disabled`, or `none` turns sharing off; so does any value that
is not an absolute path, because a relative one would name a different store
from every directory.

For packages whose effective build inputs pass the conservative reuse gate,
each entry is keyed by a deterministic build fingerprint over its recorded
build inputs: the polint version, the resolved `rustc` and `cargo`, any
toolchain override, the Cargo profile and any injected `dev` or `release`
profile defaults, selected compiler-flag and profile/target environment
variables (`RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`, `CARGO_BUILD_RUSTFLAGS`,
`CARGO_BUILD_TARGET`, `CARGO_INCREMENTAL`, `CARGO_BUILD_INCREMENTAL`, `RUSTC`,
`CARGO_BUILD_RUSTC`, `RUSTC_BOOTSTRAP`, `RUSTC_WRAPPER`,
`CARGO_BUILD_RUSTC_WRAPPER`, `RUSTC_WORKSPACE_WRAPPER`,
`CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER`, and `CARGO_PROFILE_*` / `CARGO_TARGET_*`
/ `CARGO_UNSTABLE_*` excluding `CARGO_TARGET_DIR`), the OS and architecture,
the repository's `Cargo.toml`/`Cargo.lock`/`rust-toolchain*`, every applicable
package, ancestor, and Cargo-home `.cargo/config*`, ancestor and package
manifests and lockfiles, declared binary target names, and the content of every
file in the package, including Rust sources and data consumed by
`include_bytes!` or `include_str!`. Everything is hashed from bytes, never
modification times. Eligible self-contained packages also record and reuse a
local target stamp (`rules-target/polint-store-stamp.json`) even when
`POLINT_CACHE_STORE=off`. Local stamps bind canonical checkout, rule package,
target directory, profile, target, toolchain, and binary target identity so
shared target directories do not collide across checkouts, and every stamp hit
or store restore re-verifies the executable's full length and SHA-256 digest
before running it. Any failure, missing entry, unreadable file, or corrupt
binary is a miss that compiles locally instead. To avoid spawning `rustc -vV`
and `cargo -V` on every warm hit, polint caches probed toolchain answers in
`rules-target/polint-toolchain-memo.json` only when the full resolution chain
— invocation directory, `PATH`/`PATHEXT`, environment overrides, Cargo configs,
ancestor `rust-toolchain*` files, rustup settings/overrides/update-hashes,
linked toolchain symlinks, toolchain manifests, and the real executables behind
rustup proxies — is independently stat-validated; any wrapper, script, or
unprovable selection bypasses the memo and probes both tools directly.
Committing the rule package's `Cargo.lock` is what lets a fresh checkout
compute the same key the build in another one published under. Cargo
configuration is hashed by content and never by location, so two machines or
containers whose cargo homes sit at different paths but hold the same
`config*` files compute the same key and share one compiled host.

Direct reuse (both local stamps and the machine-global store) is guarded by a
conservative heuristic that declines reuse — sending the build straight through
Cargo without reading or writing stamps — whenever it detects or cannot rule out
an input outside the fingerprinted package surface: any `path` dependency that
leaves the rule package (including absolute, workspace-inherited,
target-specific, patched, nested, or symlink-escaping paths, or unresolved
`workspace = true` dependencies); any build script (`build.rs` or custom
`package.build` on the root or any nested crate) or local procedural-macro crate
(`[lib] proc-macro = true`); a Cargo config with `patch`, `replace`, `paths`,
source replacement, `include`, `[env]`, or a target runner; an active compiler
or workspace wrapper (`RUSTC_WRAPPER`, `RUSTC_WORKSPACE_WRAPPER`, or `[build]`
equivalents — including tools such as `sccache`, whose external caching or
wrapper behavior polint cannot verify from the rule package alone); extra build
inputs such as `package.links`, escaping `readme`/`license-file`, escaping,
non-parenthesized, or dynamic `include*!`/`env!`/`option_env!` macros (outside
`CARGO_PKG_*`), escaping `#[path = "..."]`, or `#[cfg_attr(..., path = ...)]`;
and Rust sources containing checkout-path tokens (`CARGO_MANIFEST_DIR`,
`OUT_DIR`, `CARGO`, `RUSTC`). Anything unreadable, unparseable, or symlinked
under the rule package fails closed to Cargo as well. Known heuristic limit:
registry or git dependency crates (in particular third-party procedural-macro
dependencies that read external files or environment variables at compile time)
are not statically analyzed by the source scan; rule packs relying on
compile-time external reads from dependency procedural macros should expose an
explicit local `build.rs` or external `path` crate so Cargo always evaluates
freshness.

The store is one user's state on one machine, at the trust level of
`~/.cargo/registry`: polint creates it `0700` on Unix and never shares it between
users or over a network. Point `POLINT_CACHE_STORE` only at local storage you
alone can write. Deleting the directory is always safe. The store keeps itself
within `POLINT_CACHE_STORE_MAX_MB`, as described under [Disk budget](#disk-budget).
`polint cache status` reports its path, disk usage, entry/blob counts, and
budget read-only (`shared_store` in JSON) when sharing is enabled, while
`polint cache clean` and `polint cache prune` leave the shared store untouched.

### Corrections

Files under `.polint/corrections/` are read on every check that builds the call
graph and are never cached. Their names and contents are part of the digest of
the call edges, so everything derived from those edges follows a change to them.
Stored package graphs do not depend on them. See [corrections](CORRECTIONS.md).

### Contributor build cache

The repository disables Cargo incremental compilation because its artifacts are
stored separately in every worktree and can grow much larger than the final
build outputs. For shared compile reuse across worktrees, install
[`sccache`](https://github.com/mozilla/sccache) and configure it once in
`~/.cargo/config.toml`:

```toml
[build]
rustc-wrapper = "sccache"
```

The repository caps sccache's shared local cache at 10 GiB. Each worktree keeps
its own `target` directory, avoiding Cargo lock contention and collisions
between concurrently developed branches.

The integration tests build their rule hosts in one shared
`target/polint-cli-test-rules` directory per worktree. Each test names its rule
package after the test and fixture layout, so a re-run rebuilds that test's host
in place rather than adding another one, and the directory stays within the
rules target budget above like any other.

