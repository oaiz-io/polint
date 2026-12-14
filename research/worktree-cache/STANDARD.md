# Terms and interpretation

- **Observed** means measured on the described machine or read from a pinned
  implementation (high confidence for that population/revision). **Inferred**
  means a consequence or possible interleaving, not a reproduced bug unless
  stated. **Proposed** means a design or threshold, not product behavior.
- **Family** = primary checkout plus linked worktrees of one common Git
  directory at the same project-relative subroot. A **generation** is one
  exact provider input key; a branch name is neither an input nor a lease.
- **Action key** selects work by inputs. **Content ID** identifies immutable
  encoded logical output. **Manifest** binds one action to output and
  dependencies. **Root** in GC means a retained manifest or standalone
  record. **Orphan** means no understood retained manifest references a
  blob; a snapshot count alone never authorizes removal during publication.
- **Logical bytes** = file lengths. **Allocation** = reported blocks, not
  exclusive disk ownership. **Rounded** = modeled 4 KiB per-file granularity.
  **Warm** must specify whole-layer, per-file or end-to-end reuse.
- **Portable** means both key and answer (including locations, evidence,
  precision and limitations) remain valid under relocation. **Source-validated**
  is an existing CI role, not a proof of portability or authentication.
