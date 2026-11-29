use std::cell::RefCell;
use std::io;
use std::path::Path;

use super::*;
use crate::ports::{Clock, CommandOutput, CommandRunner, RegistryQuery};
use crate::release::adapters::EMPTY_ARTIFACTS;

struct ClockFake;
impl Clock for ClockFake {
    fn now_unix(&self) -> u64 {
        0
    }
}

struct RegistryFake;
impl RegistryQuery for RegistryFake {
    fn published_versions(&self, _ecosystem: &str, _package: &str) -> io::Result<Vec<String>> {
        Ok(Vec::new())
    }
}

const ARCHIVES: [&str; 3] = [
    "tool-aarch64-apple-darwin.tar.xz",
    "tool-aarch64-unknown-linux-musl.tar.xz",
    "tool-x86_64-unknown-linux-musl.tar.xz",
];

fn manifest(tag: &str, version: &str) -> String {
    format!(
        r#"{{"announcement_tag":"{tag}","releases":[{{"app_name":"tool","app_version":"{version}","artifacts":["{}","{}","{}"]}}]}}"#,
        ARCHIVES[0], ARCHIVES[1], ARCHIVES[2]
    )
}

const ONE_LIVE_ARTIFACT: &str =
    r#"{"total_count":1,"artifacts":[{"name":"artifacts-dist-manifest","expired":false}]}"#;

fn release_view(assets: &[&str]) -> String {
    let assets = assets
        .iter()
        .map(|name| format!(r#"{{"name":"{name}"}}"#))
        .collect::<Vec<_>>()
        .join(",");
    format!(r#"{{"tagName":"v1.0.0","isDraft":false,"assets":[{assets}]}}"#)
}

/// The observed GitHub side of one release. Every field is what the fake `gh`
/// answers; the run is the exact tag-commit run of `release.yml`.
struct Github {
    release: Result<String, String>,
    run_conclusion: &'static str,
    run_status: &'static str,
    /// `None`: the artifact download fails; `Some(text)`: it writes this manifest.
    artifact: Option<String>,
    /// The run's artifact list for the manifest name, as the GitHub API returns it.
    artifact_list: &'static str,
    upload_ok: bool,
    calls: RefCell<Vec<String>>,
}

impl Github {
    /// The observed incident: a green run, every archive on the Release, no
    /// manifest, and the host job's manifest artifact intact.
    fn incident() -> Self {
        Self {
            release: Ok(release_view(&ARCHIVES)),
            run_conclusion: "success",
            run_status: "completed",
            artifact: Some(manifest("v1.0.0", "1.0.0")),
            artifact_list: ONE_LIVE_ARTIFACT,
            upload_ok: true,
            calls: RefCell::new(Vec::new()),
        }
    }

    fn calls_starting(&self, prefix: &str) -> Vec<String> {
        self.calls
            .borrow()
            .iter()
            .filter(|call| call.starts_with(prefix))
            .cloned()
            .collect()
    }
}

fn ok(stdout: impl Into<String>) -> CommandOutput {
    CommandOutput {
        status: Some(0),
        stdout: stdout.into(),
        stderr: String::new(),
    }
}

fn fail(stderr: &str) -> CommandOutput {
    CommandOutput {
        status: Some(1),
        stdout: String::new(),
        stderr: stderr.to_string(),
    }
}

impl CommandRunner for Github {
    fn run(&self, program: &str, args: &[&str], _cwd: &Path) -> io::Result<CommandOutput> {
        self.calls
            .borrow_mut()
            .push(format!("{program} {}", args.join(" ")));
        Ok(match (program, args) {
            ("git", ["rev-list", ..]) => ok("abc123\n"),
            ("gh", ["release", "view", ..]) => match &self.release {
                Ok(view) => ok(view.clone()),
                Err(stderr) => fail(stderr),
            },
            ("gh", ["run", "list", ..]) => ok(format!(
                r#"[{{"databaseId":46,"status":"{}","conclusion":"{}","headBranch":"v1.0.0","headSha":"abc123","url":"https://example/run/46"}}]"#,
                self.run_status, self.run_conclusion
            )),
            ("gh", ["run", "view", ..]) => ok(format!(
                r#"{{"status":"completed","conclusion":"{}","url":"https://example/run/46","jobs":[]}}"#,
                self.run_conclusion
            )),
            ("gh", ["api", endpoint]) => {
                assert_eq!(
                    *endpoint,
                    "repos/{owner}/{repo}/actions/runs/46/artifacts?name=artifacts-dist-manifest&per_page=100"
                );
                ok(self.artifact_list)
            }
            ("gh", ["run", "download", run, "--name", name, "--dir", dir]) => {
                assert_eq!(*run, "46");
                assert_eq!(*name, DIST_MANIFEST_ARTIFACT);
                match &self.artifact {
                    Some(text) => {
                        std::fs::create_dir_all(dir)?;
                        std::fs::write(Path::new(dir).join(DIST_MANIFEST), text)?;
                        ok("")
                    }
                    None => fail("no valid artifacts found to download"),
                }
            }
            ("gh", ["release", "upload", "v1.0.0", "--", file]) => {
                assert!(file.ends_with(DIST_MANIFEST));
                assert!(
                    Path::new(file).exists(),
                    "uploaded file must be the downloaded manifest"
                );
                if self.upload_ok {
                    ok("")
                } else {
                    fail("asset under the same name already exists")
                }
            }
            other => panic!("unexpected command {other:?}"),
        })
    }
}

fn repair(github: &Github) -> ManifestRepair {
    let (clock, registry) = (ClockFake, RegistryFake);
    let ctx = EffectCtx {
        runner: github,
        clock: &clock,
        registry: &registry,
        repo_root: Path::new("/repo"),
        artifacts: &EMPTY_ARTIFACTS,
    };
    repair_missing_dist_manifest(&ctx, "1.0.0", "tool")
}

#[test]
fn green_run_with_only_the_manifest_missing_is_repaired_from_the_run_artifact() {
    let github = Github::incident();
    assert_eq!(repair(&github), ManifestRepair::Repaired { run_id: 46 });
    let uploads = github.calls_starting("gh release upload");
    assert_eq!(uploads.len(), 1);
    assert!(
        !uploads[0].contains("--clobber"),
        "the repair must never overwrite an asset: {}",
        uploads[0]
    );
    // The scratch download is cleaned up.
    let file = uploads[0].rsplit(' ').next().unwrap();
    assert!(!Path::new(file).exists());
}

#[test]
fn a_release_that_has_its_manifest_is_left_alone() {
    let mut assets = ARCHIVES.to_vec();
    assets.push(DIST_MANIFEST);
    let github = Github {
        release: Ok(release_view(&assets)),
        ..Github::incident()
    };
    assert_eq!(repair(&github), ManifestRepair::NotApplicable);
    assert!(github.calls_starting("gh run").is_empty());
}

#[test]
fn a_run_that_is_not_green_is_never_repaired() {
    for (status, conclusion) in [
        ("in_progress", ""),
        ("completed", "failure"),
        ("completed", "cancelled"),
    ] {
        let github = Github {
            run_status: status,
            run_conclusion: conclusion,
            ..Github::incident()
        };
        assert_eq!(
            repair(&github),
            ManifestRepair::NotApplicable,
            "{status}/{conclusion}"
        );
        assert!(github.calls_starting("gh run download").is_empty());
        assert!(github.calls_starting("gh release upload").is_empty());
    }
}

#[test]
fn other_missing_assets_refuse_the_repair_and_name_them() {
    let github = Github {
        release: Ok(release_view(&ARCHIVES[..2])),
        ..Github::incident()
    };
    let ManifestRepair::Refused { run_id, detail } = repair(&github) else {
        panic!("expected a refusal");
    };
    assert_eq!(run_id, Some(46));
    assert!(detail.contains(ARCHIVES[2]), "{detail}");
    assert!(github.calls_starting("gh release upload").is_empty());
}

#[test]
fn an_absent_artifact_refuses_without_uploading() {
    let github = Github {
        artifact: None,
        ..Github::incident()
    };
    let ManifestRepair::Refused { detail, .. } = repair(&github) else {
        panic!("expected a refusal");
    };
    assert!(detail.contains(DIST_MANIFEST_ARTIFACT), "{detail}");
    assert!(github.calls_starting("gh release upload").is_empty());
}

#[test]
fn a_manifest_for_another_tag_or_version_is_refused() {
    for (text, needle) in [
        (manifest("v0.9.0", "1.0.0"), "announces `v0.9.0`"),
        (manifest("v1.0.0", "0.9.0"), "at 0.9.0"),
        (
            r#"{"announcement_tag":"v1.0.0","releases":[]}"#.to_string(),
            "does not list package",
        ),
        ("not json".to_string(), "not a cargo-dist manifest"),
    ] {
        let github = Github {
            artifact: Some(text),
            ..Github::incident()
        };
        let ManifestRepair::Refused { detail, .. } = repair(&github) else {
            panic!("expected a refusal for {needle}");
        };
        assert!(detail.contains(needle), "{detail}");
        assert!(github.calls_starting("gh release upload").is_empty());
    }
}

#[test]
fn an_unreadable_or_draft_release_is_not_repaired() {
    for release in [
        Err("HTTP 502".to_string()),
        Err("release not found".to_string()),
        Ok(r#"{"tagName":"v1.0.0","isDraft":true,"assets":[]}"#.to_string()),
    ] {
        let github = Github {
            release,
            ..Github::incident()
        };
        assert_eq!(repair(&github), ManifestRepair::NotApplicable);
        assert!(github.calls_starting("gh run").is_empty());
    }
}

#[test]
fn a_failed_upload_is_reported_not_claimed() {
    let github = Github {
        upload_ok: false,
        ..Github::incident()
    };
    let ManifestRepair::Refused { detail, .. } = repair(&github) else {
        panic!("expected a refusal");
    };
    assert!(detail.contains("already exists"), "{detail}");
}

#[test]
fn a_rerun_with_two_live_manifest_artifacts_is_refused() {
    let github = Github {
        artifact_list: r#"{"total_count":2,"artifacts":[{"name":"artifacts-dist-manifest","expired":false},{"name":"artifacts-dist-manifest","expired":false}]}"#,
        ..Github::incident()
    };
    let ManifestRepair::Refused { detail, .. } = repair(&github) else {
        panic!("expected a refusal");
    };
    assert!(detail.contains("2 unexpired"), "{detail}");
    assert!(github.calls_starting("gh run download").is_empty());
    assert!(github.calls_starting("gh release upload").is_empty());
}

#[test]
fn an_expired_earlier_artifact_does_not_block_the_live_one() {
    let github = Github {
        artifact_list: r#"{"total_count":2,"artifacts":[{"name":"artifacts-dist-manifest","expired":true},{"name":"artifacts-dist-manifest","expired":false}]}"#,
        ..Github::incident()
    };
    assert_eq!(repair(&github), ManifestRepair::Repaired { run_id: 46 });
}
