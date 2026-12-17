# Baselines


Use a baseline when adopting polint in a repository that already has valid
findings. The baseline is always checked in at `.polint/baseline.yaml` as
compact YAML:

```yaml
version: 1

baseline:
  - "local/backend-context-propagation e337fbb73d44b2b7 backend/app/handler.go"
ignore:
  - "local/no-raw-colors 1b7c9a00e493aa21 frontend/Button.tsx"
```

Each entry is one string:

```text
<rule_id> <fingerprint> <file>
```

`baseline` entries are existing debt: they stay visible in human output but do
not fail the process. `ignore` entries are central accepted exceptions: they are
suppressed from output and failure. Baseline matching uses `rule_id +
fingerprint` and refreshes unambiguous moved paths; ignore matching is
file-specific to avoid suppressing unrelated findings with the same fingerprint.

```bash
polint baseline create
polint check --baseline --new-only
polint baseline update
```

`--new-only` emits and fails only on diagnostics not covered by the baseline or
central ignore list.

## Scoped checks and updates

Repositories often share one `.polint/baseline.yaml` across multiple profiles or
directory scans (for example, `--profile core core/internal` and
`--profile frontend apps/web-app`).

When a `polint check --baseline` or `polint baseline update` run is scoped by
`--profile`, `--only-rule`, or narrowed target paths (or when a rule is skipped
because a required capability is unavailable):

- Entries outside the active rule or path scope are reported as `out_of_scope`
  instead of `fixed`.
- Out-of-scope entries do not participate in cross-file relocation matching, so
  a new finding inside the scanned scope is never masked by an entry from an
  unscanned path.
- `polint baseline update` removes only genuinely fixed in-scope entries and
  preserves all out-of-scope entries untouched (including `parser/*` entries whose
  language parser did not run in the active profile and unmatched `polint/*`
  entries on rule-filtered runs). Unscoped `polint baseline update` (no
  `--profile`, `--only-rule`, or CLI target paths) evaluates the full configured
  workspace, so stale entries outside `workspace.include`, inside
  `workspace.exclude`, or on `<workspace>` can still be pruned.
- When a rule panics or fails, its baseline entries remain `out_of_scope` rather
  than `fixed` (under `--only-rule`, this requires a thin-SDK rule host or an
  embedded rule host built on a current `polint` release that retains
  `internal/<rule_id>` diagnostics).
- `polint baseline update` preserves existing YAML comments, blank lines, entry
  ordering, and quote styles for untouched entries when updating standard block
  sequences in `.polint/baseline.yaml` (falling back to canonical rendering only
  for non-block YAML layouts). Inline `# ...` comments on an entry line travel
  with (and are removed with) that entry; standalone `# ...` lines such as
  section headers stay in place so headers above remaining entries are not
  deleted.

