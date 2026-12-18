# Changed-File Facts

`ChangedFiles<'_>` is the diff-to-target-ref fact view used by **review rules**.
A rule requests it on a `#[polint::rule(..., kind = "review")]` function exactly
like any other typed fact view; the same parameter is how polint derives the
`changeset` capability.

The view is **empty under `polint check`**. It is populated only by
`polint review <ref>`, which computes a diff between `HEAD` and the merge-base
with the target ref (or the explicit `a...b` range) and injects it into the
analysis database before rules run. This is how "fire only when this path
changed" or "restrict real analysis to changed code" is expressed as ordinary
Rust instead of TOML.

## `ChangedFiles<'_>` query methods

| Method | Returns | Meaning |
|--------|---------|---------|
| `iter()` | `impl Iterator<Item = ChangedFileRef<'_>>` | Changed files, in deterministic path-sorted order. |
| `is_empty()` | `bool` | `true` when no files changed (always `true` under `polint check`). |
| `contains_path(path)` | `bool` | Exact repo-relative, `/`-normalized path match. |
| `matches_glob(glob)` | `bool` | `true` when any changed path matches the glob. |
| `lines_for(path)` | `&[(u32, u32)]` | New-side changed line ranges for `path` (`&[]` if absent or deleted). |
| `source(path)` | `Option<&'a str>` | Borrows the eligible new-side worktree source text captured for the exact normalized repo-relative changed `path`, equivalent to [`ChangedFileRef::source`]. Performs no filesystem I/O. |

## `ChangedFileRef<'_>` (one changed entry)

| Method | Returns | Meaning |
|--------|---------|---------|
| `path()` | `&str` | Repo-relative, `/`-normalized path, identical in form to `Diagnostic.file`. |
| `status()` | `ChangeStatus` | How the file changed. |
| `lines()` | `&[(u32, u32)]` | New-side changed line ranges (inclusive, 1-based); empty when deleted. |
| `source()` | `Option<&'a str>` | Borrows the eligible new-side worktree source text already captured for this run (`Some("")` for an existing eligible empty file; `None` when deleted, absent, out of scope, excluded, unsupported, unreadable, or unavailable). Performs no filesystem I/O. |
| `matches_glob(glob)` | `bool` | Whether this file's path matches the glob. |
| `is_added()` / `is_modified()` / `is_deleted()` / `is_renamed()` | `bool` | Status predicates. |

## `ChangeStatus`

| Variant | Meaning |
|---------|---------|
| `Added` | New file on the working side (also used for copies). |
| `Modified` | Existed on both sides; content changed (also type-changes). |
| `Deleted` | Removed on the working side. Carries no new-side line ranges. |
| `Renamed` | Renamed; the carried `path()` is the **new-side** path. |

## Source Text Availability and Changed-Only Loading

- `ChangedFileRef::source()` and `ChangedFiles::source(path)` borrow the
  eligible new-side worktree source text already captured for the current run
  without performing filesystem reads inside the SDK.
- `ChangedFiles::source(path)` matches only exact normalized repo-relative paths
  present in the changeset (it returns `None` for unchanged files even when
  `SourceFiles<'_>` is also loaded, and always returns `None` under
  `polint check`).
- Both methods return `None` for deleted files, paths absent from the worktree,
  non-regular files or symlink escapes, out-of-scope or excluded paths,
  unsupported extensions, files skipped by load limits (preserving the load
  diagnostic), or runs where source text was omitted on the wire (for example,
  a thin-SDK rule host driven by an older engine that did not send source text
  for `ChangedFiles`-only rules). Omitted text is tracked explicitly and is
  never mistaken for an empty file.
- An existing eligible empty file returns `Some("")`.
- Renamed entries borrow the new-side path (`path()`).
- Changeset metadata (`iter()`, `status()`, `path()`, `lines()`,
  `contains_path()`, `matches_glob()`) is completely independent of source
  availability: `ChangedFiles::iter()` still yields deleted, excluded, and
  non-source paths even when their `.source()` is `None`.
- When `polint review` runs with default diff gating on a single local rule
  pack, no `[path_contexts]` pairing, and every active review rule requests
  exclusively `ChangedFiles<'_>` (plus any zero-view rules), polint validates
  and reads only the eligible non-deleted changed paths instead of walking the
  entire repository. An eligible empty diff performs zero repository walks and
  zero source reads.
- Any broader active demand (`SourceFiles<'_>`, syntax, metrics, module/symbol
  graph, or deep views, optional capabilities, legacy capability-only rules, or
  unknown views), `--no-diff-gate`, `[path_contexts]`, multi-pack execution, or
  ambiguous ignore rules falls back to ordinary full repository discovery.
- Rules that need full-repository source lookup alongside `SourceFiles<'_>` can
  use `SourceFiles::by_path(path)` for indexed `O(log N)` exact-path lookup
  without changing `SourceFiles::iter()` order.

## Lookup Behavior

- `iter()` yields changed files in their stored order (`polint review` injects
  entries sorted by normalized repo-relative path) and never reorders entries.
- Path ordering is validated once when the changeset is injected or hydrated.
  For path-sorted changesets, `contains_path(path)`, `lines_for(path)`, and
  `source(path)` use a lower-bound binary search (`O(log N)` comparisons for
  `N` changed files, with no extra heap allocation) and return the first
  matching entry when duplicates exist.
- If an unsorted changeset is supplied directly, a fallback index is built
  lazily on the first path lookup to preserve first-match semantics without
  reordering `iter()`.
- `matches_glob(glob)` scans the stored entries against the compiled glob
  matcher (`O(N)` entries per call).
- `polint review`'s finding-level diff gate uses the same validated path lookup
  algorithm (`ReviewChangeset::path_lookup`) when matching diagnostics against
  changed files.

## Limits

- **Line ranges are new-side, 1-based, inclusive.** A pure-deletion hunk
  contributes no new-side range. Deleted files carry an empty range list.
- **Binary files** appear as changed entries with empty line ranges (git emits
  no textual hunks for them).
- **Path form is load-bearing.** Changed paths are repo-relative and
  `/`-normalized so they compare equal to `Diagnostic.file`
  (`SourceFile.relative_path`). The default finding-level diff gate in
  `polint review` matches diagnostics against these paths and line ranges, so a
  normalization mismatch would silently drop findings.
- The view is **intentionally absent from `polint facts list` / `polint facts
  sample`**. The changeset is host-injected and cannot be sampled from a plain
  `polint facts sample` run (no diff is present there), so listing it would be
  dishonest. It is documented here instead.

## Small Rule Shape

```rust
use polint::sdk::prelude::*;

#[polint::rule(
    id = "review/migrations",
    description = "Migrations changed — a DB owner must review.",
    severity = "warn",
    kind = "review"
)]
fn migrations(ctx: &mut RuleCtx<'_>, changes: ChangedFiles<'_>) -> RuleResult {
    let rule_id = ctx.rule_id().to_string();
    for changed in changes.iter() {
        if changed.matches_glob("db/migrations/**") {
            let line = changed.lines().first().map(|&(lo, _)| lo).unwrap_or(1);
            ctx.report(Diagnostic::warning(
                rule_id.clone(),
                changed.path().to_string(),
                DiagnosticRange::point(line, 1),
                "Migration changed: a DB owner must review.",
            ));
        }
    }
    Ok(())
}
```

When a review rule also inspects the text of changed source files without
needing unchanged repository files, request `ChangedFiles<'_>` alone and borrow
`changed.source()` (or `changes.source(path)`):

```rust
use polint::sdk::prelude::*;

#[polint::rule(
    id = "review/no-todo-in-changed-go",
    description = "Warn on TODO markers in changed Go files.",
    severity = "warn",
    kind = "review"
)]
fn no_todo_in_changed_go(ctx: &mut RuleCtx<'_>, changes: ChangedFiles<'_>) -> RuleResult {
    for changed in changes.iter() {
        if !changed.path().ends_with(".go") {
            continue;
        }
        let Some(source) = changed.source() else {
            continue;
        };
        if source.contains("TODO") {
            let line = changed.lines().first().map(|&(lo, _)| lo).unwrap_or(1);
            ctx.report(Diagnostic::warning(
                ctx.rule_id(),
                changed.path(),
                DiagnosticRange::point(line, 1),
                "Changed Go file contains a TODO marker.",
            ));
        }
    }
    Ok(())
}
```
