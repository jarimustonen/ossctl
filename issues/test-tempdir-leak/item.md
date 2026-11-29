---
created: 2026-11-29
updated: 2026-11-29
type: chore
status: done
priority: normal
lane: unlaned
closed: 2026-11-29
closed_by: agent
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

## Resolution

### 2026-11-29T19:43:12Z · @agent

Fixed. The homebrew-tap publish (create and tap-write paths) now removes its fresh_workdir tap clone through a drop guard, so production cuts no longer leave a tap checkout in the temp directory (CHANGELOG [Unreleased] Fixed). Test fakes read staged formula bytes at 'git add' time instead of scanning temp_dir afterwards, and the coordinator fake mirrors 'git worktree remove --force' for the seeded sealed checkout (the cut-*-sealedhead / cut-*-priorbump leftovers were test-only: production removes them via real git). Proof: cargo test --workspace with an isolated empty TMPDIR left 3 entries before the change and 0 after.
