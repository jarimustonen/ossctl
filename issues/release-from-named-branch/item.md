---
created: 2026-12-18
updated: 2026-12-18
type: feature
reporter: conductor
status: testing
preparation: ready
priority: normal
---

# Release a patch from a named maintenance branch

## Description


A consumer (Taskfleet) must cut a 0.29.x patch from a maintenance branch whose history has diverged from the default branch. Stable 0.12.9 resolves the live origin HEAD (`git ls-remote --symref`, `crates/shipshape-cli/src/sys.rs:1078`) and journals/advances that branch after tag push and destination verification (`crates/shipshape-core/src/release/coordinator.rs:578`). With a diverged default branch, a release from another branch would publish and then fail permanently on the default-branch advance, or on an ancestor default branch wrongly fast-forward it.

Expected: `release plan` accepts an explicit existing origin branch; the sealed plan records it; cut and resume use and recheck only that branch and advance only it, without force; the default branch is untouched. Omitting the option keeps today's behaviour exactly. Test a divergent default branch staying untouched across the held-tag/resume protocol.
