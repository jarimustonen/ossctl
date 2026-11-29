---
created: 2026-11-29
updated: 2026-11-29
type: chore
status: done
priority: normal
lane: unlaned
closed: 2026-11-29
---

# project-canon doctor fails §24: deferrals name closed or missing issues

## Problem

`project-canon doctor` fails canon §24 ("a stated blocker is re-verified, never inherited") in this
repository. Each finding is a deferral phrase that names an issue which is missing or no longer open:
<!-- canon:s24-allow: quoted doctor output listing the findings this issue resolved; not an active deferral -->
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

## Resolution

### 2026-11-29T19:47:55Z · @issuectl

Both homebrew adapter comments (homebrew.rs, adapters/mod.rs) deferred to homebrew-adapter-fs-port, closed as duplicate of a Homebrew hardening cluster that is itself closed. No open owner exists and the fs port is test-seam hygiene with no reachable failure, so none was filed; the comments now state the exception as deliberate without claiming an owner. The quoted findings in this issue carry canon:s24-allow. project-canon doctor passes §24.
