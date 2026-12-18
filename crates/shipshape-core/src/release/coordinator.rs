//! Phase-barrier coordinator: ordering, phase barriers, and tag ownership
//! (ADR-0002 §2).
//!
//! Drives every configured ecosystem adapter through the sealed barriers
//! **dry-run-all → build-all → publish-all → tag-once → dist → verify →
//! advance-branch**, with tagging owned by the coordinator alone (never an adapter).
//! This is the one stateful,
//! partially-irreversible operation in `shipshape`; the guarantees it enforces are:
//!
//! - **Publish from a clean checkout of the sealed commit
//!   (`release-cut-clean-checkout`).** Before any effect phase, [`execute`]
//!   materializes a throwaway detached `git worktree` at
//!   [`plan.head_sha`](crate::protocol::plan::ReleasePlan::head_sha) and re-roots the
//!   effect context there ([`EffectCtx::with_repo_root`]), so every dry-run / build /
//!   publish / dist command runs against the **approved bytes**, never the operator's
//!   live, mutable working tree. A cut is therefore reproducible and immune to a
//!   mid-cut edit of the tree; it **fails closed** ([`CutError::Checkout`]) if the
//!   sealed commit is not present locally, and the checkout is torn down on every
//!   exit path. The journal (git-common-dir, ADR-0003) and the coordinator-owned tag
//!   stay on the **real** repo — only the adapter commands move.
//! - **Strict barriers.** Every target must clear a phase before *any* target
//!   enters the next. A publish can never precede an all-targets build; a tag can
//!   never precede an all-targets publish. A failure in phase *K* blocks entry to
//!   *K+1* and records a `phase_completed { phase, outcome: failed }` fact. The sole
//!   exception is observation-only verify after a post-tag dist failure: it records
//!   every destination outcome but can never complete the failed run.
//! - **One scoped exception — cargo-ecosystem interleave (ADR-0002 amendment,
//!   2026-08-06).** For a multi-crate cargo workspace whose dependent crate pins a
//!   workspace dependency that is **not yet on the crates.io index** (`dep =
//!   "=X.Y.Z"`, the shape `/shipshape-init` emits, cut in lockstep), the dependent **cannot
//!   be packaged in build-all** — `cargo package` resolves the `=`-pinned dependency
//!   against the index while preparing the upload, and that version is only published
//!   later, in publish-all (`release-cut-build-phase-dep-ordering`). So the cargo
//!   adapter **defers the dependent's packaging into its `cargo publish`**, which
//!   packages+publishes as one unit in the dep-ordered publish phase, *after* the
//!   dependency is published and index-visible. (A dependent whose workspace deps are
//!   already on the index — a re-cut — still packages in build-all; the adapter probes
//!   the registry to decide.) The coordinator does not special-case this: publish-all
//!   already walks same-ecosystem targets in dependency order and the adapter's
//!   `publish` already index-waits on the target's own deps, so `publish core → wait
//!   index → package+publish cli` falls out of the existing dep-ordered publish phase.
//!   The **outer barrier still holds**: dry-run-all runs first (every target, a
//!   `cargo check` for cargo), the pre-publish compile safety net is a global
//!   build-all barrier before **any** publish, tagging is still coordinator-only and
//!   once-after-all-publishes, and the post-tag homebrew phase is unchanged. Only the
//!   dependent's *packaging* interleaves with publish.
//! - **Coordinator-only tagging.** The shared git tag is created and pushed here,
//!   exactly once, only after every publish has succeeded, through the injected
//!   [`Tagger`] port. The three tag steps
//!   (`tag_created_local` → `tag_pushed_remote` → `github_release_created` /
//!   `github_release_delegated`) are independently journalled so an interrupted tag
//!   phase resumes step-by-step. The **GitHub Release** step is conditional on
//!   ownership: for a plan with a target whose CI owns the Release
//!   ([`ci_owns_github_release`](super::adapters::ReleaseAdapter::ci_owns_github_release)
//!   — `cargo-dist`) the tag-triggered CI owns Release creation + the cross-platform
//!   binary upload, so the coordinator pushes the tag (which triggers CI) but journals
//!   `github_release_delegated` and does **not** create the Release — avoiding a
//!   double-create clash. Otherwise the coordinator creates the Release itself
//!   (`github_release_created`), the ADR-0002 default. This is a strict subset of
//!   CI-delegation: a PyPI-trusted-publisher or `release-please` target is
//!   CI-delegated for its *publish* yet does not own the GitHub Release, so those
//!   plans still get an engine-created Release
//!   (`coordinator-release-vs-cargo-dist-ownership`).
//! - **CI-delegated targets are skipped, not failed.** A target whose adapter
//!   declares [`is_ci_delegated`](ReleaseAdapter::is_ci_delegated) (its artifact is
//!   produced by the tag-triggered CI, e.g. `cargo-dist`'s `release.yml`, or a
//!   `cargo-publish-ci` workflow running `cargo publish` with the repo's registry
//!   secret) is
//!   journalled `target_delegated` in publish-all and skipped — never published
//!   from this host, never counted as a failure. This closes the partial-publish
//!   trap where an honest [`AdapterError::Unsupported`](super::adapters::AdapterError::Unsupported)
//!   from such an adapter, after
//!   an irreversible crates.io publish, would wedge the run. For a plan whose
//!   registry targets are ALL delegated, the tag push is the cut's terminal
//!   *actionable* step — everything after it is observation (the "publish in CI /
//!   tag-only cut" mode, `release-ci-publish-mode`). Delegation is per target, so a
//!   mixed plan (one engine-published target, one delegated) still publishes the
//!   engine-owned one here, in the same barrier.
//! - **Delegated is never assumed — it is observed.** Whatever CI owns, the verify
//!   barrier must SEE at its destination before the run is complete: a delegated
//!   GitHub Release by its uploaded archives, a delegated tap by its formula, a
//!   delegated registry publish by the version on the registry index — each polled
//!   with a bounded wait, since CI needs minutes. `Unknown` is not green.
//! - **Post-tag distribution finalize.** Targets whose artifact only *exists*
//!   after the tag is pushed — the Homebrew formula, whose `url` is the just-created
//!   tag archive — are finalized in a fifth **dist** barrier that runs after
//!   tag-once: the coordinator resolves the pushed tag archive, computes its real
//!   `sha256`, and hands it to the Homebrew adapter so the generated `.rb` carries a
//!   correct hash (no draft-PR placeholder). It runs for every cut (a no-op when
//!   there is no post-tag target) and leads into verification.
//! - **Verified release commit reaches the default branch.** After every declared
//!   destination is observed, the remote default branch is selected and journalled,
//!   then fast-forwarded to the sealed release commit without force. Only
//!   `advance_branch ok` completes a v6 run; resume reuses the selected branch.
//! - **No auto-rollback.** On any failure the coordinator *stops and journals
//!   precisely what landed* — it never undoes a published artifact. Recovery is
//!   the human's, through `release verify` / `release resume` (wave-3), which read
//!   the durable state this coordinator leaves behind.
//!
//! # Event shape (what resume + `release show` build on)
//!
//! Every state transition is a fact appended to the [`Journal`] via
//! append-then-apply (ADR-0003 §2) and mirrored to the injected [`ProgressSink`]
//! for `--output=jsonl` streaming (§12). The event stream for a clean two-target
//! cut is:
//!
//! ```text
//! run_created
//! phase_entered dry_run ; target_dry_run … ; phase_completed dry_run ok
//! phase_entered build   ; target_built …   ; phase_completed build ok
//! phase_entered publish ; target_published …(receipt each) / target_delegated …(CI-owned) ; phase_completed publish ok
//! phase_entered tag     ; tag_created_local ; tag_pushed_remote ; github_release_created (or github_release_delegated when a CI-delegated target owns the Release) ; phase_completed tag ok
//! phase_entered dist    ; target_published …(homebrew, real sha256) ; phase_completed dist ok
//! phase_entered verify  ; target_verified … ; phase_completed verify ok
//! phase_entered advance_branch ; default_branch_selected ; default_branch_advanced ; phase_completed advance_branch ok
//! ```
//!
//! `run_created` is written by [`Journal::create`] before [`execute`] runs; for a
//! v6 run the final `phase_completed advance_branch ok` flips the run to
//! [`RunStatus::Completed`](crate::protocol::journal::RunStatus::Completed).
//!
//! # Resume-readiness (idempotent re-entry)
//!
//! [`execute`] is safe to call on a journal that already carries partial progress
//! (the shape wave-3 `release resume` relies on): a phase already recorded
//! [`PhaseOutcome::Ok`] is skipped whole, and within a re-entered phase a target
//! already in the corresponding projection set (`dry_run` / `built` / `published`)
//! is skipped rather than re-executed. So a cut that failed publishing target *B*
//! after publishing *A* re-runs to complete *B* and tag — **without**
//! re-publishing *A*. (Ground-truth remote reconciliation before a re-publish is
//! wave-3's `reconcile`; this layer provides the journal-driven skip it builds
//! on.)

use std::collections::HashSet;

use crate::ports::{CommandRunner, Tagger};
use crate::protocol::journal::{
    EventKind, JournalEvent, Phase, PhaseOutcome, PublishReceipt as JournalReceipt, RunState,
};
use crate::protocol::plan::ReleasePlan;
use crate::protocol::reconcile::DelegatedRunStatus;
use crate::protocol::release::{PublishReceipt as AdapterReceipt, VerifyOutcome};

use super::adapters::{
    hash_file, observe_cargo_dist_github_release, resolve, verification_artifacts, AdapterTarget,
    EcosystemAdapter, EffectCtx, HomebrewAsset, HomebrewFormula, ReleaseAdapter, ReleaseArtifacts,
    SourceTarball,
};
use super::journal::Journal;
use super::journal_target_ids;
use crate::contract::schema::{Adapter, Registry, Target};

/// A destination for coordinator output: durable facts can stream as JSONL while
/// advisory wait updates can provide text-mode liveness without changing that
/// public journal-event stream.
///
/// The coordinator calls [`Self::event`] with each fact **after** it has been
/// appended to the journal (never before — a streamed event the journal did not
/// commit would be a lie). Use [`NullSink`] when no streaming is wanted (the
/// journal is still the durable record).
pub trait ProgressSink {
    /// Handle one just-journalled event (e.g. write it as a JSONL line).
    fn event(&mut self, event: &JournalEvent);

    /// Handle an advisory verify-wait update. Unlike [`Self::event`], this is not
    /// a durable release fact. The default keeps existing sinks compatible.
    fn verify_wait(&mut self, _progress: &VerifyWaitProgress) {}

    /// Handle an advisory note that verify attempted to repair a destination
    /// (today: a cargo-dist Release missing only `dist-manifest.json`). Like
    /// [`Self::verify_wait`] it is not a journal fact; the journal records the
    /// re-observed verdict. The default keeps existing sinks compatible.
    fn verify_repair(&mut self, _repair: &VerifyRepairNotice) {}
}

/// What verify did about a destination it could repair. Emitted once per attempt.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct VerifyRepairNotice {
    /// Stable id of the target whose destination was repaired.
    pub target: String,
    /// The destination acted on.
    pub destination: String,
    /// `true` when the repair was applied; `false` when it was refused.
    pub repaired: bool,
    /// The GitHub Actions run whose artifact supplied the repair, when resolved.
    pub run_id: Option<u64>,
    /// Human-readable account of what was done or why it was not.
    pub detail: String,
}

/// Advisory progress emitted at a bounded cadence while verify waits for a
/// CI-owned destination. It is separate from durable journal facts by design.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct VerifyWaitProgress {
    /// Stable id of the target whose destination is pending.
    pub target: String,
    /// Destination currently being observed (workflow, registry, Release, or tap).
    pub destination: String,
    /// Current non-terminal observation state.
    pub state: String,
    /// Seconds consumed from the shared verify window.
    pub elapsed_secs: u64,
    /// Seconds left in the shared verify window.
    pub remaining_secs: u64,
}

/// A [`ProgressSink`] that discards every event — for callers (and tests) that
/// only care about the durable journal.
pub struct NullSink;

impl ProgressSink for NullSink {
    fn event(&mut self, _event: &JournalEvent) {}
}

/// Why a `release cut` could not complete. Carries enough to render the §10 error
/// envelope **and** to point the operator at recovery: the run's journal already
/// records exactly what landed (there is no rollback), so `release verify
/// <run_id>` / `release resume <run_id>` pick up from here.
#[derive(Debug)]
pub enum CutError {
    /// A phase barrier failed. `target` names the offending target (a per-target
    /// dry-run/build/publish failure) or is `None` for a coordinator-owned tag
    /// step. The run is stopped, the failure is journalled, and nothing is undone.
    PhaseFailed {
        /// The phase whose barrier failed.
        phase: Phase,
        /// The target that failed, or `None` for a coordinator step (tagging).
        target: Option<String>,
        /// The underlying failure, rendered for the operator.
        message: String,
    },
    /// A journal append failed — the run's durable record could not be written,
    /// so the coordinator refuses to proceed (acting without recording is the one
    /// thing worse than stopping).
    Journal(std::io::Error),
    /// The sealed plan could not be turned into executable targets — an
    /// unresolved package name, or two targets that collide on one ecosystem id.
    /// Caught before any external action.
    Plan(String),
    /// The sealed commit ([`ReleasePlan::head_sha`]) could not be materialized as a
    /// clean checkout to publish from — it is not present locally (never committed,
    /// not fetched, or garbage-collected) or the throwaway worktree could not be
    /// created. **Fail-closed**, before any effect phase: a cut publishes from a
    /// fresh checkout of the sealed HEAD (not the live working tree), so if that
    /// commit is unavailable there is nothing safe to publish from
    /// (`release-cut-clean-checkout`). Nothing external has happened.
    Checkout(String),
    /// A GitHub-backed delegated workflow is still queued/in progress after the
    /// bounded observation window. Distinct so callers can retry rather than
    /// treating it as a missing destination.
    DelegatedRunPending {
        /// Delegated target id.
        target: String,
        /// Exact run/workflow context.
        message: String,
    },
    /// A GitHub-backed delegated workflow ended in failure/cancellation.
    DelegatedRunFailed {
        /// Delegated target id.
        target: String,
        /// Actionable conclusion and failed job names.
        message: String,
    },
}

impl std::fmt::Display for CutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PhaseFailed {
                phase,
                target,
                message,
            } => match target {
                Some(t) => write!(
                    f,
                    "{}-phase failed on target `{t}`: {message}",
                    phase.as_str()
                ),
                None => write!(f, "{}-phase failed: {message}", phase.as_str()),
            },
            Self::Journal(e) => write!(f, "could not write the release journal: {e}"),
            Self::Plan(m) => write!(f, "the sealed plan is not executable: {m}"),
            Self::Checkout(m) => {
                write!(
                    f,
                    "could not check out the sealed commit to publish from: {m}"
                )
            }
            Self::DelegatedRunPending { target, message } => {
                write!(f, "verify-phase pending on target `{target}`: {message}")
            }
            Self::DelegatedRunFailed { target, message } => {
                write!(f, "verify-phase failed on target `{target}`: {message}")
            }
        }
    }
}

impl std::error::Error for CutError {}

/// One resolved unit of work: a target's journal id, its compiled-in adapter, and
/// the per-target input the adapter operates on.
struct TargetPlan {
    /// The stable journal key for this target (its ecosystem wire string).
    id: String,
    /// The compiled-in adapter resolved from the target's adapter identity.
    adapter: EcosystemAdapter,
    /// The per-target release input (contract slice + resolved package + version).
    input: AdapterTarget,
}

/// Execute a sealed, already-drift-checked `plan` across the four phase barriers,
/// journalling every transition through `journal` and mirroring each fact to
/// `sink`.
///
/// The caller (`release cut`) is responsible for having **refused on drift** (the
/// plan module's `plan_id` re-hash) and for having created `journal` with the
/// matching `RunCreated` event; this function does not re-check the seal — it
/// executes the plan it is handed. `ctx` supplies the injected effect ports each
/// adapter shells out through; `tagger` owns the shared tag.
///
/// # Reproducible cut: publish from a clean checkout of the sealed commit
///
/// Before any effect phase runs, this materializes a fresh, detached checkout of
/// [`plan.head_sha`](ReleasePlan::head_sha) (a temporary `git worktree`) and
/// re-roots `ctx` at it via [`EffectCtx::with_repo_root`], so **every** `dry_run` /
/// `build` / `publish` / dist command runs against the approved bytes — never the
/// operator's live, mutable working tree. This makes a cut reproducible and immune
/// to a mid-cut edit of the tree (the version / self-visibility guards become a
/// property of the sealed commit, not a point-in-time snapshot). The checkout is
/// torn down on **every** exit path (success, phase failure, or panic) by the
/// `SealedCheckout` guard's `Drop`. If the sealed commit is not present locally,
/// the cut **fails closed** with [`CutError::Checkout`] before touching anything.
///
/// The **journal** and the **tag** deliberately do *not* move: the journal stays
/// rooted under the real repo's git-common-dir (ADR-0003; `journal` already carries
/// that path) and `tagger` operates on the real repo (a linked worktree shares the
/// object store, so the tag it creates against `plan.head_sha` is visible
/// everywhere). Only the adapter effect commands are re-rooted.
///
/// ## Caveats of the fresh checkout
///
/// - **Cold builds.** A fresh worktree has no `target/` (or `node_modules/`, …), so a
///   cargo cut recompiles from scratch every time — reproducibility bought at a
///   per-cut build-time cost. A shared `CARGO_TARGET_DIR` cache keyed by the sealed
///   commit is a possible future optimization (tracked as a follow-up).
/// - **Tracked-only bytes.** The checkout is the commit's *tracked* tree: untracked
///   / git-ignored files the operator built against are absent. This is the intended
///   reproducibility property (the published bytes are exactly the sealed commit),
///   but a workspace that git-ignores its `Cargo.lock` publishes without it, and a
///   build-input a CI step generates-but-never-commits will be missing — such inputs
///   must be committed to be part of a cut.
/// - **The common case is fine.** Cutting when `HEAD == plan.head_sha` (the operator
///   committed the release commit, then ran `release cut`) works: git permits a
///   detached worktree at an already-checked-out commit (only a *branch* checked out
///   twice is refused).
///
/// # Errors
/// Returns [`CutError`] on a missing/uncheckout-able sealed commit
/// ([`CutError::Checkout`], fail-closed before any phase), the first phase failure
/// (barrier blocked), a journal write failure, or an unexecutable plan. On a
/// [`CutError::PhaseFailed`] the partial state is already durably journalled —
/// **nothing is rolled back**.
pub fn execute(
    journal: &mut Journal<'_>,
    plan: &ReleasePlan,
    ctx: &EffectCtx<'_>,
    tagger: &dyn Tagger,
    sink: &mut dyn ProgressSink,
) -> Result<(), CutError> {
    // `execute` is public and used by resume as well as fresh cuts, so repeat the
    // no-effects plan validation even when a caller did not run the CLI preflight.
    validate_plan(plan)?;
    if journal.state().release_branch != plan.release_branch {
        return Err(CutError::Plan(
            "journal and sealed plan disagree on the named release branch".into(),
        ));
    }
    let targets = resolve_target_plans(plan)?;

    // Resolve the GitHub `origin` slug from the REAL repo root, BEFORE re-rooting to
    // the checkout. `git remote get-url origin` reads git *config*, not checkout
    // *contents*, so it must run against the real repo: reading it from the throwaway
    // worktree cwd (under `$TMPDIR`) could silently miss the slug under a
    // conditional-include (`includeIf gitdir:`) config or a strict `safe.directory`
    // guard — the exact silent-downgrade (homebrew/binary lose their tarball/URL)
    // this feature exists to prevent (llm-review). The slug depends only on the plan
    // + `origin`, never on build output, so resolving it once up front is correct.
    let repo_slug = resolve_repo_slug(ctx, &targets);

    // The commit every effect phase builds/publishes from. For a fresh cut this is the
    // sealed pre-bump `head_sha` (the bump phase below commits ON TOP of it and moves the
    // checkout to the bump commit). For a RESUME of a --bump run whose bump already landed
    // (`state.bump` recorded), it is the recorded bump commit — so the resumed
    // dry-run/build/publish operate on the BUMPED tree, never the pre-bump one (which
    // would publish the OLD version while the tag points at the bump commit; llm-review
    // consensus critical fix). A no-bump run always uses `head_sha`.
    let checkout_commit = journal
        .state()
        .bump
        .as_ref()
        .map_or_else(|| plan.head_sha.clone(), |b| b.commit.clone());

    // Publish from a CLEAN CHECKOUT of that commit, not the live tree
    // (`release-cut-clean-checkout`). Materialize a throwaway detached `git worktree`
    // (fail-closed if the commit is absent locally), then re-root the effect context there
    // so every adapter command below runs against the approved bytes. The guard tears the
    // worktree down on every exit path (Drop). The journal + tagger stay on the real repo.
    let checkout = SealedCheckout::materialize(ctx, &checkout_commit)?;
    let checkout_ctx = ctx.with_repo_root(checkout.path());
    let ctx = &checkout_ctx;

    // Engine-owned version bump (--bump plans only) — FIRST, before any build/publish,
    // so every later phase builds and publishes the BUMPED tree. On a fresh run it applies
    // the sealed edits in the checkout, runs any bump_hook, commits, and journals the bump
    // commit; on resume (bump already recorded) it is a no-op (the checkout was already
    // materialized AT the bump commit above, so no re-apply and never a double-bump). A
    // no-bump plan is a clean no-op here.
    bump_phase(journal, sink, ctx, plan)?;
    // The commit the tag must point at: the bump commit for a --bump run, else head_sha.
    let tag_commit = journal
        .state()
        .bump
        .as_ref()
        .map_or_else(|| plan.head_sha.clone(), |b| b.commit.clone());

    if plan.release_branch.is_some() && plan.bump.is_some() {
        let contains = tagger
            .commit_contains(&tag_commit, &plan.head_sha)
            .map_err(|error| {
                CutError::Plan(format!(
                    "cannot prove the bump commit descends from the sealed branch tip: {error}"
                ))
            })?;
        if !contains || tag_commit == plan.head_sha {
            return Err(CutError::Plan(
                "the bump commit must descend from the sealed branch tip".into(),
            ));
        }
    }

    // The source-tarball URL + homebrew formula inputs depend only on the plan + the
    // already-resolved slug, never on any build output, so the dry-run/build phases
    // preview the *real*, fully parameterized commands (the homebrew adapter needs
    // the tap to even decide create-vs-bump). Only `assets` (the binary upload set)
    // is build-produced, so it is empty for these pre-build phases and accumulated
    // during build-all.
    let source_tarball = repo_slug
        .as_deref()
        .and_then(|slug| source_tarball(slug, plan, &targets));
    let homebrew = homebrew_inputs(plan, &targets);
    let pre_artifacts = ReleaseArtifacts {
        assets: Vec::new(),
        source_tarball: source_tarball.clone(),
        repo_slug: repo_slug.clone(),
        homebrew: homebrew.clone(),
        homebrew_assets: Vec::new(),
    };
    let pre_ctx = ctx.with_artifacts(&pre_artifacts);

    // dry-run-all → build-all: re-runnable, side-effect-free barriers. build-all
    // is where the concrete asset paths become known, so it accumulates them.
    reversible_phase(journal, sink, &pre_ctx, Phase::DryRun, &targets, None)?;
    let mut assets = Vec::new();
    reversible_phase(
        journal,
        sink,
        &pre_ctx,
        Phase::Build,
        &targets,
        Some(&mut assets),
    )?;

    // Thread the build's concrete artifacts into publish-all: the aggregated
    // asset paths (binary) join the already-resolved slug / source-tarball /
    // homebrew inputs.
    //
    // Resume caveat: a resume that skipped a completed build phase re-gathers
    // nothing here (`assets` stays empty), so the binary adapter would see an
    // empty/partial upload set. On a fresh cut the set is complete; making the
    // aggregated build manifest survive resume (journaling it per target) is a
    // documented follow-up. See `threads_no_assets_when_build_phase_is_resumed`
    // for the pinned current behavior.
    let artifacts = ReleaseArtifacts {
        assets,
        source_tarball,
        repo_slug,
        homebrew,
        homebrew_assets: Vec::new(),
    };
    // publish-all: per-target irreversible; receipts journalled per target. The
    // publish phase is the only one that sees the build-complete artifacts. It
    // publishes the engine-owned targets, journals CI-delegated targets as skipped,
    // and defers post-tag targets (homebrew) to the dist phase below.
    publish_phase(
        journal,
        sink,
        &ctx.with_artifacts(&artifacts),
        &targets,
        plan,
        tagger,
    )?;
    // tag-once: coordinator-only, only after every publish succeeded. When the plan
    // carries a target whose tag-triggered CI OWNS the GitHub Release (cargo-dist),
    // the coordinator creates + pushes the tag but does NOT create the Release itself
    // (it would clash with CI over the same Release). This is the narrow
    // `ci_owns_github_release()` capability, NOT the broader `is_ci_delegated()`: a
    // PyPI-trusted-publisher or release-please target is CI-delegated for its publish
    // yet does not own the GitHub Release, so those plans still get an engine-created
    // Release (`coordinator-release-vs-cargo-dist-ownership`). A plan with NO targets
    // (publish-none) is a third state again — tag-only, no Release from anyone.
    tag_phase(
        journal,
        sink,
        tagger,
        plan,
        &tag_commit,
        release_disposition(&targets),
    )?;
    // dist (post-tag finalize): now the tag archive exists, finalize homebrew with
    // its real sha256. Runs for every cut (a no-op when there is no post-tag
    // target); the following verify barrier is the only completion signal. (`repo_slug` /
    // `homebrew` were moved into `artifacts` above; re-read them from there.)
    dist_then_verify(journal, sink, ctx, &targets, plan, &artifacts)?;
    if plan
        .phases
        .contains(&crate::protocol::plan::PlanPhase::AdvanceBranch)
    {
        advance_branch_phase(journal, sink, tagger, &tag_commit, plan)
    } else {
        // Legacy sealed plans retain their approved execution semantics.
        Ok(())
    }
}

/// Finalize post-tag distribution and always gather destination evidence after an
/// ordinary dist phase failure. Kept separate so [`execute`] remains a readable
/// high-level phase sequence.
fn dist_then_verify(
    journal: &mut Journal<'_>,
    sink: &mut dyn ProgressSink,
    ctx: &EffectCtx<'_>,
    targets: &[TargetPlan],
    plan: &ReleasePlan,
    artifacts: &ReleaseArtifacts,
) -> Result<(), CutError> {
    let dist_result = dist_phase(
        journal,
        sink,
        ctx,
        targets,
        plan,
        artifacts.repo_slug.as_deref(),
        artifacts.homebrew.as_ref(),
    );
    match dist_result {
        Ok(()) => verify_phase(
            journal,
            sink,
            ctx,
            targets,
            plan,
            artifacts.homebrew.as_ref(),
            VerifyMode::CompletionBarrier,
        ),
        Err(dist_error @ CutError::PhaseFailed { .. }) => {
            let verify_result = verify_phase(
                journal,
                sink,
                ctx,
                targets,
                plan,
                artifacts.homebrew.as_ref(),
                VerifyMode::ObserveAfterDistFailure,
            );
            match verify_result {
                Ok(()) => Err(with_post_failure_verification(
                    dist_error,
                    journal.state(),
                    None,
                )),
                Err(verify_error @ CutError::PhaseFailed { .. }) => {
                    Err(with_post_failure_verification(
                        dist_error,
                        journal.state(),
                        Some(&verify_error),
                    ))
                }
                // A journal failure while recording the urgent post-failure
                // observation is more fundamental than the already-recorded dist
                // failure. Plan/checkout errors cannot arise inside verify.
                Err(verify_error) => Err(verify_error),
            }
        }
        // Never continue effects after the journal itself failed.
        Err(other) => Err(other),
    }
}

/// Evidence that allows a named run to continue from a changed remote tip, but
/// only if that tip already contains the release commit.
#[derive(Clone, Copy)]
pub enum BranchContinuation<'a> {
    /// A journalled bump commit (including an externally authorized, held tag).
    AppliedBump(&'a str),
    /// An existing publish of the sealed tree, even if the tag is not yet pushed.
    PublishedTree,
    /// The local tag may already be on origin, even without a push receipt.
    ObserveTag(&'a str),
}

/// Determine what evidence a named run has to continue after branch drift.
#[must_use]
pub fn branch_continuation<'a>(
    state: &'a RunState,
    tag: &'a str,
    observed_publish: bool,
) -> Option<BranchContinuation<'a>> {
    if let Some(bump) = &state.bump {
        Some(BranchContinuation::AppliedBump(&bump.commit))
    } else if observed_publish || !state.published.is_empty() {
        Some(BranchContinuation::PublishedTree)
    } else if tag_step_done(state, tag, |s| s.created_local) {
        Some(BranchContinuation::ObserveTag(tag))
    } else {
        None
    }
}

/// Require the named origin branch at the sealed tip or, with evidence of a
/// started release, already containing its commit. Does not fetch or write.
///
/// # Errors
/// A missing branch, a conflicting tip, or an unsuccessful remote observation.
pub fn check_release_branch(
    tagger: &dyn Tagger,
    branch: &str,
    base: &str,
    continuation: Option<BranchContinuation<'_>>,
) -> std::io::Result<()> {
    let tip = tagger.branch_tip(branch)?.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("origin/{branch} does not exist"),
        )
    })?;
    if tip == base {
        return Ok(());
    }
    let recovery = match continuation {
        Some(BranchContinuation::AppliedBump(commit)) => Some(commit),
        Some(BranchContinuation::PublishedTree) => Some(base),
        Some(BranchContinuation::ObserveTag(tag))
            if tagger.remote_tag_commit(tag)?.as_deref() == Some(base) =>
        {
            Some(base)
        }
        _ => None,
    };
    if let Some(commit) = recovery {
        if tip == commit || tagger.commit_contains(&tip, commit).map_err(|error| {
            std::io::Error::other(format!("cannot check whether origin/{branch} at {tip} contains {commit}: {error}; fetch the named branch and retry"))
        })? {
            return Ok(());
        }
    }
    let detail = recovery.map_or_else(String::new, |commit| format!(
        " and does not contain release commit {commit}; reconcile that commit into origin/{branch} before resuming"
    ));
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!("origin/{branch} is at {tip}, not the sealed commit {base}{detail}"),
    ))
}

/// Fast-forward the selected origin branch to the release commit only after every
/// declared destination has been observed. The journal fact makes retries and
/// resume idempotent; the [`Tagger`] implementation must reject divergence and
/// must never force-push.
fn advance_branch_phase(
    journal: &mut Journal<'_>,
    sink: &mut dyn ProgressSink,
    tagger: &dyn Tagger,
    tag_commit: &str,
    plan: &ReleasePlan,
) -> Result<(), CutError> {
    let phase = Phase::AdvanceBranch;
    if phase_completed_ok(journal.state(), phase) {
        return Ok(());
    }
    record(journal, sink, EventKind::PhaseEntered { phase })?;
    let branch = if let Some(branch) = &plan.release_branch {
        branch.clone()
    } else if let Some(branch) = journal.state().selected_default_branch.clone() {
        branch
    } else {
        let branch = match tagger.default_branch() {
            Ok(branch) => branch,
            Err(error) => {
                return fail_phase(
                    journal,
                    sink,
                    phase,
                    None,
                    format!("resolve remote default branch: {error}"),
                );
            }
        };
        record(
            journal,
            sink,
            EventKind::DefaultBranchSelected {
                branch: branch.clone(),
            },
        )?;
        branch
    };
    let named = plan.release_branch.is_some();
    let evidence = if named {
        &journal.state().release_branch_advanced
    } else {
        &journal.state().default_branch
    };
    match evidence.as_ref() {
        Some(evidence) if evidence.branch == branch && evidence.commit == tag_commit => {
            // A crash after the fact but before the phase completion still
            // requires live containment for an explicitly selected branch.
            if named {
                if let Err(error) = tagger.advance_named_branch(&branch, &plan.head_sha, tag_commit)
                {
                    return fail_phase(
                        journal,
                        sink,
                        phase,
                        None,
                        format!("recheck origin/{branch}: {error}"),
                    );
                }
            }
        }
        Some(evidence) => {
            return fail_phase(
                journal,
                sink,
                phase,
                None,
                format!(
                    "journal branch evidence conflicts with this release: recorded {} at {}, expected {} at {}",
                    evidence.branch, evidence.commit, branch, tag_commit
                ),
            );
        }
        None => {
            let advanced = if named {
                tagger.advance_named_branch(&branch, &plan.head_sha, tag_commit)
            } else {
                tagger.advance_branch(&branch, tag_commit)
            };
            if let Err(error) = advanced {
                return fail_phase(
                    journal,
                    sink,
                    phase,
                    None,
                    format!("advance origin/{branch} to {tag_commit}: {error}"),
                );
            }
            let commit = tag_commit.to_string();
            let event = if named {
                EventKind::ReleaseBranchAdvanced { branch, commit }
            } else {
                EventKind::DefaultBranchAdvanced { branch, commit }
            };
            record(journal, sink, event)?;
        }
    }
    record(
        journal,
        sink,
        EventKind::PhaseCompleted {
            phase,
            outcome: PhaseOutcome::Ok,
        },
    )
}

/// Preflight a plan **without** touching external state or creating a run: check
/// it resolves into executable targets (every package resolved, no two targets
/// sharing a journal id).
///
/// `release cut` calls this *before* `Journal::create` so an unexecutable plan is
/// refused up front rather than leaving an orphaned `run_created` run behind.
/// [`execute`] re-runs the same resolution (defense in depth).
///
/// # Errors
/// [`CutError::Plan`] when a target has no resolved package, two *identical*
/// targets (same ecosystem, package, registry, and adapter) collide on one
/// journal id, or a Homebrew target has no unambiguous servable platform set.
pub fn validate_plan(plan: &ReleasePlan) -> Result<(), CutError> {
    resolve_target_plans(plan)?;
    if plan
        .targets
        .iter()
        .any(|target| target.registry == Registry::Homebrew)
    {
        let conditions: Vec<_> = plan
            .homebrew_platforms
            .iter()
            .filter_map(|triple| {
                crate::release::adapters::homebrew::homebrew_platform_condition(triple)
            })
            .collect();
        if conditions.is_empty() {
            return Err(CutError::Plan(
                "Homebrew formula has no Homebrew-servable cargo-dist platforms; supported platforms are macOS and Linux GNU or musl; refusing to write a formula with no installable archive".into(),
            ));
        }
        let unique: std::collections::BTreeSet<_> = conditions.iter().copied().collect();
        if unique.len() != conditions.len() {
            return Err(CutError::Plan(
                "Homebrew formula platform set is ambiguous: GNU and musl variants for the same OS/CPU map to one formula condition; declare exactly one archive per Homebrew OS/CPU condition".into(),
            ));
        }
    }
    Ok(())
}

/// Turn the sealed plan's abstract targets into concrete, adapter-backed units of
/// work — the one place a `null`-package or a duplicate target is refused (before
/// any external action).
///
/// Several targets in one ecosystem are supported (e.g. `shipshape-core` then
/// `shipshape` on crates.io): each is keyed by a distinct per-target journal id
/// ([`journal_target_ids`]), and the plan's (normalizer-canonical) order — which
/// lists a dependency before its dependents — is the publish order the barriers
/// walk. The coordinator alone owns cross-target ordering; the cargo adapter
/// publishes exactly its own target's crate and only *index-waits* on that crate's
/// workspace deps (ADR-0004, one target = one publish unit — no topo-sort, no
/// closure). The only collision left here is two byte-identical targets, a
/// degenerate contract duplicate.
fn resolve_target_plans(plan: &ReleasePlan) -> Result<Vec<TargetPlan>, CutError> {
    let ids = journal_target_ids(&plan.targets);
    let mut out = Vec::with_capacity(plan.targets.len());
    let mut seen: Vec<String> = Vec::new();
    for (t, id) in plan.targets.iter().zip(ids) {
        // A target whose package is still unresolved at cut time cannot publish —
        // the plan warned it would need inference; refuse rather than guess.
        let package = t.package.clone().ok_or_else(|| {
            CutError::Plan(format!(
                "target `{}` has no resolved package name — pin an explicit `package` \
                 in OSS-RELEASE.md and re-plan",
                t.ecosystem.as_str()
            ))
        })?;
        if seen.contains(&id) {
            return Err(CutError::Plan(format!(
                "two targets resolve to the same journal id `{id}` — the plan has two \
                 identical targets (same ecosystem, package, registry, and adapter); \
                 remove the duplicate target in OSS-RELEASE.md"
            )));
        }
        seen.push(id.clone());
        let input = AdapterTarget {
            target: Target {
                ecosystem: t.ecosystem,
                package: Some(package.clone()),
                registry: t.registry,
                adapter: t.adapter,
            },
            package,
            version: plan.version.clone(),
        };
        out.push(TargetPlan {
            id,
            adapter: resolve(t.adapter),
            input,
        });
    }
    Ok(out)
}

/// A throwaway, detached `git worktree` checked out at the plan's sealed commit —
/// the reproducible root every effect phase runs from (`release-cut-clean-checkout`).
///
/// [`materialize`](Self::materialize) creates it through the injected
/// [`CommandRunner`](crate::ports::CommandRunner) (no direct process effect in
/// `shipshape-core`) after **failing closed** if the sealed commit is not present
/// locally, so a cut can never publish from an unavailable or ambiguous tree. The
/// `Drop` impl removes the worktree on every *normal* exit path (success, phase
/// failure, or an unwinding panic), routed through the same runner, and follows the
/// removal with a best-effort `git worktree prune` to sweep any admin entry a
/// hard-killed prior run leaked. A hard kill (`SIGKILL`/`SIGTERM`, power loss,
/// `panic=abort`) skips `Drop` and leaves a `prune`-able stale entry at a unique
/// path — never wrong published output, and swept by the next cut's `prune`.
struct SealedCheckout<'a> {
    /// The runner the worktree add/remove shell out through (the effect seam).
    runner: &'a dyn CommandRunner,
    /// The **real** repository root — where the `git worktree add`/`remove` commands
    /// run (the worktree admin lives with the real repo, not inside the checkout).
    repo_root: &'a std::path::Path,
    /// The materialized checkout's path — the working directory every effect phase
    /// re-roots to, and the worktree `Drop` removes.
    path: std::path::PathBuf,
}

impl<'a> SealedCheckout<'a> {
    /// Materialize a clean detached checkout of `head_sha`, failing closed if that
    /// commit is not present in the local object store.
    ///
    /// Uses `ctx.repo_root` (the real repo) as the working directory for the git
    /// commands; the returned guard's [`path`](Self::path) is the checkout root the
    /// caller re-roots the effect context to.
    fn materialize(ctx: &EffectCtx<'a>, head_sha: &str) -> Result<SealedCheckout<'a>, CutError> {
        // Fail closed unless the sealed commit is present locally: `git cat-file -e
        // <sha>^{commit}` exits 0 only for a commit object that exists. A cut
        // publishes from THIS commit's bytes, so an absent/rewritten/gc'd commit is a
        // hard stop, not a fall-back-to-live-tree.
        let commitish = format!("{head_sha}^{{commit}}");
        let probe = ctx
            .runner
            .run("git", &["cat-file", "-e", &commitish], ctx.repo_root)
            .map_err(|e| {
                CutError::Checkout(format!(
                    "cannot probe the sealed commit `{head_sha}` (`git cat-file` failed to run: {e})"
                ))
            })?;
        if probe.status != Some(0) {
            return Err(CutError::Checkout(format!(
                "the sealed commit `{head_sha}` is not present in this repository (never \
                 committed, not fetched, or garbage-collected). Commit and push the release \
                 commit, then re-plan/cut — a cut publishes from a clean checkout of the sealed \
                 HEAD, never the live working tree"
            )));
        }

        let path = checkout_path(head_sha);
        let path_str = path.to_string_lossy().to_string();
        // `--detach` avoids creating a branch; the destination path is fresh (unique
        // per pid + nanos) so `git worktree add` never collides with a prior cut.
        let out = ctx
            .runner
            .run(
                "git",
                &["worktree", "add", "--detach", &path_str, head_sha],
                ctx.repo_root,
            )
            .map_err(|e| {
                CutError::Checkout(format!(
                    "cannot create a clean checkout worktree for `{head_sha}` \
                     (`git worktree add` failed to run: {e})"
                ))
            })?;
        if out.status != Some(0) {
            return Err(CutError::Checkout(format!(
                "`git worktree add` could not check out the sealed commit `{head_sha}` into a \
                 clean worktree at `{path_str}`: {}",
                out.stderr.trim()
            )));
        }

        Ok(SealedCheckout {
            runner: ctx.runner,
            repo_root: ctx.repo_root,
            path,
        })
    }

    /// The checkout root — the working directory the coordinator re-roots the effect
    /// context to for every phase.
    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for SealedCheckout<'_> {
    fn drop(&mut self) {
        // Best-effort teardown on every normal exit path (success, phase failure,
        // unwinding panic). Routed through the runner so the coordinator performs no
        // direct process effect; `--force` also drops the worktree even if a leg
        // dirtied it (e.g. a build wrote target/). A failed removal only leaves a
        // prunable stale worktree — never affects what was published.
        let path_str = self.path.to_string_lossy().to_string();
        let _ = self.runner.run(
            "git",
            &["worktree", "remove", "--force", &path_str],
            self.repo_root,
        );
        // Sweep any admin entry left dangling — both this removal's (if `remove`
        // failed because the OS/tmp-reaper already deleted the directory) and any a
        // hard-killed PRIOR cut leaked (whose `Drop` never ran). `prune` only drops
        // entries whose worktree directory is gone and unlocked, so it can never
        // touch a valid user worktree; the single-active-cut flock means at most one
        // shipshape cut worktree is live at a time.
        let _ = self
            .runner
            .run("git", &["worktree", "prune"], self.repo_root);
    }
}

/// A fresh, unpredictable path for the sealed-commit checkout worktree — unique per
/// cut (pid + a nanosecond stamp + a short sha prefix) so concurrent cuts/tests
/// never collide and a crashed prior cut's leftover never blocks `git worktree add`.
/// Computing the path is not a filesystem effect; `git worktree add` (through the
/// runner) is what creates the directory.
fn checkout_path(head_sha: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let short: String = head_sha.chars().take(12).collect();
    std::env::temp_dir().join(format!(
        "shipshape-cut-{}-{short}-{nanos}",
        std::process::id()
    ))
}

/// What the tag phase does about the GitHub Release object — the THREE distinct
/// states, kept explicit so the publish-none case can never be read as either of
/// the other two.
///
/// The distinction matters because "no engine-created Release" has two completely
/// different causes: something IS published and CI owns the Release object
/// (delegation), versus nothing is published by anyone (publish-none). Collapsing
/// them into one `Option<&str>` is what made a zero-target plan quietly create a
/// Release nobody asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReleaseDisposition<'a> {
    /// The coordinator creates the Release: the tag is the container for what the
    /// engine just published. The default for any plan with targets.
    Engine,
    /// A target's tag-triggered CI owns the Release (`cargo-dist`) and would clash
    /// with an engine-created one; the coordinator journals the delegation instead.
    /// Something IS published here — just not by the engine.
    DelegatedToCi(&'a str),
    /// **Publish-none:** the plan has no targets at all (an authored `targets: []`),
    /// so the tag is the entire release. Nothing is published by the engine or by
    /// CI, nothing would be attached to a Release, and creating an empty one would
    /// manufacture the outward-facing publish surface the contract explicitly
    /// declined — on a repo that may have no GitHub remote or `gh` auth at all,
    /// where the attempt would fail the cut AFTER the irreversible tag push. So the
    /// tag phase creates and pushes the tag and stops, matching what `release plan`
    /// warned ("this plan would create the git tag only").
    ///
    /// **No `SEAL_VERSION` bump accompanies this variant**, deliberately: no earlier
    /// binary could ever have sealed a zero-target plan, because version resolution
    /// projected the release version *through* the targets and so refused every
    /// publish-none contract with `version_undeterminable`. There is therefore no
    /// stored plan whose execution semantics this changes — the set of affected
    /// `plan_id`s is empty.
    TagOnly,
}

/// Classify a plan's Release disposition from its resolved targets.
///
/// Derived from the targets alone — the same input the sealed plan binds — so a run's
/// disposition cannot drift between attempts for a fixed `plan_id`.
fn release_disposition(targets: &[TargetPlan]) -> ReleaseDisposition<'_> {
    if targets.is_empty() {
        return ReleaseDisposition::TagOnly;
    }
    match targets
        .iter()
        .find(|tp| tp.adapter.ci_owns_github_release())
    {
        Some(tp) => ReleaseDisposition::DelegatedToCi(tp.input.target.adapter.as_str()),
        None => ReleaseDisposition::Engine,
    }
}

/// Whether the cut carries a GitHub-backed distribution target — the binary
/// (`manual`, GitHub Releases) or a homebrew formula, both of which need the
/// repo's `origin` slug threaded into publish.
fn needs_github_slug(targets: &[TargetPlan]) -> bool {
    targets.iter().any(|tp| {
        matches!(
            tp.input.target.adapter,
            Adapter::Manual | Adapter::HomebrewTap | Adapter::HomebrewCore
        )
    })
}

/// Resolve the repo's `owner/repo` GitHub slug from its `origin` remote — the
/// input the two GitHub-backed distribution adapters need (binary's receipt URL,
/// homebrew's source-tarball URL + sha256).
///
/// Only shells out when a target actually consumes it (a binary or homebrew
/// target is in the cut); other cuts never touch git here. `None` when there is
/// no resolvable GitHub remote — a non-GitHub repo simply threads no slug (each
/// consumer then degrades honestly: binary records no `remote_url`, homebrew
/// threads no tarball).
fn resolve_repo_slug(ctx: &EffectCtx<'_>, targets: &[TargetPlan]) -> Option<String> {
    if !needs_github_slug(targets) {
        return None;
    }
    let out = ctx
        .runner
        .run("git", &["remote", "get-url", "origin"], ctx.repo_root)
        .ok()?;
    if out.status != Some(0) {
        return None;
    }
    crate::vcs::parse_github_slug(out.stdout.trim())
}

/// Resolve the cut's source tarball URL for the **pre-tag** phases (dry-run /
/// build preview) — the input a downstream Homebrew formula bump previews (`--url`).
///
/// Only produced when a homebrew target is in the cut; other cuts thread no
/// tarball. The `url` is the deterministic GitHub tag-archive URL for the plan's
/// tag (matching [`tag_archive_url`]).
///
/// # Why the pre-tag `sha256` is `None` (and where the real one is computed)
///
/// A Homebrew `--sha256` must be the hash of the exact bytes `--url` serves —
/// GitHub's tag archive — which **does not exist during dry-run / build**: the tag
/// is pushed in the coordinator-owned tag-once phase, *after* publish-all
/// (ADR-0002 §2), so there is nothing to fetch yet. A local `git archive` of the
/// same tree is **not** a substitute (its gzip framing diverges from GitHub's
/// served tarball, so the digest would be wrong), so the pre-tag preview threads
/// `sha256: None`.
///
/// The **real** digest is computed by the post-tag [`dist_phase`], which fetches
/// the pushed archive and hashes it ([`compute_source_tarball_sha256`]) before
/// finalizing the formula — so a homebrew cut no longer opens a draft PR with a
/// hand-filled hash (`release-engine-cut-cargo-dist-flow`).
fn source_tarball(slug: &str, plan: &ReleasePlan, targets: &[TargetPlan]) -> Option<SourceTarball> {
    let needed = targets.iter().any(|tp| {
        matches!(
            tp.input.target.adapter,
            Adapter::HomebrewTap | Adapter::HomebrewCore
        )
    });
    if !needed {
        return None;
    }
    let tag = format!("v{}", plan.version);
    Some(SourceTarball {
        url: format!("https://github.com/{slug}/archive/refs/tags/{tag}.tar.gz"),
        sha256: None,
    })
}

/// Resolve the Homebrew formula inputs — the destination tap + license — the
/// [`homebrew`](super::adapters::homebrew) adapter's first-formula bootstrap
/// needs beyond the source-tarball URL.
///
/// Only produced when a homebrew target is in the cut; other cuts thread `None`.
/// Both values are carried on the (already content-addressed) plan, copied there
/// from the normalized contract, so this is a pure re-projection — no external
/// state, no re-reading the contract.
fn homebrew_inputs(plan: &ReleasePlan, targets: &[TargetPlan]) -> Option<HomebrewFormula> {
    let needed = targets.iter().any(|tp| {
        matches!(
            tp.input.target.adapter,
            Adapter::HomebrewTap | Adapter::HomebrewCore
        )
    });
    if !needed {
        return None;
    }
    Some(HomebrewFormula {
        tap: plan.homebrew_tap.clone(),
        license: plan.license.clone(),
        description: plan.description.clone(),
        version: plan.version.clone(),
        platforms: plan.homebrew_platforms.clone(),
    })
}

/// Run a re-runnable phase (`dry_run` or `build`) as a strict barrier: every
/// target clears it (or is already recorded as cleared) before the phase
/// completes `Ok`; the first failure records `phase_completed … failed` and stops.
///
/// For the build phase `assets` accumulates each target's built artifact paths
/// (`Some` sink), so the coordinator can thread them into publish; the dry-run
/// phase passes `None`. A target skipped by resume contributes nothing — its
/// artifacts were gathered on the run that first built it.
fn reversible_phase(
    journal: &mut Journal<'_>,
    sink: &mut dyn ProgressSink,
    ctx: &EffectCtx<'_>,
    phase: Phase,
    targets: &[TargetPlan],
    mut assets: Option<&mut Vec<String>>,
) -> Result<(), CutError> {
    // Resume-readiness: a phase already completed Ok is skipped whole.
    if phase_completed_ok(journal.state(), phase) {
        return Ok(());
    }
    record(journal, sink, EventKind::PhaseEntered { phase })?;
    for tp in targets {
        // Skip a target already recorded as having cleared this phase.
        if target_cleared(journal.state(), phase, &tp.id) {
            continue;
        }
        let outcome = match phase {
            Phase::DryRun => tp.adapter.dry_run(ctx, &tp.input).map(|_| ()),
            Phase::Build => tp.adapter.build(ctx, &tp.input).map(|built| {
                if let Some(sink) = assets.as_deref_mut() {
                    sink.extend(built.artifacts);
                }
            }),
            Phase::Bump
            | Phase::Publish
            | Phase::Tag
            | Phase::Dist
            | Phase::Verify
            | Phase::AdvanceBranch => unreachable!("reversible_phase only runs dry_run/build"),
        };
        match outcome {
            Ok(()) => {
                let ev = match phase {
                    Phase::DryRun => EventKind::TargetDryRun {
                        target: tp.id.clone(),
                    },
                    Phase::Build => EventKind::TargetBuilt {
                        target: tp.id.clone(),
                    },
                    _ => unreachable!(),
                };
                record(journal, sink, ev)?;
            }
            Err(e) => return fail_phase(journal, sink, phase, Some(tp.id.clone()), e.to_string()),
        }
    }
    record(
        journal,
        sink,
        EventKind::PhaseCompleted {
            phase,
            outcome: PhaseOutcome::Ok,
        },
    )?;
    Ok(())
}

/// Run the publish-all barrier: each engine-owned target's `publish` is per-target
/// irreversible, so its receipt is journalled **immediately, before the next
/// target is attempted** (ADR-0003 §2 — never batched). The first failure records
/// `phase_completed publish failed` and stops with **no rollback** of what already
/// landed.
///
/// Two target classes are **not** published here:
/// - **CI-delegated** targets ([`is_ci_delegated`](ReleaseAdapter::is_ci_delegated)
///   — `cargo-dist` et al.) are journalled `target_delegated` and skipped: their
///   artifact is produced by the tag-triggered CI, so publishing from this host is
///   impossible, and treating the adapter's honest
///   [`AdapterError::Unsupported`](super::adapters::AdapterError::Unsupported) as a
///   failure would wedge the run after an irreversible crates.io publish. The
///   coordinator branches on the declared capability, **never** by catching
///   `Unsupported` (a genuine `Unsupported` from a non-delegated adapter still
///   fails the cut).
/// - **Post-tag** targets ([`needs_post_tag`] — homebrew) are deferred to the
///   [`dist_phase`], which runs after tag-once so the tag archive its formula
///   points at actually exists (a correct `sha256` cannot be computed before then).
fn publish_phase(
    journal: &mut Journal<'_>,
    sink: &mut dyn ProgressSink,
    ctx: &EffectCtx<'_>,
    targets: &[TargetPlan],
    plan: &ReleasePlan,
    tagger: &dyn Tagger,
) -> Result<(), CutError> {
    let phase = Phase::Publish;
    if phase_completed_ok(journal.state(), phase) {
        return Ok(());
    }
    record(journal, sink, EventKind::PhaseEntered { phase })?;
    if let Some(branch) = &plan.release_branch {
        let tag = format!("v{}", plan.version);
        let continuation = branch_continuation(journal.state(), &tag, false);
        if let Err(error) = check_release_branch(tagger, branch, &plan.head_sha, continuation) {
            return fail_phase(journal, sink, phase, None, error.to_string());
        }
    }
    for tp in targets {
        // An already-published target (from a prior attempt) is never re-published.
        if journal.state().published.contains_key(&tp.id) {
            continue;
        }
        // Post-tag targets (homebrew) are finalized in the dist phase, not here —
        // their tarball only exists after the tag is pushed.
        if needs_post_tag(tp) {
            continue;
        }
        // A CI-delegated target already journalled `target_delegated` (a prior
        // attempt) is not re-journalled.
        if journal.state().delegated.contains(&tp.id) {
            continue;
        }
        // CI-delegated target: the tag-triggered CI produces its artifact, not the
        // engine. Journal the delegation and skip — do NOT publish, do NOT fail.
        if tp.adapter.is_ci_delegated() {
            record(
                journal,
                sink,
                EventKind::TargetDelegated {
                    target: tp.id.clone(),
                    adapter: tp.input.target.adapter.as_str().to_string(),
                },
            )?;
            continue;
        }
        match tp.adapter.publish(ctx, &tp.input) {
            Ok(receipt) => {
                record(
                    journal,
                    sink,
                    EventKind::TargetPublished {
                        target: tp.id.clone(),
                        receipt: to_journal_receipt(&receipt),
                    },
                )?;
            }
            Err(e) => return fail_phase(journal, sink, phase, Some(tp.id.clone()), e.to_string()),
        }
    }
    record(
        journal,
        sink,
        EventKind::PhaseCompleted {
            phase,
            outcome: PhaseOutcome::Ok,
        },
    )?;
    Ok(())
}

/// Run the engine-owned version-bump barrier (`--bump` plans only) — FIRST, before
/// dry-run-all, so every later phase builds and publishes the bumped tree
/// (`release-rust-workspace-multicrate` facet 2/3).
///
/// Applies the sealed edit set inside the clean checkout (version, `=`-pins, Cargo.lock,
/// CHANGELOG), runs any declared `bump_hook`, commits, and journals the resulting bump
/// commit as [`EventKind::BumpApplied`]. A no-bump plan is a clean no-op (returns before
/// entering the barrier). **Idempotent on resume:** a re-entered phase that already
/// carries the `BumpApplied` fact skips the (destructive) re-apply and just completes the
/// barrier — never double-bumps — while a phase interrupted *before* `BumpApplied` re-runs
/// the apply from the freshly re-materialized clean checkout (safe: the checkout is the
/// pristine sealed tree each cut). A failed apply records `phase_completed bump failed`
/// and stops before any build/publish — nothing external has happened.
fn bump_phase(
    journal: &mut Journal<'_>,
    sink: &mut dyn ProgressSink,
    ctx: &EffectCtx<'_>,
    plan: &ReleasePlan,
) -> Result<(), CutError> {
    let Some(bump) = plan.bump.as_ref() else {
        return Ok(());
    };
    let phase = Phase::Bump;
    if phase_completed_ok(journal.state(), phase) {
        return Ok(());
    }
    record(journal, sink, EventKind::PhaseEntered { phase })?;

    // Idempotent re-entry: if a prior attempt already applied + journalled the bump (an
    // interruption between `BumpApplied` and `phase_completed`), do NOT re-apply — the
    // commit already exists (the caller materialized the checkout AT it) and re-running the
    // edits/hook would be a double-bump. Only complete the barrier. Otherwise apply the
    // bump against the pristine checkout.
    if journal.state().bump.is_none() {
        let effective_date = crate::release::bump_exec::civil_date(ctx.clock.now_unix());
        match crate::release::bump_exec::apply_bump(ctx, bump, &effective_date) {
            Ok(outcome) => {
                record(
                    journal,
                    sink,
                    EventKind::BumpApplied {
                        commit: outcome.commit,
                        effective_date: outcome.effective_date,
                    },
                )?;
            }
            Err(e) => return fail_phase(journal, sink, phase, None, e.to_string()),
        }
    }

    record(
        journal,
        sink,
        EventKind::PhaseCompleted {
            phase,
            outcome: PhaseOutcome::Ok,
        },
    )?;
    Ok(())
}

/// Run the tag-once barrier — coordinator-owned, reached only after every publish
/// succeeded. Drives the three tag steps in order, each journalled separately and
/// each skipped if already recorded (resume). Any step failure records
/// `phase_completed tag failed` and stops, leaving completed steps journalled.
///
/// # GitHub Release ownership (`coordinator-release-vs-cargo-dist-ownership`)
///
/// The tag (`create_tag` → `push_tag`) is **always** created and pushed here —
/// that pushed tag is what triggers a CI-owned target's release workflow. The
/// third step, the GitHub Release, follows the plan's [`ReleaseDisposition`]:
///
/// - [`Engine`](ReleaseDisposition::Engine) (targets exist, none of them CI-owns the
///   Release): the coordinator creates the Release itself through the injected
///   [`Tagger`], exactly the ADR-0002 behavior, journalling
///   [`EventKind::GithubReleaseCreated`].
/// - [`DelegatedToCi(adapter)`](ReleaseDisposition::DelegatedToCi) (a target whose CI
///   owns the Release, e.g. `cargo-dist`): the tag-triggered CI owns Release creation
///   and the cross-platform binary upload, so the coordinator does **not** create it —
///   creating it first would clash with CI (its `gh release create` then fails on
///   "release already exists"). It records [`EventKind::GithubReleaseDelegated`]
///   (carrying `adapter`) instead, so resume/verify treat the missing engine-created
///   Release as intentional and a resumed run never re-attempts it.
/// - [`TagOnly`](ReleaseDisposition::TagOnly) (publish-none — the plan has no targets
///   at all): neither. The tag is the entire release; see the variant's doc.
///
/// The first two journal exactly one Release-disposition fact per tag, and the
/// step is idempotent on resume (skipped once its fact is recorded). A
/// **contradictory** already-recorded disposition — a delegation demanded when the
/// journal already carries an engine-created Release, or vice versa — is refused as
/// a tag-phase failure rather than silently producing a dual-disposition state (it
/// is unreachable for a fixed `plan_id`, so it can only mean the adapter's ownership
/// classification changed under a resumed run's binary).
fn tag_phase(
    journal: &mut Journal<'_>,
    sink: &mut dyn ProgressSink,
    tagger: &dyn Tagger,
    plan: &ReleasePlan,
    tag_commit: &str,
    disposition: ReleaseDisposition<'_>,
) -> Result<(), CutError> {
    let phase = Phase::Tag;
    if phase_completed_ok(journal.state(), phase) {
        return Ok(());
    }
    record(journal, sink, EventKind::PhaseEntered { phase })?;

    let tag = format!("v{}", plan.version);
    let title = format!("Release {}", plan.version);

    if !tag_step_done(journal.state(), &tag, |s| s.created_local) {
        // Tag the run's landed commit: the engine-owned BUMP commit for a --bump run
        // (the bump advanced HEAD past the sealed pre-bump commit), else the plan's
        // sealed head_sha. Either way it is a fixed commit bound to the approval seam,
        // never "whatever HEAD is now".
        if let Err(e) = tagger.create_tag(&tag, tag_commit, &title) {
            return fail_phase(journal, sink, phase, None, format!("create local tag: {e}"));
        }
        record(
            journal,
            sink,
            EventKind::TagCreatedLocal { tag: tag.clone() },
        )?;
    }
    if !tag_step_done(journal.state(), &tag, |s| s.pushed_remote) {
        if let Some(branch) = &plan.release_branch {
            let continuation = branch_continuation(journal.state(), &tag, false);
            if let Err(error) = check_release_branch(tagger, branch, &plan.head_sha, continuation) {
                return fail_phase(journal, sink, phase, None, error.to_string());
            }
        }
        let pushed = if plan.release_branch.is_some() {
            tagger.push_named_release_tag(&tag)
        } else {
            tagger.push_tag(&tag)
        };
        if let Err(e) = pushed {
            return fail_phase(journal, sink, phase, None, format!("push tag: {e}"));
        }
        record(
            journal,
            sink,
            EventKind::TagPushedRemote { tag: tag.clone() },
        )?;
    }
    // Refuse a contradictory already-recorded disposition before acting: the three
    // Release outcomes are mutually exclusive, so a disposition demanded over a
    // different already-journalled one is an invariant violation, not a step to append
    // on top of the other. Fail-and-journal, never a dual-disposition state. Each
    // branch checks for the outcomes it is NOT — including `TagOnly`, which tolerates
    // neither: a run that already created or delegated a Release cannot complete as
    // "nothing was published". (Unreachable for a fixed `plan_id` — the disposition is
    // a pure function of the sealed plan's targets — so this can only fire when a
    // resumed run's binary reclassifies an adapter's ownership.)
    let contradiction = match disposition {
        ReleaseDisposition::DelegatedToCi(adapter) => {
            tag_step_done(journal.state(), &tag, |s| s.github_release).then(|| {
                format!(
                    "tag {tag} already has an engine-created GitHub Release, but the plan \
                 delegates the Release to CI ({adapter}); the adapter's ownership \
                 classification changed between attempts — reconcile the tag by hand"
                )
            })
        }
        ReleaseDisposition::Engine => {
            tag_step_done(journal.state(), &tag, |s| s.github_release_delegated).then(|| {
                format!(
                    "tag {tag}'s GitHub Release was already delegated to CI, but the plan now \
                 has the coordinator create it; the adapter's ownership classification \
                 changed between attempts — reconcile the tag by hand"
                )
            })
        }
        ReleaseDisposition::TagOnly => tag_step_done(journal.state(), &tag, |s| {
            s.github_release || s.github_release_delegated
        })
        .then(|| {
            format!(
                "tag {tag} already carries a GitHub Release disposition, but this plan has \
                 no publish targets and must be tag-only — a publish-none run cannot \
                 complete over a Release that was created or delegated; reconcile the tag \
                 by hand"
            )
        }),
    };
    if let Some(message) = contradiction {
        return fail_phase(journal, sink, phase, None, message);
    }

    github_release_step(journal, sink, tagger, disposition, &tag, &title)?;

    record(
        journal,
        sink,
        EventKind::PhaseCompleted {
            phase,
            outcome: PhaseOutcome::Ok,
        },
    )?;
    Ok(())
}

/// Execute the tag phase's third step — the GitHub Release — per the plan's
/// [`ReleaseDisposition`]. Idempotent: each branch is skipped once its fact is
/// journalled, so a resumed run neither re-creates nor re-delegates.
fn github_release_step(
    journal: &mut Journal<'_>,
    sink: &mut dyn ProgressSink,
    tagger: &dyn Tagger,
    disposition: ReleaseDisposition<'_>,
    tag: &str,
    title: &str,
) -> Result<(), CutError> {
    match disposition {
        ReleaseDisposition::DelegatedToCi(adapter) => {
            // A target's CI owns the GitHub Release: the tag pushed above triggers its
            // workflow, which creates+finalizes the Release and uploads the cross-platform
            // binaries. Record the delegation and do NOT create the Release — creating it
            // would clash with CI.
            if !tag_step_done(journal.state(), tag, |s| s.github_release_delegated) {
                record(
                    journal,
                    sink,
                    EventKind::GithubReleaseDelegated {
                        tag: tag.to_string(),
                        delegated_to: adapter.to_string(),
                    },
                )?;
            }
        }
        ReleaseDisposition::Engine => {
            if !tag_step_done(journal.state(), tag, |s| s.github_release) {
                match tagger.create_github_release(tag, title) {
                    Ok(url) => record(
                        journal,
                        sink,
                        EventKind::GithubReleaseCreated {
                            tag: tag.to_string(),
                            url,
                        },
                    )?,
                    Err(e) => {
                        return fail_phase(
                            journal,
                            sink,
                            Phase::Tag,
                            None,
                            format!("create GitHub Release: {e}"),
                        )
                    }
                }
            }
        }
        // Publish-none: the tag IS the release. No Release object is created and none
        // is delegated — there is no artifact for either to carry, and journalling a
        // delegation would falsely claim CI publishes something.
        ReleaseDisposition::TagOnly => {}
    }
    Ok(())
}

/// Whether a target is finalized in the **post-tag** dist phase rather than
/// publish-all: a homebrew formula, whose `url` is the tag archive that only exists
/// after tag-once, so a correct `sha256` cannot be computed until then.
fn needs_post_tag(tp: &TargetPlan) -> bool {
    matches!(
        tp.input.target.adapter,
        Adapter::HomebrewTap | Adapter::HomebrewCore
    )
}

/// Maximum attempts for a retryable post-tag distribution publish. Three attempts
/// absorb a brief GitHub 5xx/rate-limit window without turning a cut into an
/// unbounded retry loop after the point of no return.
const DIST_PUBLISH_ATTEMPTS: u32 = 3;
/// Backoff base for distribution retries (2s, then 4s), through the
/// injected clock so tests never sleep in wall-clock time.
const DIST_PUBLISH_BACKOFF: std::time::Duration = std::time::Duration::from_secs(2);

/// Run the dist (post-tag finalize) barrier: finalize every post-tag target now
/// that the tag archive exists. For homebrew this resolves the pushed tag archive,
/// computes its **real** `sha256`, and hands it to the homebrew adapter so the
/// generated `.rb` (or `bump-formula-pr`) carries a correct hash — not the pre-tag
/// `sha256: None` draft-PR placeholder the publish phase could only produce.
///
/// Runs for every cut: one with no post-tag target enters and completes the barrier
/// as a clean no-op, so `dist ok` is the single, uniform completion signal. The
/// homebrew publish is per-target irreversible (it opens a PR), so its receipt is
/// journalled immediately and an already-published target (resume) is skipped. A
/// failure records `phase_completed dist failed` and stops — the tag already
/// landed, so this leaves an accurate, resumable record with no rollback.
fn dist_phase(
    journal: &mut Journal<'_>,
    sink: &mut dyn ProgressSink,
    ctx: &EffectCtx<'_>,
    targets: &[TargetPlan],
    plan: &ReleasePlan,
    repo_slug: Option<&str>,
    homebrew: Option<&HomebrewFormula>,
) -> Result<(), CutError> {
    let phase = Phase::Dist;
    if phase_completed_ok(journal.state(), phase) {
        return Ok(());
    }
    record(journal, sink, EventKind::PhaseEntered { phase })?;

    let post_tag: Vec<&TargetPlan> = targets.iter().filter(|tp| needs_post_tag(tp)).collect();
    if !post_tag.is_empty() {
        // Resolve the pushed tag archive and hash its exact bytes. Only possible
        // with a GitHub slug; without one the tarball is unresolvable and the
        // homebrew publish fails honestly below (its `source_tarball` is `None`).
        let source_tarball = match repo_slug {
            Some(slug) => {
                let url = tag_archive_url(slug, &plan.version);
                match compute_source_tarball_sha256(ctx, &url) {
                    Ok(sha256) => Some(SourceTarball {
                        url,
                        sha256: Some(sha256),
                    }),
                    Err(message) => return fail_phase(journal, sink, phase, None, message),
                }
            }
            None => None,
        };
        let homebrew_assets = match (repo_slug, homebrew) {
            (Some(slug), Some(formula)) => {
                match fetch_homebrew_assets(ctx, slug, plan, formula, &post_tag) {
                    Ok(assets) => assets,
                    Err(message) => return fail_phase(journal, sink, phase, None, message),
                }
            }
            _ => Vec::new(),
        };
        let artifacts = ReleaseArtifacts {
            assets: Vec::new(),
            source_tarball,
            repo_slug: repo_slug.map(str::to_string),
            homebrew: homebrew.cloned(),
            homebrew_assets,
        };
        let dist_ctx = ctx.with_artifacts(&artifacts);
        for tp in post_tag {
            // An already-finalized target (from a prior attempt) is never re-run.
            if journal.state().published.contains_key(&tp.id) {
                continue;
            }
            match publish_dist_with_retry(&dist_ctx, tp) {
                Ok(receipt) => {
                    record(
                        journal,
                        sink,
                        EventKind::TargetPublished {
                            target: tp.id.clone(),
                            receipt: to_journal_receipt(&receipt),
                        },
                    )?;
                }
                Err(e) => {
                    return fail_phase(journal, sink, phase, Some(tp.id.clone()), e.to_string())
                }
            }
        }
    }

    record(
        journal,
        sink,
        EventKind::PhaseCompleted {
            phase,
            outcome: PhaseOutcome::Ok,
        },
    )?;
    Ok(())
}

fn publish_dist_with_retry(
    ctx: &EffectCtx<'_>,
    target: &TargetPlan,
) -> Result<AdapterReceipt, super::adapters::AdapterError> {
    let mut attempt = 1;
    loop {
        match target.adapter.publish(ctx, &target.input) {
            Ok(receipt) => return Ok(receipt),
            Err(error)
                if error.is_retryable_dist_setup_failure() && attempt < DIST_PUBLISH_ATTEMPTS =>
            {
                ctx.clock
                    .sleep(DIST_PUBLISH_BACKOFF.saturating_mul(attempt));
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Enrich a post-tag dist failure with the observation facts the coordinator
/// gathered before returning. The original failure remains primary (and resumable),
/// but the operator immediately sees which destinations actually match instead of
/// receiving the old "verify is not implemented yet" dead end after irreversible
/// publishes.
fn with_post_failure_verification(
    error: CutError,
    state: &RunState,
    verify_error: Option<&CutError>,
) -> CutError {
    let CutError::PhaseFailed {
        phase,
        target,
        mut message,
    } = error
    else {
        return error;
    };
    let observations = state
        .targets
        .iter()
        .map(|target| {
            let outcome = state
                .verified
                .get(target)
                .map_or("not_observed", |outcome| outcome.as_str());
            format!("{target}={outcome}")
        })
        .collect::<Vec<_>>()
        .join(", ");
    message = format!(
        "{message}; post-failure verify ran after the irreversible tag/publishes and observed journal targets: {observations}"
    );
    if let Some(verify_error) = verify_error {
        message = format!("{message}; post-failure verify reported: {verify_error}");
    }
    CutError::PhaseFailed {
        phase,
        target,
        message,
    }
}

/// Maximum time the verify barrier waits for a CI-delegated destination to appear:
/// cargo-dist creating its GitHub Release and uploading the cross-platform archives,
/// its Homebrew job writing the tap formula, or a `cargo-publish-ci` workflow
/// publishing the crate to the registry index.
const DELEGATED_RELEASE_VERIFY_TIMEOUT_SECS: u64 = 20 * 60;
/// Delay between observation attempts on any delegated destination (GitHub Release,
/// tap formula, registry index). Routed through
/// [`Clock::sleep`](crate::ports::Clock::sleep) so tests advance virtual time.
const DELEGATED_RELEASE_VERIFY_POLL_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(15);
/// Less frequent than polls: enough to prove liveness without noisy logs.
const DELEGATED_RELEASE_VERIFY_PROGRESS_INTERVAL_SECS: u64 = 60;

const DELEGATED_RELEASE_VERIFY_MAX_SLEEPS: u64 =
    DELEGATED_RELEASE_VERIFY_TIMEOUT_SECS / DELEGATED_RELEASE_VERIFY_POLL_INTERVAL.as_secs() + 2;

/// One per-invocation wall-time and fallback-attempt budget shared by workflow
/// preflight and every delegated destination in this verify phase. A resume starts
/// a fresh window, preserving the existing retry behavior.
struct DelegatedVerifyWindow {
    start: u64,
    sleeps: u64,
    next_progress_at: std::collections::HashMap<String, u64>,
}

impl DelegatedVerifyWindow {
    fn new(ctx: &EffectCtx<'_>) -> Self {
        Self {
            start: ctx.clock.now_unix(),
            sleeps: 0,
            next_progress_at: std::collections::HashMap::new(),
        }
    }

    fn snapshot(&self, ctx: &EffectCtx<'_>) -> (u64, u64) {
        let elapsed = ctx.clock.now_unix().saturating_sub(self.start);
        (
            elapsed,
            DELEGATED_RELEASE_VERIFY_TIMEOUT_SECS.saturating_sub(elapsed),
        )
    }

    fn sleep(&mut self, ctx: &EffectCtx<'_>) -> bool {
        let (_, remaining) = self.snapshot(ctx);
        if remaining == 0 || self.sleeps >= DELEGATED_RELEASE_VERIFY_MAX_SLEEPS {
            return false;
        }
        ctx.clock.sleep(std::time::Duration::from_secs(
            remaining.min(DELEGATED_RELEASE_VERIFY_POLL_INTERVAL.as_secs()),
        ));
        self.sleeps += 1;
        true
    }

    fn stream_wait(
        &mut self,
        sink: &mut dyn ProgressSink,
        ctx: &EffectCtx<'_>,
        target: &str,
        destination: String,
        state: &str,
    ) {
        let (elapsed_secs, remaining_secs) = self.snapshot(ctx);
        if remaining_secs == 0 {
            return;
        }
        let next = self.next_progress_at.entry(target.to_string()).or_default();
        if elapsed_secs < *next {
            return;
        }
        sink.verify_wait(&VerifyWaitProgress {
            target: target.to_string(),
            destination,
            state: state.to_string(),
            elapsed_secs,
            remaining_secs,
        });
        *next = elapsed_secs.saturating_add(DELEGATED_RELEASE_VERIFY_PROGRESS_INTERVAL_SECS);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VerifyMode {
    /// The ordinary final barrier: all Matches records Verify Ok and completes.
    CompletionBarrier,
    /// Emergency observation after Dist Failed: records every target outcome but
    /// always records Verify Failed, so a red dist run can never become Completed.
    ObserveAfterDistFailure,
}

#[derive(Debug)]
enum DelegatedVerifyFailure {
    Pending(String),
    Failed(String),
    Unknown(String),
}

fn delegated_failure(
    status: DelegatedRunStatus,
    detail: Option<String>,
) -> Option<DelegatedVerifyFailure> {
    match status {
        DelegatedRunStatus::Success => None,
        DelegatedRunStatus::Pending => Some(DelegatedVerifyFailure::Pending(
            detail.unwrap_or_else(|| "the delegated workflow is still pending".to_string()),
        )),
        DelegatedRunStatus::Failed => Some(DelegatedVerifyFailure::Failed(detail.unwrap_or_else(
            || "the delegated workflow ended with a terminal failure".to_string(),
        ))),
        DelegatedRunStatus::Unknown => Some(DelegatedVerifyFailure::Unknown(
            detail
                .unwrap_or_else(|| "the delegated workflow run could not be observed".to_string()),
        )),
    }
}

/// Poll every distinct GitHub-backed delegated workflow once per round. A
/// terminal failure is returned as soon as that round observes it, so a pending
/// workflow earlier in target order can never hide a cancelled one. The attempt
/// cap is independent of wall-clock movement; the elapsed-time check remains the
/// normal production deadline.
fn wait_for_delegated_runs(
    ctx: &EffectCtx<'_>,
    targets: &[TargetPlan],
    delegated: &std::collections::BTreeSet<String>,
    version: &str,
    window: &mut DelegatedVerifyWindow,
    sink: &mut dyn ProgressSink,
) -> Option<Result<(), (String, DelegatedVerifyFailure)>> {
    let mut seen = HashSet::new();
    let owners: Vec<(String, Adapter)> = targets
        .iter()
        .filter(|target| delegated.contains(&target.id))
        .filter(|target| {
            matches!(
                target.input.target.adapter,
                Adapter::CargoDist | Adapter::CargoPublishCi
            )
        })
        .filter(|target| seen.insert(target.input.target.adapter))
        .map(|target| (target.id.clone(), target.input.target.adapter))
        .collect();
    if owners.is_empty() {
        return None;
    }
    let mut ready = HashSet::new();
    loop {
        let mut pending = Vec::new();
        let mut first_unknown = None;
        for (target, adapter) in &owners {
            if ready.contains(adapter) {
                continue;
            }
            let Some(run) = super::delegated::observe_github_run(ctx, *adapter, version) else {
                continue;
            };
            match delegated_failure(run.status, run.detail) {
                None => {
                    ready.insert(*adapter);
                }
                Some(failure @ DelegatedVerifyFailure::Failed(_)) => {
                    return Some(Err((target.clone(), failure)));
                }
                Some(failure @ DelegatedVerifyFailure::Unknown(_)) => {
                    first_unknown.get_or_insert_with(|| (target.clone(), failure));
                }
                Some(failure @ DelegatedVerifyFailure::Pending(_)) => {
                    pending.push((target.clone(), *adapter, failure));
                }
            }
        }
        if let Some(unknown) = first_unknown {
            return Some(Err(unknown));
        }
        if ready.len() == owners.len() {
            return Some(Ok(()));
        }
        for (target, adapter, _) in &pending {
            window.stream_wait(
                sink,
                ctx,
                target,
                format!("GitHub Actions workflow ({})", adapter.as_str()),
                "pending",
            );
        }
        if !window.sleep(ctx) {
            let (target, _, failure) = pending
                .into_iter()
                .next()
                .expect("an unresolved workflow owner is pending");
            return Some(Err((target, failure)));
        }
    }
}

struct DelegatedDestinationState<'a> {
    target: &'a TargetPlan,
    outcome: VerifyOutcome,
    ever_reachable: bool,
    settled: bool,
}

fn delegated_destination_label(plan: &ReleasePlan, target: &AdapterTarget) -> String {
    match (target.target.adapter, target.target.registry) {
        (_, Registry::Homebrew) => format!(
            "Homebrew tap {} formula {}@{}",
            plan.homebrew_tap.as_deref().unwrap_or("<unconfigured>"),
            target.package,
            plan.version
        ),
        (Adapter::CargoDist, _) => {
            format!(
                "GitHub Release v{} assets for {}",
                plan.version, target.package
            )
        }
        (Adapter::CargoPublishCi, _) | (_, Registry::Npm | Registry::Pypi | Registry::TestPypi) => {
            format!(
                "{} registry {}@{}",
                target.target.registry.as_str(),
                target.package,
                target.version
            )
        }
        _ => format!(
            "GitHub Release v{} assets for {}",
            plan.version, target.package
        ),
    }
}

fn observe_delegated_destination_once(
    ctx: &EffectCtx<'_>,
    plan: &ReleasePlan,
    state: &mut DelegatedDestinationState<'_>,
) {
    let target = &state.target.input;
    state.outcome = match (target.target.adapter, target.target.registry) {
        (_, Registry::Homebrew) => {
            let Some(tap) = plan.homebrew_tap.as_deref() else {
                debug_assert!(false, "delegated Homebrew target planned without a tap");
                state.outcome = VerifyOutcome::Unknown;
                state.settled = true;
                return;
            };
            super::adapters::homebrew::verify_tap_formula(
                ctx,
                tap,
                &target.package,
                &plan.version,
                false,
                Some(&plan.homebrew_platforms),
            )
        }
        (Adapter::CargoDist, _) => {
            observe_cargo_dist_github_release(ctx, &plan.version, &target.package)
        }
        (Adapter::CargoPublishCi, _) | (_, Registry::Npm | Registry::Pypi | Registry::TestPypi) => {
            match ctx
                .registry
                .published_versions(target.ecosystem().as_str(), &target.package)
            {
                Ok(versions) => {
                    state.ever_reachable = true;
                    if versions.iter().any(|version| version == &target.version) {
                        VerifyOutcome::Matches
                    } else {
                        VerifyOutcome::Missing
                    }
                }
                Err(_) if state.ever_reachable => VerifyOutcome::Missing,
                Err(_) => VerifyOutcome::Unknown,
            }
        }
        _ => observe_cargo_dist_github_release(ctx, &plan.version, &target.package),
    };
    state.settled = matches!(
        (target.target.registry, state.outcome),
        (_, VerifyOutcome::Matches) | (Registry::GhReleases, VerifyOutcome::Conflicts)
    );
}

/// How many times one verify invocation tries to repair a cargo-dist Release that
/// lacks only `dist-manifest.json`. One attempt normally suffices; the spare ones
/// absorb a transient artifact or upload failure without hammering GitHub for the
/// whole verify window. A resume starts a fresh budget.
const DIST_MANIFEST_REPAIR_ATTEMPTS: u32 = 3;

fn is_cargo_dist_release(state: &DelegatedDestinationState<'_>) -> bool {
    let target = &state.target.input.target;
    target.adapter == Adapter::CargoDist && target.registry != Registry::Homebrew
}

/// Repair a green cargo-dist release whose Release lacks only `dist-manifest.json`
/// (see [`super::dist_manifest_repair`]), then re-observe every unsettled
/// cargo-dist Release target through the ordinary verify path. Returns whether an
/// attempt was made, so the caller can bound attempts. All cargo-dist targets of
/// one cut share one Release, so a single attempt covers them all.
fn repair_missing_dist_manifests(
    ctx: &EffectCtx<'_>,
    plan: &ReleasePlan,
    states: &mut [DelegatedDestinationState<'_>],
    sink: &mut dyn ProgressSink,
) -> bool {
    use super::dist_manifest_repair::{repair_missing_dist_manifest, ManifestRepair};
    let Some(state) = states.iter().find(|state| {
        !state.settled && state.outcome == VerifyOutcome::Missing && is_cargo_dist_release(state)
    }) else {
        return false;
    };
    let target = state.target.id.clone();
    let destination = delegated_destination_label(plan, &state.target.input);
    let (repaired, run_id, detail) =
        match repair_missing_dist_manifest(ctx, &plan.version, &state.target.input.package) {
            ManifestRepair::NotApplicable => return false,
            ManifestRepair::Refused { run_id, detail } => (
                false,
                run_id,
                format!("did not repair the missing dist-manifest.json: {detail}"),
            ),
            ManifestRepair::Repaired { run_id } => (
                true,
                Some(run_id),
                format!(
                    "uploaded dist-manifest.json from artifact `{}` of the green release run {run_id}, because the Release had been published without it",
                    super::dist_manifest_repair::DIST_MANIFEST_ARTIFACT
                ),
            ),
        };
    sink.verify_repair(&VerifyRepairNotice {
        target,
        destination,
        repaired,
        run_id,
        detail,
    });
    if repaired {
        for state in states
            .iter_mut()
            .filter(|state| !state.settled && is_cargo_dist_release(state))
        {
            observe_delegated_destination_once(ctx, plan, state);
        }
    }
    true
}

/// Forwards every progress callback and remembers the last refused repair per
/// target, so a verify failure can say why the engine did not repair it. Under
/// `--json` the advisory stream is silent, and the fatal error is the one place
/// a machine caller reads that reason.
struct RepairRefusalMemo<'a, 'b> {
    inner: &'a mut dyn ProgressSink,
    refusals: &'b mut std::collections::HashMap<String, String>,
}

impl ProgressSink for RepairRefusalMemo<'_, '_> {
    fn event(&mut self, event: &JournalEvent) {
        self.inner.event(event);
    }

    fn verify_wait(&mut self, progress: &VerifyWaitProgress) {
        self.inner.verify_wait(progress);
    }

    fn verify_repair(&mut self, repair: &VerifyRepairNotice) {
        if repair.repaired {
            self.refusals.remove(&repair.target);
        } else {
            self.refusals
                .insert(repair.target.clone(), repair.detail.clone());
        }
        self.inner.verify_repair(repair);
    }
}

/// Poll all unresolved CI-owned destinations once per round under the remaining
/// shared barrier window. Round-robin polling prevents plan order from starving a
/// later registry or tap and preserves each destination's accumulated truth.
fn verify_delegated_destinations(
    ctx: &EffectCtx<'_>,
    plan: &ReleasePlan,
    targets: &[TargetPlan],
    delegated: &std::collections::BTreeSet<String>,
    verified: &std::collections::BTreeMap<String, VerifyOutcome>,
    window: &mut DelegatedVerifyWindow,
    sink: &mut dyn ProgressSink,
) -> std::collections::HashMap<String, VerifyOutcome> {
    let mut states: Vec<DelegatedDestinationState<'_>> = targets
        .iter()
        .filter(|target| delegated.contains(&target.id))
        .filter(|target| verified.get(&target.id) != Some(&VerifyOutcome::Matches))
        .map(|target| DelegatedDestinationState {
            target,
            outcome: VerifyOutcome::Unknown,
            ever_reachable: false,
            settled: false,
        })
        .collect();
    if states.is_empty() {
        return std::collections::HashMap::new();
    }
    let mut repair_attempts = 0;
    loop {
        for state in states.iter_mut().filter(|state| !state.settled) {
            observe_delegated_destination_once(ctx, plan, state);
        }
        if repair_attempts < DIST_MANIFEST_REPAIR_ATTEMPTS
            && repair_missing_dist_manifests(ctx, plan, &mut states, sink)
        {
            repair_attempts += 1;
        }
        if states.iter().all(|state| state.settled) {
            break;
        }
        for state in states.iter().filter(|state| !state.settled) {
            window.stream_wait(
                sink,
                ctx,
                &state.target.id,
                delegated_destination_label(plan, &state.target.input),
                state.outcome.as_str(),
            );
        }
        if !window.sleep(ctx) {
            break;
        }
    }
    states
        .into_iter()
        .map(|state| (state.target.id.clone(), state.outcome))
        .collect()
}

/// Observe every destination after dist. A v5 cut is not complete until each
/// receipt or CI-delegation has an observed-good result; Unknown is deliberately
/// a barrier failure, never an implicit success.
///
/// **Publish-none (zero targets) passes vacuously, and that is correct.** "There is
/// nothing to observe" is not the same claim as [`VerifyOutcome::Unknown`] ("a
/// declared destination could not be read"), which stays a barrier failure. The one
/// property this barrier guarantees — no target ended the cut unobserved — holds
/// over an empty set by construction.
///
/// Three upstream gates, not this comment, are what keep an empty target set from
/// being an *accident* that reports green:
/// 1. the normalizer re-expands an omitted/`null` `targets` into the ecosystem
///    default, so only a literal `targets: []` yields an empty set from a well-formed
///    contract;
/// 2. every malformed `targets` shape that falls back to an empty vector also records
///    a normalization ERROR, and the CLI refuses to plan or cut a contract that is
///    not `Normalized::is_valid()` — the fallback can never reach a plan; and
/// 3. a contract declaring a binary `distribution` alongside an empty target set is a
///    normalization floor, so "no targets" cannot coexist with a CI-published
///    surface that this barrier would then not observe.
///
/// A change to any of those three is what would make this vacuous pass unsound.
#[allow(clippy::too_many_lines)] // phase barrier intentionally keeps every target verdict together
fn verify_phase(
    journal: &mut Journal<'_>,
    sink: &mut dyn ProgressSink,
    ctx: &EffectCtx<'_>,
    targets: &[TargetPlan],
    plan: &ReleasePlan,
    homebrew: Option<&HomebrewFormula>,
    mode: VerifyMode,
) -> Result<(), CutError> {
    let phase = Phase::Verify;
    if phase_completed_ok(journal.state(), phase) {
        return Ok(());
    }
    let mut verification_artifacts = verification_artifacts(plan);
    verification_artifacts.homebrew = homebrew.cloned();
    let verify_ctx = ctx.with_artifacts(&verification_artifacts);
    record(journal, sink, EventKind::PhaseEntered { phase })?;
    let mut window = DelegatedVerifyWindow::new(&verify_ctx);
    if mode == VerifyMode::CompletionBarrier {
        if let Some(Err((target, failure))) = wait_for_delegated_runs(
            &verify_ctx,
            targets,
            &journal.state().delegated,
            &plan.version,
            &mut window,
            sink,
        ) {
            record(
                journal,
                sink,
                EventKind::TargetVerified {
                    target: target.clone(),
                    outcome: VerifyOutcome::Unknown,
                },
            )?;
            record(
                journal,
                sink,
                EventKind::PhaseCompleted {
                    phase,
                    outcome: PhaseOutcome::Failed,
                },
            )?;
            return match failure {
                DelegatedVerifyFailure::Pending(message) => {
                    Err(CutError::DelegatedRunPending { target, message })
                }
                DelegatedVerifyFailure::Failed(message) => {
                    Err(CutError::DelegatedRunFailed { target, message })
                }
                DelegatedVerifyFailure::Unknown(message) => Err(CutError::PhaseFailed {
                    phase,
                    target: Some(target),
                    message,
                }),
            };
        }
    }
    let mut repair_refusals = std::collections::HashMap::new();
    let delegated_outcomes = if mode == VerifyMode::CompletionBarrier {
        let mut memo = RepairRefusalMemo {
            inner: &mut *sink,
            refusals: &mut repair_refusals,
        };
        verify_delegated_destinations(
            &verify_ctx,
            plan,
            targets,
            &journal.state().delegated,
            &journal.state().verified,
            &mut window,
            &mut memo,
        )
    } else {
        std::collections::HashMap::new()
    };
    let mut first_failure: Option<(String, DelegatedVerifyFailure)> = None;
    for tp in targets {
        if journal.state().verified.get(&tp.id) == Some(&VerifyOutcome::Matches) {
            continue;
        }
        let is_delegated = journal.state().delegated.contains(&tp.id);
        let delegated_failure = (mode == VerifyMode::ObserveAfterDistFailure && is_delegated)
            .then(|| {
                super::delegated::observe_github_run(
                    &verify_ctx,
                    tp.input.target.adapter,
                    &plan.version,
                )
            })
            .flatten()
            .and_then(|run| delegated_failure(run.status, run.detail));
        let outcome = if delegated_failure.is_some() {
            // A pending/failed/unobservable workflow has not earned a destination
            // verdict. Journal Unknown, never a false Missing.
            VerifyOutcome::Unknown
        } else if is_delegated {
            if mode == VerifyMode::CompletionBarrier {
                delegated_outcomes
                    .get(&tp.id)
                    .copied()
                    .unwrap_or(VerifyOutcome::Unknown)
            } else {
                let mut state = DelegatedDestinationState {
                    target: tp,
                    outcome: VerifyOutcome::Unknown,
                    ever_reachable: false,
                    settled: false,
                };
                observe_delegated_destination_once(&verify_ctx, plan, &mut state);
                state.outcome
            }
        } else if let Some(receipt) = journal.state().published.get(&tp.id) {
            let receipt = AdapterReceipt {
                adapter: tp.input.target.adapter,
                ecosystem: tp.input.target.ecosystem,
                package: tp.input.package.clone(),
                version: receipt.version.clone(),
                canonical_ref: tp.input.canonical_ref(),
                digest: receipt.digest.clone(),
                remote_url: receipt.registry_url.clone(),
                timestamp: 0,
            };
            tp.adapter
                .verify(&verify_ctx, &receipt)
                .unwrap_or(VerifyOutcome::Unknown)
        } else {
            VerifyOutcome::Missing
        };
        record(
            journal,
            sink,
            EventKind::TargetVerified {
                target: tp.id.clone(),
                outcome,
            },
        )?;
        let failure = delegated_failure.or_else(|| match outcome {
            VerifyOutcome::Matches => None,
            VerifyOutcome::Unknown => Some(DelegatedVerifyFailure::Unknown(format!(
                "could not observe {} at its destination",
                tp.id
            ))),
            VerifyOutcome::Missing => Some(DelegatedVerifyFailure::Unknown(match repair_refusals
                .get(&tp.id)
            {
                Some(refusal) => format!("{} is missing at its destination; {refusal}", tp.id),
                None => format!("{} is missing at its destination", tp.id),
            })),
            VerifyOutcome::Conflicts => Some(DelegatedVerifyFailure::Unknown(format!(
                "{} conflicts with its recorded receipt",
                tp.id
            ))),
        });
        if first_failure.is_none() {
            if let Some(failure) = failure {
                first_failure = Some((tp.id.clone(), failure));
            }
        }
    }
    match (mode, first_failure) {
        (VerifyMode::CompletionBarrier, None) => {
            record(
                journal,
                sink,
                EventKind::PhaseCompleted {
                    phase,
                    outcome: PhaseOutcome::Ok,
                },
            )?;
            Ok(())
        }
        (VerifyMode::ObserveAfterDistFailure, Some((target, failure))) => fail_phase(
            journal,
            sink,
            phase,
            Some(target),
            match failure {
                DelegatedVerifyFailure::Pending(message)
                | DelegatedVerifyFailure::Failed(message)
                | DelegatedVerifyFailure::Unknown(message) => message,
            },
        ),
        (VerifyMode::CompletionBarrier, Some((target, failure))) => {
            record(
                journal,
                sink,
                EventKind::PhaseCompleted {
                    phase,
                    outcome: PhaseOutcome::Failed,
                },
            )?;
            match failure {
                DelegatedVerifyFailure::Pending(message) => {
                    Err(CutError::DelegatedRunPending { target, message })
                }
                DelegatedVerifyFailure::Failed(message) => {
                    Err(CutError::DelegatedRunFailed { target, message })
                }
                DelegatedVerifyFailure::Unknown(message) => Err(CutError::PhaseFailed {
                    phase,
                    target: Some(target),
                    message,
                }),
            }
        }
        (VerifyMode::ObserveAfterDistFailure, None) => fail_phase(
            journal,
            sink,
            phase,
            None,
            "all declared destinations match, but the preceding dist barrier failed and the run remains resumable".to_string(),
        ),
    }
}

/// The deterministic GitHub source-archive URL for `version`'s tag — the `url` a
/// downstream Homebrew formula points at, and the bytes whose `sha256` the dist
/// phase computes once the tag is pushed. Matches the pre-tag preview
/// [`source_tarball`] so the previewed and finalized `url` agree byte-for-byte.
fn tag_archive_url(slug: &str, version: &str) -> String {
    format!("https://github.com/{slug}/archive/refs/tags/v{version}.tar.gz")
}

/// How many times to (re)fetch the tag archive before giving up. GitHub's archive
/// endpoint is eventually consistent with a just-pushed tag — it can 404 for a few
/// seconds after `push_tag` — so a single fetch would spuriously fail the dist phase
/// on an otherwise-healthy cut.
const TAG_ARCHIVE_FETCH_ATTEMPTS: u32 = 5;

/// Backoff between tag-archive fetch attempts (through [`Clock::sleep`], so tests
/// advance a virtual clock rather than sleeping for real).
///
/// [`Clock::sleep`]: crate::ports::Clock::sleep
const TAG_ARCHIVE_FETCH_BACKOFF: std::time::Duration = std::time::Duration::from_secs(3);

/// Compute the `sha256` of the pushed tag archive at `url` by downloading and
/// hashing it through the injected [`CommandRunner`](crate::ports::CommandRunner)
/// — the coordinator never touches the network or filesystem directly.
///
/// Both effects go through the runner: `curl` streams the archive to a private,
/// unpredictable temp file (with a bounded retry, since the archive can be briefly
/// 404 right after the tag is pushed), then a SHA-256 CLI hashes it (its digest
/// lands on stdout, so a test fake supplies it deterministically and the coordinator
/// never reads the file itself). The temp file is removed on **every** exit path.
/// This hashes the EXACT bytes the formula's `url` serves — GitHub's tag archive for
/// the just-pushed tag — matching the working manual recipe; a local `git archive`
/// is deliberately NOT used (its gzip framing diverges from GitHub's served tarball,
/// so its digest would be wrong and `brew` would reject the download).
///
/// Returns the lowercase 64-hex digest, or an operator-facing error string when the
/// download/hash could not be performed or produced no usable digest.
fn compute_source_tarball_sha256(ctx: &EffectCtx<'_>, url: &str) -> Result<String, String> {
    let tmp = source_tarball_tmp_path();
    let tmp_str = tmp.to_string_lossy().to_string();
    let result = fetch_and_hash(ctx, url, &tmp_str);
    // Clean up on EVERY path (success or failure), routed through the runner so the
    // coordinator performs no direct filesystem effect. Its outcome is irrelevant.
    let _ = ctx.runner.run("rm", &["-f", &tmp_str], ctx.repo_root);
    result
}

/// Download the tag archive to `tmp` (with retry) then hash it. Split from
/// [`compute_source_tarball_sha256`] so the caller can guarantee temp-file cleanup
/// regardless of which step fails.
fn fetch_and_hash(ctx: &EffectCtx<'_>, url: &str, tmp: &str) -> Result<String, String> {
    fetch_tag_archive(ctx, url, tmp)?;
    hash_file(ctx, tmp)
}

/// Fetch `url` to `tmp` via `curl`, retrying a non-zero exit (a transient 404 on the
/// not-yet-consistent tag archive) up to [`TAG_ARCHIVE_FETCH_ATTEMPTS`] with backoff.
/// A spawn failure (`curl` absent) is fatal immediately — retrying cannot help.
/// `--` terminates option parsing so a `url` starting with `-` can never be read as
/// a flag.
fn fetch_tag_archive(ctx: &EffectCtx<'_>, url: &str, tmp: &str) -> Result<(), String> {
    let mut last = String::new();
    for attempt in 0..TAG_ARCHIVE_FETCH_ATTEMPTS {
        let out = ctx
            .runner
            .run("curl", &["-sSfL", "-o", tmp, "--", url], ctx.repo_root)
            .map_err(|e| format!("cannot run `curl` to fetch the source tarball `{url}`: {e}"))?;
        if out.status == Some(0) {
            return Ok(());
        }
        last = format!(
            "exit {}: {}",
            out.status
                .map_or_else(|| "signal".to_string(), |c| c.to_string()),
            out.stderr.trim()
        );
        if attempt + 1 < TAG_ARCHIVE_FETCH_ATTEMPTS {
            ctx.clock.sleep(TAG_ARCHIVE_FETCH_BACKOFF);
        }
    }
    Err(format!(
        "`curl` could not fetch the source tarball `{url}` after {TAG_ARCHIVE_FETCH_ATTEMPTS} \
         attempts ({last}); the tag archive may not be published yet"
    ))
}

/// A fresh, unpredictable temp path for the downloaded source tarball — unique per
/// attempt (pid + a nanosecond stamp) so concurrent cuts/tests never collide and a
/// retry never trips over a prior attempt's file. Computing the path is not a
/// filesystem effect; `curl` (through the runner) is what creates the file.
/// Wall-clock ceiling and poll interval for cargo-dist's asynchronously-uploaded
/// GitHub Release archives. These deliberately match the crates.io index wait: a
/// release cut is bounded and a missing artifact is a hard failure, never a source
/// build fallback.
const RELEASE_ASSET_WAIT_TIMEOUT_SECS: u64 = 300;
const RELEASE_ASSET_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3);

/// Fetch and hash every archive the generated Homebrew formula will serve. cargo-dist
/// starts only after the coordinator pushes the tag, so this runs in the post-tag dist
/// phase and waits for the exact assets rather than racing CI or writing placeholders.
fn fetch_homebrew_assets(
    ctx: &EffectCtx<'_>,
    slug: &str,
    plan: &ReleasePlan,
    formula: &HomebrewFormula,
    targets: &[&TargetPlan],
) -> Result<Vec<HomebrewAsset>, String> {
    let package = targets
        .first()
        .ok_or_else(|| "homebrew dist has no target".to_string())?
        .input
        .package
        .as_str();
    let mut assets = Vec::new();
    for triple in formula.platforms.iter().filter(|triple| {
        crate::release::adapters::homebrew::homebrew_platform_condition(triple).is_some()
    }) {
        let filename = format!("{package}-{triple}.tar.xz");
        let url = format!(
            "https://github.com/{slug}/releases/download/v{}/{filename}",
            plan.version
        );
        let tmp = std::env::temp_dir().join(format!(
            "shipshape-homebrew-{filename}-{}",
            std::process::id()
        ));
        let tmp_str = tmp.to_string_lossy().to_string();
        let start = ctx.clock.now_unix();
        #[allow(unused_assignments)]
        let mut last = String::new();
        let sha256_result = loop {
            let out = ctx.runner.run("curl", &["-sSfL", "-o", &tmp_str, "--", &url], ctx.repo_root)
                .map_err(|e| format!("cannot run `curl` while waiting for Homebrew release asset `{filename}`: {e}"))?;
            if out.status == Some(0) {
                break hash_file(ctx, &tmp_str)
                    .map_err(|e| format!("cannot hash Homebrew release asset `{filename}`: {e}"));
            }
            last = format!(
                "exit {}: {}",
                out.status
                    .map_or_else(|| "signal".to_string(), |c| c.to_string()),
                out.stderr.trim()
            );
            let waited = ctx.clock.now_unix().saturating_sub(start);
            if waited >= RELEASE_ASSET_WAIT_TIMEOUT_SECS {
                break Err(format!("Homebrew release asset `{filename}` was not visible after {waited}s (bounded release-asset wait; cargo-dist CI may have failed or not uploaded it): {last}. Refusing to write a source-build or unchecked formula"));
            }
            ctx.clock.sleep(RELEASE_ASSET_POLL_INTERVAL);
        };
        let _ = ctx.runner.run("rm", &["-f", &tmp_str], ctx.repo_root);
        let sha256 = sha256_result?;
        assets.push(HomebrewAsset {
            triple: triple.clone(),
            url,
            sha256,
        });
    }
    if assets.is_empty() {
        return Err("Homebrew formula has no Homebrew-servable cargo-dist platforms; refusing to write a formula with no installable archive".to_string());
    }
    Ok(assets)
}

fn source_tarball_tmp_path() -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!(
        "shipshape-src-tarball-{}-{nanos}.tar.gz",
        std::process::id()
    ))
}

/// Journal `phase_completed { phase, failed }` and return the [`CutError`] — the
/// single "stop and journal, never roll back" exit every phase failure funnels
/// through. If even the failure-record cannot be written, that journal error wins
/// (it is the more fundamental problem).
fn fail_phase(
    journal: &mut Journal<'_>,
    sink: &mut dyn ProgressSink,
    phase: Phase,
    target: Option<String>,
    message: String,
) -> Result<(), CutError> {
    record(
        journal,
        sink,
        EventKind::PhaseCompleted {
            phase,
            outcome: PhaseOutcome::Failed,
        },
    )?;
    Err(CutError::PhaseFailed {
        phase,
        target,
        message,
    })
}

/// Append `kind` to the journal (append-then-apply) and mirror the resulting
/// event to `sink`. The event handed to `sink` is reconstructed from the applied
/// state's watermark (`applied_seq`/`updated_ts`) so streaming never invents a
/// `seq`/`ts` the durable log does not carry.
fn record(
    journal: &mut Journal<'_>,
    sink: &mut dyn ProgressSink,
    kind: EventKind,
) -> Result<(), CutError> {
    let idempotency_key = kind.idempotency_key();
    let kind_for_sink = kind.clone();
    let state = journal.append(kind).map_err(CutError::Journal)?;
    let event = JournalEvent {
        schema_version: state.schema_version,
        seq: state.applied_seq,
        ts: state.updated_ts,
        idempotency_key,
        kind: kind_for_sink,
    };
    sink.event(&event);
    Ok(())
}

/// Whether `phase`'s barrier is already recorded as completed `Ok`.
fn phase_completed_ok(state: &RunState, phase: Phase) -> bool {
    state
        .phases
        .iter()
        .any(|r| r.phase == phase && r.outcome == PhaseOutcome::Ok)
}

/// Whether `target` is already recorded as having cleared `phase` (dry-run or
/// build) — the per-target resume skip.
fn target_cleared(state: &RunState, phase: Phase, target: &str) -> bool {
    match phase {
        Phase::DryRun => state.dry_run.contains(target),
        Phase::Build => state.built.contains(target),
        Phase::Publish | Phase::Dist => state.published.contains_key(target),
        Phase::Verify => state.verified.get(target) == Some(&VerifyOutcome::Matches),
        Phase::Bump | Phase::Tag | Phase::AdvanceBranch => false,
    }
}

/// Whether a given tag landing-step (via `pick`) is already recorded for `tag`.
fn tag_step_done(
    state: &RunState,
    tag: &str,
    pick: impl Fn(&crate::protocol::journal::TagState) -> bool,
) -> bool {
    state.tags.get(tag).is_some_and(pick)
}

/// Project an adapter's rich [`AdapterReceipt`] onto the leaner
/// [`JournalReceipt`] the journal persists (the journal owns its own receipt
/// shape, ADR-0003). The canonical ref, adapter identity, and publish timestamp
/// are dropped — the journal already carries the target key and the event `ts`.
fn to_journal_receipt(r: &AdapterReceipt) -> JournalReceipt {
    JournalReceipt {
        ecosystem: r.ecosystem.as_str().to_string(),
        package: Some(r.package.clone()),
        version: r.version.clone(),
        registry_url: r.remote_url.clone(),
        digest: r.digest.clone(),
    }
}

#[cfg(test)]
mod tests;
