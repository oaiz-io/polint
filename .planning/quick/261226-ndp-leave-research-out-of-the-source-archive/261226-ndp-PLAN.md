# Leave research out of the source archive

- `uses: oaiz-io/polint@<ref>` makes the runner download this repository as an archive before the job starts. That archive is 109 MB, and `research/` is most of it. The action itself only reads `action.yml` and `scripts/action/`.
- Mark `/research` as `export-ignore` in `.gitattributes`. Git checkouts, the published crates and the release binaries must stay the same.
- Check the archive GitHub serves for the branch: its size, that `research/` is gone, and that every other file is still there.
