---
created: 2026-11-29
updated: 2026-11-29
type: chore
status: open
priority: normal
lane: unlaned
---

# Tests leave temporary directories behind

## Problem

`cargo test` leaves temporary directories behind in `$TMPDIR`: `shipshape-cut-*-priorbump`,
`shipshape-cut-*-sealedhead` and `shipshape-homebrew-tool-1.2.3-*` remain after a green run. On a
developer machine or a shared CI host they accumulate with every test run.

## Done when

- A full `cargo test --workspace` leaves no new shipshape-created entries in `$TMPDIR` (pass and fail paths
  of the affected tests clean up, e.g. via `tempfile::TempDir` guards).
- Green gate passes.
