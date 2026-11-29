---
created: 2026-11-28
updated: 2026-11-29
type: bug
reporter: pi-conductor
status: fixed
priority: normal
provenance: agent
source_ref: agent:taskfleet-conductor/release:v0.23.0/dist-manifest-missing
lane: unlaned
closed: 2026-11-29
closed_by: worker
commits:
- hash: 16e1bfb
  summary: repair a green cargo-dist Release missing only dist-manifest.json
- hash: f8539eb
  summary: refuse the repair when a run holds two manifest artifacts
---

# Green cargo-dist release omits dist-manifest.json; verify stops on gh-releases

## Description

## Observed

Two consecutive Taskfleet releases (Open-Habitat/taskfleet v0.22.0 on 2026-11-26 and v0.23.0 on 2026-11-28, run 46120531630) published a GitHub Release without `dist-manifest.json`, although every job of cargo-dist 0.33.0's generated `release.yml` was green. `release cut` then stopped in verify with `rust:taskfleet:gh-releases is missing at its destination`; crates.io and Homebrew matched. v0.21.0 and v0.21.1 (same day, same workflow file; `release.yml` did not change between v0.21.1 and v0.22.0) had the asset.

## Likely cause

In the `host` job, `actions/upload-artifact@v7` uploads `artifacts-dist-manifest` and the next step, `actions/download-artifact@v8` with `pattern: artifacts-*`, runs about one second later. In run 46120531630 it reported "Total of 5 artifact(s) downloaded" (plan manifest, three local builds, global), without the artifact uploaded a second earlier in the same job, so `gh release create … artifacts/*` had no `dist-manifest.json`. This looks like the artifact listing no longer seeing a just-finalized upload from the same job (a GitHub-side change between 26.11. 06:36 and 07:01 UTC), not a repository change. Not confirmed against GitHub or cargo-dist issues.

## Recovery used both times

`gh run download <run> -n artifacts-dist-manifest`, `gh release upload <tag> dist-manifest.json`, then the wrapper's `resume`; `verify` matched all four targets.

## Expected

A green release workflow never leaves the gh-releases target unreconcilable. Options: the engine recognises a release whose only missing asset is `dist-manifest.json` and offers or performs the recovery from the host job's artifact; or the generated workflow copies `dist-manifest.json` into `artifacts/` directly instead of relying on the round trip (needs a cargo-dist-compatible way, since `dist generate --check` rejects hand edits); or check upstream cargo-dist for a fix.

## Resolution

### 2026-11-29T18:54:03Z · @worker

No upstream fix exists (cargo-dist 0.33.1/0.34.0 keep the host job's upload-then-download order; several downstream projects hit the same race in November 2026). Fixed in the engine: during `release cut`/`resume` verify, when the cargo-dist release run is green, the Release is published, the run holds exactly one unexpired `artifacts-dist-manifest` artifact whose manifest announces this tag and package@version, and every other asset that manifest names is already on the Release, shipshape uploads that manifest (no --clobber), re-verifies through the normal manifest-vs-assets check, and prints `repaired:` in text output. Any other gap uploads nothing, and the verify error says why. `release verify` stays read-only. Usable from the next shipshape release; downstream repos need no workflow change.
