# Verification and corrections

Single-investigator study; no independent subagent review. A second pass
checked contradictions against pinned sources and repeated measurements.

- **Format:** the 74,234-file population exists, but its manifests say 0.5.0.
  Names ending in `json` in the API did not establish the 0.6.0 wire format.
- **Identity:** the 0.6.0 file cache changes with plan, the syntax layer does
  not have a separate plan salt. The controlled experiment verified both.
- **Retention:** 0.6.0 tries to reclaim some evicted blobs; it is not the old
  manifest-only algorithm. Parallel publication sometimes preserved both
  generations. Neither observation establishes safe retention.
- **Other stores:** SQLite is test-only and rejects a different workspace
  owner. There is already an automatic executable budget. Sidecar and call
  artifacts escape the category list. The timing-record mismatch check found
  no differing parser payload bytes for a repeated filename in the sample.
- **Analogy:** v2.13.2, not the initial v2.13 release, has the inspected
  module-relative position code. No externally quoted disk multiplier was
  treated as an acceptance result.
- **Limits:** no deliberately scheduled cache faults, no measured full CLI
  latency or GC overhead, and no path-purity proof for arbitrary evidence.
  See [validation](VALIDATION.md) before promoting any design.
