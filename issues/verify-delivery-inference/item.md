---
created: 2026-11-29
updated: 2026-11-29
type: bug
status: cannot-reproduce
priority: normal
lane: unlaned
closed: 2026-11-29
closed_by: conductor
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

## Triage analysis

**Verdict: expected behaviour.** Verify does not decide gh-releases delivery by asset count, and a
wrong verdict is not reachable on a real cargo-dist release. No fix is needed.
**Severity:** none (no defect found). **Affected area:** `release/adapters/binary.rs`
(`observe_cargo_dist_release`), `release/delegated.rs`, the verify barrier in
`release/coordinator.rs`, and `release/reconcile.rs` (`classify_delegated`).
**Repro status:** the reported behaviour does not reproduce. Probed with existing tests and a
throwaway unit test (not committed).

### How a cargo-dist gh-releases target is decided today

Two gates, both required, and the same in a live cut and in post-hoc `release verify`:

1. **The workflow run.** `delegated::observe_github_run` finds the one `release.yml` push run whose
   head branch is `v<version>` and whose head SHA is the tag's commit. A queued or in-progress run is
   `Pending`. A completed run that is not `success` is `Failed`, with the failed jobs named. No visible
   run is `Pending`. More than one matching run, or anything unreadable, is `Unknown`. In a cut,
   `wait_for_delegated_runs` blocks until the run succeeds (or the window runs out) before any
   destination is looked at. In reconcile, a run that is not `Success` makes the outcome `Unknown`
   without reading the destination.
2. **The destination, checked against cargo-dist's own inventory.** `gh release view v<version>`
   returns the asset names. A draft, a tag mismatch, or `release not found` is `Missing`, and any
   other failure is `Unknown`. `dist-manifest.json` must be among the assets; it is then downloaded
   and must announce the same tag and, for the planned package, the same `app_version`
   (otherwise `Conflicts`). An unknown package or unparseable manifest is `Unknown`. The result is
   `Matches` only when the manifest lists at least one artifact and every one of them is present on
   the Release **by exact name**. Otherwise it is `Missing`. If a green run's Release lacks only the
   manifest, verify first repairs it from the run's artifact (the 0.12.7 change) and then checks again.

`Missing`, `Unknown` and `Conflicts` all fail the verify barrier. Only `Matches` passes. Asset count
plays no part. The plain `observe_release_assets` check ("at least one asset" when no expected list
is given) is used only by the engine-owned `manual` binary adapter, never for a cargo-dist target.

### The scenarios asked about

| Scenario | Verdict | Correct? |
|---|---|---|
| Workflow still running | Cut: waits and reports `Pending`. Reconcile: `Unknown` | yes (mild at worst: stop and resume) |
| Partial upload (upload step fails) | `gh release create … artifacts/*` fails, so the run is `Failed`; the destination is never read | yes |
| Partial Release with a green run | some manifest artifact is absent, so `Missing` | yes |
| Renamed or replaced assets | the manifest names are absent, so `Missing` (probe confirmed) | yes |
| Same number of assets, wrong names | `Missing` (probe confirmed: the count is ignored) | yes |
| Re-run with extra assets | extras are ignored; `Matches` if the manifest set is present (probe confirmed). A re-run reuses the run id, so it does not show up as a second run | yes |
| Tag deleted and re-pushed at the same commit | two matching runs, so `Unknown` (red, needs a person) | a false red, mild |
| Stale manifest from an earlier version | `announcement_tag` or `app_version` mismatch gives `Conflicts` | yes |
| Draft Release | `Missing` | yes |

For comparison, the live v0.12.7 Release has all 10 artifacts named in its manifest, plus the
manifest itself, and the names match exactly.

### Residuals considered and not filed

- **Presence is by name only.** Size, asset `state` and checksum are not checked. A truncated or
  `starter`-state asset under the correct name would pass. This needs a green release run, though,
  and cargo-dist uploads every file in one `gh release create`, which fails the job if any upload
  fails. It falls under the tracker bar's cosmic-ray scenarios.
- **The manifest vouches for itself, and the contract's platform list is not compared.** If a
  repository's `dist-workspace.toml` drops a target, the manifest lists fewer artifacts and the
  gh-releases target still passes. This is a documented choice: the contract's platform list may be
  broader than cargo-dist's targets. Wherever a Homebrew target exists, its check covers the gap,
  because the formula is held to the sealed platform set. The cause would be the repository's own
  configuration change, not a wrong verdict about this cut's delivery.

### Fix sketch

None needed. If the name-only residual ever matters, `release_asset_names` could also request
`state,size` and treat any asset that is not `uploaded`, or has size 0, as absent. That is a
small, local change in `adapters/binary.rs`.
