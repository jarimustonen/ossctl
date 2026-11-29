---
created: 2026-11-29
updated: 2026-11-29
type: chore
status: open
priority: normal
lane: unlaned
---

# project-canon doctor fails §24: deferrals name closed or missing issues

## Problem

`project-canon doctor` fails canon §24 ("a stated blocker is re-verified, never inherited") in this
repository. Each finding is a deferral phrase that names an issue which is missing or no longer open:
- deferral at crates/shipshape-core/src/release/adapters/homebrew.rs:579 names local issue "homebrew-adapter-fs-port" with non-open status "duplicate"
- deferral at crates/shipshape-core/src/release/adapters/mod.rs:64 names local issue "homebrew-adapter-fs-port" with non-open status "duplicate"
Some are probably stale (the owning issue was closed or renamed and the comment still defers to it), some
are historical text (released CHANGELOG sections, test fixtures) and some may be ordinary prose that only
looks like an `<slug> issue` reference.

## Done when

- Each finding is resolved by what is true now: a stale deferral is removed (work done) or re-pointed to an
  open local owner (filed if real and missing, unlaned); historical or example text is annotated with
  `canon:s24-allow: <reason>` as the canon prescribes; prose that the detector misreads is rephrased only if
  that reads as well, otherwise reported as a detector false positive.
- `project-canon doctor` passes §24 here.
