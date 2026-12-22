// SPDX-License-Identifier: Apache-2.0
//! Fail-closed restart admission for in-app updates.
//!
//! Downloading an updater payload is harmless, but installing it replaces the
//! running bundle and `relaunch()` terminates every in-process agent future.
//! A single backend snapshot keeps all update entry points on the same rule:
//! no install or relaunch while CodeFactory owns live work.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::Row;
use std::sync::atomic::Ordering;
use tauri::{AppHandle, State};

use crate::commands::tasks::SchedulerHandles;
use crate::commands::terminal::TerminalState;
use crate::errors::AppError;
use crate::AppState;

const UPDATE_RECEIPT_STATES: &str = "'install_started','unknown','applied'";
const UPDATE_TARGET_RESOURCE_KIND: &str = "app_update_target";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateInstallState {
    Queued,
    InstallPermitted,
    DefinitelyNotApplied,
    StillUnknown,
    Conflict,
    Applied,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpdateInstallReceiptView {
    pub id: String,
    pub objective_id: Option<String>,
    pub target_version: String,
    pub target_build: String,
    pub state: UpdateInstallState,
    pub recovery_replay_count: i64,
    pub observed_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UpdateInstallAdmission {
    InstallPermitted(UpdateInstallReceiptView),
    DefinitelyNotApplied(UpdateInstallReceiptView),
    StillUnknown(UpdateInstallReceiptView),
    Conflict(UpdateInstallReceiptView),
    Applied(UpdateInstallReceiptView),
}

impl UpdateInstallAdmission {
    pub(crate) fn view(&self) -> &UpdateInstallReceiptView {
        match self {
            Self::InstallPermitted(view)
            | Self::DefinitelyNotApplied(view)
            | Self::StillUnknown(view)
            | Self::Conflict(view)
            | Self::Applied(view) => view,
        }
    }

    pub(crate) const fn state(&self) -> UpdateInstallState {
        match self {
            Self::InstallPermitted(_) => UpdateInstallState::InstallPermitted,
            Self::DefinitelyNotApplied(_) => UpdateInstallState::DefinitelyNotApplied,
            Self::StillUnknown(_) => UpdateInstallState::StillUnknown,
            Self::Conflict(_) => UpdateInstallState::Conflict,
            Self::Applied(_) => UpdateInstallState::Applied,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateClaimPermit {
    pub objective_id: String,
    pub remediation_id: String,
    pub owner: String,
    pub claim_epoch: i64,
    pub binding_id: String,
    pub resource_generation: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ObjectiveBlockers {
    count: i64,
    owners: Vec<String>,
    exempt_objective_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct UpdateSafetyStatus {
    pub safe_to_restart: bool,
    pub restart_reserved: bool,
    pub active_chat_turns: usize,
    pub active_task_schedulers: usize,
    pub active_delivery_leases: i64,
    pub active_objective_leases: i64,
    pub objective_blocker_owners: Vec<String>,
    pub pending_permissions: usize,
    pub managed_browser_sessions: usize,
    pub terminal_sessions: usize,
    pub update_objective_id: Option<String>,
    pub update_install_state: Option<UpdateInstallState>,
    pub update_receipt_id: Option<String>,
    pub target_version: Option<String>,
    pub target_build: Option<String>,
    pub forced: bool,
    pub locked: bool,
    pub force_token: Option<String>,
    pub active_sessions: Vec<UpdateSession>,
}

impl UpdateSafetyStatus {
    fn evaluate(mut self) -> Self {
        self.safe_to_restart = self.update_install_state.is_none()
            && !self.locked
            && !self.restart_reserved
            && self.active_chat_turns == 0
            && self.active_task_schedulers == 0
            && self.active_delivery_leases == 0
            && self.active_objective_leases == 0
            && self.pending_permissions == 0
            && self.managed_browser_sessions == 0
            && self.terminal_sessions == 0;
        self
    }
}

/// Consent authorizes a cooperative stop of exactly these executors, never a
/// restart over live work. Pinning each flag also prevents address reuse if a
/// session is replaced between the preview and the click.
type StopFlag = std::sync::Arc<std::sync::atomic::AtomicBool>;

struct OfferedStop {
    token: String,
    version: String,
    build: String,
    flags: Vec<StopFlag>,
    issued: std::time::Instant,
}

impl OfferedStop {
    fn matches(&self, version: &str, build: &str, flags: &[StopFlag]) -> bool {
        self.version == version
            && self.build == build
            && self.issued.elapsed() < std::time::Duration::from_secs(120)
            && self.flags.len() == flags.len()
            && self
                .flags
                .iter()
                .zip(flags)
                .all(|(a, b)| std::sync::Arc::ptr_eq(a, b))
    }
}

#[derive(Default)]
pub(crate) struct ForceConsent(Option<OfferedStop>);

impl ForceConsent {
    fn offer(&mut self, version: &str, build: &str, flags: Vec<StopFlag>) -> String {
        if let Some(previous) = &self.0 {
            if previous.matches(version, build, &flags) {
                return previous.token.clone();
            }
        }
        let token = uuid::Uuid::new_v4().to_string();
        self.0 = Some(OfferedStop {
            token: token.clone(),
            version: version.into(),
            build: build.into(),
            flags,
            issued: std::time::Instant::now(),
        });
        token
    }

    fn accept(&mut self, token: &str, version: &str, build: &str, flags: &[StopFlag]) -> bool {
        self.0.take().is_some_and(|offer| {
            !flags.is_empty() && offer.token == token && offer.matches(version, build, flags)
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpdateSession {
    pub id: String,
    pub title: String,
}

fn interruptible_work(
    chats: &std::collections::HashMap<String, std::sync::Arc<crate::ChatRunControl>>,
    schedulers: &std::collections::HashMap<String, crate::commands::tasks::SchedulerHandle>,
) -> (Vec<String>, Vec<StopFlag>) {
    let mut work: Vec<_> = chats
        .iter()
        .map(|(session, run)| (session.clone(), "chat", run.cancel.clone()))
        .chain(
            schedulers
                .iter()
                .map(|(session, run)| (session.clone(), "task", run.cancel.clone())),
        )
        .filter(|(_, _, stop)| !stop.load(Ordering::SeqCst))
        .collect();
    work.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
    let (mut sessions, flags): (Vec<_>, Vec<_>) = work
        .into_iter()
        .map(|(session, _, flag)| (session, flag))
        .unzip();
    sessions.dedup();
    (sessions, flags)
}

// Observe the interactive desktop without requesting input, showing a dialog,
// or switching desktops. Unknown availability on supported OSes blocks restart.
#[cfg(target_os = "macos")]
pub(crate) fn desktop_locked() -> bool {
    use std::ffi::{c_char, c_void};
    type Ref = *const c_void;
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGSessionCopyCurrentDictionary() -> Ref;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFStringCreateWithCString(allocator: Ref, text: *const c_char, encoding: u32) -> Ref;
        fn CFDictionaryGetValue(dictionary: Ref, key: Ref) -> Ref;
        fn CFRelease(object: Ref);
        static kCFBooleanTrue: Ref;
    }
    // SAFETY: Copy/Create return owned objects, released once below.
    // CFDictionaryGetValue returns a borrowed CFBoolean singleton.
    unsafe {
        let session = CGSessionCopyCurrentDictionary();
        if session.is_null() {
            return true;
        }
        let read = |name: &std::ffi::CStr| {
            let key = CFStringCreateWithCString(std::ptr::null(), name.as_ptr(), 0x08000100);
            if key.is_null() {
                return None;
            }
            let value = CFDictionaryGetValue(session, key);
            CFRelease(key);
            Some(value == kCFBooleanTrue)
        };
        let locked = read(c"CGSSessionScreenIsLocked").unwrap_or(true)
            || !read(c"kCGSSessionOnConsoleKey").unwrap_or(false);
        CFRelease(session);
        locked
    }
}

#[cfg(windows)]
pub(crate) fn desktop_locked() -> bool {
    use std::ffi::c_void;
    #[link(name = "user32")]
    extern "system" {
        fn OpenInputDesktop(flags: u32, inherit: i32, access: u32) -> *mut c_void;
        fn GetUserObjectInformationW(
            handle: *mut c_void,
            index: i32,
            value: *mut c_void,
            length: u32,
            needed: *mut u32,
        ) -> i32;
        fn CloseDesktop(handle: *mut c_void) -> i32;
    }
    // SAFETY: read-only DESKTOP_READOBJECTS and UOI_NAME, bounded stack
    // buffer, and the handle is closed exactly once on all successful opens.
    unsafe {
        let desktop = OpenInputDesktop(0, 0, 1);
        if desktop.is_null() {
            return true;
        }
        let mut name = [0u16; 128];
        let mut needed = 0;
        let result = GetUserObjectInformationW(
            desktop,
            2,
            name.as_mut_ptr().cast(),
            std::mem::size_of_val(&name) as u32,
            &mut needed,
        );
        CloseDesktop(desktop);
        let end = name.iter().position(|n| *n == 0).unwrap_or(name.len());
        result == 0 || !String::from_utf16_lossy(&name[..end]).eq_ignore_ascii_case("Default")
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
pub(crate) fn desktop_locked() -> bool {
    false
}

#[cfg(test)]
async fn count_nonterminal_objectives(pool: &sqlx::SqlitePool) -> Result<i64, sqlx::Error> {
    // Kept in step with ObjectiveStatus::is_terminal by construction: waiting
    // states are durable resumable work, not completion, and must survive a
    // restart — while a `failed` terminal is finished and must not.
    let sql = format!(
        "SELECT COUNT(*) FROM objectives
         WHERE status NOT IN ({})",
        crate::agent::objective::ObjectiveStatus::TERMINAL_SQL
    );
    sqlx::query_scalar(&sql).fetch_one(pool).await
}

fn objective_owner(row: &sqlx::sqlite::SqliteRow) -> Result<String, sqlx::Error> {
    let status: String = row.try_get("status")?;
    let domain: String = row.try_get("domain")?;
    let recovery_owner: Option<String> = row.try_get("recovery_owner")?;
    Ok(recovery_owner
        .filter(|owner| !owner.trim().is_empty())
        .unwrap_or_else(|| match status.as_str() {
            "waiting_core_input" => format!("core-input:{domain}"),
            "waiting_authorization" => format!("authorization:{domain}"),
            "waiting_business_decision" => format!("business-decision:{domain}"),
            "legacy_orphan" => "legacy-orphan:system".into(),
            _ => format!("objective-supervisor:{domain}"),
        }))
}

const CURRENT_UPDATE_CLAIM_SQL: &str = "SELECT COUNT(*)
     FROM objectives objective
     JOIN objective_remediations remediation
       ON remediation.id=objective.remediation_id
      AND remediation.objective_id=objective.id
     JOIN objective_bindings binding
       ON binding.id=remediation.binding_id
      AND binding.objective_id=objective.id
     WHERE objective.id=? AND objective.domain='update'
       AND objective.status='waiting_system'
       AND objective.remediation_id=? AND objective.lease_owner=?
       AND objective.lease_expires_at>?
       AND remediation.domain='update'
       AND remediation.status='claimed' AND remediation.lease_owner=?
       AND remediation.lease_expires_at>? AND remediation.attempt_index=?
       AND binding.id=? AND binding.domain='update'
       AND binding.resource_kind=? AND binding.resource_id=?
       AND binding.resource_generation=?";

pub(crate) fn update_target_resource_id(target_version: &str, target_build: &str) -> String {
    format!(
        "v{}:{}b{}:{}",
        target_version.len(),
        target_version,
        target_build.len(),
        target_build
    )
}

pub(crate) fn parse_update_target_resource_id(resource_id: &str) -> Option<(String, String)> {
    let remainder = resource_id.strip_prefix('v')?;
    let version_len_end = remainder.find(':')?;
    let version_len = remainder[..version_len_end].parse::<usize>().ok()?;
    let version_start = version_len_end + 1;
    let version_end = version_start.checked_add(version_len)?;
    let version = remainder.get(version_start..version_end)?.to_string();
    let build_remainder = remainder.get(version_end..)?.strip_prefix('b')?;
    let build_len_end = build_remainder.find(':')?;
    let build_len = build_remainder[..build_len_end].parse::<usize>().ok()?;
    let build_start = build_len_end + 1;
    let build_end = build_start.checked_add(build_len)?;
    if build_end != build_remainder.len() {
        return None;
    }
    let build = build_remainder.get(build_start..build_end)?.to_string();
    Some((version, build))
}

pub(crate) fn validate_update_identity(
    target_version: &str,
    target_build: &str,
) -> Result<(), AppError> {
    if target_version.trim().is_empty() {
        return Err(AppError::Other("update target version is required".into()));
    }
    let build = target_build.trim();
    if build.len() != 40
        || !build
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(AppError::Other(
            "update target build_git_sha must be an exact lowercase 40-character commit SHA".into(),
        ));
    }
    Ok(())
}

async fn update_claim_matches_target(
    pool: &sqlx::SqlitePool,
    now: i64,
    claim: &UpdateClaimPermit,
    target_version: &str,
    target_build: &str,
) -> Result<bool, sqlx::Error> {
    let count: i64 = sqlx::query_scalar(CURRENT_UPDATE_CLAIM_SQL)
        .bind(&claim.objective_id)
        .bind(&claim.remediation_id)
        .bind(&claim.owner)
        .bind(now)
        .bind(&claim.owner)
        .bind(now)
        .bind(claim.claim_epoch)
        .bind(&claim.binding_id)
        .bind(UPDATE_TARGET_RESOURCE_KIND)
        .bind(update_target_resource_id(target_version, target_build))
        .bind(claim.resource_generation)
        .fetch_one(pool)
        .await?;
    Ok(count == 1)
}

async fn update_claim_matches_target_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    now: i64,
    claim: &UpdateClaimPermit,
    target_version: &str,
    target_build: &str,
) -> Result<bool, sqlx::Error> {
    let count: i64 = sqlx::query_scalar(CURRENT_UPDATE_CLAIM_SQL)
        .bind(&claim.objective_id)
        .bind(&claim.remediation_id)
        .bind(&claim.owner)
        .bind(now)
        .bind(&claim.owner)
        .bind(now)
        .bind(claim.claim_epoch)
        .bind(&claim.binding_id)
        .bind(UPDATE_TARGET_RESOURCE_KIND)
        .bind(update_target_resource_id(target_version, target_build))
        .bind(claim.resource_generation)
        .fetch_one(&mut **tx)
        .await?;
    Ok(count == 1)
}

/// Count only currently leased Objective work except a caller-held,
/// target-bound Update mutation permit. Durable user waits and unleased
/// recovery state survive restart, but they do not represent executing work.
/// Merely finding a unique Update claim in SQLite is never enough to infer
/// that it owns this updater request.
/// M238: the renderer's queued update Objective is the update itself. Once the
/// supervisor claims it, its lease must not read as local work blocking the update.
async fn load_queued_update_blockers(
    pool: &sqlx::SqlitePool,
    now: i64,
    queued_objective_id: &str,
) -> Result<ObjectiveBlockers, sqlx::Error> {
    load_blockers_except(pool, now, Some(queued_objective_id)).await
}

async fn load_objective_blockers(
    pool: &sqlx::SqlitePool,
    now: i64,
    exact_update_claim: Option<&UpdateClaimPermit>,
    target_version: &str,
    target_build: &str,
) -> Result<ObjectiveBlockers, sqlx::Error> {
    let exempt_objective_id = if let Some(claim) = exact_update_claim {
        update_claim_matches_target(pool, now, claim, target_version, target_build)
            .await?
            .then_some(claim.objective_id.as_str())
    } else {
        None
    };
    load_blockers_except(pool, now, exempt_objective_id).await
}

async fn load_blockers_except(
    pool: &sqlx::SqlitePool,
    now: i64,
    exempt_objective_id: Option<&str>,
) -> Result<ObjectiveBlockers, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, status, domain, recovery_owner
         FROM objectives
         WHERE status IN ('active','waiting_system')
           AND lease_owner IS NOT NULL
           AND lease_expires_at>?
           AND (? IS NULL OR id<>?)
         ORDER BY id",
    )
    .bind(now)
    .bind(exempt_objective_id)
    .bind(exempt_objective_id)
    .fetch_all(pool)
    .await?;
    let mut owners = rows
        .iter()
        .map(objective_owner)
        .collect::<Result<Vec<_>, _>>()?;
    owners.sort();
    owners.dedup();
    Ok(ObjectiveBlockers {
        count: rows.len() as i64,
        owners,
        exempt_objective_id: exempt_objective_id.map(str::to_string),
    })
}

async fn ensure_update_receipt_schema(pool: &sqlx::SqlitePool) -> Result<(), sqlx::Error> {
    let ddl = format!(
        "CREATE TABLE IF NOT EXISTS update_install_receipts (
            id TEXT PRIMARY KEY,
            objective_id TEXT,
            target_version TEXT NOT NULL,
            target_build TEXT NOT NULL,
            pre_install_version TEXT,
            pre_install_build TEXT,
            recovery_replay_count INTEGER NOT NULL DEFAULT 0,
            status TEXT NOT NULL CHECK(status IN ({UPDATE_RECEIPT_STATES})),
            created_at INTEGER NOT NULL,
            observed_at INTEGER NOT NULL,
            UNIQUE(target_version, target_build)
        )"
    );
    sqlx::query(&ddl).execute(pool).await?;
    for (column, declaration) in [
        ("pre_install_version", "TEXT"),
        ("pre_install_build", "TEXT"),
        ("recovery_replay_count", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        let exists = sqlx::query("PRAGMA table_info(update_install_receipts)")
            .fetch_all(pool)
            .await?
            .iter()
            .any(|row| {
                row.try_get::<String, _>("name")
                    .is_ok_and(|name| name == column)
            });
        if !exists {
            sqlx::query(&format!(
                "ALTER TABLE update_install_receipts ADD COLUMN {column} {declaration}"
            ))
            .execute(pool)
            .await?;
        }
    }
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_update_install_receipts_status
         ON update_install_receipts(status, observed_at)",
    )
    .execute(pool)
    .await?;
    // One process-independent unresolved slot fences every target. A second
    // target must observe/reconcile the first attempt before it can install.
    sqlx::query(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_update_install_receipts_one_unresolved
         ON update_install_receipts ((1))
         WHERE status IN ('install_started', 'unknown')",
    )
    .execute(pool)
    .await?;
    // M239: an attempt that ended without installing leaves the unresolved slot
    // but stays on record, so a retry never rewrites what happened.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS update_install_receipts_retired (
            id TEXT PRIMARY KEY,
            objective_id TEXT,
            target_version TEXT NOT NULL,
            target_build TEXT NOT NULL,
            pre_install_version TEXT,
            pre_install_build TEXT,
            recovery_replay_count INTEGER NOT NULL,
            status TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            observed_at INTEGER NOT NULL,
            retired_reason TEXT NOT NULL,
            retired_at INTEGER NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    Ok(())
}

async fn retire_receipt(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    receipt_id: &str,
    reason: &str,
    now: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO update_install_receipts_retired
         SELECT id, objective_id, target_version, target_build, pre_install_version,
                pre_install_build, recovery_replay_count, status, created_at, observed_at, ?, ?
         FROM update_install_receipts WHERE id=?",
    )
    .bind(reason)
    .bind(now)
    .bind(receipt_id)
    .execute(&mut **tx)
    .await?;
    sqlx::query("DELETE FROM update_install_receipts WHERE id=?")
        .bind(receipt_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// M239: the user asked to try again. Only an attempt known to have ended
/// (`unknown`) is released; `install_started` may still be running.
pub(crate) async fn retire_failed_update_attempt(
    pool: &sqlx::SqlitePool,
    version: &str,
    build: &str,
    current_version: &str,
    current_build: &str,
    now: i64,
) -> Result<bool, sqlx::Error> {
    ensure_update_receipt_schema(pool).await?;
    let mut tx = pool.begin().await?;
    let id = sqlx::query_scalar::<_, String>(
        "SELECT id FROM update_install_receipts WHERE status='unknown'
         AND target_version=? AND target_build=?
         AND pre_install_version=? AND pre_install_build=? LIMIT 1",
    )
    .bind(version)
    .bind(build)
    .bind(current_version)
    .bind(current_build)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(id) = &id {
        retire_receipt(&mut tx, id, "user_retry", now).await?;
    }
    tx.commit().await?;
    Ok(id.is_some())
}

fn update_receipt_view(
    row: &sqlx::sqlite::SqliteRow,
    state: UpdateInstallState,
) -> Result<UpdateInstallReceiptView, sqlx::Error> {
    Ok(UpdateInstallReceiptView {
        id: row.try_get("id")?,
        objective_id: row.try_get("objective_id")?,
        target_version: row.try_get("target_version")?,
        target_build: row.try_get("target_build")?,
        state,
        recovery_replay_count: row.try_get("recovery_replay_count")?,
        observed_at: row.try_get("observed_at")?,
    })
}

fn classify_update_receipt(
    row: &sqlx::sqlite::SqliteRow,
    current_version: &str,
    current_build: &str,
) -> Result<UpdateInstallState, sqlx::Error> {
    let target_version: String = row.try_get("target_version")?;
    let target_build: String = row.try_get("target_build")?;
    if current_version == target_version && current_build == target_build {
        return Ok(UpdateInstallState::Applied);
    }
    let pre_install_version: Option<String> = row.try_get("pre_install_version")?;
    let pre_install_build: Option<String> = row.try_get("pre_install_build")?;
    Ok(match (pre_install_version, pre_install_build) {
        (Some(version), Some(build)) if current_version == version && current_build == build => {
            UpdateInstallState::DefinitelyNotApplied
        }
        (Some(_), Some(_)) => UpdateInstallState::Conflict,
        _ => UpdateInstallState::StillUnknown,
    })
}

fn admission_from_observation(
    view: UpdateInstallReceiptView,
    state: UpdateInstallState,
) -> UpdateInstallAdmission {
    match state {
        UpdateInstallState::Applied => UpdateInstallAdmission::Applied(view),
        UpdateInstallState::DefinitelyNotApplied => {
            UpdateInstallAdmission::DefinitelyNotApplied(view)
        }
        UpdateInstallState::Conflict => UpdateInstallAdmission::Conflict(view),
        UpdateInstallState::StillUnknown => UpdateInstallAdmission::StillUnknown(view),
        UpdateInstallState::Queued | UpdateInstallState::InstallPermitted => {
            UpdateInstallAdmission::StillUnknown(view)
        }
    }
}

/// Write-ahead admission for the updater plugin. The partial unique index is a
/// process-independent CAS: at most one target may be unresolved, and every
/// later caller must observe/reconcile it instead of starting another install.
pub(crate) async fn admit_update_install(
    pool: &sqlx::SqlitePool,
    claim: Option<&UpdateClaimPermit>,
    target_version: &str,
    target_build: &str,
    current_version: &str,
    current_build: &str,
    now: i64,
) -> Result<UpdateInstallAdmission, sqlx::Error> {
    ensure_update_receipt_schema(pool).await?;
    let mut tx = pool.begin().await?;

    if let Some(claim) = claim {
        if !update_claim_matches_target_in_tx(&mut tx, now, claim, target_version, target_build)
            .await?
        {
            tx.rollback().await?;
            return Err(sqlx::Error::Protocol(
                "update mutation permit is stale or bound to another target".into(),
            ));
        }
    }

    // Reconcile the single global unresolved slot before considering the
    // requested target. `install_started` itself is not proof that the prior
    // installer stopped: only startup/error observation may move it to
    // `unknown`, preventing a concurrent caller from replaying an in-flight
    // install.
    if let Some(unresolved) = sqlx::query(
        "SELECT id, objective_id, target_version, target_build, pre_install_version,
                pre_install_build, recovery_replay_count, status, observed_at
         FROM update_install_receipts
         WHERE status IN ('install_started', 'unknown')
         ORDER BY created_at, id LIMIT 1",
    )
    .fetch_optional(&mut *tx)
    .await?
    {
        let unresolved_id: String = unresolved.try_get("id")?;
        let unresolved_version: String = unresolved.try_get("target_version")?;
        let unresolved_build: String = unresolved.try_get("target_build")?;
        let unresolved_status: String = unresolved.try_get("status")?;
        let observation = classify_update_receipt(&unresolved, current_version, current_build)?;
        if observation == UpdateInstallState::Applied {
            sqlx::query(
                "UPDATE update_install_receipts
                 SET status='applied', observed_at=? WHERE id=?",
            )
            .bind(now)
            .bind(&unresolved_id)
            .execute(&mut *tx)
            .await?;
            if unresolved_version == target_version && unresolved_build == target_build {
                let row = sqlx::query(
                    "SELECT id, objective_id, target_version, target_build, pre_install_version,
                            pre_install_build, recovery_replay_count, status, observed_at
                     FROM update_install_receipts WHERE id=?",
                )
                .bind(&unresolved_id)
                .fetch_one(&mut *tx)
                .await?;
                let view = update_receipt_view(&row, UpdateInstallState::Applied)?;
                tx.commit().await?;
                return Ok(UpdateInstallAdmission::Applied(view));
            }
        } else if unresolved_status == "unknown"
            && claim.is_some()
            && (unresolved_version != target_version || unresolved_build != target_build)
        {
            // M239: this attempt ended and the running app is not its target, so
            // it can no longer install. Holding the slot would block every release.
            retire_receipt(&mut tx, &unresolved_id, "superseded_by_newer_target", now).await?;
        } else {
            let unresolved_objective_id: Option<String> = unresolved.try_get("objective_id")?;
            let replay_count: i64 = unresolved.try_get("recovery_replay_count")?;
            let exact_owned_target = unresolved_version == target_version
                && unresolved_build == target_build
                && claim.is_some_and(|claim| {
                    unresolved_objective_id.as_deref() == Some(claim.objective_id.as_str())
                });
            if unresolved_status == "unknown"
                && observation == UpdateInstallState::DefinitelyNotApplied
                && exact_owned_target
                && replay_count == 0
            {
                let replayed = sqlx::query(
                    "UPDATE update_install_receipts
                     SET status='install_started', recovery_replay_count=1, observed_at=?
                     WHERE id=? AND objective_id=? AND status='unknown'
                       AND recovery_replay_count=0",
                )
                .bind(now)
                .bind(&unresolved_id)
                .bind(
                    &claim
                        .expect("exact_owned_target requires claim")
                        .objective_id,
                )
                .execute(&mut *tx)
                .await?;
                if replayed.rows_affected() == 1 {
                    let row = sqlx::query(
                        "SELECT id, objective_id, target_version, target_build,
                                pre_install_version, pre_install_build,
                                recovery_replay_count, status, observed_at
                         FROM update_install_receipts WHERE id=?",
                    )
                    .bind(&unresolved_id)
                    .fetch_one(&mut *tx)
                    .await?;
                    let view = update_receipt_view(&row, UpdateInstallState::InstallPermitted)?;
                    tx.commit().await?;
                    return Ok(UpdateInstallAdmission::InstallPermitted(view));
                }
            }
            let row = sqlx::query(
                "SELECT id, objective_id, target_version, target_build, pre_install_version,
                        pre_install_build, recovery_replay_count, status, observed_at
                 FROM update_install_receipts WHERE id=?",
            )
            .bind(&unresolved_id)
            .fetch_one(&mut *tx)
            .await?;
            let state = if unresolved_status == "install_started" {
                UpdateInstallState::StillUnknown
            } else {
                observation
            };
            let view = update_receipt_view(&row, state)?;
            tx.commit().await?;
            return Ok(admission_from_observation(view, state));
        }
    }

    if let Some(existing) = sqlx::query(
        "SELECT id, objective_id, target_version, target_build, pre_install_version,
                pre_install_build, recovery_replay_count, status, observed_at
         FROM update_install_receipts
         WHERE target_version=? AND target_build=?",
    )
    .bind(target_version)
    .bind(target_build)
    .fetch_optional(&mut *tx)
    .await?
    {
        let existing_id: String = existing.try_get("id")?;
        let observation = classify_update_receipt(&existing, current_version, current_build)?;
        if observation == UpdateInstallState::Applied {
            sqlx::query(
                "UPDATE update_install_receipts
                 SET status='applied', observed_at=? WHERE id=?",
            )
            .bind(now)
            .bind(&existing_id)
            .execute(&mut *tx)
            .await?;
            let row = sqlx::query(
                "SELECT id, objective_id, target_version, target_build, pre_install_version,
                        pre_install_build, recovery_replay_count, status, observed_at
                 FROM update_install_receipts WHERE id=?",
            )
            .bind(&existing_id)
            .fetch_one(&mut *tx)
            .await?;
            let view = update_receipt_view(&row, UpdateInstallState::Applied)?;
            tx.commit().await?;
            return Ok(UpdateInstallAdmission::Applied(view));
        }

        // Applied history, ownerless legacy rows, and rows owned by a different
        // Objective are immutable evidence. None may be rebound or replayed.
        let state = if existing.try_get::<String, _>("status")? == "applied" {
            UpdateInstallState::Conflict
        } else {
            observation
        };
        let view = update_receipt_view(&existing, state)?;
        tx.commit().await?;
        return Ok(admission_from_observation(view, state));
    }

    let Some(claim) = claim else {
        tx.rollback().await?;
        return Err(sqlx::Error::Protocol(
            "update install requires an exact current supervisor claim".into(),
        ));
    };
    let receipt_id = uuid::Uuid::new_v4().to_string();
    let already_applied = current_version == target_version && current_build == target_build;
    let initial_status = if already_applied {
        "applied"
    } else {
        "install_started"
    };
    let inserted = sqlx::query(
        "INSERT OR IGNORE INTO update_install_receipts
         (id, objective_id, target_version, target_build,
          pre_install_version, pre_install_build, recovery_replay_count,
          status, created_at, observed_at)
         VALUES (?, ?, ?, ?, ?, ?, 0, ?, ?, ?)",
    )
    .bind(&receipt_id)
    .bind(&claim.objective_id)
    .bind(target_version)
    .bind(target_build)
    .bind(current_version)
    .bind(current_build)
    .bind(initial_status)
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;

    if inserted {
        #[cfg(target_os = "macos")]
        if !already_applied {
            super::update_workspace::bind(&mut tx, &receipt_id, target_version, target_build, now / 1000).await?;
        }
        let row = sqlx::query(
            "SELECT id, objective_id, target_version, target_build, pre_install_version,
                    pre_install_build, recovery_replay_count, status, observed_at
             FROM update_install_receipts WHERE id=?",
        )
        .bind(&receipt_id)
        .fetch_one(&mut *tx)
        .await?;
        let initial_state = if already_applied {
            UpdateInstallState::Applied
        } else {
            UpdateInstallState::InstallPermitted
        };
        let view = update_receipt_view(&row, initial_state)?;
        tx.commit().await?;
        return Ok(if already_applied {
            UpdateInstallAdmission::Applied(view)
        } else {
            UpdateInstallAdmission::InstallPermitted(view)
        });
    }

    // A concurrent process won the single unresolved slot. Observe whichever
    // target it admitted; never convert the loser into another mutation.
    let row = sqlx::query(
        "SELECT id, objective_id, target_version, target_build, pre_install_version,
                pre_install_build, recovery_replay_count, status, observed_at
         FROM update_install_receipts
         WHERE status IN ('install_started', 'unknown')
            OR (target_version=? AND target_build=?)
         ORDER BY CASE WHEN status IN ('install_started', 'unknown') THEN 0 ELSE 1 END,
                  created_at, id
         LIMIT 1",
    )
    .bind(target_version)
    .bind(target_build)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| {
        sqlx::Error::Protocol("update receipt admission lost without observable winner".into())
    })?;
    let state = classify_update_receipt(&row, current_version, current_build)?;
    let state = if row.try_get::<String, _>("status")? == "install_started" {
        UpdateInstallState::StillUnknown
    } else {
        state
    };
    let view = update_receipt_view(&row, state)?;
    tx.commit().await?;
    Ok(admission_from_observation(view, state))
}

// Serialize the durable transition and publication of the one-shot permission.
// Dropping a UI waiter must not cancel the task between these two operations.
#[cfg(target_os = "macos")]
fn publish_applied(pool: &sqlx::SqlitePool, id: &str, now: i64, refresh: bool)
    -> tokio::task::JoinHandle<Result<(), sqlx::Error>>
{
    static GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let pool = pool.clone();
    let id = id.to_owned();
    tokio::spawn(async move {
        let _guard = GATE.lock().await;
        let changed = sqlx::query("UPDATE update_install_receipts SET status='applied', observed_at=? WHERE id=? AND status='install_started'")
            .bind(now).bind(&id).execute(&pool).await?;
        if changed.rows_affected() == 1 {
            super::update_workspace::record_first_start(&id);
        } else if refresh || sqlx::query_scalar::<_,String>("SELECT status FROM update_install_receipts WHERE id=?")
            .bind(&id).fetch_one(&pool).await? != "applied" {
            sqlx::query("UPDATE update_install_receipts SET status='applied', observed_at=? WHERE id=? RETURNING id")
                .bind(now).bind(&id).fetch_one(&pool).await?;
        }
        Ok(())
    })
}

pub(crate) async fn observe_latest_update_install(
    pool: &sqlx::SqlitePool,
    current_version: &str,
    current_build: &str,
    now: i64,
) -> Result<Option<UpdateInstallReceiptView>, sqlx::Error> {
    ensure_update_receipt_schema(pool).await?;
    let Some(row) = sqlx::query(
        "SELECT id, objective_id, target_version, target_build, pre_install_version,
                pre_install_build, recovery_replay_count, status, observed_at
         FROM update_install_receipts
         ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .fetch_optional(pool)
    .await?
    else {
        return Ok(None);
    };
    let id: String = row.try_get("id")?;
    let state = classify_update_receipt(&row, current_version, current_build)?;
    if state == UpdateInstallState::Applied {
        #[cfg(target_os = "macos")]
        publish_applied(pool, &id, now, true).await.map_err(|e| sqlx::Error::Protocol(e.to_string()))??;
        #[cfg(not(target_os = "macos"))]
        sqlx::query("UPDATE update_install_receipts SET status='applied', observed_at=? WHERE id=?")
            .bind(now).bind(&id).execute(pool).await?;
    } else {
        sqlx::query(
            "UPDATE update_install_receipts
             SET status='unknown', observed_at=?
             WHERE id=? AND status='install_started'",
        )
        .bind(now)
        .bind(&id)
        .execute(pool)
        .await?;
    }
    let row = sqlx::query(
        "SELECT id, objective_id, target_version, target_build, pre_install_version,
                pre_install_build, recovery_replay_count, status, observed_at
         FROM update_install_receipts WHERE id=?",
    )
    .bind(&id)
    .fetch_one(pool)
    .await?;
    update_receipt_view(&row, state).map(Some)
}

/// Synthetic previous-install state consumed by the exact release executable.
///
/// The fixture is deliberately file-backed and reopened before observation so
/// an in-memory happy path cannot stand in for the updater restart boundary.
/// The previous version/build comes from the prior public release manifest in
/// the release workflow; the current identity comes from the candidate binary.
pub(crate) async fn run_update_upgrade_smoke_fixture(
    state_path: &std::path::Path,
    previous_version: &str,
    previous_build: &str,
    current_version: &str,
    current_build: &str,
) -> Result<serde_json::Value, AppError> {
    validate_update_identity(previous_version, previous_build)?;
    validate_update_identity(current_version, current_build)?;
    if previous_version == current_version || previous_build == current_build {
        return Err(AppError::Other(
            "update upgrade smoke requires distinct previous and current identities".into(),
        ));
    }

    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(state_path)
        .create_if_missing(true);
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(options.clone())
        .await?;
    crate::agent::objective::ensure_schema(&pool).await?;
    let store = crate::agent::objective::ObjectiveStore::new(pool.clone());
    let fixture_key = uuid::Uuid::new_v4().to_string();
    let historical_id = format!("upgrade-history-{fixture_key}");
    store
        .create(crate::agent::objective::CreateObjective {
            id: historical_id.clone(),
            kind: crate::agent::objective::ObjectiveKind::LocalMutation,
            session_id: Some(format!("upgrade-session-{fixture_key}")),
            root_turn_id: None,
            domain: crate::agent::objective::RecoveryDomain::Chat,
            requested_acceptance: "historical_work_remains_durable".into(),
            created_surface: "update_upgrade_smoke".into(),
        })
        .await
        .map_err(|error| AppError::Other(format!("create upgrade fixture objective: {error}")))?;
    let update_objective_id =
        ensure_update_objective(&pool, current_version, current_build).await?;
    ensure_update_receipt_schema(&pool).await?;
    let now = chrono::Utc::now().timestamp_millis();
    let receipt_id = format!("upgrade-receipt-{fixture_key}");
    sqlx::query(
        "INSERT INTO update_install_receipts
         (id, objective_id, target_version, target_build,
          pre_install_version, pre_install_build, recovery_replay_count,
          status, created_at, observed_at)
         VALUES (?, ?, ?, ?, ?, ?, 0, 'install_started', ?, ?)",
    )
    .bind(&receipt_id)
    .bind(&update_objective_id)
    .bind(current_version)
    .bind(current_build)
    .bind(previous_version)
    .bind(previous_build)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await?;
    pool.close().await;

    let reopened = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(options)
        .await?;
    crate::agent::objective::ensure_schema(&reopened).await?;
    let first = observe_latest_update_install(&reopened, current_version, current_build, now + 1)
        .await?
        .ok_or_else(|| AppError::Other("upgrade receipt disappeared after restart".into()))?;
    let second = observe_latest_update_install(&reopened, current_version, current_build, now + 2)
        .await?
        .ok_or_else(|| AppError::Other("upgrade receipt disappeared on second restart".into()))?;
    let update_receipt_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM update_install_receipts WHERE id=?")
            .bind(&receipt_id)
            .fetch_one(&reopened)
            .await?;
    let historical_objective_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM objectives WHERE id=? AND status NOT IN ('completed','failed','cancelled')",
    )
    .bind(&historical_id)
    .fetch_one(&reopened)
    .await?;
    let persisted_objective: Option<String> =
        sqlx::query_scalar("SELECT objective_id FROM update_install_receipts WHERE id=?")
            .bind(&receipt_id)
            .fetch_optional(&reopened)
            .await?
            .flatten();
    reopened.close().await;

    Ok(serde_json::json!({
        "scenario_id": "E2E-006",
        "status": if first.state == UpdateInstallState::Applied
            && second.state == UpdateInstallState::Applied
            && update_receipt_count == 1
            && historical_objective_count == 1
            && persisted_objective.as_deref() == Some(update_objective_id.as_str())
        { "pass" } else { "fail" },
        "previous_version": previous_version,
        "previous_build": previous_build,
        "current_version": current_version,
        "current_build": current_build,
        "first_observation": first.state,
        "second_observation": second.state,
        "update_receipt_count": update_receipt_count,
        "historical_objective_count": historical_objective_count,
        "same_update_objective": persisted_objective.as_deref() == Some(update_objective_id.as_str()),
        "database_reopened": true,
    }))
}

pub(crate) async fn mark_update_install_unknown(
    pool: &sqlx::SqlitePool,
    receipt_id: &str,
) -> Result<(), sqlx::Error> {
    ensure_update_receipt_schema(pool).await?;
    sqlx::query(
        "UPDATE update_install_receipts
         SET status='unknown', observed_at=?
         WHERE id=? AND status='install_started'",
    )
    .bind(chrono::Utc::now().timestamp_millis())
    .bind(receipt_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub(crate) fn current_app_identity(app: &AppHandle) -> Result<(String, String), AppError> {
    let version = app.package_info().version.to_string();
    let build = option_env!("CODEFACTORY_BUILD_GIT_SHA")
        .map(str::trim)
        .filter(|build| !build.is_empty())
        .ok_or_else(|| {
            AppError::Other(
                "current app build_git_sha is unavailable; update remains observe-only".into(),
            )
        })?
        .to_string();
    validate_update_identity(&version, &build)?;
    Ok((version, build))
}

async fn count_active_delivery_leases(
    pool: &sqlx::SqlitePool,
    now: i64,
) -> Result<i64, sqlx::Error> {
    // A takeover claim is observe-only until its positive epoch has been
    // reconciled. Its lease serializes observers, but it cannot authorize a
    // local or remote mutation and is safe to interrupt for an app restart.
    // The predicate is interpolated from the single shared definition in
    // `agent::delivery_run` — the same one the foreground admission path uses —
    // so the restart guard and delivery admission can never drift apart.
    let query = format!(
        "SELECT COUNT(*) FROM delivery_runs
         WHERE status NOT IN ('completed', 'failed', 'cancelled', 'rejected')
           AND lease_owner IS NOT NULL
           AND lease_expires_at IS NOT NULL
           AND lease_expires_at > ?
           AND ({})",
        crate::agent::delivery_run::LEASE_MUTATION_CAPABLE_SQL
    );
    sqlx::query_scalar(&query).bind(now).fetch_one(pool).await
}

pub(crate) async fn ensure_update_objective(
    pool: &sqlx::SqlitePool,
    target_version: &str,
    target_build: &str,
) -> Result<String, AppError> {
    use crate::agent::objective::{
        current_process_instance, DecisionRouter, ObjectiveStatus, ObjectiveStore, RecoveryDomain,
        RouteSignal,
    };

    validate_update_identity(target_version, target_build)?;
    crate::agent::objective::ensure_schema(pool).await?;
    let resource_id = update_target_resource_id(target_version, target_build);
    if let Some(objective_id) = sqlx::query_scalar::<_, String>(
        "SELECT binding.objective_id
         FROM objective_bindings binding
         JOIN objectives objective ON objective.id=binding.objective_id
         WHERE binding.domain='update' AND binding.resource_kind=?
           AND binding.resource_id=?
         ORDER BY binding.resource_generation DESC LIMIT 1",
    )
    .bind(UPDATE_TARGET_RESOURCE_KIND)
    .bind(&resource_id)
    .fetch_optional(pool)
    .await?
    {
        let store = ObjectiveStore::new(pool.clone());
        let objective = store
            .get(&objective_id)
            .await
            .map_err(|error| AppError::Other(error.to_string()))?
            .ok_or_else(|| AppError::Other("bound update objective disappeared".into()))?;
        if objective.status == ObjectiveStatus::WaitingCoreInput
            && objective.failure_code.as_deref()
                == Some(crate::agent::objective::TECHNICAL_RECOVERY_EXHAUSTED)
        {
            let mut decision = DecisionRouter::route(
                &objective,
                RouteSignal::CapabilityRestored {
                    domain: RecoveryDomain::Update,
                    reason: "update_objective_rearmed".into(),
                    next_observation_at: chrono::Utc::now().timestamp_millis(),
                    resume_cursor: Some(resource_id.clone()),
                },
            )
            .map_err(|error| AppError::Other(error.to_string()))?;
            decision.request_key = None;
            match store.apply_decision(objective.revision, decision).await {
                Ok(_) => {}
                Err(error) if error.to_string().contains("revision") => {}
                Err(error) => return Err(AppError::Other(error.to_string())),
            }
        }
        return Ok(objective_id);
    }

    if let Some((objective_id, existing_resource)) = sqlx::query_as::<_, (String, String)>(
        "SELECT objective.id, binding.resource_id
         FROM objectives objective
         JOIN objective_bindings binding ON binding.objective_id=objective.id
         WHERE objective.domain='update'
           AND objective.status NOT IN ('completed','cancelled','failed','legacy_orphan')
           AND binding.domain='update' AND binding.resource_kind=?
         ORDER BY objective.created_at, objective.id LIMIT 1",
    )
    .bind(UPDATE_TARGET_RESOURCE_KIND)
    .fetch_optional(pool)
    .await?
    {
        let store = ObjectiveStore::new(pool.clone());
        let existing = store
            .get(&objective_id)
            .await
            .map_err(|error| AppError::Other(error.to_string()))?
            .ok_or_else(|| AppError::Other("conflicting update objective disappeared".into()))?;
        // M239: the manifest has moved on, so a target nobody is working on can
        // never install. Only a live worker keeps it.
        let held = existing.lease_owner.is_some()
            && existing
                .lease_expires_at
                .is_some_and(|expires| expires > chrono::Utc::now().timestamp_millis());
        if !held {
            let mut decision = existing.as_decision();
            decision.decision_type = crate::agent::objective::DecisionType::FailedInternal;
            decision.status = ObjectiveStatus::LegacyOrphan;
            decision.failure_code = Some("update_target_superseded".into());
            decision.failure_signature = Some(format!(
                "sha256:{:x}",
                Sha256::digest(
                    format!("{}\0{}\0{}", objective_id, existing_resource, resource_id).as_bytes()
                )
            ));
            decision.recovery_owner = None;
            decision.remediation_id = None;
            decision.next_observation_at = None;
            decision.next_action_authorized = false;
            decision.requires_user_action = false;
            decision.request_key = None;
            decision.decision_key = None;
            match store.apply_decision(existing.revision, decision).await {
                Ok(_) => {}
                Err(error) if error.to_string().contains("revision") => {
                    return Err(AppError::Other(
                        "update target changed while reconciling the old target".into(),
                    ));
                }
                Err(error) => return Err(AppError::Other(error.to_string())),
            }
            sqlx::query(
                "UPDATE objective_remediations
                 SET status='superseded', lease_owner=NULL, lease_expires_at=NULL
                 WHERE objective_id=? AND status NOT IN ('superseded','completed','failed')",
            )
            .bind(&objective_id)
            .execute(pool)
            .await?;
        } else {
            return Err(AppError::Other(format!(
                "update target {resource_id} cannot replace the system-owned target {existing_resource} on objective {objective_id}"
            )));
        }
    }

    let objective_id = uuid::Uuid::new_v4().to_string();
    let binding_id = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now().timestamp_millis();
    let process_instance = current_process_instance();
    let identity_digest = format!(
        "sha256:{:x}",
        Sha256::digest(
            format!(
                "{}\0{}\0{}",
                objective_id, UPDATE_TARGET_RESOURCE_KIND, resource_id
            )
            .as_bytes()
        )
    );
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO objectives
         (id, revision, kind, status, decision_type, domain, requested_acceptance,
          requires_user_action, recovery_owner, created_surface,
          created_process_instance, last_observed_process_instance,
          last_progress_at, created_at, updated_at)
         VALUES (?, 1, 'local_mutation', 'active', 'continue', 'update',
                 'installed_exact_update', 0, 'objective-supervisor:update',
                 'updater', ?, ?, ?, ?, ?)",
    )
    .bind(&objective_id)
    .bind(&process_instance)
    .bind(&process_instance)
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    let bound = sqlx::query(
        "INSERT OR IGNORE INTO objective_bindings
         (id, objective_id, domain, resource_kind, resource_id,
          resource_generation, identity_digest, resume_cursor, created_at, updated_at)
         VALUES (?, ?, 'update', ?, ?, 1, ?, ?, ?, ?)",
    )
    .bind(&binding_id)
    .bind(&objective_id)
    .bind(UPDATE_TARGET_RESOURCE_KIND)
    .bind(&resource_id)
    .bind(&identity_digest)
    .bind(&resource_id)
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    if bound.rows_affected() != 1 {
        tx.rollback().await?;
        return sqlx::query_scalar::<_, String>(
            "SELECT objective_id FROM objective_bindings
             WHERE domain='update' AND resource_kind=? AND resource_id=?
             ORDER BY resource_generation DESC LIMIT 1",
        )
        .bind(UPDATE_TARGET_RESOURCE_KIND)
        .bind(&resource_id)
        .fetch_one(pool)
        .await
        .map_err(AppError::from);
    }
    tx.commit().await?;

    let store = ObjectiveStore::new(pool.clone());
    let objective = store
        .get(&objective_id)
        .await
        .map_err(|error| AppError::Other(error.to_string()))?
        .ok_or_else(|| AppError::Other("queued update objective disappeared".into()))?;
    if objective.status == ObjectiveStatus::Active {
        let decision = DecisionRouter::route(
            &objective,
            RouteSignal::TechnicalFailure {
                domain: RecoveryDomain::Update,
                failure_code: "update_install_requested".into(),
                failure_signature: format!(
                    "sha256:{:x}",
                    Sha256::digest(format!("{}\0{}", objective_id, resource_id).as_bytes())
                ),
                next_observation_at: now,
                resume_cursor: Some(resource_id),
            },
        )
        .map_err(|error| AppError::Other(error.to_string()))?;
        match store.apply_decision(objective.revision, decision).await {
            Ok(_) => {}
            Err(error) if error.to_string().contains("revision") => {}
            Err(error) => return Err(AppError::Other(error.to_string())),
        }
    }
    Ok(objective_id)
}

/// Observe whether a claimed Update remediation has reached a restart-safe
/// point without reserving the process or writing an install receipt. The
/// mutating admission path repeats the same checks under the same runtime
/// locks, so a later race still fails closed.
pub(crate) async fn observe_update_restart_safety_inner(
    target_version: &str,
    target_build: &str,
    claim_permit: &UpdateClaimPermit,
    state: &AppState,
    schedulers: &SchedulerHandles,
    terminals: &TerminalState,
) -> Result<UpdateSafetyStatus, AppError> {
    validate_update_identity(target_version.trim(), target_build.trim())?;
    let target_version = target_version.trim();
    let target_build = target_build.trim();
    let chat_turns = state.chat_cancels.lock().await;
    let task_schedulers = schedulers.lock().await;
    let permissions = state.pending_permissions.lock().await;
    let terminal_map = terminals.0.lock().await;
    let now = chrono::Utc::now().timestamp_millis();
    let pool = state.db.read().await;
    let objective_blockers =
        load_objective_blockers(&pool, now, Some(claim_permit), target_version, target_build)
            .await?;
    if objective_blockers.exempt_objective_id.is_none() {
        return Err(AppError::Other(
            "update mutation permit is stale or bound to another target".into(),
        ));
    }
    let restart_reserved = state.update_restart_reserved.load(Ordering::SeqCst);
    let status = UpdateSafetyStatus {
        safe_to_restart: false,
        restart_reserved,
        active_chat_turns: chat_turns.len(),
        active_task_schedulers: task_schedulers.len(),
        active_delivery_leases: count_active_delivery_leases(&pool, now).await?,
        active_objective_leases: objective_blockers.count,
        objective_blocker_owners: objective_blockers.owners,
        pending_permissions: permissions.len(),
        managed_browser_sessions: crate::tools::browser_session::list_managed_sessions().len(),
        terminal_sessions: crate::commands::terminal::busy_session_count(&terminal_map),
        update_objective_id: objective_blockers.exempt_objective_id,
        update_install_state: None,
        update_receipt_id: None,
        target_version: Some(target_version.to_string()),
        target_build: Some(target_build.to_string()),
        locked: desktop_locked(),
        ..Default::default()
    }
    .evaluate();
    Ok(status)
}

/// Called under the admission gate. A poll for an existing job remains
/// observable even if work arrived since it was queued. New jobs, however,
/// cannot be created from a stale idle preview.
async fn queue_when_idle(
    pool: &sqlx::SqlitePool,
    target_version: &str,
    target_build: &str,
    idle: bool,
) -> Result<Option<String>, AppError> {
    if idle {
        return ensure_update_objective(pool, target_version, target_build)
            .await
            .map(Some);
    }
    Ok(sqlx::query_scalar(
        "SELECT binding.objective_id
         FROM objective_bindings binding
         JOIN objectives objective ON objective.id=binding.objective_id
         WHERE objective.domain='update' AND objective.status IN ('active','waiting_system')
           AND binding.domain='update' AND binding.resource_kind=? AND binding.resource_id=?
         ORDER BY binding.resource_generation DESC LIMIT 1",
    )
    .bind(UPDATE_TARGET_RESOURCE_KIND)
    .bind(update_target_resource_id(target_version, target_build))
    .fetch_optional(pool)
    .await?)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn reserve_update_install_inner(
    target_version: String,
    target_build: String,
    claim_permit: Option<UpdateClaimPermit>,
    require_idle: bool,
    app: &AppHandle,
    state: &AppState,
    schedulers: &SchedulerHandles,
    terminals: &TerminalState,
) -> Result<UpdateSafetyStatus, AppError> {
    validate_update_identity(target_version.trim(), target_build.trim())?;
    let target_version = target_version.trim().to_string();
    let target_build = target_build.trim().to_string();
    let queued_objective_id = if claim_permit.is_none() && !require_idle {
        let pool = state.db.read().await;
        Some(ensure_update_objective(&pool, &target_version, &target_build).await?)
    } else {
        None
    };
    // The Objective supervisor takes this same gate around claim admission.
    // Once this guard is held, its already-admitted work is visible through
    // durable leases, and no new remediation can slip between our safety
    // snapshot and the restart reservation bit.
    let _restart_admission = state.update_restart_admission.lock().await;
    // Hold every admission map until the reservation bit is set. Each producer
    // rechecks that bit while holding its own map, closing the check/install
    // race instead of relying on a best-effort snapshot.
    let chat_turns = state.chat_cancels.lock().await;
    let task_schedulers = schedulers.lock().await;
    let permissions = state.pending_permissions.lock().await;
    let terminal_map = terminals.0.lock().await;
    let active_chat_turns = chat_turns.len();
    let active_task_schedulers = task_schedulers.len();
    let pending_permissions = permissions.len();
    let terminal_sessions = crate::commands::terminal::busy_session_count(&terminal_map);
    let managed_browser_sessions = crate::tools::browser_session::list_managed_sessions().len();

    // A delivery worker can outlive the chat future that started it. Its
    // unexpired durable lease is therefore independent restart-blocking work.
    let now = chrono::Utc::now().timestamp_millis();
    let pool = state.db.read().await;
    ensure_update_receipt_schema(&pool).await?;
    let active_delivery_leases = count_active_delivery_leases(&pool, now).await?;
    let objective_blockers = if let Some(queued) = queued_objective_id.as_deref() {
        load_queued_update_blockers(&pool, now, queued).await?
    } else {
        load_objective_blockers(
            &pool,
            now,
            claim_permit.as_ref(),
            &target_version,
            &target_build,
        )
        .await?
    };
    if claim_permit.is_some() && objective_blockers.exempt_objective_id.is_none() {
        return Err(AppError::Other(
            "update mutation permit is stale or bound to another target".into(),
        ));
    }

    let mut status = UpdateSafetyStatus {
        safe_to_restart: false,
        restart_reserved: state.update_restart_reserved.load(Ordering::SeqCst),
        active_chat_turns,
        active_task_schedulers,
        active_delivery_leases,
        active_objective_leases: objective_blockers.count,
        objective_blocker_owners: objective_blockers.owners,
        pending_permissions,
        managed_browser_sessions,
        terminal_sessions,
        update_objective_id: objective_blockers
            .exempt_objective_id
            .clone()
            .or_else(|| queued_objective_id.clone()),
        update_install_state: None,
        update_receipt_id: None,
        target_version: Some(target_version.clone()),
        target_build: Some(target_build.clone()),
        locked: desktop_locked(),
        ..Default::default()
    }
    .evaluate();
    if claim_permit.is_none() && require_idle {
        let (current_version, current_build) = current_app_identity(app)?;
        status.update_install_state = pending_receipt(
            &pool,
            &target_version,
            &target_build,
            &current_version,
            &current_build,
        )
        .await?;
        if status.update_install_state.is_some() {
            status.safe_to_restart = false;
            return Ok(status);
        }
        let verified = state
            .update_download
            .lock()
            .await
            .verified_for(&target_version, &target_build);
        status.update_objective_id = queue_when_idle(
            &pool,
            &target_version,
            &target_build,
            status.safe_to_restart && verified,
        )
        .await?;
        if status.update_objective_id.is_none() {
            if !verified {
                return Err(AppError::Other("更新包已过期，请重新下载".into()));
            }
            return Ok(status);
        }
    }
    if claim_permit.is_none() {
        status.safe_to_restart = false;
        status.update_install_state = Some(UpdateInstallState::Queued);
        return Ok(status);
    }
    if status.safe_to_restart {
        // Resolve both proof dimensions before taking the process reservation;
        // missing build identity must fail closed without leaving it stuck.
        let (current_version, current_build) = current_app_identity(app)?;
        status.restart_reserved = state
            .update_restart_reserved
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok();
        status.safe_to_restart = status.restart_reserved;
        if status.restart_reserved {
            let admission_now = chrono::Utc::now().timestamp_millis();
            let admission = admit_update_install(
                &pool,
                claim_permit.as_ref(),
                &target_version,
                &target_build,
                &current_version,
                &current_build,
                admission_now,
            )
            .await;
            match admission {
                Ok(admission) => {
                    status.update_objective_id = admission.view().objective_id.clone();
                    status.update_install_state = Some(admission.state());
                    status.update_receipt_id = Some(admission.view().id.clone());
                    if !matches!(admission, UpdateInstallAdmission::InstallPermitted(_)) {
                        state.update_restart_reserved.store(false, Ordering::SeqCst);
                        status.restart_reserved = false;
                        status.safe_to_restart = false;
                    }
                }
                Err(error) => {
                    state.update_restart_reserved.store(false, Ordering::SeqCst);
                    return Err(error.into());
                }
            }
        }
    }
    Ok(status)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn reserve_update_install(
    target_version: String,
    target_build: String,
    claim_permit: Option<UpdateClaimPermit>,
    require_idle: Option<bool>,
    app: AppHandle,
    state: State<'_, AppState>,
    schedulers: State<'_, SchedulerHandles>,
    terminals: State<'_, TerminalState>,
) -> Result<UpdateSafetyStatus, AppError> {
    reserve_update_install_inner(
        target_version,
        target_build,
        claim_permit,
        require_idle.unwrap_or(false),
        &app,
        &state,
        &schedulers,
        &terminals,
    )
    .await
}

/// Startup observation for a prior updater write-ahead receipt. A matching
/// package version *and* build proves the install applied; any other state is
/// retained as observe-only and never authorizes another install.
#[tauri::command]
pub async fn observe_update_install(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Option<UpdateInstallReceiptView>, AppError> {
    let (current_version, current_build) = current_app_identity(&app)?;
    let pool = state.db.read().await;
    Ok(read_update_install(&pool, &current_version, &current_build).await?)
}

async fn read_update_install(
    pool: &sqlx::SqlitePool,
    current_version: &str,
    current_build: &str,
) -> Result<Option<UpdateInstallReceiptView>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT id, objective_id, target_version, target_build, pre_install_version,
                pre_install_build, recovery_replay_count, status, observed_at
         FROM update_install_receipts ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let state = classify_update_receipt(&row, current_version, current_build)?;
    #[cfg(target_os = "macos")]
    if state == UpdateInstallState::Applied {
        let id: String = row.try_get("id")?;
        publish_applied(pool, &id, chrono::Utc::now().timestamp_millis(), false)
            .await.map_err(|e| sqlx::Error::Protocol(e.to_string()))??;
        let committed = sqlx::query("SELECT * FROM update_install_receipts WHERE id=? AND status='applied' AND target_version=? AND target_build=?")
            .bind(id).bind(current_version).bind(current_build).fetch_one(pool).await?;
        return update_receipt_view(&committed, state).map(Some);
    }
    let state = if state != UpdateInstallState::Applied
        && row.try_get::<String, _>("status")? == "install_started"
    {
        UpdateInstallState::StillUnknown
    } else {
        state
    };
    update_receipt_view(&row, state).map(Some)
}

/// Startup reconciliation owns the transition out of install_started. A
/// preview can only observe it, including when another target is now offered.
async fn pending_receipt(
    pool: &sqlx::SqlitePool,
    version: &str,
    build: &str,
    current_version: &str,
    current_build: &str,
) -> Result<Option<UpdateInstallState>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT target_version,target_build,pre_install_version,pre_install_build,status
         FROM update_install_receipts
         WHERE status IN ('install_started','unknown') LIMIT 1",
    )
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else { return Ok(None) };
    if row.try_get::<String, _>("status")? == "install_started" {
        return Ok(Some(UpdateInstallState::StillUnknown));
    }
    // A completed old attempt can be superseded by a new target (M239).
    if row.try_get::<String, _>("target_version")? != version
        || row.try_get::<String, _>("target_build")? != build
    {
        return Ok(None);
    }
    Ok(
        match classify_update_receipt(&row, current_version, current_build)? {
            state @ (UpdateInstallState::StillUnknown | UpdateInstallState::Conflict) => {
                Some(state)
            }
            _ => None,
        },
    )
}

/// Read-only with respect to the durable queue. Closing a preview or cancelling
/// a prefetch cannot leave a supervisor job that will restart the app later.
#[tauri::command]
pub async fn preview_update_install(
    app: AppHandle,
    target_version: String,
    target_build: String,
    state: State<'_, AppState>,
    schedulers: State<'_, SchedulerHandles>,
    terminals: State<'_, TerminalState>,
) -> Result<UpdateSafetyStatus, AppError> {
    validate_update_identity(&target_version, &target_build)?;
    let pool = state.db.read().await.clone();
    let now = chrono::Utc::now().timestamp_millis();
    let (current_version, current_build) = current_app_identity(&app)?;
    let update_install_state = pending_receipt(
        &pool,
        &target_version,
        &target_build,
        &current_version,
        &current_build,
    )
    .await?;
    let blockers = load_blockers_except(&pool, now, None).await?;
    let deliveries = count_active_delivery_leases(&pool, now).await?;
    let (sessions, flags, active_chat_turns, active_task_schedulers) = {
        let chats = state.chat_cancels.lock().await;
        let tasks = schedulers.lock().await;
        let (sessions, flags) = interruptible_work(&chats, &tasks);
        (sessions, flags, chats.len(), tasks.len())
    };
    let mut active_sessions = Vec::with_capacity(sessions.len());
    for id in sessions {
        let title =
            sqlx::query_scalar::<_, Option<String>>("SELECT title FROM sessions WHERE id=?")
                .bind(&id)
                .fetch_optional(&pool)
                .await?
                .flatten()
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| "未命名会话".into());
        active_sessions.push(UpdateSession { id, title });
    }
    let pending_permissions = state.pending_permissions.lock().await.len();
    let terminal_sessions = {
        let terminal_map = terminals.0.lock().await;
        crate::commands::terminal::busy_session_count(&terminal_map)
    };
    let verified = state
        .update_download
        .lock()
        .await
        .verified_for(&target_version, &target_build);
    let mut consent = state.update_consent.lock().await;
    let locked = desktop_locked();
    let restart_reserved = state.update_restart_reserved.load(Ordering::SeqCst);
    let force_token = if verified
        && update_install_state.is_none()
        && !flags.is_empty()
        && !locked
        && !restart_reserved
    {
        Some(consent.offer(&target_version, &target_build, flags))
    } else {
        *consent = ForceConsent::default();
        None
    };
    Ok(UpdateSafetyStatus {
        restart_reserved,
        active_chat_turns,
        active_task_schedulers,
        active_delivery_leases: deliveries,
        active_objective_leases: blockers.count,
        objective_blocker_owners: blockers.owners,
        pending_permissions,
        managed_browser_sessions: crate::tools::browser_session::list_managed_sessions().len(),
        terminal_sessions,
        target_version: Some(target_version),
        target_build: Some(target_build),
        locked,
        active_sessions,
        force_token,
        update_install_state,
        ..Default::default()
    }
    .evaluate())
}

#[tauri::command]
pub async fn force_update_install(
    app: AppHandle,
    target_version: String,
    target_build: String,
    force_token: String,
    state: State<'_, AppState>,
    schedulers: State<'_, SchedulerHandles>,
) -> Result<(), AppError> {
    validate_update_identity(&target_version, &target_build)?;
    let _admission = state.update_restart_admission.lock().await;
    let pool = state.db.read().await.clone();
    let (current_version, current_build) = current_app_identity(&app)?;
    let unresolved = pending_receipt(
        &pool,
        &target_version,
        &target_build,
        &current_version,
        &current_build,
    )
    .await?;
    let chats = state.chat_cancels.lock().await;
    let tasks = schedulers.lock().await;
    let download = state.update_download.lock().await;
    let mut consent = state.update_consent.lock().await;
    let (_, flags) = interruptible_work(&chats, &tasks);
    if !consent.accept(&force_token, &target_version, &target_build, &flags)
        || unresolved.is_some()
        || !download.verified_for(&target_version, &target_build)
        || state.update_restart_reserved.load(Ordering::SeqCst)
        || desktop_locked()
    {
        return Err(AppError::Other(
            "升级条件已变化，请重新核对受影响的会话".into(),
        ));
    }
    // No await between validating the locked set and signalling the exact runs.
    // In particular, never remove an executor from the admission maps here.
    for flag in flags {
        flag.store(true, Ordering::SeqCst);
    }
    Ok(())
}

/// M239: the user asked to try again after an update stalled or failed.
#[tauri::command]
pub async fn retry_update_install(
    app: AppHandle,
    target_version: String,
    target_build: String,
    state: State<'_, AppState>,
) -> Result<(), AppError> {
    let target_version = target_version.trim().to_string();
    let target_build = target_build.trim().to_string();
    validate_update_identity(&target_version, &target_build)?;
    let _admission = state.update_restart_admission.lock().await;
    let pool = state.db.read().await;
    let (current_version, current_build) = current_app_identity(&app)?;
    if state.update_restart_reserved.load(Ordering::SeqCst)
        || pending_receipt(
            &pool,
            &target_version,
            &target_build,
            &current_version,
            &current_build,
        )
        .await?
        .is_some()
    {
        return Err(AppError::Other("正在核对安装结果，暂时无法重试".into()));
    }
    let retired = retire_failed_update_attempt(
        &pool,
        &target_version,
        &target_build,
        &current_version,
        &current_build,
        chrono::Utc::now().timestamp_millis(),
    )
    .await?;
    tracing::warn!(%target_version, %target_build, retired, "user retried a stalled update");
    ensure_update_objective(&pool, &target_version, &target_build).await?;
    Ok(())
}

#[tauri::command]
pub async fn release_update_install_reservation(
    state: State<'_, AppState>,
) -> Result<(), AppError> {
    release_update_install_reservation_inner(&state);
    Ok(())
}

pub(crate) fn release_update_install_reservation_inner(state: &AppState) {
    state.update_restart_reserved.store(false, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::{
        admit_update_install, count_active_delivery_leases, count_nonterminal_objectives,
        ensure_update_objective, load_objective_blockers, observe_latest_update_install,
        retire_failed_update_attempt, run_update_upgrade_smoke_fixture, update_target_resource_id, UpdateClaimPermit,
        UpdateInstallAdmission, UpdateInstallState, UpdateSafetyStatus,
    };
    use crate::agent::objective::{ObjectiveStatus, ObjectiveStore, TECHNICAL_RECOVERY_EXHAUSTED};

    const CURRENT_VERSION: &str = "1.79.0";
    const CURRENT_BUILD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const TARGET_VERSION: &str = "1.80.0";
    const TARGET_BUILD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[tokio::test]
    async fn previous_to_current_fixture_reconciles_once_with_historical_stuck_objective() {
        let fixture = tempfile::tempdir().unwrap();
        let evidence = run_update_upgrade_smoke_fixture(
            &fixture.path().join("upgrade.db"),
            CURRENT_VERSION,
            CURRENT_BUILD,
            TARGET_VERSION,
            TARGET_BUILD,
        )
        .await
        .unwrap();

        assert_eq!(evidence["scenario_id"], "E2E-006");
        assert_eq!(evidence["status"], "pass");
        assert_eq!(evidence["update_receipt_count"], 1);
        assert_eq!(evidence["historical_objective_count"], 1);
        assert_eq!(evidence["first_observation"], "applied");
        assert_eq!(evidence["second_observation"], "applied");
        assert_eq!(evidence["same_update_objective"], true);
    }

    async fn claimed_update_permit(
        pool: &sqlx::SqlitePool,
        objective_id: &str,
        owner: &str,
        target_version: &str,
        target_build: &str,
    ) -> UpdateClaimPermit {
        use crate::agent::objective::{
            CreateObjective, DecisionRouter, ObjectiveKind, ObjectiveStore, RecoveryDomain,
            RouteSignal,
        };

        crate::agent::objective::ensure_schema(pool).await.unwrap();
        let store = ObjectiveStore::new(pool.clone());
        let objective = store
            .create(CreateObjective {
                id: objective_id.into(),
                kind: ObjectiveKind::LocalMutation,
                session_id: None,
                root_turn_id: None,
                domain: RecoveryDomain::Update,
                requested_acceptance: "installed_exact_update".into(),
                created_surface: "test".into(),
            })
            .await
            .unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        let resource_id = update_target_resource_id(target_version, target_build);
        sqlx::query(
            "INSERT INTO objective_bindings
             (id, objective_id, domain, resource_kind, resource_id,
              resource_generation, identity_digest, resume_cursor, created_at, updated_at)
             VALUES (?, ?, 'update', 'app_update_target', ?, 1, ?, ?, ?, ?)",
        )
        .bind(format!("binding-{objective_id}"))
        .bind(objective_id)
        .bind(&resource_id)
        .bind(format!("sha256:{objective_id}"))
        .bind(&resource_id)
        .bind(now)
        .bind(now)
        .execute(pool)
        .await
        .unwrap();
        let waiting = DecisionRouter::route(
            &objective,
            RouteSignal::TechnicalFailure {
                domain: RecoveryDomain::Update,
                failure_code: "update_install_requested".into(),
                failure_signature: format!("sha256:{objective_id}:update"),
                next_observation_at: now,
                resume_cursor: Some(resource_id),
            },
        )
        .unwrap();
        store
            .apply_decision(objective.revision, waiting)
            .await
            .unwrap();
        let claim = store
            .claim_due_remediations(owner, 1, 30_000)
            .await
            .unwrap()
            .pop()
            .unwrap();
        UpdateClaimPermit {
            objective_id: claim.objective.id,
            remediation_id: claim.remediation_id,
            owner: owner.into(),
            claim_epoch: claim.claim_epoch,
            binding_id: claim.binding_id.unwrap(),
            resource_generation: claim.resource_generation.unwrap(),
        }
    }

    #[tokio::test]
    async fn m238_queued_update_does_not_block_itself() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::raw_sql(
            "CREATE TABLE objectives (
                id TEXT PRIMARY KEY, status TEXT NOT NULL, domain TEXT NOT NULL,
                recovery_owner TEXT, remediation_id TEXT, lease_owner TEXT,
                lease_expires_at INTEGER
            );
            INSERT INTO objectives VALUES
              ('update-self','active','update','update','r1','owner',9000),
              ('real-work','active','task','task','r2','owner',9000);",
        )
        .execute(&pool)
        .await
        .unwrap();
        let blockers = super::load_queued_update_blockers(&pool, 1_000, "update-self")
            .await
            .unwrap();
        assert_eq!(blockers.count, 1, "only real work blocks the update");
    }

    #[tokio::test]
    async fn cf038_arriving_work_does_not_leave_a_hidden_update_in_the_queue() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::agent::objective::ensure_schema(&pool).await.unwrap();
        let arrive = UpdateSafetyStatus {
            active_chat_turns: 1,
            ..Default::default()
        }
        .evaluate();
        let queue = |idle| super::queue_when_idle(&pool, TARGET_VERSION, TARGET_BUILD, idle);
        assert!(queue(arrive.safe_to_restart).await.unwrap().is_none());
        assert_eq!(count_nonterminal_objectives(&pool).await.unwrap(), 0);
        let id = queue(true).await.unwrap().unwrap();
        assert_eq!(queue(false).await.unwrap(), Some(id));
        assert_eq!(count_nonterminal_objectives(&pool).await.unwrap(), 1);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn cf038c_first_read_waits_for_persisted_applied() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect("sqlite::memory:").await.unwrap();
        super::ensure_update_receipt_schema(&pool).await.unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO update_install_receipts(id,objective_id,target_version,target_build,status,created_at,observed_at) VALUES(?, 'fixture', ?, ?, 'install_started', 1000, 1000)")
            .bind(&id).bind(TARGET_VERSION).bind(TARGET_BUILD).execute(&pool).await.unwrap();
        let read = || super::read_update_install(&pool, TARGET_VERSION, TARGET_BUILD);
        let (one,two) = tokio::join!(read(),read());
        for result in [one,two] {
            let view = result.unwrap().unwrap();
            assert_eq!(view.state, UpdateInstallState::Applied);
            assert_eq!(view.id,id);
        }
        let status:String = sqlx::query_scalar("SELECT status FROM update_install_receipts WHERE id=?")
            .bind(&id).fetch_one(&pool).await.unwrap();
        assert_eq!(status,"applied", "UI must not outrun the durable transition");
        use crate::commands::update_workspace::take_first_start_for_test as take;
        assert!(take(&id));
        let (ui, background) = tokio::join!(read(), observe_latest_update_install(&pool, TARGET_VERSION, TARGET_BUILD, 2000));
        assert_eq!(ui.unwrap().unwrap().id, background.unwrap().unwrap().id);
        assert!(!take(&id), "ordinary restart must not renew eligibility");

        // Hold the sole SQLite connection while dropping the caller's waiter.
        let next = uuid::Uuid::new_v4().to_string();
        sqlx::query("UPDATE update_install_receipts SET id=?,status='install_started'")
            .bind(&next).execute(&pool).await.unwrap();
        let held = pool.acquire().await.unwrap();
        drop(super::publish_applied(&pool, &next, 3000, false));
        tokio::task::yield_now().await;
        drop(held);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !take(&next) { tokio::task::yield_now().await; }
        }).await.expect("cancelled waiter must not cancel publication");
        assert_eq!(read().await.unwrap().unwrap().id, next);
        assert!(!take(&next));
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn cf038c_workspace_owner_and_receipt() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect("sqlite::memory:").await.unwrap();
        let objective = uuid::Uuid::new_v4().to_string();
        let permit = claimed_update_permit(&pool, &objective, "fixture-owner", TARGET_VERSION, TARGET_BUILD).await;
        let g = crate::commands::update_workspace::fixture_prepare(&pool, TARGET_VERSION, TARGET_BUILD).await;
        let mut wrong = permit.clone();
        wrong.owner = "other".into();
        assert!(admit_update_install(&pool, Some(&wrong), TARGET_VERSION,TARGET_BUILD,CURRENT_VERSION,CURRENT_BUILD,1000).await.is_err());
        let admission = admit_update_install(&pool,Some(&permit),TARGET_VERSION,TARGET_BUILD,CURRENT_VERSION,CURRENT_BUILD,1000).await.unwrap();
        let UpdateInstallAdmission::InstallPermitted(view) = admission else { panic!("not admitted") };
        assert_eq!(view.objective_id.as_deref(),Some(objective.as_str()));
        let row:(String,String) = sqlx::query_as("SELECT generation,phase FROM update_workspace WHERE receipt=?").bind(&view.id).fetch_one(&pool).await.unwrap();
        assert_eq!(row,(g,"bound".into()));
    }

    #[tokio::test]
    async fn cf038_preview_never_relabels_an_in_flight_receipt() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(3)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let permit = claimed_update_permit(
            &pool,
            "update-preview",
            "owner",
            TARGET_VERSION,
            TARGET_BUILD,
        )
        .await;
        admit_update_install(
            &pool,
            Some(&permit),
            TARGET_VERSION,
            TARGET_BUILD,
            CURRENT_VERSION,
            CURRENT_BUILD,
            1_000,
        )
        .await
        .unwrap();
        let read_back = super::read_update_install(&pool, CURRENT_VERSION, CURRENT_BUILD)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(read_back.state, UpdateInstallState::StillUnknown);
        let preview = |version| {
            super::pending_receipt(&pool, version, TARGET_BUILD, CURRENT_VERSION, CURRENT_BUILD)
        };
        assert_eq!(
            preview(TARGET_VERSION).await.unwrap(),
            Some(UpdateInstallState::StillUnknown)
        );
        assert_eq!(
            preview("1.81.0").await.unwrap(),
            Some(UpdateInstallState::StillUnknown)
        );
        let status: String = sqlx::query_scalar("SELECT status FROM update_install_receipts")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "install_started");
        observe_latest_update_install(&pool, CURRENT_VERSION, CURRENT_BUILD, 1_500)
            .await
            .unwrap();
        assert_eq!(preview("1.81.0").await.unwrap(), None);
    }

    #[tokio::test]
    async fn cf038_retry_does_not_retire_another_target_or_unproven_failure() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(3)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let permit = claimed_update_permit(
            &pool,
            "update-retry-scope",
            "owner",
            TARGET_VERSION,
            TARGET_BUILD,
        )
        .await;
        admit_update_install(
            &pool,
            Some(&permit),
            TARGET_VERSION,
            TARGET_BUILD,
            CURRENT_VERSION,
            CURRENT_BUILD,
            1_000,
        )
        .await
        .unwrap();
        observe_latest_update_install(&pool, CURRENT_VERSION, CURRENT_BUILD, 1_500)
            .await
            .unwrap();
        assert!(!retire_failed_update_attempt(
            &pool,
            "1.81.0",
            TARGET_BUILD,
            CURRENT_VERSION,
            CURRENT_BUILD,
            2_000
        )
        .await
        .unwrap());
        assert!(!retire_failed_update_attempt(
            &pool,
            TARGET_VERSION,
            TARGET_BUILD,
            CURRENT_VERSION,
            TARGET_BUILD,
            2_500
        )
        .await
        .unwrap());
        assert!(retire_failed_update_attempt(
            &pool,
            TARGET_VERSION,
            TARGET_BUILD,
            CURRENT_VERSION,
            CURRENT_BUILD,
            3_000
        )
        .await
        .unwrap());
    }

    #[test]
    fn cf038_lock_screen_blocks_even_otherwise_idle_restart() {
        let status = UpdateSafetyStatus {
            locked: true,
            ..Default::default()
        }
        .evaluate();
        assert!(!status.safe_to_restart);
    }

    #[test]
    fn cf038_consent_is_single_use_and_bound_to_exact_turns_and_build() {
        use super::ForceConsent;
        let mut consent = ForceConsent::default();
        let first = super::StopFlag::default();
        let second = super::StopFlag::default();
        let offer = |consent: &mut ForceConsent| {
            consent.offer(TARGET_VERSION, TARGET_BUILD, vec![first.clone()])
        };
        let token = offer(&mut consent);
        assert_eq!(offer(&mut consent), token);
        assert!(!consent.accept(
            &token,
            TARGET_VERSION,
            CURRENT_BUILD,
            std::slice::from_ref(&first)
        ));
        let token = offer(&mut consent);
        assert!(!consent.accept(
            &token,
            TARGET_VERSION,
            TARGET_BUILD,
            std::slice::from_ref(&second)
        ));
        let token = offer(&mut consent);
        assert!(consent.accept(
            &token,
            TARGET_VERSION,
            TARGET_BUILD,
            std::slice::from_ref(&first)
        ));
        assert!(!consent.accept(
            &token,
            TARGET_VERSION,
            TARGET_BUILD,
            std::slice::from_ref(&first)
        ));
    }

    #[test]
    fn restart_is_safe_only_when_every_runtime_owner_is_idle() {
        assert!(UpdateSafetyStatus::default().evaluate().safe_to_restart);

        for active_owner in [
            UpdateSafetyStatus {
                active_chat_turns: 1,
                ..UpdateSafetyStatus::default()
            },
            UpdateSafetyStatus {
                active_task_schedulers: 1,
                ..UpdateSafetyStatus::default()
            },
            UpdateSafetyStatus {
                active_delivery_leases: 1,
                ..UpdateSafetyStatus::default()
            },
            UpdateSafetyStatus {
                active_objective_leases: 1,
                ..UpdateSafetyStatus::default()
            },
            UpdateSafetyStatus {
                pending_permissions: 1,
                ..UpdateSafetyStatus::default()
            },
            UpdateSafetyStatus {
                managed_browser_sessions: 1,
                ..UpdateSafetyStatus::default()
            },
            UpdateSafetyStatus {
                terminal_sessions: 1,
                ..UpdateSafetyStatus::default()
            },
        ] {
            assert!(!active_owner.evaluate().safe_to_restart);
        }
    }

    #[tokio::test]
    async fn only_mutation_capable_unexpired_delivery_leases_block_restart() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE delivery_runs (
                id TEXT PRIMARY KEY,
                status TEXT NOT NULL,
                lease_owner TEXT,
                lease_expires_at INTEGER,
                claim_epoch INTEGER NOT NULL,
                reconciled_claim_epoch INTEGER NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        for (id, status, owner, expiry, claim_epoch, reconciled_claim_epoch) in [
            ("active", "waiting", Some("worker"), Some(2_000_i64), 3, 3),
            (
                "observe-only-takeover",
                "platform_incident",
                Some("observer"),
                Some(2_000_i64),
                708,
                2,
            ),
            (
                "legacy-zero-epoch",
                "waiting",
                Some("legacy-owner"),
                Some(2_000_i64),
                0,
                0,
            ),
            ("expired", "waiting", Some("worker"), Some(999_i64), 3, 3),
            ("done", "completed", Some("worker"), Some(2_000_i64), 3, 3),
            ("failed", "failed", Some("worker"), Some(2_000_i64), 3, 3),
            (
                "cancelled",
                "cancelled",
                Some("worker"),
                Some(2_000_i64),
                3,
                3,
            ),
            (
                "rejected",
                "rejected",
                Some("worker"),
                Some(2_000_i64),
                3,
                3,
            ),
            ("unowned", "waiting", None, Some(2_000_i64), 3, 3),
        ] {
            sqlx::query(
                "INSERT INTO delivery_runs
                 (id,status,lease_owner,lease_expires_at,claim_epoch,reconciled_claim_epoch)
                 VALUES (?,?,?,?,?,?)",
            )
            .bind(id)
            .bind(status)
            .bind(owner)
            .bind(expiry)
            .bind(claim_epoch)
            .bind(reconciled_claim_epoch)
            .execute(&pool)
            .await
            .unwrap();
        }

        assert_eq!(count_active_delivery_leases(&pool, 1_000).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn durable_unleased_waits_do_not_block_restart() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE objectives (
                id TEXT PRIMARY KEY,
                status TEXT NOT NULL,
                domain TEXT NOT NULL,
                recovery_owner TEXT,
                remediation_id TEXT,
                lease_owner TEXT,
                lease_expires_at INTEGER
            );
            CREATE TABLE objective_remediations (
                id TEXT PRIMARY KEY,
                objective_id TEXT NOT NULL,
                binding_id TEXT,
                domain TEXT NOT NULL,
                status TEXT NOT NULL,
                lease_owner TEXT,
                lease_expires_at INTEGER,
                attempt_index INTEGER NOT NULL
            );
            CREATE TABLE objective_bindings (
                id TEXT PRIMARY KEY,
                objective_id TEXT NOT NULL,
                domain TEXT NOT NULL,
                resource_kind TEXT NOT NULL,
                resource_id TEXT NOT NULL,
                resource_generation INTEGER NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();

        for (id, status) in [
            ("active-without-runtime-owner", "active"),
            ("expired-system-lease", "waiting_system"),
            ("waiting-core-input", "waiting_core_input"),
            ("waiting-authorization", "waiting_authorization"),
            ("waiting-business", "waiting_business_decision"),
            ("legacy-orphan", "legacy_orphan"),
            ("completed", "completed"),
            ("cancelled", "cancelled"),
        ] {
            sqlx::query(
                "INSERT INTO objectives
                 (id,status,domain,recovery_owner,remediation_id,lease_owner,lease_expires_at)
                 VALUES (?,?,'tool',NULL,NULL,NULL,NULL)",
            )
            .bind(id)
            .bind(status)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "UPDATE objectives
             SET recovery_owner='objective-supervisor:tool', lease_owner='expired-owner',
                 lease_expires_at=999
             WHERE id='expired-system-lease'",
        )
        .execute(&pool)
        .await
        .unwrap();

        assert_eq!(count_nonterminal_objectives(&pool).await.unwrap(), 6);
        let blockers = load_objective_blockers(&pool, 1_000, None, TARGET_VERSION, TARGET_BUILD)
            .await
            .unwrap();
        assert_eq!(blockers.count, 0);
        assert!(blockers.owners.is_empty());
        assert!(
            UpdateSafetyStatus {
                active_objective_leases: blockers.count,
                ..UpdateSafetyStatus::default()
            }
            .evaluate()
            .safe_to_restart
        );
    }

    #[tokio::test]
    async fn exact_claimed_update_is_exempt_but_other_live_objective_leases_block() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE objectives (
                id TEXT PRIMARY KEY,
                status TEXT NOT NULL,
                domain TEXT NOT NULL,
                recovery_owner TEXT,
                remediation_id TEXT,
                lease_owner TEXT,
                lease_expires_at INTEGER
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE objective_remediations (
                id TEXT PRIMARY KEY,
                objective_id TEXT NOT NULL,
                binding_id TEXT,
                domain TEXT NOT NULL,
                status TEXT NOT NULL,
                lease_owner TEXT,
                lease_expires_at INTEGER,
                attempt_index INTEGER NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE objective_bindings (
                id TEXT PRIMARY KEY,
                objective_id TEXT NOT NULL,
                domain TEXT NOT NULL,
                resource_kind TEXT NOT NULL,
                resource_id TEXT NOT NULL,
                resource_generation INTEGER NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();

        for (id, status, domain, recovery_owner, remediation_id, lease_owner) in [
            (
                "update-self",
                "waiting_system",
                "update",
                Some("objective-supervisor:update"),
                Some("remediation-update"),
                Some("update-owner"),
            ),
            (
                "chat-active-stream-closed",
                "active",
                "chat",
                Some("objective-supervisor:chat"),
                None,
                None,
            ),
            (
                "chat-active-with-lease",
                "active",
                "chat",
                Some("objective-supervisor:chat"),
                None,
                Some("chat-owner"),
            ),
            (
                "provider-waiting",
                "waiting_system",
                "provider",
                Some("objective-supervisor:provider"),
                Some("remediation-provider"),
                Some("provider-owner"),
            ),
            ("core-input", "waiting_core_input", "auth", None, None, None),
        ] {
            sqlx::query(
                "INSERT INTO objectives
                 (id,status,domain,recovery_owner,remediation_id,lease_owner,lease_expires_at)
                 VALUES (?,?,?,?,?,?,?)",
            )
            .bind(id)
            .bind(status)
            .bind(domain)
            .bind(recovery_owner)
            .bind(remediation_id)
            .bind(lease_owner)
            .bind(lease_owner.map(|_| 2_000_i64))
            .execute(&pool)
            .await
            .unwrap();
        }
        for (id, objective_id, binding_id, domain, owner, epoch) in [
            (
                "remediation-update",
                "update-self",
                Some("binding-update"),
                "update",
                "update-owner",
                7_i64,
            ),
            (
                "remediation-provider",
                "provider-waiting",
                None,
                "provider",
                "provider-owner",
                2_i64,
            ),
        ] {
            sqlx::query(
                "INSERT INTO objective_remediations
                 (id,objective_id,binding_id,domain,status,lease_owner,lease_expires_at,attempt_index)
                 VALUES (?,?,?,?, 'claimed', ?, 2000, ?)",
            )
            .bind(id)
            .bind(objective_id)
            .bind(binding_id)
            .bind(domain)
            .bind(owner)
            .bind(epoch)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO objective_bindings
             (id,objective_id,domain,resource_kind,resource_id,resource_generation)
             VALUES ('binding-update','update-self','update','app_update_target',?,3)",
        )
        .bind(update_target_resource_id("1.80.0", "build-18000"))
        .execute(&pool)
        .await
        .unwrap();

        let permit = UpdateClaimPermit {
            objective_id: "update-self".into(),
            remediation_id: "remediation-update".into(),
            owner: "update-owner".into(),
            claim_epoch: 7,
            binding_id: "binding-update".into(),
            resource_generation: 3,
        };

        let mismatched_target =
            load_objective_blockers(&pool, 1_000, Some(&permit), "1.80.1", "build-18001")
                .await
                .unwrap();
        assert_eq!(
            mismatched_target.count, 3,
            "all three unexpired Objective leases are live restart blockers"
        );

        let blockers =
            load_objective_blockers(&pool, 1_000, Some(&permit), "1.80.0", "build-18000")
                .await
                .unwrap();

        assert_eq!(blockers.count, 2);
        assert_eq!(
            blockers.owners,
            vec![
                "objective-supervisor:chat".to_string(),
                "objective-supervisor:provider".to_string(),
            ]
        );
    }

    async fn force_exhausted_update(pool: &sqlx::SqlitePool, objective_id: &str) {
        sqlx::query(
            "UPDATE objective_remediations
             SET status='superseded', lease_owner=NULL, lease_expires_at=NULL
             WHERE objective_id=?",
        )
        .bind(objective_id)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE objectives
             SET status='waiting_core_input', decision_type='core_input_required',
                 requires_user_action=1, request_key=?, failure_code=?,
                 recovery_owner=NULL, remediation_id=NULL,
                 next_observation_at=NULL, lease_owner=NULL, lease_expires_at=NULL
             WHERE id=?",
        )
        .bind(format!("{TECHNICAL_RECOVERY_EXHAUSTED}:{objective_id}"))
        .bind(TECHNICAL_RECOVERY_EXHAUSTED)
        .bind(objective_id)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn exact_exhausted_update_is_rearmed_in_a_fresh_recovery_generation() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(5)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let objective_id = ensure_update_objective(&pool, TARGET_VERSION, TARGET_BUILD)
            .await
            .unwrap();
        force_exhausted_update(&pool, &objective_id).await;

        let recovered_id = ensure_update_objective(&pool, TARGET_VERSION, TARGET_BUILD)
            .await
            .unwrap();
        assert_eq!(recovered_id, objective_id);
        let recovered = ObjectiveStore::new(pool.clone())
            .get(&objective_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(recovered.status, ObjectiveStatus::WaitingSystem);
        assert_eq!(recovered.recovery_generation, 1);
        assert!(recovered.remediation_id.is_some());
        assert!(!recovered.requires_user_action);
    }

    #[tokio::test]
    async fn exhausted_old_update_target_is_audibly_superseded_by_the_new_target() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(5)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let old_id = ensure_update_objective(&pool, TARGET_VERSION, TARGET_BUILD)
            .await
            .unwrap();
        force_exhausted_update(&pool, &old_id).await;

        let next_build = "cccccccccccccccccccccccccccccccccccccccc";
        let next_id = ensure_update_objective(&pool, "1.81.0", next_build)
            .await
            .unwrap();
        assert_ne!(next_id, old_id);
        let store = ObjectiveStore::new(pool.clone());
        assert_eq!(
            store.get(&old_id).await.unwrap().unwrap().status,
            ObjectiveStatus::LegacyOrphan
        );
        assert_eq!(
            store.get(&next_id).await.unwrap().unwrap().status,
            ObjectiveStatus::WaitingSystem
        );
    }

    #[tokio::test]
    async fn expired_update_claim_is_neither_exempt_nor_a_live_blocker() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE objectives (
                id TEXT PRIMARY KEY, status TEXT NOT NULL, domain TEXT NOT NULL,
                recovery_owner TEXT, remediation_id TEXT, lease_owner TEXT,
                lease_expires_at INTEGER
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE objective_remediations (
                id TEXT PRIMARY KEY, objective_id TEXT NOT NULL, binding_id TEXT,
                domain TEXT NOT NULL,
                status TEXT NOT NULL,
                lease_owner TEXT, lease_expires_at INTEGER, attempt_index INTEGER NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE objective_bindings (
                id TEXT PRIMARY KEY, objective_id TEXT NOT NULL, domain TEXT NOT NULL,
                resource_kind TEXT NOT NULL, resource_id TEXT NOT NULL,
                resource_generation INTEGER NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO objectives VALUES
             ('update-self','waiting_system','update','objective-supervisor:update',
              'remediation-update','update-owner',900)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO objective_remediations VALUES
             ('remediation-update','update-self','binding-update','update',
              'claimed','update-owner',900,7)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO objective_bindings VALUES
             ('binding-update','update-self','update','app_update_target',?,3)",
        )
        .bind(update_target_resource_id("1.80.0", "build-18000"))
        .execute(&pool)
        .await
        .unwrap();

        let blockers = load_objective_blockers(
            &pool,
            1_000,
            Some(&UpdateClaimPermit {
                objective_id: "update-self".into(),
                remediation_id: "remediation-update".into(),
                owner: "update-owner".into(),
                claim_epoch: 7,
                binding_id: "binding-update".into(),
                resource_generation: 3,
            }),
            "1.80.0",
            "build-18000",
        )
        .await
        .unwrap();
        assert_eq!(blockers.exempt_objective_id, None);
        assert_eq!(
            blockers.count, 0,
            "an expired claim cannot exempt itself or impersonate live work"
        );
    }

    #[tokio::test]
    async fn startup_observation_reconciles_exact_build_without_blind_replay() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(5)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let permit = claimed_update_permit(
            &pool,
            "objective-update-observe",
            "update-observe-owner",
            TARGET_VERSION,
            TARGET_BUILD,
        )
        .await;

        let first = admit_update_install(
            &pool,
            Some(&permit),
            TARGET_VERSION,
            TARGET_BUILD,
            CURRENT_VERSION,
            CURRENT_BUILD,
            1_000,
        )
        .await
        .unwrap();
        assert!(matches!(
            &first,
            UpdateInstallAdmission::InstallPermitted(_)
        ));
        assert_eq!(
            first.view().objective_id.as_deref(),
            Some(permit.objective_id.as_str())
        );

        let in_flight = admit_update_install(
            &pool,
            Some(&permit),
            TARGET_VERSION,
            TARGET_BUILD,
            CURRENT_VERSION,
            CURRENT_BUILD,
            2_000,
        )
        .await
        .unwrap();
        assert!(matches!(in_flight, UpdateInstallAdmission::StillUnknown(_)));

        let reconciled = observe_latest_update_install(&pool, TARGET_VERSION, TARGET_BUILD, 3_000)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reconciled.state, UpdateInstallState::Applied);
        assert_eq!(reconciled.target_version, TARGET_VERSION);
        assert_eq!(reconciled.target_build, TARGET_BUILD);
    }

    #[tokio::test]
    async fn definitely_not_applied_reauthorizes_only_the_current_exact_claim_once() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(5)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let permit = claimed_update_permit(
            &pool,
            "objective-update-retry",
            "update-owner",
            TARGET_VERSION,
            TARGET_BUILD,
        )
        .await;

        let first = admit_update_install(
            &pool,
            Some(&permit),
            TARGET_VERSION,
            TARGET_BUILD,
            CURRENT_VERSION,
            CURRENT_BUILD,
            1_000,
        )
        .await
        .unwrap();
        assert!(matches!(first, UpdateInstallAdmission::InstallPermitted(_)));

        let observed = observe_latest_update_install(&pool, CURRENT_VERSION, CURRENT_BUILD, 1_500)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observed.state, UpdateInstallState::DefinitelyNotApplied);

        let one_recovery = admit_update_install(
            &pool,
            Some(&permit),
            TARGET_VERSION,
            TARGET_BUILD,
            CURRENT_VERSION,
            CURRENT_BUILD,
            2_000,
        )
        .await
        .unwrap();
        assert!(
            matches!(one_recovery, UpdateInstallAdmission::InstallPermitted(_)),
            "an exact live claim may retry once when the installed identity is still exactly the pre-install build"
        );

        let exhausted = admit_update_install(
            &pool,
            Some(&permit),
            TARGET_VERSION,
            TARGET_BUILD,
            CURRENT_VERSION,
            CURRENT_BUILD,
            3_000,
        )
        .await
        .unwrap();
        assert!(!matches!(
            exhausted,
            UpdateInstallAdmission::InstallPermitted(_)
        ));
    }

    #[tokio::test]
    async fn a_third_installed_identity_is_conflict_and_never_reauthorized() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(5)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let permit = claimed_update_permit(
            &pool,
            "objective-update-conflict",
            "update-owner",
            TARGET_VERSION,
            TARGET_BUILD,
        )
        .await;
        admit_update_install(
            &pool,
            Some(&permit),
            TARGET_VERSION,
            TARGET_BUILD,
            CURRENT_VERSION,
            CURRENT_BUILD,
            1_000,
        )
        .await
        .unwrap();

        let observed = observe_latest_update_install(
            &pool,
            "1.79.5",
            "cccccccccccccccccccccccccccccccccccccccc",
            1_500,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(observed.state, UpdateInstallState::Conflict);

        let conflict = admit_update_install(
            &pool,
            Some(&permit),
            TARGET_VERSION,
            TARGET_BUILD,
            "1.79.5",
            "cccccccccccccccccccccccccccccccccccccccc",
            2_000,
        )
        .await
        .unwrap();
        assert_eq!(format!("{:?}", conflict.state()), "Conflict");
        assert!(!matches!(
            conflict,
            UpdateInstallAdmission::InstallPermitted(_)
        ));
    }

    /// M239: an attempt that ended without installing must not fence every later
    /// release; it is the reason an idle Windows app sat in the queue with no exit.
    #[tokio::test]
    async fn a_failed_attempt_on_an_old_target_does_not_block_a_newer_target() {
        for (current_version, current_build) in [
            (CURRENT_VERSION, CURRENT_BUILD),
            // The user installed a build by hand after the attempt failed.
            ("1.79.5", "cccccccccccccccccccccccccccccccccccccccc"),
        ] {
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(5)
                .connect("sqlite::memory:")
                .await
                .unwrap();
            let old = claimed_update_permit(&pool, "update-old", "owner", TARGET_VERSION, TARGET_BUILD).await;
            admit_update_install(&pool, Some(&old), TARGET_VERSION, TARGET_BUILD, CURRENT_VERSION, CURRENT_BUILD, 1_000)
                .await
                .unwrap();
            observe_latest_update_install(&pool, current_version, current_build, 1_500)
                .await
                .unwrap();

            let next_build = "dddddddddddddddddddddddddddddddddddddddd";
            let next = claimed_update_permit(&pool, "update-next", "owner", "1.81.0", next_build).await;
            let admission = admit_update_install(&pool, Some(&next), "1.81.0", next_build, current_version, current_build, 2_000)
                .await
                .unwrap();
            assert!(matches!(admission, UpdateInstallAdmission::InstallPermitted(_)));
            let retired: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM update_install_receipts_retired WHERE target_version=?",
            )
            .bind(TARGET_VERSION)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(retired, 1, "the failed attempt stays on record");
        }
    }

    #[tokio::test]
    async fn an_attempt_still_in_flight_keeps_fencing_a_newer_target() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(5)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let old = claimed_update_permit(&pool, "update-old", "owner", TARGET_VERSION, TARGET_BUILD).await;
        admit_update_install(&pool, Some(&old), TARGET_VERSION, TARGET_BUILD, CURRENT_VERSION, CURRENT_BUILD, 1_000)
            .await
            .unwrap();
        let next_build = "dddddddddddddddddddddddddddddddddddddddd";
        let next = claimed_update_permit(&pool, "update-next", "owner", "1.81.0", next_build).await;
        let admission = admit_update_install(&pool, Some(&next), "1.81.0", next_build, CURRENT_VERSION, CURRENT_BUILD, 2_000)
            .await
            .unwrap();
        assert!(!matches!(admission, UpdateInstallAdmission::InstallPermitted(_)));
        assert!(!retire_failed_update_attempt(&pool, TARGET_VERSION, TARGET_BUILD, CURRENT_VERSION, CURRENT_BUILD, 3_000).await.unwrap());
    }

    #[tokio::test]
    async fn user_retry_reopens_an_attempt_that_used_up_its_automatic_retry() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(5)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let permit = claimed_update_permit(&pool, "update-retry", "owner", TARGET_VERSION, TARGET_BUILD).await;
        let admit = |now| admit_update_install(&pool, Some(&permit), TARGET_VERSION, TARGET_BUILD, CURRENT_VERSION, CURRENT_BUILD, now);
        admit(1_000).await.unwrap();
        observe_latest_update_install(&pool, CURRENT_VERSION, CURRENT_BUILD, 1_100).await.unwrap();
        admit(2_000).await.unwrap();
        observe_latest_update_install(&pool, CURRENT_VERSION, CURRENT_BUILD, 2_100).await.unwrap();
        assert!(!matches!(admit(3_000).await.unwrap(), UpdateInstallAdmission::InstallPermitted(_)));

        assert!(retire_failed_update_attempt(&pool, TARGET_VERSION, TARGET_BUILD, CURRENT_VERSION, CURRENT_BUILD, 4_000).await.unwrap());
        assert!(matches!(admit(5_000).await.unwrap(), UpdateInstallAdmission::InstallPermitted(_)));
    }

    #[tokio::test]
    async fn a_newer_target_replaces_an_old_target_only_when_nothing_is_running_it() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(5)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let old_id = ensure_update_objective(&pool, TARGET_VERSION, TARGET_BUILD).await.unwrap();
        let store = ObjectiveStore::new(pool.clone());
        assert_eq!(store.get(&old_id).await.unwrap().unwrap().status, ObjectiveStatus::WaitingSystem);

        let next_build = "cccccccccccccccccccccccccccccccccccccccc";
        let next_id = ensure_update_objective(&pool, "1.81.0", next_build).await.unwrap();
        assert_ne!(next_id, old_id);
        assert_eq!(store.get(&old_id).await.unwrap().unwrap().status, ObjectiveStatus::LegacyOrphan);
        let open: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM objective_remediations
             WHERE objective_id=? AND status NOT IN ('superseded','completed','failed')",
        )
        .bind(&old_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(open, 0, "the replaced target must not be claimable again");

        let claimed = store.claim_due_remediations("owner", 1, 60_000).await.unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].objective.id, next_id);
        let third = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        assert!(
            ensure_update_objective(&pool, "1.82.0", third).await.is_err(),
            "a target a worker holds right now cannot be swapped out"
        );
    }
}
