---
status: complete
---

# Quick task 261226-ndp: leave research out of the source archive

`/research` is now `export-ignore`. The archive GitHub builds for
`uses: oaiz-io/polint@<ref>` no longer carries the research papers. Git
checkouts, published crates and release binaries stay the same. Workflows get
the smaller download when they move to a release that includes this change.

## Verification

- GitHub's archive of 4dcf49c3 is 9.5 MB. Its archive of `main` at 32acedd3 is
  108.9 MB.
- The new archive lacks 531 files, all under `research/`. No file was added,
  and `action.yml` and `scripts/action/` are present.
- Nothing in the repository builds from a source archive. `eval-gate.yml` and
  `bench-run.yml` read `research/` from a Git checkout.
- `make check` was not run, because no code changed.
