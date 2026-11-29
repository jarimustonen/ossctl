---
created: 2026-11-29
updated: 2026-11-29
type: bug
status: open
priority: normal
lane: unlaned
---

# Does release verify judge gh-releases delivery by asset count?

## Question

An earlier issuectl release narrative noted that `release verify` appeared to decide the gh-releases
delivery from the number of assets on the GitHub Release, rather than from the outcome of the delegated
release workflow run. If true, a release could be judged delivered (or missing) for the wrong reason:
for example a partial upload with the expected count, or a renamed asset set.

Not confirmed. 0.12.7 added a `dist-manifest.json` repair in the same area.

## Wanted

Analysis: how verify actually decides gh-releases delivery today, whether a wrong verdict is reachable on a
real cargo-dist release, and a fix sketch if so.
