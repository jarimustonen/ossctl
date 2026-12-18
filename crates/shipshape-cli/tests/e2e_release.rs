mod e2e;

use std::fs;
use std::process::Command;

use e2e::{error_code, json, only_run_id, plan_id, Shims, TempRepo};

#[test]
fn plan_is_deterministic_and_has_the_release_shape() {
    let repo = TempRepo::new("approved");
    let shims = Shims::new();

    let first = repo.run(&shims, &["--json", "release", "plan"]);
    let second = repo.run(&shims, &["--json", "release", "plan"]);

    assert!(first.status.success(), "first plan failed: {first:?}");
    assert!(second.status.success(), "second plan failed: {second:?}");
    let first = json(&first);
    let second = json(&second);
    assert_eq!(first["data"]["plan_id"], second["data"]["plan_id"]);
    assert_eq!(first["data"]["version"], "0.1.0");
    assert!(first["data"].get("release_branch").is_none());
    assert_eq!(
        first["data"]["phases"],
        serde_json::json!([
            "dry-run-all",
            "build-all",
            "publish-all",
            "tag",
            "dist",
            "verify",
            "advance-branch"
        ])
    );
    assert!(
        shims.log().is_empty(),
        "planning must not run external shims"
    );
}

#[test]
fn cut_refuses_a_draft_contract() {
    let repo = TempRepo::new("draft");
    let shims = Shims::new();

    let output = repo.run(
        &shims,
        &["--json", "release", "cut", "--plan", "irrelevant"],
    );

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(error_code(&output), "not_approved");
    assert!(
        shims.log().is_empty(),
        "approval refusal must happen before effects"
    );
}

#[test]
fn cut_with_the_wrong_plan_id_reports_plan_stale() {
    let repo = TempRepo::new("approved");
    let shims = Shims::new();

    let plan = plan_id(&repo, &shims);
    repo.append_commit("drift.txt", "the sealed HEAD has moved\n");
    let output = repo.run(&shims, &["--json", "release", "cut", "--plan", &plan]);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(error_code(&output), "plan_stale");
    assert!(
        shims.log().is_empty(),
        "plan drift refusal must happen before effects"
    );
}

#[test]
fn dry_run_failure_is_journaled_and_never_tags() {
    let repo = TempRepo::new("approved");
    let shims = Shims::new();
    let plan = plan_id(&repo, &shims);
    shims.fail_after_version_probe("cargo", "simulated cargo failure");

    let cut = repo.run(&shims, &["--json", "release", "cut", "--plan", &plan]);

    assert_eq!(cut.status.code(), Some(2));
    assert_eq!(error_code(&cut), "release_failed");
    shims.assert_called("cargo");
    let run_id = only_run_id(&repo);
    let journal = fs::read_to_string(repo.journal_dir().join(&run_id).join("journal.jsonl"))
        .expect("read journal");
    assert!(journal.contains("phase_completed"));
    assert!(journal.contains("dry_run"));
    assert!(journal.contains("failed"));

    let list = repo.run(&shims, &["--json", "release", "list"]);
    assert!(list.status.success(), "list failed: {list:?}");
    assert_eq!(json(&list)["data"]["in_flight_count"], 1);
    assert_eq!(json(&list)["data"]["runs"][0]["run_id"], run_id);

    let show = repo.run(&shims, &["--json", "release", "show", &run_id]);
    assert!(show.status.success(), "show failed: {show:?}");
    assert_eq!(
        json(&show)["data"]["state"]["phases"],
        serde_json::json!([{"phase": "dry_run", "outcome": "failed"}])
    );
    assert!(!Command::new("git")
        .args(["rev-parse", "--verify", "refs/tags/v0.1.0"])
        .current_dir(repo.path())
        .output()
        .expect("query git tag")
        .status
        .success());
}

#[test]
fn a_publish_none_repo_plans_and_cuts_a_tag_only_release() {
    // End to end for the private, never-published repo: the contract's explicit
    // `targets: []` survives into the plan (no phantom crates.io target), the plan
    // says so, and the cut tags without publishing anything or creating a GitHub
    // Release — no `cargo` and no `gh` process is ever spawned.
    let repo = TempRepo::new("approved");
    repo.use_publish_none_contract();
    let shims = Shims::new();

    let plan = repo.run(&shims, &["--json", "release", "plan"]);
    assert!(plan.status.success(), "plan failed: {plan:?}");
    let plan_json = json(&plan);
    assert_eq!(plan_json["data"]["targets"], serde_json::json!([]));
    let warnings = plan_json["warnings"].as_array().expect("warnings array");
    assert!(
        warnings
            .iter()
            .any(|w| w.as_str().unwrap_or_default().contains("git tag only")),
        "the plan must say it is tag-only: {warnings:?}"
    );

    let plan_id = plan_json["data"]["plan_id"].as_str().expect("plan id");
    let cut = repo.run(&shims, &["--json", "release", "cut", "--plan", plan_id]);
    assert!(cut.status.success(), "tag-only cut failed: {cut:?}");
    let stream = std::str::from_utf8(&cut.stdout).unwrap();

    // The tag landed …
    assert!(Command::new("git")
        .args(["rev-parse", "--verify", "refs/tags/v0.1.0"])
        .current_dir(repo.path())
        .output()
        .expect("query git tag")
        .status
        .success());
    // … and nothing else did: no publish, no Release, no external publisher invoked.
    assert!(
        shims.log().is_empty(),
        "a tag-only cut ran external publishers: {}",
        shims.log()
    );
    let run_id = only_run_id(&repo);
    let journal = fs::read_to_string(repo.journal_dir().join(&run_id).join("journal.jsonl"))
        .expect("read journal");
    for forbidden in [
        "target_published",
        "target_delegated",
        "github_release_created",
        "github_release_delegated",
    ] {
        assert!(
            !journal.contains(forbidden),
            "tag-only cut journalled {forbidden}:\n{journal}"
        );
    }
    assert!(journal.contains("tag_pushed_remote"));
    assert!(journal.contains("default_branch_advanced"));
    assert_eq!(stream, journal);
    assert!(journal.lines().all(
        |line| serde_json::from_str::<serde_json::Value>(line).unwrap()["schema_version"] == 6
    ));
    let verify_ok = journal.lines().any(|line| {
        let event: serde_json::Value = serde_json::from_str(line).expect("journal event JSON");
        event["kind"] == "phase_completed" && event["phase"] == "verify" && event["outcome"] == "ok"
    });
    assert!(
        verify_ok,
        "verify must complete (nothing to observe is not Unknown):\n{journal}"
    );
}

const MAINTENANCE: &str = "maintenance/0.1";
const MAINTENANCE_REF: &str = "refs/heads/maintenance/0.1";

fn named_branch_repo(diverge_default: bool) -> (TempRepo, String, String, String) {
    let repo = TempRepo::new("approved");
    let default = repo.git(&["symbolic-ref", "--short", "HEAD"]);
    repo.git(&["switch", "-c", MAINTENANCE]);
    repo.use_publish_none_contract();
    repo.append_commit(
        "CHANGELOG.md",
        "# Changelog\n\n## [Unreleased]\n\n### Fixed\n\n- Patch.\n",
    );
    repo.git(&["push", "origin", MAINTENANCE]);
    let base = repo.git(&["rev-parse", "HEAD"]);
    if diverge_default {
        repo.git(&["switch", &default]);
        repo.append_commit("default-only.txt", "default-only change\n");
        repo.git(&["push", "origin", &default]);
        repo.git(&["switch", MAINTENANCE]);
    }
    let default_tip = repo.git(&["rev-parse", &format!("refs/heads/{default}")]);
    (repo, default, default_tip, base)
}

fn remote_ref(repo: &TempRepo, reference: &str) -> Option<String> {
    repo.git(&["ls-remote", "origin", reference])
        .split_once('\t')
        .map(|(sha, _)| sha.to_owned())
}

fn named_patch_plan(repo: &TempRepo, shims: &Shims) -> String {
    let output = repo.run(
        shims,
        &[
            "--json",
            "release",
            "plan",
            "--bump",
            "patch",
            "--branch",
            MAINTENANCE,
        ],
    );
    assert!(
        output.status.success(),
        "named patch plan failed: {output:?}"
    );
    let report = json(&output);
    assert_eq!(report["data"]["release_branch"], MAINTENANCE);
    assert_eq!(report["data"]["version"], "0.1.1");
    report["data"]["plan_id"].as_str().unwrap().to_owned()
}

#[cfg(unix)]
#[test]
fn named_patch_resumes_a_held_tag_without_touching_a_divergent_default() {
    use std::os::unix::fs::PermissionsExt;

    let (repo, default, default_tip, base) = named_branch_repo(true);
    let default_ref = format!("refs/heads/{default}");
    let shims = Shims::new();
    let plan = named_patch_plan(&repo, &shims);
    let hook = repo.remote_path().join("hooks/update");
    fs::write(
        &hook,
        r#"#!/bin/sh
case "$1" in
    refs/tags/*)
        commit=$(git rev-parse "$3^{commit}") || exit 1
        authorized=$(git rev-parse --verify refs/heads/release-authorization) || exit 1
        [ "$commit" = "$authorized" ] || exit 1 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    let cut = repo.run(&shims, &["--json", "release", "cut", "--plan", &plan]);
    assert_eq!(error_code(&cut), "release_failed");
    let run_id = only_run_id(&repo);
    let journal = repo.journal_dir().join(&run_id).join("journal.jsonl");
    let held = fs::read_to_string(&journal).unwrap();
    assert_eq!(std::str::from_utf8(&cut.stdout).unwrap(), held);
    let created: serde_json::Value = serde_json::from_str(held.lines().next().unwrap()).unwrap();
    assert_eq!(created["schema_version"], 7);
    assert_eq!(created["release_branch"], MAINTENANCE);
    assert!(
        held.contains("tag_created_local") && !held.contains("tag_pushed_remote"),
        "{held}"
    );
    assert_eq!(
        remote_ref(&repo, MAINTENANCE_REF).as_deref(),
        Some(base.as_str())
    );
    assert_eq!(
        remote_ref(&repo, &default_ref).as_deref(),
        Some(default_tip.as_str())
    );
    assert_eq!(remote_ref(&repo, "refs/tags/v0.1.1"), None);

    let output = repo.run(&shims, &["--json", "release", "verify", &run_id]);
    let branch = &json(&output)["data"]["release_branch"];
    assert_eq!(branch["branch"], MAINTENANCE);
    assert_eq!(branch["remote_tip"], base);
    assert_eq!(branch["outcome"], "missing");
    assert_eq!(fs::read_to_string(&journal).unwrap(), held);

    // Resume does not infer a release branch from the current checkout. It must
    // also refuse a missing named branch, not fall back or recreate it.
    repo.git(&["switch", &default]);
    repo.git(&["push", "origin", "--delete", MAINTENANCE]);
    let blocked = repo.run(&shims, &["--json", "release", "resume", &run_id]);
    assert_eq!(error_code(&blocked), "release_branch_not_found");
    assert_eq!(fs::read_to_string(&journal).unwrap(), held);
    assert_eq!(remote_ref(&repo, "refs/tags/v0.1.1"), None);
    repo.git(&["push", "origin", &format!("{base}:{MAINTENANCE_REF}")]);
    // The consumer's held-tag gate fast-forwards the branch to the journalled
    // bump before it authorizes the tag. Resume must work in that order too.
    let release = repo.git(&["rev-parse", "v0.1.1^{commit}"]);
    repo.git(&["push", "origin", &format!("{release}:{MAINTENANCE_REF}")]);
    repo.git(&[
        "push",
        "origin",
        &format!("{release}:refs/heads/release-authorization"),
    ]);
    assert_eq!(remote_ref(&repo, "refs/tags/v0.1.1"), None);

    let resume = repo.run(&shims, &["--json", "release", "resume", &run_id]);
    assert!(resume.status.success(), "named resume failed: {resume:?}");
    assert_ne!(release, base);
    assert_eq!(repo.git(&["rev-parse", "v0.1.1^1"]), base);
    assert_eq!(
        remote_ref(&repo, MAINTENANCE_REF).as_deref(),
        Some(release.as_str())
    );
    assert_eq!(
        remote_ref(&repo, &default_ref).as_deref(),
        Some(default_tip.as_str())
    );
    let completed = fs::read_to_string(&journal).unwrap();
    assert!(
        completed.contains("release_branch_advanced")
            && !completed.contains("default_branch_selected")
    );
    assert_eq!(completed.matches("\"kind\":\"bump_applied\"").count(), 1);
    let output = repo.run(&shims, &["--json", "release", "verify", &run_id]);
    let branch = &json(&output)["data"]["release_branch"];
    assert_eq!(branch["outcome"], "matches");
    assert_eq!(branch["remote_tip"], release);
}

#[cfg(unix)]
#[test]
fn named_resume_observes_an_already_pushed_tag_whose_receipt_was_lost() {
    use std::os::unix::fs::PermissionsExt;

    let (repo, _, _, base) = named_branch_repo(true);
    let shims = Shims::new();
    let planned = repo.run(
        &shims,
        &["--json", "release", "plan", "--branch", MAINTENANCE],
    );
    assert!(planned.status.success(), "named plan failed: {planned:?}");
    let plan_json = json(&planned);
    let plan = plan_json["data"]["plan_id"].as_str().unwrap();
    let hook = repo.remote_path().join("hooks/update");
    fs::write(
        &hook,
        "#!/bin/sh\ncase \"$1\" in refs/tags/*) exit 1;; esac\n",
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let cut = repo.run(&shims, &["--json", "release", "cut", "--plan", plan]);
    assert_eq!(error_code(&cut), "release_failed");
    let run_id = only_run_id(&repo);
    fs::remove_file(hook).unwrap();

    // Model a successful tag push whose receipt never reached the journal. Make a
    // further branch commit so equality alone cannot stand in for ancestry.
    repo.git(&["switch", "--detach", "v0.1.0^{commit}"]);
    repo.append_commit("post-release.txt", "not part of the release\n");
    let later = repo.git(&["rev-parse", "HEAD"]);
    repo.git(&["push", "origin", &format!("{later}:{MAINTENANCE_REF}")]);
    let refused = repo.run(&shims, &["--json", "release", "resume", &run_id]);
    assert_eq!(
        error_code(&refused),
        "invalid_release_branch",
        "without the remote tag the sealed branch has drifted"
    );
    assert_eq!(remote_ref(&repo, "refs/tags/v0.1.0"), None);

    repo.git(&["push", "origin", "refs/tags/v0.1.0"]);
    let resume = repo.run(&shims, &["--json", "release", "resume", &run_id]);
    assert!(
        resume.status.success(),
        "already-pushed tag was not adopted: {resume:?}"
    );
    assert_eq!(
        remote_ref(&repo, MAINTENANCE_REF).as_deref(),
        Some(later.as_str())
    );
    assert_eq!(repo.git(&["rev-parse", "v0.1.0^{commit}"]), base);
}

#[test]
fn named_patch_does_not_fast_forward_an_ancestor_default() {
    let (repo, default, default_tip, base) = named_branch_repo(false);
    repo.git(&["merge-base", "--is-ancestor", &default_tip, &base]);
    repo.git(&["config", "push.followTags", "true"]);
    repo.git(&["tag", "-am", "local-only tag", "scratch"]);
    let shims = Shims::new();
    let plan = named_patch_plan(&repo, &shims);
    let cut = repo.run(&shims, &["--json", "release", "cut", "--plan", &plan]);
    assert!(cut.status.success(), "named cut failed: {cut:?}");
    let release = repo.git(&["rev-parse", "v0.1.1^{commit}"]);
    assert_ne!(release, base);
    assert_eq!(remote_ref(&repo, "refs/tags/scratch"), None);
    assert_eq!(
        remote_ref(&repo, MAINTENANCE_REF).as_deref(),
        Some(release.as_str())
    );
    assert_eq!(
        remote_ref(&repo, &format!("refs/heads/{default}")).as_deref(),
        Some(default_tip.as_str())
    );
}

#[cfg(unix)]
#[test]
fn named_advance_does_not_recreate_a_concurrently_deleted_branch() {
    let (repo, default, default_tip, base) = named_branch_repo(false);
    let shims = Shims::new();
    let plan = named_patch_plan(&repo, &shims);
    // Delete the ref after the final observation and before Git advertises refs
    // for the push. Without the exact lease, a plain push could recreate it.
    shims.set_script(
        "git",
        r#"#!/bin/sh
export PATH="${PATH#*:}"
if [ "$1 $2" = "push --porcelain" ] && [ ! -f "$SHIM_DIR/branch-deleted" ]; then
    remote=$(git remote get-url --push origin) || exit 1
    git --git-dir="$remote" update-ref -d refs/heads/maintenance/0.1 || exit 1
    touch "$SHIM_DIR/branch-deleted" || exit 1
fi
exec git "$@"
"#,
    );
    let cut = repo.run(&shims, &["--json", "release", "cut", "--plan", &plan]);
    assert_eq!(error_code(&cut), "release_failed");
    let run_id = only_run_id(&repo);
    let events =
        fs::read_to_string(repo.journal_dir().join(&run_id).join("journal.jsonl")).unwrap();
    assert!(events.contains("\"phase\":\"advance_branch\",\"outcome\":\"failed\""));
    assert_eq!(remote_ref(&repo, MAINTENANCE_REF), None);
    assert!(remote_ref(&repo, "refs/tags/v0.1.1").is_some());
    let default_ref = format!("refs/heads/{default}");
    assert_eq!(
        remote_ref(&repo, &default_ref).as_deref(),
        Some(default_tip.as_str())
    );

    repo.git(&["push", "origin", &format!("{base}:{MAINTENANCE_REF}")]);
    let resume = repo.run(&shims, &["--json", "release", "resume", &run_id]);
    assert!(resume.status.success(), "named resume failed: {resume:?}");
    let release = repo.git(&["rev-parse", "v0.1.1^{commit}"]);
    assert_eq!(
        remote_ref(&repo, MAINTENANCE_REF).as_deref(),
        Some(release.as_str())
    );
    assert_eq!(
        remote_ref(&repo, &default_ref).as_deref(),
        Some(default_tip.as_str())
    );
}

#[test]
fn named_branch_is_bound_to_the_plan_address_and_cannot_be_removed_from_its_record() {
    let (repo, _, _, _) = named_branch_repo(false);
    let shims = Shims::new();
    let named = named_patch_plan(&repo, &shims);
    let default = repo.run(&shims, &["--json", "release", "plan", "--bump", "patch"]);
    assert!(
        default.status.success(),
        "default patch plan failed: {default:?}"
    );
    assert_ne!(json(&default)["data"]["plan_id"], named);
    let path = repo
        .journal_dir()
        .with_file_name("plans")
        .join(format!("{named}.json"));
    let original = fs::read(&path).unwrap();
    for replacement in [None, Some("another-branch")] {
        let mut document: serde_json::Value = serde_json::from_slice(&original).unwrap();
        let public = document["plan"].as_object_mut().unwrap();
        match replacement {
            Some(branch) => {
                public.insert("release_branch".into(), branch.into());
            }
            None => {
                public.remove("release_branch");
            }
        }
        fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        let cut = repo.run(&shims, &["--json", "release", "cut", "--plan", &named]);
        assert_eq!(error_code(&cut), "plan_store_corrupt");
        assert_eq!(remote_ref(&repo, "refs/tags/v0.1.1"), None);
    }
}

#[test]
fn named_branch_drift_is_refused_before_a_run_starts() {
    let (repo, _, _, base) = named_branch_repo(false);
    let shims = Shims::new();
    for (branch, error) in [
        ("refs/heads/maintenance/0.1", "invalid_release_branch"),
        ("does-not-exist", "release_branch_not_found"),
    ] {
        let output = repo.run(&shims, &["--json", "release", "plan", "--branch", branch]);
        assert_eq!(error_code(&output), error);
    }
    let plan = named_patch_plan(&repo, &shims);
    repo.append_commit("advance.txt", "concurrent maintenance change\n");
    repo.git(&["push", "origin", MAINTENANCE]);
    repo.git(&["switch", "--detach", &base]);
    let output = repo.run(&shims, &["--json", "release", "cut", "--plan", &plan]);
    assert_eq!(error_code(&output), "invalid_release_branch");
    assert!(!fs::read_dir(repo.journal_dir())
        .unwrap()
        .any(|entry| entry.unwrap().path().is_dir()));
    assert_eq!(remote_ref(&repo, "refs/tags/v0.1.1"), None);
}

#[test]
fn cargo_dist_version_mismatch_refuses_before_journal_or_repository_mutation() {
    let repo = TempRepo::new("approved");
    repo.use_cargo_dist_target();
    let shims = Shims::new();
    let plan = plan_id(&repo, &shims);
    let manifest_before = fs::read_to_string(repo.path().join("Cargo.toml")).unwrap();
    let contract_before = fs::read_to_string(repo.path().join("OSS-RELEASE.md")).unwrap();
    shims.set("dist", 0, "cargo-dist 0.31.0\n");

    let cut = repo.run(&shims, &["--json", "release", "cut", "--plan", &plan]);

    assert_eq!(cut.status.code(), Some(2));
    assert_eq!(error_code(&cut), "release_dependency_missing");
    let stderr = String::from_utf8_lossy(&cut.stderr);
    assert!(stderr.contains("cargo-dist 0.34.0"), "{stderr}");
    assert!(
        stderr.contains("cargo install cargo-dist --version 0.34.0 --locked"),
        "{stderr}"
    );
    let release_run_count = fs::read_dir(repo.journal_dir())
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .count();
    assert_eq!(
        release_run_count, 0,
        "dependency refusal created a release journal"
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("Cargo.toml")).unwrap(),
        manifest_before
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("OSS-RELEASE.md")).unwrap(),
        contract_before
    );
    assert!(!Command::new("git")
        .args(["rev-parse", "--verify", "refs/tags/v0.1.0"])
        .current_dir(repo.path())
        .output()
        .expect("query git tag")
        .status
        .success());
    assert!(
        shims
            .log()
            .lines()
            .all(|line| line.contains(" <--version>")),
        "preflight ran a mutating tool command: {}",
        shims.log()
    );
}

#[test]
fn missing_cargo_dist_refuses_a_bump_cut_before_any_mutation() {
    let repo = TempRepo::new("approved");
    repo.use_cargo_dist_target();
    let shims = Shims::new();
    let head = || {
        String::from_utf8(
            Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(repo.path())
                .output()
                .expect("query HEAD")
                .stdout,
        )
        .expect("HEAD is UTF-8")
    };
    let head_before = head();
    let manifest_before = fs::read_to_string(repo.path().join("Cargo.toml")).unwrap();
    let planned = repo.run(&shims, &["--json", "release", "plan", "--bump", "patch"]);
    assert!(planned.status.success(), "plan failed: {planned:?}");
    let plan = json(&planned)["data"]["plan_id"]
        .as_str()
        .expect("plan id")
        .to_string();
    shims.set("dist", 127, "");

    let cut = repo.run(
        &shims,
        &[
            "--json", "release", "cut", "--plan", &plan, "--bump", "patch",
        ],
    );

    assert_eq!(cut.status.code(), Some(2));
    assert_eq!(error_code(&cut), "release_dependency_missing");
    assert_eq!(head(), head_before);
    assert_eq!(
        fs::read_to_string(repo.path().join("Cargo.toml")).unwrap(),
        manifest_before
    );
    assert!(
        fs::read_dir(repo.journal_dir())
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .all(|entry| !entry.file_type().is_ok_and(|kind| kind.is_dir())),
        "dependency refusal created a release journal"
    );
    assert!(!Command::new("git")
        .args(["rev-parse", "--verify", "refs/tags/v0.1.1"])
        .current_dir(repo.path())
        .output()
        .expect("query git tag")
        .status
        .success());
    assert!(
        shims
            .log()
            .lines()
            .all(|line| line.contains(" <--version>")),
        "preflight ran a mutating tool command: {}",
        shims.log()
    );
}

#[test]
fn resume_rechecks_cargo_dist_before_retrying_an_incomplete_build() {
    let repo = TempRepo::new("approved");
    repo.use_cargo_dist_target();
    let shims = Shims::new();
    let plan = plan_id(&repo, &shims);
    shims.set_script(
        "dist",
        r#"#!/bin/sh
printf 'dist' >> "$SHIM_DIR/log"
for arg in "$@"; do printf ' <%s>' "$arg" >> "$SHIM_DIR/log"; done
printf '\n' >> "$SHIM_DIR/log"
if [ "$1" = "--version" ]; then
  printf 'cargo-dist 0.34.0\n'
  exit 0
fi
printf 'simulated dist build failure\n' >&2
exit 1
"#,
    );
    let cut = repo.run(&shims, &["--json", "release", "cut", "--plan", &plan]);
    assert_eq!(error_code(&cut), "release_failed");
    let run_id = only_run_id(&repo);
    let journal_path = repo.journal_dir().join(&run_id).join("journal.jsonl");
    let journal_before = fs::read_to_string(&journal_path).unwrap();
    assert!(journal_before.contains("\"phase\":\"build\""));
    shims.set_script("dist", "#!/bin/sh\nprintf 'cargo-dist 0.31.0\\n'\nexit 0\n");

    let resume = repo.run(&shims, &["--json", "release", "resume", &run_id]);

    assert_eq!(resume.status.code(), Some(2));
    assert_eq!(error_code(&resume), "release_dependency_missing");
    assert!(String::from_utf8_lossy(&resume.stderr).contains("cargo-dist 0.34.0"));
    assert_eq!(
        fs::read_to_string(journal_path).unwrap(),
        journal_before,
        "dependency refusal appended release events before the build retry"
    );
}

#[test]
fn delegated_release_with_zero_assets_fails_verify_and_is_posthoc_observable() {
    let repo = TempRepo::new("approved");
    repo.use_cargo_dist_target();
    let shims = Shims::new();
    shims.set_script(
        "gh",
        r#"#!/bin/sh
printf 'gh' >> "$SHIM_DIR/log"
for arg in "$@"; do printf ' <%s>' "$arg" >> "$SHIM_DIR/log"; done
printf '\n' >> "$SHIM_DIR/log"
if [ "$1 $2" = "run list" ]; then
  sha=$(git rev-parse HEAD)
  printf '[{"databaseId":42,"status":"completed","conclusion":"success","headBranch":"v0.1.0","headSha":"%s","url":"https://example/actions/runs/42"}]' "$sha"
elif [ "$1 $2" = "release view" ]; then
  printf '{"tagName":"v0.1.0","isDraft":false,"assets":[]}'
else
  printf '{}'
fi
"#,
    );
    let plan = plan_id(&repo, &shims);

    let cut = repo.run(&shims, &["--json", "release", "cut", "--plan", &plan]);

    assert_eq!(cut.status.code(), Some(2));
    assert_eq!(error_code(&cut), "release_failed");
    // The fake GitHub confirms no manifest artifact here, so the engine must not touch
    // the Release, and the fatal error says why it did not repair it.
    let stderr = String::from_utf8_lossy(&cut.stderr);
    assert!(
        stderr.contains("did not repair the missing dist-manifest.json"),
        "{stderr}"
    );
    assert!(!shims.log().contains("gh <release> <upload>"));
    let run_id = only_run_id(&repo);
    let journal = fs::read_to_string(repo.journal_dir().join(&run_id).join("journal.jsonl"))
        .expect("read journal");
    let verify_failed = journal.lines().any(|line| {
        let event: serde_json::Value = serde_json::from_str(line).expect("journal event JSON");
        event["kind"] == "phase_completed"
            && event["phase"] == "verify"
            && event["outcome"] == "failed"
    });
    assert!(
        verify_failed,
        "zero release assets must fail the verify barrier:\n{journal}"
    );

    let verify = repo.run(&shims, &["--json", "release", "verify", &run_id]);
    assert!(
        verify.status.success(),
        "post-hoc verify failed: {verify:?}"
    );
    let report = json(&verify);
    assert_eq!(report["data"]["summary"]["reconciled"], 1);
    assert_eq!(report["data"]["summary"]["missing"], 1);
    assert_eq!(report["data"]["targets"][0]["outcome"], "missing");
    shims.assert_called("gh");
}

#[test]
fn green_release_missing_only_its_manifest_is_repaired_from_the_run_artifact() {
    let repo = TempRepo::new("approved");
    repo.use_cargo_dist_target();
    let shims = Shims::new();
    shims.set_script(
        "gh",
        r#"#!/bin/sh
printf 'gh' >> "$SHIM_DIR/log"
for arg in "$@"; do printf ' <%s>' "$arg" >> "$SHIM_DIR/log"; done
printf '\n' >> "$SHIM_DIR/log"
manifest='{"announcement_tag":"v0.1.0","releases":[{"app_name":"e2e-fixture","app_version":"0.1.0","artifacts":["e2e-fixture-aarch64-apple-darwin.tar.xz"]}]}'
if [ "$1 $2" = "run list" ]; then
  sha=$(git rev-parse HEAD)
  printf '[{"databaseId":42,"status":"completed","conclusion":"success","headBranch":"v0.1.0","headSha":"%s","url":"https://example/actions/runs/42"}]' "$sha"
elif [ "$1 $2" = "release view" ]; then
  if [ -f "$SHIM_DIR/uploaded" ]; then
    printf '{"tagName":"v0.1.0","isDraft":false,"assets":[{"name":"e2e-fixture-aarch64-apple-darwin.tar.xz"},{"name":"dist-manifest.json"}]}'
  else
    printf '{"tagName":"v0.1.0","isDraft":false,"assets":[{"name":"e2e-fixture-aarch64-apple-darwin.tar.xz"}]}'
  fi
elif [ "$1" = "api" ]; then
  [ "$2" = "repos/{owner}/{repo}/actions/runs/42/artifacts?name=artifacts-dist-manifest&per_page=100" ] || exit 1
  printf '{"total_count":1,"artifacts":[{"name":"artifacts-dist-manifest","expired":false}]}'
elif [ "$1 $2" = "run download" ]; then
  [ "$3 $4 $5 $6" = "42 --name artifacts-dist-manifest --dir" ] || exit 1
  mkdir -p "$7" && printf '%s' "$manifest" > "$7/dist-manifest.json"
elif [ "$1 $2" = "release upload" ]; then
  [ "$3 $4" = "v0.1.0 --" ] && [ -f "$5" ] || exit 1
  touch "$SHIM_DIR/uploaded"
elif [ "$1 $2" = "release download" ]; then
  [ -f "$SHIM_DIR/uploaded" ] || exit 1
  printf '%s' "$manifest"
else
  printf '{}'
fi
"#,
    );
    let plan = plan_id(&repo, &shims);

    let cut = repo.run(&shims, &["release", "cut", "--plan", &plan]);

    let stdout = String::from_utf8_lossy(&cut.stdout);
    assert!(cut.status.success(), "cut failed: {cut:?}");
    assert!(
        stdout.contains("repaired: rust")
            && stdout.contains("artifacts-dist-manifest")
            && stdout.contains("run 42"),
        "the repair must be reported: {stdout}"
    );
    let uploads = shims
        .log()
        .lines()
        .filter(|line| line.starts_with("gh <release> <upload>"))
        .count();
    assert_eq!(uploads, 1, "{}", shims.log());
}

#[test]
fn abandon_marks_a_failed_run_terminally() {
    let repo = TempRepo::new("approved");
    let shims = Shims::new();
    let plan = plan_id(&repo, &shims);
    shims.fail_after_version_probe("cargo", "simulated cargo failure");
    let cut = repo.run(&shims, &["--json", "release", "cut", "--plan", &plan]);
    assert!(!cut.status.success());
    shims.assert_called("cargo");
    let run_id = only_run_id(&repo);

    let abandon = repo.run(&shims, &["--json", "release", "abandon", &run_id]);

    assert!(abandon.status.success(), "abandon failed: {abandon:?}");
    assert_eq!(json(&abandon)["data"]["status"], "abandoned");
}

#[test]
fn cut_refuses_when_the_single_active_lock_exists() {
    let repo = TempRepo::new("approved");
    let shims = Shims::new();
    let plan = plan_id(&repo, &shims);
    fs::create_dir_all(repo.journal_dir()).expect("create journal directory");
    fs::write(repo.journal_dir().join(".lock"), "test lock\n").expect("write active lock");

    let cut = repo.run(&shims, &["--json", "release", "cut", "--plan", &plan]);

    assert_eq!(cut.status.code(), Some(1));
    assert_eq!(error_code(&cut), "cut_in_progress");
    assert!(
        shims.log().is_empty(),
        "lock refusal must happen before effects"
    );
}
