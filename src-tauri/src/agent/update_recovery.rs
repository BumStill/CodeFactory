// SPDX-License-Identifier: Apache-2.0
//! Exact-identity recovery adapter for in-app updates.
//!
//! The renderer may request an update Objective, but only this adapter owns the
//! updater mutation. It consumes the supervisor's exact Objective claim,
//! writes the durable install receipt before mutation, and never turns an
//! unknown or conflicting observation into another install.

use sha2::{Digest, Sha256};
use sqlx::{Row, SqlitePool};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_updater::UpdaterExt;
use uuid::Uuid;

use super::objective::{
    CompletionArbiter, DecisionRouter, EvidenceKind, ObjectiveEvidence, ObjectiveSnapshot,
    ObjectiveStatus, ObjectiveStore, RecoveryDomain, RouteSignal, UPDATE_SAFE_POINT_PENDING,
};
use crate::commands::tasks::SchedulerHandles;
use crate::commands::terminal::TerminalState;
use crate::commands::update_safety::{
    admit_update_install, current_app_identity, mark_update_install_unknown,
    observe_update_restart_safety_inner, parse_update_target_resource_id,
    release_update_install_reservation_inner, reserve_update_install_inner,
    validate_update_identity, UpdateClaimPermit, UpdateInstallAdmission, UpdateInstallReceiptView,
    UpdateInstallState,
};
use crate::errors::AppError;
use crate::AppState;

const UPDATE_TARGET_RESOURCE_KIND: &str = "app_update_target";
const SAFE_POINT_REOBSERVE_MS: i64 = 5_000;
const UPDATE_INSTALL_PROGRESS_EVENT: &str = "update-install-progress";

#[derive(Debug, Clone, serde::Serialize)]
struct UpdateInstallProgressEvent<'a> {
    target_version: &'a str,
    target_build: &'a str,
    phase: &'a str,
    received: u64,
    total: Option<u64>,
}

fn emit_update_install_progress(
    app: &AppHandle,
    target_version: &str,
    target_build: &str,
    phase: &str,
    received: u64,
    total: Option<u64>,
) {
    if let Err(error) = app.emit(
        UPDATE_INSTALL_PROGRESS_EVENT,
        UpdateInstallProgressEvent {
            target_version,
            target_build,
            phase,
            received,
            total,
        },
    ) {
        tracing::debug!(%error, phase, "could not project updater progress");
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ClaimedUpdateTarget {
    version: String,
    build: String,
}

// The renderer can warm this single, process-local cache, never supply bytes or
// an installation permit. The supervisor re-checks the signed manifest before
// using a cached package. No second cache of credentials or files is created.
struct PreparedPackage {
    target: ClaimedUpdateTarget,
    signature: String,
    bytes: Arc<[u8]>,
}

impl PreparedPackage {
    fn matches(&self, target: &ClaimedUpdateTarget, signature: &str) -> bool {
        &self.target == target && self.signature == signature
    }
}

#[derive(Default)]
pub(crate) struct DownloadSlot {
    transfer: Option<(ClaimedUpdateTarget, Uuid, tokio::sync::oneshot::Sender<()>)>,
    package: Option<PreparedPackage>,
}

impl DownloadSlot {
    pub(crate) fn verified_for(&self, version: &str, build: &str) -> bool {
        self.package
            .as_ref()
            .is_some_and(|p| p.target.version == version && p.target.build == build)
    }

    fn cancel(&mut self, target: &ClaimedUpdateTarget) {
        if self.transfer.as_ref().is_some_and(|(t, _, _)| t == target) {
            // Dropping the sender wakes the select! below, including during
            // a pending manifest request or before the first chunk.
            self.transfer = None;
        }
        if self.package.as_ref().is_some_and(|p| &p.target == target) {
            self.package = None;
        }
    }
}

async fn exact_manifest(
    app: &AppHandle,
    target: &ClaimedUpdateTarget,
) -> Result<tauri_plugin_updater::Update, AppError> {
    let mut update = app
        .updater()
        .map_err(|error| app_error("initialize updater", error))?
        .check()
        .await
        .map_err(|error| app_error("check update manifest", error))?
        .ok_or_else(|| {
            AppError::Other("claimed update target is absent from the updater manifest".into())
        })?;
    let manifest_build = manifest_build_identity(&update.raw_json)?;
    if update.version != target.version || manifest_build != target.build {
        return Err(AppError::Other(format!(
            "updater manifest identity conflict: claimed {}@{}, observed {}@{}",
            target.version, target.build, update.version, manifest_build
        )));
    }
    update.timeout = Some(std::time::Duration::from_secs(10 * 60));
    Ok(update)
}

async fn verified_package(
    app: &AppHandle,
    state: &AppState,
    target: &ClaimedUpdateTarget,
) -> Result<(tauri_plugin_updater::Update, Arc<[u8]>), AppError> {
    let (sender, receiver) = tokio::sync::oneshot::channel::<()>();
    let request = Uuid::new_v4();
    {
        let mut slot = state.update_download.lock().await;
        if slot
            .transfer
            .as_ref()
            .is_some_and(|(_, _, tx)| !tx.is_closed())
        {
            return Err(AppError::Other("已有更新包正在下载".into()));
        }
        slot.transfer = Some((target.clone(), request, sender));
    }
    let transfer = async {
        let update = exact_manifest(app, target).await?;
        let cached = state
            .update_download
            .lock()
            .await
            .package
            .as_ref()
            .filter(|pkg| pkg.matches(target, &update.signature))
            .map(|pkg| pkg.bytes.clone());
        if let Some(bytes) = cached {
            return Ok((update, bytes));
        }
        let received = AtomicU64::new(0);
        let progress = |phase, total| {
            emit_update_install_progress(
                app,
                &target.version,
                &target.build,
                phase,
                received.load(Ordering::Relaxed),
                total,
            )
        };
        progress("downloading", None);
        // Tauri reports EOF immediately before checking the signed payload;
        // only a successful return proves that verification actually passed.
        let bytes = update
            .download(
                |chunk, total| {
                    received.fetch_add(chunk as u64, Ordering::Relaxed);
                    progress("downloading", total.filter(|n| *n > 0));
                },
                || progress("verifying", None),
            )
            .await
            .map_err(|error| app_error("download and verify exact update package", error))?;
        Ok((update, Arc::<[u8]>::from(bytes)))
    };
    let cancelled = || AppError::Other("更新下载已取消".into());
    let result = tokio::select! {
        biased;
        _ = receiver => return Err(cancelled()),
        result = transfer => result,
    };
    let mut slot = state.update_download.lock().await;
    if slot
        .transfer
        .as_ref()
        .is_none_or(|(_, id, _)| *id != request)
    {
        return Err(cancelled());
    }
    slot.transfer = None;
    if let Ok((update, bytes)) = &result {
        slot.package = Some(PreparedPackage {
            target: target.clone(),
            signature: update.signature.clone(),
            bytes: bytes.clone(),
        });
    }
    result
}

#[tauri::command]
pub async fn prepare_update_install(
    target_version: String,
    target_build: String,
    app: AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<(), AppError> {
    validate_update_identity(&target_version, &target_build)?;
    let target = ClaimedUpdateTarget {
        version: target_version,
        build: target_build,
    };
    verified_package(&app, state.inner(), &target)
        .await
        .map(|_| ())
}

#[tauri::command]
pub async fn cancel_update_download(
    target_version: String,
    target_build: String,
    state: tauri::State<'_, AppState>,
) -> Result<(), AppError> {
    validate_update_identity(&target_version, &target_build)?;
    let target = ClaimedUpdateTarget {
        version: target_version,
        build: target_build,
    };
    state.update_download.lock().await.cancel(&target);
    *state.update_consent.lock().await = Default::default();
    Ok(())
}

fn app_error(context: &str, error: impl std::fmt::Display) -> AppError {
    AppError::Other(format!("{context}: {error}"))
}

fn exact_update_claim(
    permit: &codefactory_agent_loop::tool::MutationPermit,
) -> Result<UpdateClaimPermit, AppError> {
    let binding_id = permit.binding_id.clone().ok_or_else(|| {
        AppError::Other("update recovery permit is missing its exact binding".into())
    })?;
    let resource_generation = permit.resource_generation.ok_or_else(|| {
        AppError::Other("update recovery permit is missing its resource generation".into())
    })?;
    if permit.claim_epoch <= 0 {
        return Err(AppError::Other(
            "update recovery permit claim epoch must be positive".into(),
        ));
    }
    Ok(UpdateClaimPermit {
        objective_id: permit.objective_id.clone(),
        remediation_id: permit.remediation_id.clone(),
        owner: permit.owner.clone(),
        claim_epoch: permit.claim_epoch,
        binding_id,
        resource_generation,
    })
}

async fn load_claimed_update_target(
    pool: &SqlitePool,
    objective: &ObjectiveSnapshot,
    permit: &codefactory_agent_loop::tool::MutationPermit,
) -> Result<ClaimedUpdateTarget, AppError> {
    if objective.id != permit.objective_id
        || objective.domain != RecoveryDomain::Update
        || objective.status != ObjectiveStatus::WaitingSystem
    {
        return Err(AppError::Other(
            "update recovery objective and mutation permit do not match".into(),
        ));
    }
    let binding_id = permit.binding_id.as_deref().ok_or_else(|| {
        AppError::Other("update recovery permit is missing its exact binding".into())
    })?;
    let generation = permit.resource_generation.ok_or_else(|| {
        AppError::Other("update recovery permit is missing its resource generation".into())
    })?;
    let row = sqlx::query(
        "SELECT resource_id, resource_generation
         FROM objective_bindings
         WHERE id=? AND objective_id=? AND domain='update'
           AND resource_kind=? AND resource_generation=?",
    )
    .bind(binding_id)
    .bind(&objective.id)
    .bind(UPDATE_TARGET_RESOURCE_KIND)
    .bind(generation)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| {
        AppError::Other("update recovery binding is stale or points to another target".into())
    })?;
    let resource_id: String = row.try_get("resource_id")?;
    let persisted_generation: i64 = row.try_get("resource_generation")?;
    if persisted_generation != generation
        || objective.resume_cursor.as_deref() != Some(resource_id.as_str())
    {
        return Err(AppError::Other(
            "update recovery cursor no longer matches the claimed target".into(),
        ));
    }
    let (version, build) = parse_update_target_resource_id(&resource_id)
        .ok_or_else(|| AppError::Other("update recovery target identity is malformed".into()))?;
    validate_update_identity(&version, &build)?;
    Ok(ClaimedUpdateTarget { version, build })
}

fn manifest_build_identity(raw_json: &serde_json::Value) -> Result<String, AppError> {
    let build = raw_json
        .get("build_git_sha")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            AppError::Other(
                "update manifest has no exact build_git_sha; install remains fenced".into(),
            )
        })?
        .to_string();
    validate_update_identity("manifest-version-placeholder", &build)?;
    Ok(build)
}

async fn settle_applied_update(
    pool: &SqlitePool,
    objective: &ObjectiveSnapshot,
    permit: &codefactory_agent_loop::tool::MutationPermit,
    receipt: &UpdateInstallReceiptView,
) -> Result<(), AppError> {
    if receipt.objective_id.as_deref() != Some(objective.id.as_str()) {
        return Err(AppError::Other(
            "applied update receipt belongs to another Objective".into(),
        ));
    }
    let exact_receipt: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM update_install_receipts
         WHERE id=? AND objective_id=? AND target_version=? AND target_build=?
           AND status='applied'",
    )
    .bind(&receipt.id)
    .bind(&objective.id)
    .bind(&receipt.target_version)
    .bind(&receipt.target_build)
    .fetch_one(pool)
    .await?;
    if exact_receipt != 1 || receipt.state != UpdateInstallState::Applied {
        return Err(AppError::Other(
            "update completion lacks one exact applied receipt".into(),
        ));
    }
    let now = chrono::Utc::now().timestamp_millis();
    let material = format!(
        "{}\0{}\0{}\0{}",
        objective.id, receipt.id, receipt.target_version, receipt.target_build
    );
    let evidence = ObjectiveEvidence {
        id: Uuid::new_v4().to_string(),
        kind: EvidenceKind::CurrentStateAcceptance,
        scope: objective.id.clone(),
        digest: format!("sha256:{:x}", Sha256::digest(material.as_bytes())),
        evidence_ref: format!("update-install-receipt:{}", receipt.id),
        observed_at: now,
        reached_acceptance: objective.requested_acceptance.clone(),
    };
    let decision = CompletionArbiter::decide(objective, &[evidence])
        .map_err(|error| app_error("arbitrate applied update", error))?;
    ObjectiveStore::new(pool.clone())
        .apply_claimed_decision(objective.revision, decision, permit)
        .await
        .map_err(|error| app_error("settle applied update Objective", error))?;
    Ok(())
}

fn deferred_admission_error(state: UpdateInstallState) -> AppError {
    AppError::Other(format!(
        "update install remains {:?}; no updater mutation is authorized",
        state
    ))
}

/// Execute one Update remediation. This is called only after the generic
/// supervisor has observed the typed Update binding and verified the permit is
/// current. The adapter repeats that exact check immediately before install.
pub(crate) async fn resume_update_objective(
    app: AppHandle,
    objective: ObjectiveSnapshot,
    permit: codefactory_agent_loop::tool::MutationPermit,
) -> Result<(), AppError> {
    let state = app
        .try_state::<AppState>()
        .ok_or_else(|| AppError::Other("application state is not ready".into()))?;
    let schedulers = app
        .try_state::<SchedulerHandles>()
        .ok_or_else(|| AppError::Other("task scheduler handles are not ready".into()))?;
    let terminals = app
        .try_state::<TerminalState>()
        .ok_or_else(|| AppError::Other("terminal state is not ready".into()))?;
    let pool = state.db.read().await.clone();
    let target = load_claimed_update_target(&pool, &objective, &permit).await?;
    let exact_claim = exact_update_claim(&permit)?;
    let (current_version, current_build) = current_app_identity(&app)?;

    // A restarted app that already matches the exact target needs no manifest
    // or installer I/O; the receipt/current-state evidence settles the same
    // opaque Objective. This path deliberately does not require restart-idle
    // admission: it performs no process mutation and must not be held open by
    // unrelated live work.
    if current_version == target.version && current_build == target.build {
        let admission = admit_update_install(
            &pool,
            Some(&exact_claim),
            &target.version,
            &target.build,
            &current_version,
            &current_build,
            chrono::Utc::now().timestamp_millis(),
        )
        .await?;
        return match admission {
            UpdateInstallAdmission::Applied(receipt) => {
                settle_applied_update(&pool, &objective, &permit, &receipt).await
            }
            other => Err(deferred_admission_error(other.state())),
        };
    }

    let store = ObjectiveStore::new(pool.clone());
    if objective.failure_code.as_deref() == Some(UPDATE_SAFE_POINT_PENDING) {
        let safety = observe_update_restart_safety_inner(
            &target.version,
            &target.build,
            &exact_claim,
            state.inner(),
            schedulers.inner(),
            terminals.inner(),
        )
        .await?;
        if !safety.safe_to_restart {
            store
                .defer_claimed_remediation(
                    &objective.id,
                    &permit.remediation_id,
                    &permit.owner,
                    permit.claim_epoch,
                    SAFE_POINT_REOBSERVE_MS,
                )
                .await
                .map_err(|error| app_error("defer Update safe-point observation", error))?;
            return Ok(());
        }
        let decision = DecisionRouter::route(
            &objective,
            RouteSignal::CapabilityRestored {
                domain: RecoveryDomain::Update,
                reason: "update_safe_point_reached".into(),
                next_observation_at: chrono::Utc::now().timestamp_millis(),
                resume_cursor: objective.resume_cursor.clone(),
            },
        )
        .map_err(|error| app_error("route Update safe-point observation", error))?;
        store
            .apply_claimed_decision(objective.revision, decision, &permit)
            .await
            .map_err(|error| app_error("settle Update safe-point observation", error))?;
        return Ok(());
    }

    // Even a recovered Objective without a warm cache must verify the package
    // before acquiring the restart fence or writing an install receipt.
    let failed =
        || emit_update_install_progress(&app, &target.version, &target.build, "failed", 0, None);
    let (update, bytes) = verified_package(&app, state.inner(), &target)
        .await
        .inspect_err(|_| failed())?;
    let safety = reserve_update_install_inner(
        target.version.clone(),
        target.build.clone(),
        Some(exact_claim),
        false,
        &app,
        state.inner(),
        schedulers.inner(),
        terminals.inner(),
    )
    .await
    .inspect_err(|_| failed())?;
    if !safety.safe_to_restart && safety.update_install_state.is_none() {
        let failure_signature = format!(
            "sha256:{:x}",
            Sha256::digest(
                format!("{}\0{}\0restart-safe-point", target.version, target.build).as_bytes()
            )
        );
        let decision = DecisionRouter::route(
            &objective,
            RouteSignal::TechnicalFailure {
                domain: RecoveryDomain::Update,
                failure_code: UPDATE_SAFE_POINT_PENDING.into(),
                failure_signature,
                next_observation_at: chrono::Utc::now().timestamp_millis()
                    + SAFE_POINT_REOBSERVE_MS,
                resume_cursor: objective.resume_cursor.clone(),
            },
        )
        .map_err(|error| app_error("route Update safe-point wait", error))?;
        store
            .apply_claimed_decision(objective.revision, decision, &permit)
            .await
            .map_err(|error| app_error("persist Update safe-point wait", error))?;
        return Ok(());
    }
    let receipt_id = safety.update_receipt_id.ok_or_else(|| {
        release_update_install_reservation_inner(state.inner());
        AppError::Other("update admission produced no durable receipt".into())
    })?;
    let receipt = UpdateInstallReceiptView {
        id: receipt_id,
        objective_id: safety.update_objective_id,
        target_version: target.version.clone(),
        target_build: target.build.clone(),
        state: safety.update_install_state.ok_or_else(|| {
            release_update_install_reservation_inner(state.inner());
            AppError::Other("update admission produced no typed state".into())
        })?,
        recovery_replay_count: 0,
        observed_at: chrono::Utc::now().timestamp_millis(),
    };

    match receipt.state {
        UpdateInstallState::Applied => {
            release_update_install_reservation_inner(state.inner());
            settle_applied_update(&pool, &objective, &permit, &receipt).await
        }
        UpdateInstallState::InstallPermitted => {
            let install = async {
                let claim_is_current = store
                    .claim_is_current(&permit)
                    .await
                    .map_err(|error| app_error("recheck update mutation permit", error))?;
                if !claim_is_current
                    || !state.update_restart_reserved.load(Ordering::SeqCst)
                    || crate::commands::update_safety::desktop_locked()
                {
                    return Err(AppError::Other(
                        "update admission changed before install; no mutation attempted".into(),
                    ));
                }
                emit_update_install_progress(
                    &app,
                    &target.version,
                    &target.build,
                    "installing",
                    bytes.len() as u64,
                    None,
                );
                update
                    .install(bytes.as_ref())
                    .map_err(|error| app_error("install exact update package", error))
            }
            .await;
            if let Err(error) = install {
                // Keep the receipt fail-closed even on storage errors, but do
                // not strand all new user work behind a failed installation.
                let observation = mark_update_install_unknown(&pool, &receipt.id).await;
                release_update_install_reservation_inner(state.inner());
                failed();
                observation?;
                return Err(error);
            }
            app.restart()
        }
        UpdateInstallState::DefinitelyNotApplied
        | UpdateInstallState::StillUnknown
        | UpdateInstallState::Conflict
        | UpdateInstallState::Queued => {
            failed();
            Err(deferred_admission_error(receipt.state))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::objective::{ObjectiveKind, ObjectiveStatus};
    use crate::commands::update_safety::{ensure_update_objective, UpdateInstallAdmission};
    use sqlx::sqlite::SqlitePoolOptions;

    const OLD_VERSION: &str = "1.79.0";
    const OLD_BUILD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const TARGET_VERSION: &str = "1.80.0";
    const TARGET_BUILD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[tokio::test]
    async fn cf038_cancellation_releases_only_the_matching_download() {
        let target = ClaimedUpdateTarget {
            version: TARGET_VERSION.into(),
            build: TARGET_BUILD.into(),
        };
        let other = ClaimedUpdateTarget {
            build: OLD_BUILD.into(),
            ..target.clone()
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut slot = DownloadSlot {
            transfer: Some((target.clone(), Uuid::new_v4(), tx)),
            package: Some(PreparedPackage {
                target: target.clone(),
                signature: "signed-A".into(),
                bytes: vec![42].into(),
            }),
        };
        slot.cancel(&other);
        assert!(slot.transfer.is_some() && slot.verified_for(TARGET_VERSION, TARGET_BUILD));
        slot.cancel(&target);
        assert!(slot.transfer.is_none() && !slot.verified_for(TARGET_VERSION, TARGET_BUILD));
        assert!(rx.await.is_err());
    }

    #[test]
    fn cf038_prepared_package_cannot_cross_targets_or_signatures() {
        let target = ClaimedUpdateTarget {
            version: TARGET_VERSION.into(),
            build: TARGET_BUILD.into(),
        };
        let prepared = PreparedPackage {
            target: target.clone(),
            signature: "signed-A".into(),
            bytes: vec![1, 2].into(),
        };
        assert!(prepared.matches(&target, "signed-A"));
        assert!(!prepared.matches(&target, "signed-B"));
        let other = ClaimedUpdateTarget {
            build: OLD_BUILD.into(),
            ..target
        };
        assert!(!prepared.matches(&other, "signed-A"));
    }

    async fn claimed_update(
        owner: &str,
    ) -> (
        SqlitePool,
        ObjectiveSnapshot,
        codefactory_agent_loop::tool::MutationPermit,
    ) {
        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        ensure_update_objective(&pool, TARGET_VERSION, TARGET_BUILD)
            .await
            .unwrap();
        let store = ObjectiveStore::new(pool.clone());
        let claim = store
            .claim_due_remediations(owner, 1, 60_000)
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(claim.objective.kind, ObjectiveKind::LocalMutation);
        assert_eq!(claim.objective.status, ObjectiveStatus::WaitingSystem);
        let permit = codefactory_agent_loop::tool::MutationPermit {
            objective_id: claim.objective.id.clone(),
            remediation_id: claim.remediation_id,
            owner: owner.into(),
            claim_epoch: claim.claim_epoch,
            binding_id: claim.binding_id,
            resource_generation: claim.resource_generation,
        };
        (pool, claim.objective, permit)
    }

    #[tokio::test]
    async fn exact_binding_loader_fences_other_target_generation_and_objective() {
        let (pool, objective, permit) = claimed_update("update-loader").await;
        let loaded = load_claimed_update_target(&pool, &objective, &permit)
            .await
            .unwrap();
        assert_eq!(loaded.version, TARGET_VERSION);
        assert_eq!(loaded.build, TARGET_BUILD);

        let mut stale_generation = permit.clone();
        stale_generation.resource_generation = Some(2);
        assert!(
            load_claimed_update_target(&pool, &objective, &stale_generation)
                .await
                .is_err()
        );

        let mut other_objective = permit.clone();
        other_objective.objective_id = "another-objective".into();
        assert!(
            load_claimed_update_target(&pool, &objective, &other_objective)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn exact_installed_identity_settles_the_same_opaque_objective() {
        let (pool, objective, permit) = claimed_update("update-settle").await;
        let claim = exact_update_claim(&permit).unwrap();
        let admission = admit_update_install(
            &pool,
            Some(&claim),
            TARGET_VERSION,
            TARGET_BUILD,
            TARGET_VERSION,
            TARGET_BUILD,
            chrono::Utc::now().timestamp_millis(),
        )
        .await
        .unwrap();
        let receipt = match admission {
            UpdateInstallAdmission::Applied(receipt) => receipt,
            other => panic!("expected applied receipt, got {:?}", other.state()),
        };
        settle_applied_update(&pool, &objective, &permit, &receipt)
            .await
            .unwrap();

        let settled = ObjectiveStore::new(pool.clone())
            .get(&objective.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(settled.id, objective.id);
        assert_eq!(settled.status, ObjectiveStatus::Completed);
        let evidence_objective: String = sqlx::query_scalar(
            "SELECT objective_id FROM objective_evidence
             WHERE evidence_ref=?",
        )
        .bind(format!("update-install-receipt:{}", receipt.id))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(evidence_objective, objective.id);
    }

    #[test]
    fn manifest_identity_requires_a_full_exact_build() {
        assert_eq!(
            manifest_build_identity(&serde_json::json!({ "build_git_sha": TARGET_BUILD })).unwrap(),
            TARGET_BUILD
        );
        assert!(
            manifest_build_identity(&serde_json::json!({ "build_git_sha": "bbbbbbb" })).is_err()
        );
        assert!(manifest_build_identity(&serde_json::json!({})).is_err());
        validate_update_identity(OLD_VERSION, OLD_BUILD).unwrap();
    }
}
