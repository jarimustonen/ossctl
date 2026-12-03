//! Repair of a cargo-dist GitHub Release that lacks only `dist-manifest.json`.
//!
//! cargo-dist's generated `release.yml` uploads `dist-manifest.json` as the
//! `artifacts-dist-manifest` workflow artifact in its `host` job and, about a
//! second later in the same job, downloads `artifacts-*` to assemble the Release.
//! GitHub's artifact listing does not always show an artifact the same job has
//! just finalized, so a fully green run can create a Release with every archive
//! but no manifest. Verify reads that manifest to know which archives to expect,
//! so without it the gh-releases target can never reconcile.
//!
//! The repair is deliberately narrow. It runs only when all of these hold:
//!
//! - the tagged Release exists, is published, and lacks `dist-manifest.json`;
//! - the tag-triggered `release.yml` run for the tag's commit concluded `success`;
//! - that run holds exactly one unexpired `artifacts-dist-manifest` artifact (a
//!   re-run attempt could leave two that differ only in checksums), and the
//!   manifest in it announces this tag and this package at this version;
//! - every other artifact that manifest names is already on the Release.
//!
//! Only then is the run's own manifest uploaded to the Release, without
//! `--clobber`, so an asset that appeared in the meantime is never overwritten.
//! The caller re-observes the Release through the ordinary verify path, which
//! downloads the now-attached manifest and checks every archive against it.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::contract::schema::Adapter;
use crate::protocol::reconcile::DelegatedRunStatus;

use super::adapters::binary::{release_asset_names, DistManifest, DIST_MANIFEST};
use super::adapters::EffectCtx;

/// The workflow artifact cargo-dist's `host` job uploads the manifest as.
pub const DIST_MANIFEST_ARTIFACT: &str = "artifacts-dist-manifest";

/// What one repair attempt concluded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestRepair {
    /// The situation is not the one this repair handles: the manifest is present,
    /// the Release cannot be read, or the release run is not (yet) green. Nothing
    /// was changed and nothing needs saying.
    NotApplicable,
    /// The run is green and the Release lacks its manifest, but the repair would
    /// not be safe or could not be completed. Nothing was uploaded; the detail
    /// says why.
    Refused {
        /// The release run, when it was resolved.
        run_id: Option<u64>,
        /// Why the repair did not happen.
        detail: String,
    },
    /// The run's `dist-manifest.json` was uploaded to the Release.
    Repaired {
        /// The release run whose artifact supplied the manifest.
        run_id: u64,
    },
}

/// Attempt the repair for `package` at `version`. See the module docs for the
/// exact preconditions; every effect goes through `ctx.runner`, apart from the
/// scratch directory the artifact is downloaded into and read from.
#[must_use]
pub fn repair_missing_dist_manifest(
    ctx: &EffectCtx<'_>,
    version: &str,
    package: &str,
) -> ManifestRepair {
    let Ok(observed) = release_asset_names(ctx, version) else {
        return ManifestRepair::NotApplicable;
    };
    if observed.contains(DIST_MANIFEST) {
        return ManifestRepair::NotApplicable;
    }
    let Some(run) = super::delegated::observe_github_run(ctx, Adapter::CargoDist, version) else {
        return ManifestRepair::NotApplicable;
    };
    if run.status != DelegatedRunStatus::Success {
        return ManifestRepair::NotApplicable;
    }
    let Some(run_id) = run.run_id else {
        return ManifestRepair::NotApplicable;
    };

    let scratch = scratch_dir(run_id);
    let result = download_and_upload(ctx, version, package, run_id, &observed, &scratch);
    let _ = std::fs::remove_dir_all(&scratch);
    match result {
        Ok(()) => ManifestRepair::Repaired { run_id },
        Err(detail) => ManifestRepair::Refused {
            run_id: Some(run_id),
            detail,
        },
    }
}

fn download_and_upload(
    ctx: &EffectCtx<'_>,
    version: &str,
    package: &str,
    run_id: u64,
    observed: &BTreeSet<String>,
    scratch: &Path,
) -> Result<(), String> {
    let tag = format!("v{version}");
    require_single_manifest_artifact(ctx, run_id)?;
    let run = run_id.to_string();
    let dir = scratch.to_string_lossy().to_string();
    let out = ctx
        .runner
        .run(
            "gh",
            &[
                "run",
                "download",
                &run,
                "--name",
                DIST_MANIFEST_ARTIFACT,
                "--dir",
                &dir,
            ],
            ctx.repo_root,
        )
        .map_err(|error| {
            format!(
                "could not download artifact `{DIST_MANIFEST_ARTIFACT}` from run {run_id}: {error}"
            )
        })?;
    if out.status != Some(0) {
        return Err(format!(
            "could not download artifact `{DIST_MANIFEST_ARTIFACT}` from run {run_id}: {}",
            out.stderr.trim()
        ));
    }
    let path = scratch.join(DIST_MANIFEST);
    let text = std::fs::read_to_string(&path).map_err(|error| {
        format!("artifact `{DIST_MANIFEST_ARTIFACT}` from run {run_id} has no readable `{DIST_MANIFEST}`: {error}")
    })?;
    let manifest: DistManifest = serde_json::from_str(&text).map_err(|error| {
        format!("`{DIST_MANIFEST}` from run {run_id} is not a cargo-dist manifest: {error}")
    })?;
    if manifest.announcement_tag != tag {
        return Err(format!(
            "`{DIST_MANIFEST}` from run {run_id} announces `{}`, not `{tag}`",
            manifest.announcement_tag
        ));
    }
    let Some(release) = manifest.releases.iter().find(|r| r.app_name == package) else {
        return Err(format!(
            "`{DIST_MANIFEST}` from run {run_id} does not list package `{package}`"
        ));
    };
    if release.app_version != version {
        return Err(format!(
            "`{DIST_MANIFEST}` from run {run_id} records `{package}` at {}, not {version}",
            release.app_version
        ));
    }
    if release.artifacts.is_empty() {
        return Err(format!(
            "`{DIST_MANIFEST}` from run {run_id} lists no artifacts for `{package}`"
        ));
    }
    let missing: BTreeSet<&str> = manifest
        .releases
        .iter()
        .flat_map(|release| release.artifacts.iter())
        .map(String::as_str)
        .filter(|name| *name != DIST_MANIFEST && !observed.contains(*name))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "the Release also lacks {} other asset(s) the manifest names ({}); only a Release missing nothing but `{DIST_MANIFEST}` is repaired",
            missing.len(),
            missing.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    let file = path.to_string_lossy().to_string();
    let out = ctx
        .runner
        .run(
            "gh",
            &["release", "upload", &tag, "--", &file],
            ctx.repo_root,
        )
        .map_err(|error| format!("could not upload `{DIST_MANIFEST}` to `{tag}`: {error}"))?;
    if out.status != Some(0) {
        return Err(format!(
            "could not upload `{DIST_MANIFEST}` to `{tag}`: {}",
            out.stderr.trim()
        ));
    }
    Ok(())
}

#[derive(serde::Deserialize)]
struct ArtifactList {
    artifacts: Vec<ArtifactRow>,
}

#[derive(serde::Deserialize)]
struct ArtifactRow {
    name: String,
    expired: bool,
}

/// A re-run attempt can leave an earlier attempt's manifest artifact beside the
/// green attempt's, and `gh run download --name` does not say which one it takes.
/// The two would pass every name-based check yet differ in checksums, so the
/// repair proceeds only when the run holds exactly one live manifest artifact.
fn require_single_manifest_artifact(ctx: &EffectCtx<'_>, run_id: u64) -> Result<(), String> {
    let endpoint = format!(
        "repos/{{owner}}/{{repo}}/actions/runs/{run_id}/artifacts?name={DIST_MANIFEST_ARTIFACT}&per_page=100"
    );
    let out = ctx
        .runner
        .run("gh", &["api", &endpoint], ctx.repo_root)
        .map_err(|error| format!("could not list the artifacts of run {run_id}: {error}"))?;
    if out.status != Some(0) {
        return Err(format!(
            "could not list the artifacts of run {run_id}: {}",
            out.stderr.trim()
        ));
    }
    let list: ArtifactList = serde_json::from_str(&out.stdout).map_err(|error| {
        format!("GitHub returned an unreadable artifact list for run {run_id}: {error}")
    })?;
    let live = list
        .artifacts
        .iter()
        .filter(|artifact| artifact.name == DIST_MANIFEST_ARTIFACT && !artifact.expired)
        .count();
    match live {
        1 => Ok(()),
        0 => Err(format!(
            "run {run_id} holds no unexpired `{DIST_MANIFEST_ARTIFACT}` artifact"
        )),
        n => Err(format!(
            "run {run_id} holds {n} unexpired `{DIST_MANIFEST_ARTIFACT}` artifacts (a re-run attempt); refusing to guess which belongs to the published archives"
        )),
    }
}

fn scratch_dir(run_id: u64) -> PathBuf {
    // The clock alone does not make the name unique: macOS reports time in
    // microseconds, so two repairs of the same run in one process (parallel
    // tests) could share a directory and read each other's manifest.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!(
        "shipshape-dist-manifest-{run_id}-{}-{nanos}-{seq}",
        std::process::id()
    ))
}

#[cfg(test)]
mod tests;
