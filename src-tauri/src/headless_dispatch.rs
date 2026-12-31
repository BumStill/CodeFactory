// SPDX-License-Identifier: Apache-2.0
//! U34 / CF-HDE-*: the local-only headless dispatch entry.
//!
//! ## Why this exists
//!
//! On macOS the whole window-level Accessibility surface (menu items, synthetic
//! clicks, keystrokes) stops working the moment the screen locks: the OS refuses
//! `AXUIElement` actions with "actions need the screen unlocked". The native
//! menu bar added for M7 is therefore *not* reachable from an overnight
//! orchestrator — an unattended run silently stalls until a human unlocks.
//!
//! This module is the missing input surface: a **local-only** request channel
//! that the running app accepts while the screen is locked and the window is on
//! another display. It is deliberately transport-only. It does not decide what a
//! task may do — it hands the request to the same machinery GUI input uses, so
//! there is no bypass channel (CF-HDE-R3).
//!
//! ## Threat model (short form; the PR carries the long form)
//!
//! *Who can call it.* Only a process running as the **same OS user** on the
//! **same machine**. The channel is a `0600` Unix domain socket inside the
//! app's private data directory. No TCP/UDP listener is ever opened, so there is
//! no address another machine could reach (CF-HDE-R2).
//!
//! *What it protects against.* Another local user, a socket someone else
//! replaced, a world/group-accessible socket, a group/world-writable parent
//! directory, a non-socket path, and a `tcp://` "address" are all rejected
//! before a single byte of the body is interpreted.
//!
//! *What it deliberately does NOT do.* It never infers delivery authorization
//! from the wording of a message. `delivery_authorized` is a required structured
//! boolean field; absent means the request does not even parse (M48).

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Stable identifier for this entry point, used in the audit log and as the
/// session-visible source marker (CF-HDE-R4).
pub const DISPATCH_SOURCE: &str = "local_task_entry";

/// Permission modes the app accepts (mirrors `menu_spec::PERMISSION_MODES`).
pub const PERMISSION_MODES: [&str; 3] = ["safe", "standard", "trusted"];

/// Delivery directions a `send` may take (CF-HDE-R8). Mirrors the interface's
/// Enter (`steer`) / ⌘Enter (`queue`) semantics, and `desktopDispatch.ts`'s
/// `DISPATCH_SEND_MODES`. Absent means `steer` — the interface's unmodified
/// Enter. Accepting one more value here widens nothing: the destination is
/// still decided by the interface against the same turn-admission rules.
pub const SEND_MODES: [&str; 2] = ["steer", "queue"];

/// Largest request line we will read, so a hostile client cannot make the
/// server allocate unbounded memory over the socket.
pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;

// ---------------------------------------------------------------------------
// Protocol
// ---------------------------------------------------------------------------

/// One dispatch request. `deny_unknown_fields` is load-bearing: a typo in a
/// field name must fail loudly instead of silently dropping the field (which,
/// for `delivery_authorized`, would be a security-relevant silent default).
///
/// `delivery_authorized` intentionally has **no** serde default. A request that
/// does not state it explicitly does not deserialize at all.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchReleaseUrgency { Immediate, Default, Hold }

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    /// CF-HDE-R1: create a session in a named project and send the first message.
    CreateAndSend {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_request_id: Option<String>,
        #[serde(default)]
        subscription_only: bool,
        project: String,
        message: String,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        permission_mode: Option<String>,
        delivery_authorized: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        release_urgency: Option<DispatchReleaseUrgency>,
    },
    /// CF-HDE-R1: send a message to an existing session.
    ///
    /// CF-HDE-R8: `mode` chooses the direction when a run is already in flight
    /// — `steer` interjects into it (the interface's Enter), `queue` defers to
    /// after it (the interface's ⌘Enter). Absent defaults to `steer`. When the
    /// session is idle both mean "start the next turn now".
    Send {
        session_id: String,
        message: String,
        #[serde(default)]
        mode: Option<String>,
        delivery_authorized: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        release_urgency: Option<DispatchReleaseUrgency>,
    },
    /// CF-HDE-R1: set the session's permission mode.
    SetPermission {
        session_id: String,
        permission_mode: String,
    },
    /// CF-HDE-R1: query objective state / latest reply summary / PR number.
    Status { session_id: String },
    /// Current turn state only. No transcript, event cursor or delivery claim.
    StatusBatch { session_ids: Vec<String> },
    /// Incremental turn-state delta with explicit resnapshot fallback on cursor
    /// expiry, restart, or session-set change. Read-only; no transcript/paths.
    StatusDelta {
        session_ids: Vec<String>,
        #[serde(default)]
        cursor: Option<String>,
    },
    /// Explicit acceptance; does not authorize execution or remote mutations.
    /// `objective_id` disambiguates a session that holds several merged
    /// objectives awaiting acceptance.
    CloseObjective {
        session_id: String,
        outcome: String,
        #[serde(default)]
        objective_id: Option<String>,
    },
    /// CF-HDE-R6: pick or change the model (session-scoped, or the default).
    SetModel {
        #[serde(default)]
        session_id: Option<String>,
        model: String,
    },
    /// CF-HDE-R6 (M27): switch the session shown in the GUI.
    SwitchSession { session_id: String },
    /// CF-HDE-R6: stop the current run.
    Stop {
        #[serde(default)]
        session_id: Option<String>,
    },
    /// CF-HDE-R6: list pending approval requests.
    ListApprovals {},
    /// M291/R4: inspect queued, delivered and failed messages, including deleted sessions.
    ListQueuedMessages {
        #[serde(default)]
        session_id: Option<String>,
    },
    /// PM1-R5: persistent project-PM background entry points.
    PmSend { project: Option<String>, request_id: String, message: String },
    PmStatus { project: Option<String> },
    PmListDecisions { project: Option<String> },
    /// CF-HDE-R6: approve/deny one pending request. Approving still goes
    /// through the same permission rules — this is not a blanket grant.
    ///
    /// M265: `note` is the optional sentence the user attaches to the decision
    /// ("don't hard reset, keep the stash"). It travels with the decision so
    /// the model reads one refusal with its reason. It is commentary only and
    /// never widens what was approved.
    ResolveApproval {
        approval_id: String,
        approve: bool,
        #[serde(default)]
        note: Option<String>,
    },
    /// CF-HDE-R6 (M42): move the main window back to the main display.
    FocusMainDisplay {},
    /// CF-BLD-R4: reclaim what is safe to reclaim from the build cache
    /// (caches of tasks that already ended, then the long-orphaned
    /// backlog, then the ceiling). It runs the exact command the
    /// Resources panel's button runs, so an orchestrator can do it with
    /// the screen locked. It takes no fields at all — nothing here can be
    /// talked into deleting a cache by the wording of a message.
    CleanBuildCache {},
    /// CF-QUOTA-R2: read the same subscription status as Settings.
    SetSessionUsageWindowOverride { session_id: String, ignore: bool },
    GetUsageWindows {},
    SetUsageWindow { endpoint: String, #[serde(default)] model: Option<String>, rule: Option<crate::agent::usage_windows::UsageWindow> },
    GetQuota {},
    UsageStatus {},
    /// M286/R8: read-only model catalog through the lock-screen-safe local entry.
    /// The response contains model ids and prices only.
    ListModels { #[serde(default)] endpoint: Option<String> },
    RefreshModels {},
    /// CF-QUOTA-R2: partial per-endpoint cap update; no paid endpoint changes.
    SetQuotaCap {
        endpoint: String,
        #[serde(default, deserialize_with = "deserialize_quota_cap")]
        five_hour_percent: Option<u8>,
        #[serde(default, deserialize_with = "deserialize_quota_cap")]
        weekly_percent: Option<u8>,
    },
}

fn deserialize_quota_cap<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<u8>, D::Error> {
    u8::deserialize(deserializer).map(Some)
}

/// Failure codes the interface may hand back through `Response::error`
/// (CF-HDE-R0 / R7). `not_found` is how a request whose `session_id` cannot be
/// located fails — never by silently falling back to whatever the interface is
/// showing; `delivery_failed` is how a `send` that could not actually start a
/// turn fails instead of reporting ok. Kept in one testable place so the
/// protocol's vocabulary cannot drift between the two languages.
pub const INTERFACE_ERROR_CODES: [&str; 4] =
    ["invalid_request", "denied", "not_found", "delivery_failed"];

/// A machine-readable failure. `code` is stable so a client can branch on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
}

impl ErrorBody {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self {
            code: "invalid_request".into(),
            message: message.into(),
        }
    }
    pub fn denied(message: impl Into<String>) -> Self {
        Self {
            code: "denied".into(),
            message: message.into(),
        }
    }
    pub fn not_found(message: impl Into<String>) -> Self {
        Self {
            code: "not_found".into(),
            message: message.into(),
        }
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            code: "internal".into(),
            message: message.into(),
        }
    }
}

/// One dispatch response. Always exactly one JSON line back to the client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorBody>,
}

impl Response {
    pub fn ok(result: serde_json::Value) -> Self {
        Self {
            ok: true,
            result: Some(result),
            error: None,
        }
    }
    pub fn failed(error: ErrorBody) -> Self {
        Self {
            ok: false,
            result: None,
            error: Some(error),
        }
    }
}

/// Parse and validate one raw request line.
///
/// Validation is fail-closed: anything the entry point cannot fully understand
/// is rejected here, before the host is asked to do anything.
pub fn parse_request(raw: &str) -> Result<Request, ErrorBody> {
    let request: Request = serde_json::from_str(raw)
        .map_err(|error| ErrorBody::invalid(format!("malformed dispatch request: {error}")))?;
    validate_and_normalize(request)
}

fn validate_and_normalize(mut request: Request) -> Result<Request, ErrorBody> {
    validate_request(&request)?;
    if let Request::ResolveApproval { note, .. } = &mut request {
        // Validation proved the length; normalization makes what reaches the
        // model identical no matter which entrance the note came through.
        *note = crate::agent::permission_intent::normalize_permission_note(note.take())
            .map_err(ErrorBody::invalid)?;
    }
    Ok(request)
}

fn require_non_empty(field: &str, value: &str) -> Result<(), ErrorBody> {
    if value.trim().is_empty() {
        return Err(ErrorBody::invalid(format!("{field} must not be empty")));
    }
    Ok(())
}

fn require_permission_mode(mode: &str) -> Result<(), ErrorBody> {
    if PERMISSION_MODES.contains(&mode) {
        Ok(())
    } else {
        Err(ErrorBody::invalid(format!(
            "permission_mode must be one of {}",
            PERMISSION_MODES.join(", ")
        )))
    }
}

fn require_send_mode(mode: &str) -> Result<(), ErrorBody> {
    if SEND_MODES.contains(&mode) {
        Ok(())
    } else {
        Err(ErrorBody::invalid(format!(
            "mode must be one of {}",
            SEND_MODES.join(", ")
        )))
    }
}

/// Field-level validation shared by the socket server and the CLI client, so a
/// bad request is refused before it reaches the app regardless of direction.
pub fn validate_request(request: &Request) -> Result<(), ErrorBody> {
    match request {
        Request::CreateAndSend {
            client_request_id,
            subscription_only,
            project,
            message,
            model,
            permission_mode,
            ..
        } => {
            if *subscription_only && (client_request_id.is_none() || model.is_some()) {
                return Err(ErrorBody::invalid("subscription_only requires client_request_id and does not accept a model override"));
            }
            if let Some(key) = client_request_id { require_non_empty("client_request_id", key)?; }
            require_non_empty("project", project)?;
            require_non_empty("message", message)?;
            if let Some(model) = model {
                require_non_empty("model", model)?;
            }
            if let Some(mode) = permission_mode {
                require_permission_mode(mode)?;
            }
        }
        Request::Send {
            session_id,
            message,
            mode,
            ..
        } => {
            require_non_empty("session_id", session_id)?;
            require_non_empty("message", message)?;
            if let Some(mode) = mode {
                require_send_mode(mode)?;
            }
        }
        Request::SetPermission {
            session_id,
            permission_mode,
        } => {
            require_non_empty("session_id", session_id)?;
            require_permission_mode(permission_mode)?;
        }
        Request::CloseObjective {
            session_id,
            outcome,
            objective_id,
        } => {
            require_non_empty("session_id", session_id)?;
            if outcome != "accepted" { return Err(ErrorBody::invalid("outcome must be accepted")); }
            if let Some(objective_id) = objective_id {
                require_non_empty("objective_id", objective_id)?;
            }
        }
        Request::Status { session_id } => require_non_empty("session_id", session_id)?,
        Request::StatusBatch { session_ids } => {
            if !(1..=200).contains(&session_ids.len()) {
                return Err(ErrorBody::invalid("status_batch requires 1 to 200 session_ids"));
            }
            for id in session_ids {
                require_non_empty("session_id", id)?;
            }
        }
        Request::StatusDelta { session_ids, cursor } => {
            if !(1..=200).contains(&session_ids.len()) {
                return Err(ErrorBody::invalid("status_delta requires 1 to 200 session_ids"));
            }
            for id in session_ids {
                require_non_empty("session_id", id)?;
            }
            if let Some(cursor) = cursor {
                if cursor.is_empty()
                    || cursor.len() > 128
                    || !cursor.bytes().all(|b| b.is_ascii_graphic())
                {
                    return Err(ErrorBody::invalid(
                        "cursor must be 1 to 128 printable non-whitespace ASCII characters",
                    ));
                }
            }
        }
        Request::SetModel { session_id, model } => {
            require_non_empty("model", model)?;
            if let Some(session_id) = session_id {
                require_non_empty("session_id", session_id)?;
            }
        }
        Request::SwitchSession { session_id } => require_non_empty("session_id", session_id)?,
        Request::Stop { session_id } => {
            if let Some(session_id) = session_id {
                require_non_empty("session_id", session_id)?;
            }
        }
        Request::ListApprovals {} => {}
        Request::ListQueuedMessages { session_id } => {
            if let Some(session_id) = session_id {
                require_non_empty("session_id", session_id)?;
            }
        }
        Request::PmSend { request_id, message, .. } => {
            require_non_empty("request_id", request_id)?;
            require_non_empty("message", message)?;
        }
        Request::PmStatus { .. } | Request::PmListDecisions { .. } => {},
        Request::ResolveApproval { approval_id, note, .. } => {
            require_non_empty("approval_id", approval_id)?;
            crate::agent::permission_intent::normalize_permission_note(note.clone())
                .map_err(ErrorBody::invalid)?;
        }
        Request::FocusMainDisplay {} => {}
        Request::SetSessionUsageWindowOverride { session_id, .. } => require_non_empty("session_id", session_id)?,
        Request::GetUsageWindows {} => {}
        Request::SetUsageWindow { endpoint, model, rule } => {
            require_non_empty("endpoint", endpoint)?;
            if let Some(model) = model { require_non_empty("model", model)?; }
            if let Some(rule) = rule { rule.validate().map_err(ErrorBody::invalid)?; }
        }
        Request::RefreshModels {} | Request::CleanBuildCache {} | Request::GetQuota {} | Request::UsageStatus {} => {}
        Request::ListModels { endpoint } => {
            if let Some(endpoint) = endpoint { require_non_empty("endpoint", endpoint)?; }
        }
        Request::SetQuotaCap { endpoint, five_hour_percent, weekly_percent } => {
            require_non_empty("endpoint", endpoint)?;
            if five_hour_percent.is_none() && weekly_percent.is_none() {
                return Err(ErrorBody::invalid("at least one quota cap must be supplied"));
            }
            for value in [five_hour_percent, weekly_percent].into_iter().flatten() {
                if !(1..=100).contains(value) {
                    return Err(ErrorBody::invalid("quota caps must be integers from 1 to 100"));
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Admission (CF-HDE-R3)
// ---------------------------------------------------------------------------

/// How delivery (PR / merge / release) was authorized for a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryAuthorization {
    /// The caller stated it in the structured `delivery_authorized` field.
    Explicit,
    /// The caller did not ask for delivery. The run may still do ordinary work.
    NotRequested,
}

/// The admission decision for a submitted message.
///
/// This is the *only* place delivery authorization is decided, and it reads one
/// thing: the structured boolean. The text of the message is never consulted —
/// "please merge the PR" arriving without the field is still `NotRequested`
/// (and, because the field is mandatory, such a request never even parses).
///
/// GUI input and this entry point both land here, which is what makes "same
/// input, identical admission" checkable rather than aspirational.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admission {
    pub delivery: DeliveryAuthorization,
    /// Messages from the entry point always carry this marker so the session can
    /// show where the message came from (CF-HDE-R4).
    pub source: &'static str,
}

pub fn admit(delivery_authorized: bool) -> Admission {
    Admission {
        delivery: if delivery_authorized {
            DeliveryAuthorization::Explicit
        } else {
            DeliveryAuthorization::NotRequested
        },
        source: DISPATCH_SOURCE,
    }
}

// ---------------------------------------------------------------------------
// Audit log (CF-HDE-R4)
// ---------------------------------------------------------------------------

/// One audit record: who / when / which session / the original text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    /// RFC 3339 timestamp of the dispatch.
    pub at: String,
    /// Always [`DISPATCH_SOURCE`]; the field exists so the log stays readable
    /// once other sources are added.
    pub source: String,
    pub operation: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery_authorized: Option<bool>,
    /// Audit only the authorization outcome, never token material.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeline: Option<String>,
}

impl AuditEntry {
    /// Build the "request arrived" record for `request` at `now`.
    pub fn for_request(request: &Request, now: chrono::DateTime<chrono::Utc>) -> Self {
        let mut entry = Self {
            at: now.to_rfc3339(),
            source: DISPATCH_SOURCE.to_string(),
            operation: operation_of(request).to_string(),
            session_id: None,
            project: None,
            message: None,
            delivery_authorized: None,
            tier: Some(request_tier(request).to_string()),
            auth: Some("ok".into()),
            timeline: is_privileged_request(request).then(|| TIMELINE_LOCAL_ENTRY.to_string()),
        };
        match request {
            Request::CreateAndSend {
                project,
                message,
                delivery_authorized,
                ..
            } => {
                entry.project = Some(project.clone());
                entry.message = Some(message.clone());
                entry.delivery_authorized = Some(*delivery_authorized);
            }
            Request::Send {
                session_id,
                message,
                delivery_authorized,
                ..
            } => {
                entry.session_id = Some(session_id.clone());
                entry.message = Some(message.clone());
                entry.delivery_authorized = Some(*delivery_authorized);
            }
            Request::SetPermission { session_id, .. }
            | Request::CloseObjective { session_id, .. }
            | Request::Status { session_id }
            | Request::ListQueuedMessages { session_id: Some(session_id) }
            | Request::SwitchSession { session_id } => {
                entry.session_id = Some(session_id.clone());
            }
            Request::SetModel { session_id, .. } | Request::Stop { session_id } => {
                entry.session_id = session_id.clone();
            }
            Request::SetSessionUsageWindowOverride { session_id, ignore } => {
                entry.session_id = Some(session_id.clone());
                entry.message = Some(format!("ignore_usage_windows={ignore}"));
            }
            Request::StatusBatch { session_ids } => {
                entry.message = Some(format!("session_count={}", session_ids.len()));
            }
            Request::StatusDelta { session_ids, cursor } => {
                entry.message = Some(format!(
                    "session_count={};cursor={}",
                    session_ids.len(),
                    if cursor.is_some() { "present" } else { "none" }
                ));
            }
            Request::GetUsageWindows {} => {}
            Request::SetUsageWindow { endpoint, model, rule } => {
                entry.message = Some(format!("endpoint={endpoint}; model={}; rule={}", model.as_deref().unwrap_or("<endpoint>"), serde_json::to_string(rule).unwrap_or_default()));
            }
            Request::RefreshModels {} | Request::GetQuota {} | Request::UsageStatus {} | Request::ListModels { .. } | Request::ListQueuedMessages { session_id: None } => {}
            Request::SetQuotaCap { endpoint, five_hour_percent, weekly_percent } => {
                entry.message = Some(format!("endpoint={endpoint}; five_hour_percent={five_hour_percent:?}; weekly_percent={weekly_percent:?}"));
            }
            Request::ListApprovals {} | Request::FocusMainDisplay {} | Request::CleanBuildCache {} => {}
            Request::PmSend { project, message, .. } => { entry.project = project.clone(); entry.message = Some(message.clone()); }
            Request::PmStatus { project } | Request::PmListDecisions { project } => entry.project = project.clone(),
            Request::ResolveApproval { approval_id, note, .. } => {
                // The note's text is the user's words, not audit metadata: the
                // audit line records only that an explanation came with the
                // decision (Observation Harness, M265).
                entry.message = Some(match note {
                    Some(_) => format!("approval_id={approval_id}; note=provided"),
                    None => format!("approval_id={approval_id}"),
                });
            }
        }
        entry
    }
}

/// The stable operation name for a request.
pub fn operation_of(request: &Request) -> &'static str {
    match request {
        Request::CreateAndSend { .. } => "create_and_send",
        Request::Send { .. } => "send",
        Request::SetPermission { .. } => "set_permission",
        Request::CloseObjective { .. } => "close_objective",
        Request::Status { .. } => "status",
        Request::StatusBatch { .. } => "status_batch",
        Request::StatusDelta { .. } => "status_delta",
        Request::SetModel { .. } => "set_model",
        Request::SwitchSession { .. } => "switch_session",
        Request::Stop { .. } => "stop",
        Request::ListApprovals {} => "list_approvals",
        Request::ListQueuedMessages { .. } => "list_queued_messages",
        Request::PmSend { .. } => "pm_send",
        Request::PmStatus { .. } => "pm_status",
        Request::PmListDecisions { .. } => "pm_list_decisions",
        Request::ResolveApproval { .. } => "resolve_approval",
        Request::FocusMainDisplay {} => "focus_main_display",
        Request::CleanBuildCache {} => "clean_build_cache",
        Request::SetSessionUsageWindowOverride { .. } => "set_session_usage_window_override",
        Request::GetUsageWindows {} => "get_usage_windows",
        Request::SetUsageWindow { .. } => "set_usage_window",
        Request::GetQuota {} => "get_quota",
        Request::UsageStatus {} => "usage_status",
        Request::RefreshModels {} => "refresh_models",
        Request::ListModels { .. } => "list_models",
        Request::SetQuotaCap { .. } => "set_quota_cap",
    }
}

/// Append-only JSON-lines audit log. The file is created `0600`.
#[derive(Debug, Clone)]
pub struct AuditLog {
    path: PathBuf,
}

impl AuditLog {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Append one record. Never rewrites: the log is the evidence trail.
    pub fn append(&self, entry: &AuditEntry) -> std::io::Result<()> {
        use std::io::Write;
        let line = serde_json::to_string(entry).unwrap_or_else(|_| "{}".to_string());
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&self.path)?;
        file.write_all(line.as_bytes())?;
        file.write_all(b"\n")?;
        file.flush()
    }
}

// ---------------------------------------------------------------------------
// Host
// ---------------------------------------------------------------------------

/// What the app can actually do with a request.
///
/// The server owns transport and security; the host owns behaviour. The shipping
/// implementation forwards to the same code paths the GUI uses; tests supply a
/// recording host.
pub trait DispatchHost: Send + Sync + 'static {
    fn execute(&self, request: &Request) -> Result<serde_json::Value, ErrorBody>;
}

/// The one and only peer check: the kernel-reported peer uid must equal the
/// current user's uid. Pulled out as a pure function so the counter-example
/// "another local user" is testable without a second account.
pub fn authorize_peer(peer_uid: u32, current_uid: u32) -> Result<(), ErrorBody> {
    if peer_uid != current_uid {
        return Err(ErrorBody::denied(
            "request came from a different user",
        ));
    }
    Ok(())
}

pub fn unauthenticated(message: impl Into<String>) -> ErrorBody {
    ErrorBody {
        code: "unauthenticated".into(),
        message: message.into(),
    }
}

pub fn forbidden_by_setting(message: impl Into<String>) -> ErrorBody {
    ErrorBody {
        code: "forbidden_by_setting".into(),
        message: message.into(),
    }
}

pub const PRIVILEGED_SETTING_MESSAGE: &str = "请在设置中开启「允许本地派单执行特权操作」";

pub const TIMELINE_LOCAL_ENTRY: &str = "由本地任务入口执行特权操作";

pub fn is_privileged_request(request: &Request) -> bool {
    match request {
        Request::ResolveApproval { .. } | Request::Stop { .. } | Request::SetPermission { .. }
        | Request::SetModel { .. } | Request::SetUsageWindow { .. }
        | Request::SetSessionUsageWindowOverride { .. } | Request::RefreshModels {} | Request::SetQuotaCap { .. } => true,
        Request::CreateAndSend { delivery_authorized, permission_mode, .. } => {
            *delivery_authorized || permission_mode.as_deref() == Some("trusted")
        }
        Request::Send { delivery_authorized, .. } => *delivery_authorized,
        Request::Status { .. } | Request::StatusBatch { .. } | Request::StatusDelta { .. } | Request::ListApprovals {} | Request::ListQueuedMessages { .. }
        | Request::GetUsageWindows {} | Request::GetQuota {} | Request::UsageStatus {}
        | Request::ListModels { .. } | Request::SwitchSession { .. }
        | Request::CloseObjective { .. } | Request::FocusMainDisplay {} | Request::CleanBuildCache {}
        | Request::PmSend { .. } | Request::PmStatus { .. } | Request::PmListDecisions { .. } => false,
    }
}

pub fn request_tier(request: &Request) -> &'static str {
    if is_privileged_request(request) {
        "C"
    } else if matches!(
        request,
        Request::Status { .. }
            | Request::StatusBatch { .. }
            | Request::StatusDelta { .. }
            | Request::ListApprovals {}
            | Request::GetQuota {}
            | Request::UsageStatus {}
            | Request::GetUsageWindows {}
    ) {
        "A"
    } else {
        "B"
    }
}

pub fn constant_time_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    let mut diff = left.len() ^ right.len();
    let len = left.len().max(right.len());
    for index in 0..len {
        let l = left.get(index).copied().unwrap_or(0);
        let r = right.get(index).copied().unwrap_or(0);
        diff |= (l ^ r) as usize;
    }
    diff == 0
}

/// 在目录里原子写入 0600 令牌。目录保持 0700。令牌不进日志。
#[cfg(unix)]
pub fn install_dispatch_token(dir: &std::path::Path) -> Result<String, ErrorBody> {
    socket::validate_socket_dir(dir, socket::current_uid())?;
    let mut bytes = [0_u8; 32];
    getrandom::getrandom(&mut bytes)
        .map_err(|error| ErrorBody::internal(format!("dispatch token: {error}")))?;
    let token = hex_encode(&bytes);
    write_token_file(dir, &token)?;
    Ok(token)
}

#[cfg(unix)]
fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

#[cfg(unix)]
fn write_token_file(dir: &std::path::Path, token: &str) -> Result<(), ErrorBody> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let install = || -> std::io::Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.as_file().set_permissions(std::fs::Permissions::from_mode(0o600))?;
        file.write_all(token.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(dir.join("dispatch.token"))?;
        Ok(())
    };
    install().map_err(|error| ErrorBody::internal(format!("dispatch token install: {error}")))
}

#[cfg(unix)]
pub fn read_dispatch_token(dir: &std::path::Path) -> Result<String, ErrorBody> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let invalid = || unauthenticated("No usable local dispatch token; start or update CodeFactory");
    let mut file = std::fs::OpenOptions::new().read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join("dispatch.token")).map_err(|_| invalid())?;
    let meta = file.metadata().map_err(|_| invalid())?;
    if !meta.is_file() || meta.uid() != socket::current_uid() || meta.mode() & 0o777 != 0o600 || meta.len() != 64 {
        return Err(invalid());
    }
    let mut bytes = [0; 64];
    file.read_exact(&mut bytes).map_err(|_| invalid())?;
    if !bytes.iter().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b)) {
        return Err(invalid());
    }
    String::from_utf8(bytes.to_vec()).map_err(|_| invalid())
}

#[cfg(all(test, unix))]
fn remove_dispatch_token(dir: &std::path::Path) {
    let _ = std::fs::remove_file(dir.join("dispatch.token"));
}

/// 只看 `auth`。令牌不对时不反序列化内层请求。
pub fn authenticate_line(line: &str, expected: &str) -> Result<Request, ErrorBody> {
    #[derive(Deserialize)]
    struct Credential { auth: String }
    let credential: Credential = serde_json::from_str(line)
        .map_err(|_| unauthenticated("A valid local dispatch token is required"))?;
    if !constant_time_eq(&credential.auth, expected) {
        return Err(unauthenticated("A valid local dispatch token is required"));
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Envelope {
        #[serde(rename = "auth")]
        _auth: serde::de::IgnoredAny,
        request: Request,
    }
    let envelope: Envelope = serde_json::from_str(line)
        .map_err(|_| ErrorBody::invalid("malformed dispatch request"))?;
    validate_and_normalize(envelope.request)
}

pub fn privileged_ops_enabled() -> bool {
    let Ok(text) = std::fs::read_to_string(crate::config::settings::config_path()) else {
        return false;
    };
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|value| value.get("dispatch_privileged_ops").and_then(|item| item.as_bool()))
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Socket security (Unix only)
// ---------------------------------------------------------------------------

#[cfg(unix)]
pub mod socket {
    use super::{ErrorBody, MAX_REQUEST_BYTES};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::fd::{AsRawFd, RawFd};
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};

    pub fn current_uid() -> u32 {
        // SAFETY: `geteuid` takes no arguments and cannot fail.
        unsafe { libc::geteuid() }
    }

    /// Read the peer's uid from the connected socket itself.
    ///
    /// This is the credential that matters: it comes from the kernel, not from
    /// anything either side claims.
    #[cfg(target_os = "macos")]
    pub fn peer_uid(fd: RawFd) -> Result<u32, ErrorBody> {
        // SAFETY: `xucred` is plain-old-data; the kernel fills it in.
        let mut cred: libc::xucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::xucred>() as libc::socklen_t;
        // SAFETY: valid fd, valid out-pointer, correct struct length.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_LOCAL,
                libc::LOCAL_PEERCRED,
                &mut cred as *mut libc::xucred as *mut libc::c_void,
                &mut len,
            )
        };
        if rc != 0 {
            return Err(ErrorBody::denied(format!(
                "could not read peer credentials: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(cred.cr_uid)
    }

    #[cfg(not(target_os = "macos"))]
    pub fn peer_uid(fd: RawFd) -> Result<u32, ErrorBody> {
        // SAFETY: `ucred` is plain-old-data; the kernel fills it in.
        let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: valid fd, valid out-pointer, correct struct length.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                &mut cred as *mut libc::ucred as *mut libc::c_void,
                &mut len,
            )
        };
        if rc != 0 {
            return Err(ErrorBody::denied(format!(
                "could not read peer credentials: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(cred.uid)
    }

    pub fn peer_uid_of(stream: &UnixStream) -> Result<u32, ErrorBody> {
        peer_uid(stream.as_raw_fd())
    }

    /// The endpoint must be a real socket, owned by the current user, with no
    /// group/world permission bits at all.
    pub fn validate_socket(path: &Path, peer_uid: u32, current_uid: u32) -> Result<(), ErrorBody> {
        let metadata = std::fs::symlink_metadata(path).map_err(|error| {
            ErrorBody::denied(format!("dispatch endpoint is not usable: {error}"))
        })?;
        if !metadata.file_type().is_socket() {
            return Err(ErrorBody::denied(
                "dispatch endpoint is not a Unix socket".to_string(),
            ));
        }
        if metadata.uid() != current_uid {
            return Err(ErrorBody::denied(
                "dispatch socket is not owned by the current user".to_string(),
            ));
        }
        if metadata.mode() & 0o077 != 0 {
            return Err(ErrorBody::denied(
                "dispatch socket is reachable by other users".to_string(),
            ));
        }
        if peer_uid != current_uid {
            return Err(ErrorBody::denied(
                "request came from a different user".to_string(),
            ));
        }
        Ok(())
    }

    /// The directory holding the socket must not be group/world writable —
    /// otherwise another user could swap the socket out from under us.
    pub fn validate_socket_dir(dir: &Path, current_uid: u32) -> Result<(), ErrorBody> {
        let metadata = std::fs::symlink_metadata(dir)
            .map_err(|error| ErrorBody::denied(format!("dispatch directory unusable: {error}")))?;
        if !metadata.is_dir() {
            return Err(ErrorBody::denied(
                "dispatch directory is not a directory".to_string(),
            ));
        }
        if metadata.uid() != current_uid {
            return Err(ErrorBody::denied(
                "dispatch directory is not owned by the current user".to_string(),
            ));
        }
        if metadata.mode() & 0o022 != 0 {
            return Err(ErrorBody::denied(
                "dispatch directory is writable by other users".to_string(),
            ));
        }
        Ok(())
    }

    /// Only a refused connection to this exact private socket proves staleness.
    /// A legacy listener may still be live even if it predates the app lock.
    pub(super) fn stale_socket(path: &Path) -> Result<Option<std::fs::Metadata>, ErrorBody> {
        let inspect = |error| ErrorBody::denied(format!("dispatch endpoint: {error}"));
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(inspect(e)),
        };
        let uid = current_uid();
        validate_socket(path, uid, uid)?;
        match UnixStream::connect(path) {
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => Ok(Some(metadata)),
            Err(e) => Err(inspect(e)),
            Ok(_) => Err(ErrorBody::denied("dispatch listener is already active")),
        }
    }

    pub fn prepare_socket(path: &Path) -> Result<(), ErrorBody> {
        if let Some(stale) = stale_socket(path)? {
            let current = std::fs::symlink_metadata(path)
                .map_err(|e| ErrorBody::denied(format!("dispatch endpoint: {e}")))?;
            if (current.dev(), current.ino()) != (stale.dev(), stale.ino()) {
                return Err(ErrorBody::denied("dispatch endpoint changed"));
            }
            std::fs::remove_file(path)
                .map_err(|error| ErrorBody::denied(format!("stale socket: {error}")))?;
        }
        Ok(())
    }

    /// Publish only a validated 0600 listener in a private directory.
    pub fn bind(path: &Path) -> Result<UnixListener, ErrorBody> {
        use std::os::unix::fs::DirBuilderExt;
        use std::os::unix::net::SocketAddr;

        // The final name must itself fit sun_path, even though bind uses a staging name.
        SocketAddr::from_pathname(path)
            .map_err(|error| ErrorBody::denied(format!("dispatch bind failed: {error}")))?;
        let uid = current_uid();
        let dir = path.parent().ok_or_else(|| ErrorBody::denied("missing dispatch directory"))?;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
            .map_err(|error| ErrorBody::denied(format!("dispatch dir: {error}")))?;
        validate_socket_dir(dir, uid)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| ErrorBody::denied(format!("dispatch dir: {error}")))?;
        prepare_socket(path)?;

        // umask affects every thread, including concurrent directory creation.
        // Stage privately under a name shorter than dispatch.sock. Publish without
        // replacing a listener or other file that appeared after prepare_socket.
        let pending = tempfile::Builder::new()
            .prefix(".cf-")
            .rand_bytes(8)
            .make_in(dir, |temporary| UnixListener::bind(temporary))
            .map_err(|error| ErrorBody::denied(format!("dispatch bind failed: {error}")))?;
        std::fs::set_permissions(pending.path(), std::fs::Permissions::from_mode(0o600))
            .map_err(|error| ErrorBody::denied(format!("socket mode: {error}")))?;
        validate_socket(pending.path(), uid, uid)?;
        let listener = pending.persist_noclobber(path)
            .map_err(|error| ErrorBody::denied(format!("dispatch bind failed: {}", error.error)))?;
        validate_socket(path, uid, uid)?;
        Ok(listener)
    }

    /// Read one request line, refusing anything larger than the cap.
    pub fn read_line_capped(reader: &mut BufReader<UnixStream>) -> Result<String, ErrorBody> {
        let mut line = String::new();
        let read = reader
            .take(MAX_REQUEST_BYTES as u64 + 1)
            .read_line(&mut line)
            .map_err(|error| ErrorBody::invalid(format!("could not read request: {error}")))?;
        if read == 0 {
            return Err(ErrorBody::invalid("empty request".to_string()));
        }
        if line.len() > MAX_REQUEST_BYTES {
            return Err(ErrorBody::invalid(format!(
                "request exceeds {MAX_REQUEST_BYTES} bytes"
            )));
        }
        Ok(line)
    }

    pub fn write_line(stream: &mut UnixStream, body: &str) -> std::io::Result<()> {
        stream.write_all(body.as_bytes())?;
        stream.write_all(b"\n")?;
        stream.flush()
    }

    /// Default socket path: inside the app's private per-user data directory.
    pub fn default_socket_path() -> Option<PathBuf> {
        let base = if let Ok(dir) = std::env::var("CODEFACTORY_DISPATCH_DIR") {
            PathBuf::from(dir)
        } else {
            let home = std::env::var("HOME").ok()?;
            if cfg!(target_os = "macos") {
                PathBuf::from(home).join("Library/Application Support/com.codefactory.app")
            } else {
                PathBuf::from(home).join(".config/com.codefactory.app")
            }
        };
        Some(base.join("dispatch.sock"))
    }

    /// Default audit log path, next to the socket.
    pub fn default_audit_path() -> Option<PathBuf> {
        default_socket_path().map(|path| path.with_file_name("dispatch-audit.log"))
    }
}

// ---------------------------------------------------------------------------
// Server (Unix only)
// ---------------------------------------------------------------------------

#[cfg(unix)]
mod server {
    use super::socket;
    use super::{AuditEntry, AuditLog, DispatchHost, ErrorBody, Response};
    use std::io::BufReader;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;
    use std::sync::Arc;

    /// Answer one connection: authenticate, parse, audit, execute, reply.
    ///
    /// The peer check happens **before** the body is read, so a foreign user
    /// gets a denial without the server doing any work on their behalf.
    pub(super) fn handle_connection(
        mut stream: UnixStream,
        host: &Arc<dyn DispatchHost>,
        audit: Option<&AuditLog>,
        current_uid: u32,
        token: &str,
        privileged_ops: impl FnOnce() -> bool,
    ) {
        let peer = match socket::peer_uid_of(&stream) {
            Ok(uid) => uid,
            Err(error) => {
                reply(&mut stream, Response::failed(error));
                return;
            }
        };
        if let Err(error) = super::authorize_peer(peer, current_uid) {
            reply(&mut stream, Response::failed(error));
            return;
        }

        let mut reader = BufReader::new(match stream.try_clone() {
            Ok(clone) => clone,
            Err(error) => {
                reply(
                    &mut stream,
                    Response::failed(ErrorBody::internal(format!(
                        "connection clone failed: {error}"
                    ))),
                );
                return;
            }
        });

        let response = match socket::read_line_capped(&mut reader) {
            Ok(line) => match super::authenticate_line(line.trim(), token) {
                Ok(request) => {
                    if super::is_privileged_request(&request) && !privileged_ops() {
                        Response::failed(super::forbidden_by_setting(super::PRIVILEGED_SETTING_MESSAGE))
                    } else {
                        if let Some(audit) = audit {
                            let mut entry = AuditEntry::for_request(&request, chrono::Utc::now());
                            for field in [&mut entry.session_id, &mut entry.project, &mut entry.message].into_iter().flatten() {
                                *field = field.replace(token, "[redacted]");
                            }
                            let _ = audit.append(&entry);
                        }
                        match host.execute(&request) {
                            Ok(result) => Response::ok(result),
                            Err(error) => Response::failed(error),
                        }
                    }
                }
                Err(error) => Response::failed(error),
            },
            Err(error) => Response::failed(error),
        };
        reply(&mut stream, response);
    }

    fn reply(stream: &mut UnixStream, response: Response) {
        let body = serde_json::to_string(&response).unwrap_or_else(|_| "{}".to_string());
        let _ = socket::write_line(stream, &body);
    }

    /// Serve requests until the process exits. Blocking; call from a dedicated
    /// thread. Never opens a network listener.
    pub fn serve(
        listener: UnixListener,
        host: Arc<dyn DispatchHost>,
        audit: Option<AuditLog>,
        token: String,
        privileged_ops: impl Fn() -> bool + Send + Sync + 'static,
    ) -> std::io::Result<()> {
        let privileged_ops = Arc::new(privileged_ops);
        let current_uid = socket::current_uid();
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => {
                    let host = Arc::clone(&host);
                    let audit = audit.clone();
                    let token = token.clone();
                    let privileged_ops = Arc::clone(&privileged_ops);
                    std::thread::spawn(move || {
                        handle_connection(stream, &host, audit.as_ref(), current_uid, &token, || privileged_ops())
                    });
                }
                Err(error) => tracing::warn!("dispatch accept failed: {error}"),
            }
        }
        Ok(())
    }

    /// Bind the socket and serve it on a background thread.
    pub fn spawn(
        path: &Path,
        host: Arc<dyn DispatchHost>,
        audit: Option<AuditLog>,
    ) -> Result<(), ErrorBody> {
        let listener = socket::bind(path)?;
        let dir = path.parent().ok_or_else(|| ErrorBody::internal("dispatch socket has no directory"))?;
        let token = super::install_dispatch_token(dir)?;
        let privileged_ops = super::privileged_ops_enabled;
        std::thread::Builder::new()
            .name("headless-dispatch".to_string())
            .spawn(move || {
                if let Err(error) = serve(listener, host, audit, token, privileged_ops) {
                    tracing::warn!("headless dispatch server stopped: {error}");
                }
            })
            .map_err(|error| ErrorBody::internal(format!("dispatch thread: {error}")))?;
        Ok(())
    }
}

#[cfg(unix)]
pub use server::{serve, spawn};

// ---------------------------------------------------------------------------
// Client (Unix only)
// ---------------------------------------------------------------------------

#[cfg(unix)]
pub mod client {
    use super::socket;
    use super::{ErrorBody, Response};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::path::Path;

    /// Send one raw request line and return the raw response line.
    pub fn request_raw(socket_path: &Path, request_json: &str) -> Result<String, ErrorBody> {
        let stream = connect(socket_path)?;
        exchange(stream, request_json)
    }

    fn connect(socket_path: &Path) -> Result<UnixStream, ErrorBody> {
        UnixStream::connect(socket_path).map_err(|error| {
            let message = format!("CodeFactory is not accepting local tasks ({}): {error}", socket_path.display());
            match error.kind() {
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {
                    ErrorBody { code: "dispatch_not_ready".into(), message }
                }
                _ => ErrorBody::internal(message),
            }
        })
    }

    fn exchange(mut stream: UnixStream, request_json: &str) -> Result<String, ErrorBody> {
        stream
            .write_all(request_json.trim().as_bytes())
            .and_then(|()| stream.write_all(b"\n"))
            .and_then(|()| stream.flush())
            .map_err(|error| ErrorBody::internal(format!("could not send request: {error}")))?;
        let mut reader = BufReader::new(
            stream
                .try_clone()
                .map_err(|error| ErrorBody::internal(format!("connection lost: {error}")))?,
        );
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .map_err(|error| ErrorBody::internal(format!("could not read reply: {error}")))?;
        if line.trim().is_empty() {
            return Err(ErrorBody::internal("the app closed the connection".to_string()));
        }
        Ok(line.trim().to_string())
    }

    /// Send a request and parse the structured reply.
    pub fn request(socket_path: &Path, request_json: &str) -> Result<Response, ErrorBody> {
        let stream = connect(socket_path)?;
        let uid = socket::current_uid();
        socket::validate_socket(socket_path, socket::peer_uid_of(&stream)?, uid)?;
        let dir = socket_path.parent().ok_or_else(|| super::unauthenticated("No local dispatch directory"))?;
        let token = super::read_dispatch_token(dir)?;
        let inner: serde_json::Value = serde_json::from_str(request_json)
            .map_err(|_| ErrorBody::invalid("malformed dispatch request"))?;
        let envelope = serde_json::json!({ "auth": token, "request": inner });
        let raw = exchange(stream, &envelope.to_string())?;
        serde_json::from_str(&raw)
            .map_err(|error| ErrorBody::internal(format!("malformed reply: {error}")))
    }

    /// Convenience: does the endpoint exist and look private?
    pub fn endpoint_ready(socket_path: &Path) -> Result<(), ErrorBody> {
        let uid = socket::current_uid();
        socket::validate_socket(socket_path, uid, uid)?;
        let dir = socket_path.parent().ok_or_else(|| super::unauthenticated("No local dispatch directory"))?;
        super::read_dispatch_token(dir).map(|_| ())
    }
}

/// CLI entry for the dispatch client. Returns `true` when this process was a
/// dispatch client (and the caller should not start the GUI).
///
/// Usage:
///   CodeFactory --dispatch '<json request>'
///   CodeFactory --dispatch -            (read the request JSON from stdin)
#[cfg(unix)]
pub fn run_client_cli(identifier: &str) -> bool {
    let args: Vec<String> = std::env::args().collect();
    let Some(flag) = args.get(1).map(String::as_str) else {
        return false;
    };
    if flag != "--dispatch" {
        return false;
    }
    let payload = match args.get(2).map(String::as_str) {
        Some("-") | None => {
            use std::io::Read;
            let mut buffer = String::new();
            if let Err(error) = std::io::stdin().read_to_string(&mut buffer) {
                eprintln!("could not read the request from stdin: {error}");
                std::process::exit(2);
            }
            buffer
        }
        Some(raw) => raw.to_string(),
    };
    let Some(socket_path) = socket::default_socket_path() else {
        eprintln!("could not resolve the local task entry point path");
        std::process::exit(2);
    };
    match launch_retry::dispatch_with_launch(
        &socket_path,
        &payload,
        client::request,
        || instance::reserve_launch(&instance::app_dir(identifier)?, &socket_path),
        launch_retry::launch_app,
        launch_retry::endpoint_ready,
        launch_retry::READY_TIMEOUT,
    ) {
        Ok(response) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&response).unwrap_or_default()
            );
            if response.ok {
                std::process::exit(0);
            } else {
                std::process::exit(1);
            }
        }
        Err(error) => {
            eprintln!("{}: {}", error.code, error.message);
            std::process::exit(2);
        }
    }
}

// CF-DOT-009: a kernel lock, not socket readiness or a PID/age heuristic,
// establishes ownership. Never unlink lock files: existing descriptors must
// continue to refer to the same inode across crashes and subsequent starts.
#[cfg(unix)]
pub(crate) mod instance {
    use super::{socket, ErrorBody};
    use std::fs::{DirBuilder, File, OpenOptions, TryLockError};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};

    const OWNER: &str = "desktop.lock";

    // Same scope as Tauri's app_data_dir, even with a dispatch dir override.
    pub fn app_dir(identifier: &str) -> Result<PathBuf, ErrorBody> {
        dirs::data_dir().map(|root| root.join(identifier))
            .ok_or_else(|| ErrorBody::internal("no app data directory"))
    }

    fn lock(dir: &Path, name: &str) -> Result<Option<File>, ErrorBody> {
        let failed = |e| ErrorBody::denied(format!("instance lock unavailable: {e}"));
        DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(failed)?;
        socket::validate_socket_dir(dir, socket::current_uid())?;
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(false)
            .mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(dir.join(name)).map_err(failed)?;
        let meta = file.metadata().map_err(failed)?;
        if !meta.is_file() || meta.nlink() != 1 || meta.uid() != socket::current_uid()
            || meta.mode() & 0o777 != 0o600
        {
            return Err(ErrorBody::denied("unsafe instance lock"));
        }
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(failed(e)),
        }
    }

    pub(super) fn claim(dir: &Path, path: &Path) -> Result<Option<File>, ErrorBody> {
        let Some(owner) = lock(dir, OWNER)? else { return Ok(None) };
        socket::stale_socket(path)?;
        Ok(Some(owner))
    }

    #[cfg(target_os = "macos")]
    pub fn enter(identifier: &str) -> Result<Option<File>, ErrorBody> {
        let path = socket::default_socket_path()
            .ok_or_else(|| ErrorBody::internal("no dispatch path"))?;
        claim(&app_dir(identifier)?, &path)
    }

    // Serialize cold CLI launches through publication. The child must be able
    // to acquire OWNER independently; only the launcher holds this second lock.
    pub fn reserve_launch(dir: &Path, path: &Path) -> Result<Option<File>, ErrorBody> {
        let Some(ticket) = lock(dir, "dispatch-launch.lock")? else { return Ok(None) };
        let Some(_idle) = claim(dir, path)? else { return Ok(None) };
        Ok(Some(ticket))
    }
}

/// M277 R2: only validated task submissions may cold-start the desktop.
#[cfg(unix)]
pub mod launch_retry {
    use super::{client, ErrorBody, Request, Response};
    use std::path::Path;
    use std::time::{Duration, Instant};

    /// How long a freshly launched app gets to publish its entry point.
    pub const READY_TIMEOUT: Duration = Duration::from_secs(60);
    const POLL: Duration = Duration::from_millis(100);

    /// True only for "nothing is listening on that path" failures.
    pub fn is_connection_refused(error: &ErrorBody) -> bool {
        // Only connect() sets this local code. Never match OS text in an
        // auth, write or reply failure: the task may already have run.
        error.code == "dispatch_not_ready"
    }

    /// Send the request; when the socket refuses it, launch once, wait for the
    /// entry point, and retry once. Everything is injected so the retry contract
    /// is testable without starting a real app.
    pub fn dispatch_with_launch<Req, Reserve, Launch, Ready>(
        socket_path: &Path,
        payload: &str,
        mut request: Req,
        reserve: Reserve,
        mut launch: Launch,
        ready: Ready,
        ready_timeout: Duration,
    ) -> Result<Response, ErrorBody>
    where
        Req: FnMut(&Path, &str) -> Result<Response, ErrorBody>,
        Reserve: FnOnce() -> Result<Option<std::fs::File>, ErrorBody>,
        Launch: FnMut() -> Result<(), String>,
        Ready: Fn(&Path) -> bool,
    {
        let first = match request(socket_path, payload) {
            Ok(response) => return Ok(response),
            Err(error) => error,
        };
        if !is_connection_refused(&first) || !matches!(
            super::parse_request(payload),
            Ok(Request::CreateAndSend { .. } | Request::Send { .. } | Request::PmSend { .. })
        ) {
            return Err(first);
        }
        let ticket = reserve()?;
        let launch_note = if ticket.is_none() {
            "CodeFactory already running or starting; no launch".to_string()
        } else {
            match launch() {
                Ok(()) => "launched CodeFactory in the background and retried once".to_string(),
                Err(error) => format!(
                    "tried to launch CodeFactory in the background ({error}) and retried once"
                ),
            }
        };
        let deadline = Instant::now() + ready_timeout;
        while Instant::now() < deadline && !ready(socket_path) {
            std::thread::sleep(POLL);
        }
        match request(socket_path, payload) {
            Ok(response) => Ok(response),
            Err(retry) => Err(ErrorBody::internal(format!(
                "{launch_note}; still not reachable at {}: first attempt: {}; retry: {}",
                socket_path.display(),
                first.message,
                retry.message
            ))),
        }
    }

    /// Start this same executable with no arguments (the GUI entry point),
    /// detached from the calling terminal.
    pub fn launch_app() -> Result<(), String> {
        use std::process::{Command, Stdio};
        let exe = std::env::current_exe()
            .map_err(|error| format!("could not resolve the app executable: {error}"))?;
        use crate::util::no_window::NoWindow;
        let mut command = Command::new(&exe).no_window();
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
            .spawn()
            .map(|_child| ())
            .map_err(|error| format!("could not start {}: {error}", exe.display()))
    }

    /// The entry point answers only after the app finished binding it.
    pub fn endpoint_ready(socket_path: &Path) -> bool {
        client::endpoint_ready(socket_path).is_ok()
            && std::os::unix::net::UnixStream::connect(socket_path).is_ok()
    }
}

// ---------------------------------------------------------------------------
// Bridge into the running app (the shipping host)
// ---------------------------------------------------------------------------

/// Event the app's interface listens on (`src/lib/desktopDispatch.ts`).
pub const DISPATCH_REQUEST_EVENT: &str = "dispatch:request";

#[cfg(unix)]
pub mod bridge {
    use super::{
        operation_of, AuditLog, DispatchHost, ErrorBody, Request, Response,
        DISPATCH_REQUEST_EVENT,
    };
    use std::collections::HashMap;
    use std::sync::mpsc::{channel, Receiver, Sender};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tauri::{AppHandle, Emitter, Manager, Wry};

    /// Forwards requests to the interface and waits for the reply.
    ///
    /// The behaviour is deliberately *not* re-implemented here: the request
    /// travels to the same handlers the GUI uses and comes back as one response,
    /// which is how CF-HDE-R3 ("identical admission") stays true by
    /// construction instead of by review.
    pub struct DispatchBridge {
        app: AppHandle<Wry>,
        pending: Mutex<HashMap<String, Sender<Response>>>,
        timeout: Duration,
    }

    fn wait_for_interface(rx: Receiver<Response>, timeout: Duration) -> Result<serde_json::Value, ErrorBody> {
        match rx.recv_timeout(timeout) {
            Ok(response) if response.ok => Ok(response.result.unwrap_or(serde_json::Value::Null)),
            Ok(response) => Err(response.error.unwrap_or_else(|| ErrorBody::internal("the request was refused"))),
            Err(_) => Err(ErrorBody {
                code: "frontend_timeout".to_string(),
                message: format!("frontend did not respond within {timeout:?}; the operation may have started, check status before retrying"),
            }),
        }
    }

    impl DispatchBridge {
        pub fn new(app: AppHandle<Wry>) -> Self {
            let timeout = std::env::var("CODEFACTORY_DISPATCH_TIMEOUT_MS")
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|value| *value > 0)
                .map(|value| Duration::from_millis(value.min(30_000)))
                .unwrap_or_else(|| Duration::from_secs(30));
            Self {
                app,
                pending: Mutex::new(HashMap::new()),
                timeout,
            }
        }

        /// Called by the `dispatch_reply` command with the interface's answer.
        /// Returns `false` when the request already timed out (a late reply is
        /// dropped, never applied twice).
        pub fn settle(&self, request_id: &str, response: Response) -> bool {
            let sender = self
                .pending
                .lock()
                .ok()
                .and_then(|mut map| map.remove(request_id));
            match sender {
                Some(sender) => sender.send(response).is_ok(),
                None => false,
            }
        }

        fn ask_interface(&self, request: &Request) -> Result<serde_json::Value, ErrorBody> {
            let request_id = uuid::Uuid::new_v4().to_string();
            let (tx, rx): (Sender<Response>, Receiver<Response>) = channel();
            self.pending
                .lock()
                .map_err(|_| ErrorBody::internal("dispatch bridge is poisoned"))?
                .insert(request_id.clone(), tx);
            let payload = serde_json::json!({
                "request_id": request_id,
                "operation": operation_of(request),
                "request": request,
            });
            if let Err(error) = self.app.emit(DISPATCH_REQUEST_EVENT, payload) {
                self.settle(&request_id, Response::failed(ErrorBody::internal("dropped")));
                return Err(ErrorBody::internal(format!(
                    "could not reach the app interface: {error}"
                )));
            }
            let result = wait_for_interface(rx, self.timeout);
            // Always release ownership, including timeout/disconnect. Late replies are rejected.
            if let Ok(mut pending) = self.pending.lock() {
                pending.remove(&request_id);
            }
            result
        }
    }

    impl DispatchHost for DispatchBridge {
        fn execute(&self, request: &Request) -> Result<serde_json::Value, ErrorBody> {
            match request {
                // Window placement has no interface-side equivalent, so it is
                // done natively — and it does not need the screen unlocked.
                Request::RefreshModels {} => tauri::async_runtime::block_on(crate::codex_auth::refresh_catalog(&self.app))
                    .map_err(|_| ErrorBody::internal("ChatGPT catalog refresh unsuccessful")),
                Request::FocusMainDisplay {} => super::focus_main_display(&self.app),
                Request::StatusBatch { session_ids } => tauri::async_runtime::block_on(async {
                    let state = self.app.try_state::<crate::AppState>()
                        .ok_or_else(|| ErrorBody::internal("session store is not ready"))?;
                    let pool = state.db.read().await.clone();
                    crate::agent::turn_view::status_batch(&pool, session_ids).await
                        .map_err(|_| ErrorBody::internal("could not read the session snapshot"))
                }),
                Request::StatusDelta { session_ids, cursor } => tauri::async_runtime::block_on(async {
                    let state = self.app.try_state::<crate::AppState>()
                        .ok_or_else(|| ErrorBody::internal("session store is not ready"))?;
                    let pool = state.db.read().await.clone();
                    crate::agent::turn_view::status_delta(&pool, session_ids, cursor.as_deref()).await
                        .map_err(|_| ErrorBody::internal("could not read the session status delta"))
                }),
                _ => self.ask_interface(request),
            }
        }
    }

    #[cfg(test)]
    mod timeout_tests {
        use super::*;

        #[test]
        fn m83_silent_frontend_times_out_and_late_reply_is_disconnected() {
            let (tx, rx) = channel();
            let started = std::time::Instant::now();
            let error = wait_for_interface(rx, Duration::from_millis(20)).unwrap_err();
            assert_eq!(error.code, "frontend_timeout");
            assert!(error.message.contains("frontend did not respond"));
            assert!(started.elapsed() < Duration::from_secs(1));
            assert!(tx.send(Response::ok(serde_json::json!({"late": true}))).is_err());
        }

        #[test]
        fn m83_reply_preserves_success_and_failure() {
            let (tx, rx) = channel();
            tx.send(Response::ok(serde_json::json!({"synthetic": 42}))).unwrap();
            assert_eq!(wait_for_interface(rx, Duration::from_millis(20)).unwrap()["synthetic"], 42);
            let (tx, rx) = channel();
            tx.send(Response::failed(ErrorBody::internal("synthetic failure"))).unwrap();
            assert_eq!(wait_for_interface(rx, Duration::from_millis(20)).unwrap_err().message, "synthetic failure");
        }
    }

    /// Bind the private socket and serve it on a background thread.
    pub fn start(app: &AppHandle<Wry>) -> Result<Arc<DispatchBridge>, ErrorBody> {
        let Some(path) = super::socket::default_socket_path() else {
            return Err(ErrorBody::internal(
                "could not resolve the local task entry point path",
            ));
        };
        let audit = super::socket::default_audit_path().map(AuditLog::new);
        let bridge = Arc::new(DispatchBridge::new(app.clone()));
        let host: Arc<dyn DispatchHost> = bridge.clone();
        super::spawn(&path, host, audit)?;
        tracing::info!("local task entry listening on {}", path.display());
        Ok(bridge)
    }
}

/// Move the main window back onto the main display. Native, so it works while
/// the screen is locked.
#[cfg(unix)]
pub fn focus_main_display(app: &tauri::AppHandle<tauri::Wry>) -> Result<serde_json::Value, ErrorBody> {
    use tauri::Manager;
    let window = app
        .get_window("main")
        .ok_or_else(|| ErrorBody::not_found("the app has no main window"))?;
    let monitor = window
        .primary_monitor()
        .map_err(|error| ErrorBody::internal(format!("could not read displays: {error}")))?
        .ok_or_else(|| ErrorBody::not_found("no main display is available"))?;
    let monitor_position = monitor.position();
    let monitor_size = monitor.size();
    let window_size = window
        .outer_size()
        .map_err(|error| ErrorBody::internal(format!("could not read the window size: {error}")))?;

    // Centre the window on the main display, never off its top-left corner.
    let x = monitor_position.x
        + ((monitor_size.width as i32 - window_size.width as i32).max(0) / 2);
    let y = monitor_position.y + 40;

    let already_there = window
        .current_monitor()
        .ok()
        .flatten()
        .zip(window.outer_position().ok())
        .is_some_and(|(current, position)| {
            current.position() == monitor_position
                && position.x >= monitor_position.x
                && position.y >= monitor_position.y
        });

    if !already_there {
        window
            .set_position(tauri::PhysicalPosition::new(x, y))
            .map_err(|error| ErrorBody::internal(format!("could not move the window: {error}")))?;
    }
    let _ = window.show();
    let _ = window.unminimize();
    let _ = window.set_focus();

    Ok(serde_json::json!({
        "moved": !already_there,
        "display": { "x": monitor_position.x, "y": monitor_position.y },
    }))
}

/// Non-Unix platforms have no private per-user socket in this change, so the
/// entry point reports that plainly instead of pretending to work.
#[cfg(not(unix))]
pub mod bridge {
    use super::{ErrorBody, Response};
    use std::sync::Arc;

    /// Stand-in for the Unix bridge: nothing can be forwarded because there is
    /// no private per-user endpoint to accept a request on this platform.
    #[derive(Debug)]
    pub struct DispatchBridge;

    impl DispatchBridge {
        pub fn settle(&self, _request_id: &str, _response: Response) -> bool {
            false
        }
    }

    pub fn start(_app: &tauri::AppHandle<tauri::Wry>) -> Result<Arc<DispatchBridge>, ErrorBody> {
        Err(ErrorBody::internal(
            "the local task entry point is not available on this platform yet",
        ))
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dot028_batch_status_is_an_explicit_read_only_snapshot() {
        let request = parse_request(r#"{"operation":"status_batch","session_ids":["b","a","b"]}"#).unwrap();
        let envelope = serde_json::json!({"auth":"fixture","request":request}).to_string();
        assert_eq!(authenticate_line(&envelope, "invalid").unwrap_err().code, "unauthenticated");
        assert_eq!(authenticate_line(&envelope, "fixture").unwrap(), request);
        assert_eq!(operation_of(&request), "status_batch");
        assert_eq!(request_tier(&request), "A");
        assert!(!is_privileged_request(&request));
        let audit = AuditEntry::for_request(&request, chrono::Utc::now());
        assert_eq!(audit.message.as_deref(), Some("session_count=3"));
        assert!(audit.session_id.is_none() && audit.delivery_authorized.is_none());
        for count in [200, 201] {
            let raw = serde_json::json!({"operation":"status_batch","session_ids":vec!["a";count]});
            assert_eq!(parse_request(&raw.to_string()).is_ok(), count == 200);
        }
        for bad in [
            r#"{"operation":"status_batch","session_ids":[]}"#,
            r#"{"operation":"status_batch","session_ids":["a"," "]}"#,
            r#"{"operation":"status_batch","session_ids":["a"],"cursor":1}"#,
            r#"{"operation":"status_batch","session_ids":["a"],"delivery_authorized":true}"#,
            r#"{"operation":"status","session_ids":["a"]}"#,
        ] {
            assert!(parse_request(bad).is_err(), "{bad}");
        }
        assert!(matches!(parse_request(r#"{"operation":"status","session_id":"a"}"#).unwrap(),
            Request::Status { session_id } if session_id == "a"));
    }

    #[tokio::test]
    async fn dot028_batch_not_found_is_a_visibility_miss_not_a_deletion() {
        use crate::agent::turn_view::status_batch;
        use serde_json::json;

        let db = crate::storage::db::connect_startup("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(
            "WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<200)
             INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
               SELECT 'window-'||i,'fixture','/synthetic','model',1,i+1,'thin' FROM n;
             INSERT INTO thin_session_state(session_id,state,updated_at) VALUES ('window-0','ended',1);"
        ).execute(&db).await.unwrap();
        let ids = ["window-0".to_string()];
        let hidden = status_batch(&db, &ids).await.unwrap();
        assert_eq!(hidden, json!({"mode":"snapshot","items":[{"session_id":"window-0","status":"not_found"}]}));

        // No delete/recreate or state transition. Only the list position changed.
        sqlx::query("UPDATE sessions SET updated_at=202 WHERE id='window-0'")
            .execute(&db).await.unwrap();
        let visible = status_batch(&db, &ids).await.unwrap();
        assert_eq!(visible, json!({"mode":"snapshot","items":[{"session_id":"window-0","status":"ended"}]}));
    }

    #[tokio::test]
    async fn dot028_batch_snapshot_tracks_live_owners_reopen_and_deleted_sessions() {
        use crate::agent::{turn_view, usage_windows::model_wait};
        use crate::storage::db::connect_startup;
        use serde_json::json;

        // Concurrent Unix socket fixtures can temporarily limit directory creation.
        // Use a private file directly, without changing the process mask.
        let path = tempfile::NamedTempFile::new().unwrap().into_temp_path();
        let db = connect_startup(path.to_str().unwrap()).await.unwrap();
        for id in ["dot028-live", "dot028-wait", "dot028-deleted", "dot028-hidden", "dot028-other",
                   "dot028-lost", "dot028-stale"] {
            sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
                         VALUES (?,'private title','/synthetic','fixture',1,1,'thin')")
                .bind(id).execute(&db).await.unwrap();
            sqlx::query("INSERT INTO thin_session_state(session_id,state,reason,updated_at) VALUES (?,'ended','private reply',7)")
                .bind(id).execute(&db).await.unwrap();
        }
        sqlx::raw_sql(
            "UPDATE sessions SET parent_session_id='dot028-live' WHERE id='dot028-hidden';
             DELETE FROM sessions WHERE id='dot028-lost';
             UPDATE thin_session_state SET state='running' WHERE session_id='dot028-stale';
             UPDATE thin_session_state SET state='waiting_wake' WHERE session_id='dot028-wait';"
        ).execute(&db).await.unwrap();
        model_wait::record(&db, "dot028-wait", "private model reason", Some(123456)).await.unwrap();
        let ids = ["dot028-wait", "dot028-live", "dot028-wait", "dot028-hidden", "dot028-lost", "dot028-deleted", "dot028-stale"]
            .map(str::to_owned);
        let live = crate::ChatRunControl::pending();
        crate::register_session_executor("dot028-live", &live);
        let first = turn_view::status_batch(&db, &ids).await.unwrap();
        crate::unregister_session_executor("dot028-live", &live);
        assert_eq!(first["mode"], "snapshot");
        assert_eq!(first["items"].as_array().unwrap().len(), 6);
        assert_eq!(first["items"][0], json!({"session_id":"dot028-wait","status":"waiting",
            "actor":"system","until":123456,"kind":"model","started_at":7}));
        assert_eq!(first["items"][1]["session_id"], "dot028-live");
        assert_eq!(first["items"][1]["status"], "running");
        assert_eq!(first["items"][2], json!({"session_id":"dot028-hidden","status":"not_found"}));
        assert_eq!(first["items"][3], json!({"session_id":"dot028-lost","status":"not_found"}));
        assert_eq!(first["items"][5], json!({"session_id":"dot028-stale","status":"unknown"}));
        assert_eq!(first["items"][4]["status"], "ended");
        assert!(!first.to_string().contains("private"));
        assert!(!first.to_string().contains("dot028-other"));

        // Same timestamp, different state. A deleted session may leave an orphaned thin projection.
        sqlx::raw_sql(
            "UPDATE thin_session_state SET state='waiting_user',question='private question' WHERE session_id='dot028-wait';
             DELETE FROM sessions WHERE id='dot028-deleted';"
        ).execute(&db).await.unwrap();
        db.close().await;
        let db = sqlx::SqlitePool::connect_with(
            sqlx::sqlite::SqliteConnectOptions::new().filename(&path).read_only(true),
        ).await.unwrap();
        let next = turn_view::status_batch(&db, &ids).await.unwrap();
        assert_eq!(next["items"][0]["actor"], "user");
        assert_eq!(next["items"][1]["status"], "ended");
        assert_eq!(next["items"][4], json!({"session_id":"dot028-deleted","status":"not_found"}));
        assert!(!next.to_string().contains("private"));
        assert_eq!(next, turn_view::status_batch(&db, &ids).await.unwrap());
        db.close().await;
    }

    #[test]
    fn status_delta_request_validation_enforces_bounds_and_tier_a() {
        let initial = parse_request(r#"{"operation":"status_delta","session_ids":["b","a","b"]}"#).unwrap();
        let with_null = parse_request(r#"{"operation":"status_delta","session_ids":["a"],"cursor":null}"#).unwrap();
        let with_cursor = parse_request(r#"{"operation":"status_delta","session_ids":["a"],"cursor":"ep-1"}"#).unwrap();
        let max_cursor_raw = serde_json::json!({"operation":"status_delta","session_ids":["a"],"cursor":"x".repeat(128)}).to_string();
        let max_cursor = parse_request(&max_cursor_raw).unwrap();
        let envelope = serde_json::json!({"auth":"fixture","request":with_cursor}).to_string();
        assert_eq!(authenticate_line(&envelope, "invalid").unwrap_err().code, "unauthenticated");
        assert_eq!(authenticate_line(&envelope, "fixture").unwrap(), with_cursor);
        assert_eq!(operation_of(&initial), "status_delta");
        assert_eq!(request_tier(&initial), "A");
        assert!(!is_privileged_request(&initial));
        assert_eq!(operation_of(&with_null), "status_delta");
        assert_eq!(operation_of(&with_cursor), "status_delta");
        assert_eq!(operation_of(&max_cursor), "status_delta");

        let audit_none = AuditEntry::for_request(&initial, chrono::Utc::now());
        assert_eq!(audit_none.message.as_deref(), Some("session_count=3;cursor=none"));
        let audit_present = AuditEntry::for_request(&with_cursor, chrono::Utc::now());
        assert_eq!(audit_present.message.as_deref(), Some("session_count=1;cursor=present"));
        assert!(!audit_present.message.as_deref().unwrap().contains("ep-1"));

        for count in [200, 201] {
            let raw = serde_json::json!({"operation":"status_delta","session_ids":vec!["a";count]});
            assert_eq!(parse_request(&raw.to_string()).is_ok(), count == 200);
        }
        let oversized = serde_json::json!({"operation":"status_delta","session_ids":["a"],"cursor":"x".repeat(129)}).to_string();
        for bad in [
            r#"{"operation":"status_delta","session_ids":[]}"#,
            r#"{"operation":"status_delta","session_ids":["a"," "]}"#,
            r#"{"operation":"status_delta","session_ids":["a"],"cursor":""}"#,
            r#"{"operation":"status_delta","session_ids":["a"],"cursor":"   "}"#,
            r#"{"operation":"status_delta","session_ids":["a"],"cursor":" ep-1 "}"#,
            r#"{"operation":"status_delta","session_ids":["a"],"cursor":"ep 1"}"#,
            r#"{"operation":"status_delta","session_ids":["a"],"cursor":"ep\n1"}"#,
            r#"{"operation":"status_delta","session_ids":["a"],"cursor":"ep\t1"}"#,
            r#"{"operation":"status_delta","session_ids":["a"],"cursor":"ep\u00001"}"#,
            r#"{"operation":"status_delta","session_ids":["a"],"cursor":"ep\u001b1"}"#,
            r#"{"operation":"status_delta","session_ids":["a"],"cursor":"游标"}"#,
            r#"{"operation":"status_delta","session_ids":["a"],"cursor":1}"#,
            r#"{"operation":"status_delta","session_ids":["a"],"delivery_authorized":true}"#,
            r#"{"operation":"status_delta","session_ids":["a"],"extra":1}"#,
            oversized.as_str(),
        ] {
            assert!(parse_request(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn status_delta_shrinks_unchanged_polls_and_handles_same_ms_replay_eviction_and_restart() {
        use crate::agent::turn_view::{self, StatusDeltaStore};
        use serde_json::json;

        let path = tempfile::NamedTempFile::new().unwrap().into_temp_path();
        let db = crate::storage::db::connect_startup(path.to_str().unwrap()).await.unwrap();
        let mut store = StatusDeltaStore::new("bootA", 4);

        // 0. Empty DB safely reports not_found and deltas cleanly.
        let empty_ids = vec!["missing-1".to_owned()];
        let empty_snap = turn_view::status_delta_with_store(&db, &empty_ids, None, &mut store)
            .await
            .unwrap();
        assert_eq!(empty_snap["mode"], "snapshot");
        assert_eq!(empty_snap["items"], json!([{"session_id": "missing-1", "status": "not_found"}]));

        // Insert 201 sessions so delta-0 starts outside the 200-session visibility window.
        sqlx::raw_sql(
            "WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<200)
             INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
               SELECT 'delta-'||i,'private title','/synthetic','model',1,i+10,'thin' FROM n;
             WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<200)
             INSERT INTO thin_session_state(session_id,state,reason,updated_at)
               SELECT 'delta-'||i,'ended','private reply',100 FROM n;"
        )
        .execute(&db)
        .await
        .unwrap();

        let ids: Vec<String> = (0..200).map(|i| format!("delta-{i}")).collect();

        // 1. Initial call returns authoritative snapshot and cursor (delta-0 outside 200-item window -> not_found).
        let snap = turn_view::status_delta_with_store(&db, &ids, None, &mut store)
            .await
            .unwrap();
        assert_eq!(snap["mode"], "snapshot");
        assert_eq!(snap["resnapshot_reason"], "initial");
        assert_eq!(snap["items"].as_array().unwrap().len(), 200);
        assert_eq!(snap["items"][0], json!({"session_id": "delta-0", "status": "not_found"}));
        let c1 = snap["cursor"].as_str().unwrap().to_owned();
        let snap_bytes = serde_json::to_vec(&snap).unwrap().len();
        assert!(snap_bytes > 5_000, "expected large 200-session snapshot, got {snap_bytes}");

        // 2. Unchanged poll returns empty delta and reuses cursor without churning retention.
        let idle = turn_view::status_delta_with_store(&db, &ids, Some(&c1), &mut store)
            .await
            .unwrap();
        assert_eq!(idle, json!({"mode": "delta", "cursor": c1, "changed": []}));
        let idle_bytes = serde_json::to_vec(&idle).unwrap().len();
        assert!(idle_bytes < 128, "unchanged delta must stay tiny, got {idle_bytes}");

        // 3. Visibility-window shift (delta-0 enters window, delta-1 drops out) + same-ms state change + live overlay + deletion.
        sqlx::raw_sql(
            "UPDATE sessions SET updated_at=999 WHERE id='delta-0';
             INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
               VALUES ('delta-201','private title','/synthetic','model',1,998,'thin');
             UPDATE thin_session_state SET state='waiting_user',question='private question' WHERE session_id='delta-0';
             DELETE FROM sessions WHERE id='delta-2';"
        )
        .execute(&db)
        .await
        .unwrap();
        let live = crate::ChatRunControl::pending();
        crate::register_session_executor("delta-3", &live);
        let d1 = turn_view::status_delta_with_store(&db, &ids, Some(&c1), &mut store)
            .await
            .unwrap();
        crate::unregister_session_executor("delta-3", &live);

        assert_eq!(d1["mode"], "delta");
        let c2 = d1["cursor"].as_str().unwrap().to_owned();
        assert_ne!(c2, c1);
        let changed = d1["changed"].as_array().unwrap();
        assert_eq!(changed.len(), 4);
        assert_eq!(changed[0]["session_id"], "delta-0");
        assert_eq!(changed[0]["status"], "waiting");
        assert_eq!(changed[0]["actor"], "user");
        assert_eq!(changed[1], json!({"session_id": "delta-1", "status": "not_found"}));
        assert_eq!(changed[2], json!({"session_id": "delta-2", "status": "not_found"}));
        assert_eq!(changed[3]["session_id"], "delta-3");
        assert_eq!(changed[3]["status"], "running");
        assert!(!d1.to_string().contains("private"));

        // 4. Consumer crash-before-ack replay with c1 after another change returns all changes since c1.
        sqlx::query("UPDATE thin_session_state SET state='waiting_user' WHERE session_id='delta-4'")
            .execute(&db)
            .await
            .unwrap();
        let replay = turn_view::status_delta_with_store(&db, &ids, Some(&c1), &mut store)
            .await
            .unwrap();
        assert_eq!(replay["mode"], "delta");
        let replay_ids: Vec<&str> = replay["changed"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["session_id"].as_str().unwrap())
            .collect();
        // delta-3 returned to ended after live executor unregistered; delta-0, delta-1, delta-2, delta-4 differ from c1.
        assert_eq!(replay_ids, vec!["delta-0", "delta-1", "delta-2", "delta-4"]);

        // 5. Duplicate session_ids with identical first-seen order match cleanly; reordered triggers session_set_changed.
        let dup_a = vec!["delta-0".to_owned(), "delta-4".to_owned(), "delta-0".to_owned()];
        let dup_b = vec!["delta-0".to_owned(), "delta-0".to_owned(), "delta-4".to_owned()];
        let reordered = vec!["delta-4".to_owned(), "delta-0".to_owned()];
        let dup_snap = turn_view::status_delta_with_store(&db, &dup_a, None, &mut store)
            .await
            .unwrap();
        let c_dup = dup_snap["cursor"].as_str().unwrap().to_owned();
        let dup_idle = turn_view::status_delta_with_store(&db, &dup_b, Some(&c_dup), &mut store)
            .await
            .unwrap();
        assert_eq!(dup_idle, json!({"mode": "delta", "cursor": c_dup, "changed": []}));
        let set_changed = turn_view::status_delta_with_store(&db, &reordered, Some(&c_dup), &mut store)
            .await
            .unwrap();
        assert_eq!(set_changed["mode"], "snapshot");
        assert_eq!(set_changed["resnapshot_reason"], "session_set_changed");
        assert_eq!(set_changed["items"].as_array().unwrap().len(), 2);

        // 6. Retention eviction forces explicit resnapshot instead of pretending unchanged.
        for extra in 5..9 {
            sqlx::query("UPDATE thin_session_state SET state='waiting_user' WHERE session_id=?")
                .bind(format!("delta-{extra}"))
                .execute(&db)
                .await
                .unwrap();
            let _ = turn_view::status_delta_with_store(&db, &ids, None, &mut store)
                .await
                .unwrap();
        }
        let evicted = turn_view::status_delta_with_store(&db, &ids, Some(&c1), &mut store)
            .await
            .unwrap();
        assert_eq!(evicted["mode"], "snapshot");
        assert_eq!(evicted["resnapshot_reason"], "cursor_expired");
        assert_eq!(evicted["items"].as_array().unwrap().len(), 200);

        // 7. Sequence wrap (u64::MAX) rotates boot_epoch and drops prior cursors so cursors never collide.
        let mut wrap_store = StatusDeltaStore::new("bootWrap", 4);
        wrap_store.set_next_seq_for_test(u64::MAX - 1);
        let before_wrap = turn_view::status_delta_with_store(&db, &reordered, None, &mut wrap_store)
            .await
            .unwrap();
        let c_max = before_wrap["cursor"].as_str().unwrap().to_owned();
        let after_wrap = turn_view::status_delta_with_store(&db, &reordered, None, &mut wrap_store)
            .await
            .unwrap();
        let c_rotated = after_wrap["cursor"].as_str().unwrap().to_owned();
        assert_ne!(c_rotated, c_max);
        let stale_after_wrap = turn_view::status_delta_with_store(&db, &reordered, Some(&c_max), &mut wrap_store)
            .await
            .unwrap();
        assert_eq!(stale_after_wrap["mode"], "snapshot");
        assert_eq!(stale_after_wrap["resnapshot_reason"], "cursor_expired");

        // 8. Process restart (new boot epoch) forces explicit resnapshot.
        let mut restarted = StatusDeltaStore::new("bootB", 4);
        let after_restart = turn_view::status_delta_with_store(&db, &ids, Some(&c2), &mut restarted)
            .await
            .unwrap();
        assert_eq!(after_restart["mode"], "snapshot");
        assert_eq!(after_restart["resnapshot_reason"], "cursor_expired");
        assert_eq!(after_restart["items"].as_array().unwrap().len(), 200);

        // 9. Production global status_delta entrypoint works on read-only SQLite (proves zero writes).
        db.close().await;
        let ro_db = sqlx::SqlitePool::connect_with(
            sqlx::sqlite::SqliteConnectOptions::new().filename(&path).read_only(true),
        )
        .await
        .unwrap();
        let prod_snap = turn_view::status_delta(&ro_db, &reordered, None).await.unwrap();
        assert_eq!(prod_snap["mode"], "snapshot");
        let prod_cursor = prod_snap["cursor"].as_str().unwrap().to_owned();
        let prod_idle = turn_view::status_delta(&ro_db, &reordered, Some(&prod_cursor)).await.unwrap();
        assert_eq!(prod_idle, json!({"mode": "delta", "cursor": prod_cursor, "changed": []}));
        ro_db.close().await;
    }

    fn send_json(message: &str, delivery: Option<bool>) -> String {
        match delivery {
            Some(value) => format!(
                r#"{{"operation":"send","session_id":"s-1","message":"{message}","delivery_authorized":{value}}}"#
            ),
            None => format!(r#"{{"operation":"send","session_id":"s-1","message":"{message}"}}"#),
        }
    }

    #[test]
    fn delivery_authorization_is_required_and_never_inferred_from_wording() {
        // The text explicitly asks for a merge, and the request still fails:
        // only the structured field can authorize delivery (M48).
        let raw = r#"{"operation":"send","session_id":"s-1","message":"please open a PR and merge it"}"#;
        assert!(parse_request(raw).is_err());
        let request = parse_request(&send_json("merge it", Some(false)))
            .expect("the explicit field is accepted as data");
        assert!(matches!(
            request,
            Request::Send {
                delivery_authorized: false,
                ..
            }
        ));
        assert_eq!(admit(false).delivery, DeliveryAuthorization::NotRequested);
        assert_eq!(admit(true).delivery, DeliveryAuthorization::Explicit);
        assert_eq!(admit(false).source, DISPATCH_SOURCE);
    }

    #[test]
    fn a_typo_in_a_field_name_is_rejected_instead_of_silently_dropped() {
        let raw = r#"{"operation":"send","session_id":"s-1","message":"hi","delivery_authorized":true,"delivery_authrized":true}"#;
        assert!(parse_request(raw).is_err());
    }

    #[test]
    fn unknown_operations_are_rejected() {
        assert!(parse_request(r#"{"operation":"run_shell","command":"rm -rf /"}"#).is_err());
        // A transport address is not an operation.
        assert!(parse_request(r#"{"operation":"tcp://127.0.0.1:1234"}"#).is_err());
        assert!(parse_request("").is_err());
        assert!(parse_request("not json at all").is_err());
    }

    #[test]
    fn send_mode_is_a_closed_set_and_defaults_to_steer() {
        // CF-HDE-R8: `mode` is optional (absent = the interface's plain Enter,
        // i.e. steer), and an unknown direction is refused rather than guessed —
        // guessing wrong means the user thinks they interjected and they queued.
        let absent = parse_request(&send_json("go", Some(false)))
            .expect("send without mode stays legal");
        assert!(matches!(absent, Request::Send { mode: None, .. }));
        for mode in SEND_MODES {
            let raw = format!(
                r#"{{"operation":"send","session_id":"s-1","message":"go","delivery_authorized":false,"mode":"{mode}"}}"#
            );
            let request = parse_request(&raw).expect("a known mode is accepted");
            assert!(matches!(request, Request::Send { mode: Some(_), .. }));
        }
        let bogus = r#"{"operation":"send","session_id":"s-1","message":"go","delivery_authorized":false,"mode":"shout"}"#;
        let error = parse_request(bogus).expect_err("an unknown direction must be refused");
        assert_eq!(error.code, "invalid_request");
    }

    #[test]
    fn interface_error_codes_are_stable_and_round_trip() {
        // CF-HDE-R0 / R7: the interface reports these codes back over the same
        // Response envelope, so they must deserialize here byte-for-byte.
        for code in INTERFACE_ERROR_CODES {
            let raw = format!(r#"{{"code":"{code}","message":"x"}}"#);
            let body: ErrorBody = serde_json::from_str(&raw).expect("a known code round-trips");
            assert_eq!(body.code, code);
        }
        assert_eq!(ErrorBody::not_found("x").code, "not_found");
        assert_eq!(ErrorBody::internal("x").code, "internal");
    }

    #[test]
    fn resolve_approval_carries_an_optional_note_but_never_widens_the_decision() {
        // M265: the reason for a rejection rides along with the rejection, so the
        // model sees one decision instead of a denial followed by a separate steer.
        let with_note = parse_request(
            r#"{"operation":"resolve_approval","approval_id":"a-1","approve":false,"note":"  keep the stash  "}"#,
        )
        .expect("an optional note is legal");
        match with_note {
            Request::ResolveApproval { approve, note, .. } => {
                assert!(!approve, "a note never turns a denial into an approval");
                assert_eq!(note.as_deref(), Some("keep the stash"));
            }
            other => panic!("expected resolve_approval, got {other:?}"),
        }

        // Absent and blank notes stay "no note": the pre-M265 request is unchanged.
        let absent = parse_request(r#"{"operation":"resolve_approval","approval_id":"a-1","approve":true}"#)
            .expect("the note is optional");
        assert!(matches!(absent, Request::ResolveApproval { note: None, .. }));
        let blank = parse_request(
            r#"{"operation":"resolve_approval","approval_id":"a-1","approve":false,"note":"   "}"#,
        )
        .expect("a blank note is not a failure");
        assert!(matches!(blank, Request::ResolveApproval { note: None, .. }));

        // Over the limit is refused at the boundary, never silently truncated.
        let long = format!(
            r#"{{"operation":"resolve_approval","approval_id":"a-1","approve":false,"note":"{}"}}"#,
            "x".repeat(crate::agent::permission_intent::PERMISSION_NOTE_MAX_CHARS + 1)
        );
        let error = parse_request(&long).expect_err("an over-long note is refused");
        assert_eq!(error.code, "invalid_request");
        assert!(error.message.contains("note"), "{}", error.message);
    }

    #[test]
    fn field_validation_is_fail_closed() {
        assert!(parse_request(&send_json("   ", Some(false))).is_err());
        assert!(parse_request(r#"{"operation":"send","session_id":"","message":"hi","delivery_authorized":false}"#).is_err());
        assert!(parse_request(
            r#"{"operation":"set_permission","session_id":"s-1","permission_mode":"godmode"}"#
        )
        .is_err());
        assert!(parse_request(r#"{"operation":"set_model","model":""}"#).is_err());
        assert!(parse_request(r#"{"operation":"resolve_approval","approval_id":"","approve":true}"#).is_err());
        for mode in PERMISSION_MODES {
            assert!(parse_request(&format!(
                r#"{{"operation":"set_permission","session_id":"s-1","permission_mode":"{mode}"}}"#
            ))
            .is_ok());
        }
    }

    #[test]
    fn m334_refresh_models_requires_privilege_and_has_closed_schema() {
        let request = parse_request(r#"{"operation":"refresh_models"}"#).unwrap();
        assert_eq!(operation_of(&request), "refresh_models");
        assert!(is_privileged_request(&request));
        assert!(parse_request(r#"{"operation":"refresh_models","token":"secret"}"#).is_err());
    }

    #[test]
    fn m286_list_models_dispatch_is_read_only_and_credential_free() {
        let request = parse_request(r#"{"operation":"list_models","endpoint":"openai"}"#).unwrap();
        assert_eq!(operation_of(&request), "list_models");
        let serialized = serde_json::to_string(&AuditEntry::for_request(&request, chrono::Utc::now())).unwrap();
        assert!(!serialized.contains("api_key"));
    }

    #[test]
    fn build_cache_cleanup_is_reachable_from_the_background_entry() {
        // CF-BLD-R4: reclaiming the build cache must not need the GUI (or an
        // unlocked screen). It is an ordinary forwarded operation that takes no
        // fields, so nothing about it can be argued into deleting anything.
        let request = parse_request(r#"{"operation":"clean_build_cache"}"#)
            .expect("a fieldless cleanup request parses");
        assert!(matches!(request, Request::CleanBuildCache {}));
        assert_eq!(operation_of(&request), "clean_build_cache");
        let entry = AuditEntry::for_request(&request, chrono::Utc::now());
        assert_eq!(entry.operation, "clean_build_cache");
        assert!(entry.session_id.is_none());
        assert!(entry.delivery_authorized.is_none());
    }

    #[test]
    fn every_r6_capability_has_a_parseable_request() {
        // CF-HDE-R6: model pick/change, switch session, stop, approvals,
        // main-display move — all reachable from the background entry.
        for raw in [
            r#"{"operation":"create_and_send","project":"/tmp/p","message":"go","model":"deepseek/v4","permission_mode":"trusted","delivery_authorized":true}"#,
            r#"{"operation":"set_model","session_id":"s-1","model":"deepseek/v4"}"#,
            r#"{"operation":"set_model","model":"deepseek/v4"}"#,
            r#"{"operation":"switch_session","session_id":"s-1"}"#,
            r#"{"operation":"stop","session_id":"s-1"}"#,
            r#"{"operation":"stop"}"#,
            r#"{"operation":"list_approvals"}"#,
            r#"{"operation":"resolve_approval","approval_id":"a-1","approve":true}"#,
            r#"{"operation":"focus_main_display"}"#,
        ] {
            parse_request(raw).unwrap_or_else(|error| panic!("{raw} -> {}", error.message));
        }
    }

    #[test]
    fn audit_records_who_when_session_and_the_original_text() {
        let request = parse_request(&send_json("fix #590", Some(true))).unwrap();
        let entry = AuditEntry::for_request(&request, chrono::Utc::now());
        assert_eq!(entry.source, DISPATCH_SOURCE);
        assert_eq!(entry.operation, "send");
        assert_eq!(entry.session_id.as_deref(), Some("s-1"));
        assert_eq!(entry.message.as_deref(), Some("fix #590"));
        assert_eq!(entry.delivery_authorized, Some(true));
        assert!(!entry.at.is_empty());
    }

    #[test]
    fn audit_log_is_append_only_json_lines_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dispatch-audit.log");
        let log = AuditLog::new(&path);
        let request = parse_request(&send_json("one", Some(false))).unwrap();
        log.append(&AuditEntry::for_request(&request, chrono::Utc::now()))
            .unwrap();
        log.append(&AuditEntry::for_request(&request, chrono::Utc::now()))
            .unwrap();
        let body = std::fs::read_to_string(&path).unwrap();
        assert_eq!(body.lines().count(), 2);
        for line in body.lines() {
            let parsed: AuditEntry = serde_json::from_str(line).unwrap();
            assert_eq!(parsed.source, DISPATCH_SOURCE);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o077,
                0
            );
        }
    }

    #[test]
    fn another_local_user_is_rejected() {
        assert!(authorize_peer(1000, 1001).is_err());
        assert!(authorize_peer(1001, 1001).is_ok());
    }
}

#[cfg(all(test, unix))]
#[path = "../tests/support/short_socket.rs"]
mod short_socket;

#[cfg(all(test, unix))]
mod unix_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};

    fn private_dir() -> tempfile::TempDir {
        let dir = short_socket::short_socket_dir();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    #[test]
    fn a_world_readable_or_non_socket_endpoint_is_rejected() {
        let uid = socket::current_uid();
        let dir = private_dir();
        let path = dir.path().join("dispatch.sock");

        // A regular file is not an endpoint.
        std::fs::write(&path, "not a socket").unwrap();
        assert!(socket::validate_socket(&path, uid, uid).is_err());

        // A socket reachable by other users is refused too.
        std::fs::remove_file(&path).unwrap();
        let _listener = UnixListener::bind(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(socket::validate_socket(&path, uid, uid).is_err());

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(socket::validate_socket(&path, uid, uid).is_ok());
    }

    #[test]
    fn a_group_writable_directory_is_rejected() {
        let uid = socket::current_uid();
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(socket::validate_socket_dir(dir.path(), uid).is_err());
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(socket::validate_socket_dir(dir.path(), uid).is_ok());
    }

    #[test]
    fn socket_bind_preserves_concurrent_directory_permissions() {
        const CHILD: &str = "CF_SOCKET_CREATION_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // A regression may alter the entire process's creation mask. Keep
            // even the failure case out of other tests and real app directories.
            let root = private_dir();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "headless_dispatch::unix_tests::socket_bind_preserves_concurrent_directory_permissions",
                    "--nocapture",
                ])
                .env_clear()
                .env(CHILD, root.path())
                .env("HOME", root.path())
                .env("TMPDIR", root.path())
                .current_dir(root.path())
                .output()
                .unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            assert!(String::from_utf8_lossy(&output.stdout).contains("concurrent directory modes checked"));
            return;
        }

        use std::os::unix::fs::DirBuilderExt;
        let root = std::env::temp_dir();
        assert_eq!(root.as_os_str(), std::env::var_os(CHILD).unwrap());
        let path = root.join("dispatch.sock");
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                for _ in 0..512 {
                    let listener = socket::bind(&path).unwrap();
                    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
                    drop(listener);
                    std::fs::remove_file(&path).unwrap();
                }
            });
            start.wait();
            let other = root.join("audit");
            for _ in 0..512 {
                std::fs::DirBuilder::new().mode(0o700).create(&other).unwrap();
                let mode = std::fs::metadata(&other).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o700, "unrelated directory created with mode {mode:o}");
                std::fs::remove_dir(&other).unwrap();
            }
        });
        println!("concurrent directory modes checked");
    }

    #[test]
    fn competing_socket_binds_publish_one_private_listener_without_staging_files() {
        let dir = private_dir();
        let path = dir.path().join("dispatch.sock");
        let start = std::sync::Barrier::new(2);
        let bind = || {
            start.wait();
            socket::bind(&path)
        };
        let (a, b) = std::thread::scope(|scope| {
            let first = scope.spawn(bind);
            let second = bind();
            (first.join().unwrap(), second)
        });
        assert_ne!(a.is_ok(), b.is_ok());
        let _owner = a.or(b).unwrap();
        let _client = UnixStream::connect(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn bind_creates_a_private_socket_and_refuses_to_clobber_foreign_files() {
        let dir = private_dir();
        let path = dir.path().join("dispatch.sock");
        let listener = socket::bind(&path).expect("a fresh private socket binds");
        drop(listener);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o077,
            0,
            "socket must not be group/world accessible"
        );

        // Something that is not our socket must never be replaced.
        let other = dir.path().join("other.sock");
        std::fs::write(&other, "important").unwrap();
        assert!(socket::prepare_socket(&other).is_err());
        assert!(other.exists());
    }

    #[test]
    fn the_kernel_reports_the_connected_peers_uid() {
        // Two ends of one socket pair are, by construction, the same user.
        // This is the credential the server trusts.
        let (_client, server) = UnixStream::pair().unwrap();
        assert_eq!(socket::peer_uid_of(&server).unwrap(), socket::current_uid());
    }

    #[test]
    fn usage_windows_real_socket_round_trip_is_model_scoped_and_audited() {
        struct WindowHost(std::sync::Mutex<crate::config::settings::Settings>);
        impl DispatchHost for WindowHost {
            fn execute(&self, request: &Request) -> Result<serde_json::Value, ErrorBody> {
                let mut settings = self.0.lock().unwrap();
                match request {
                    Request::SetUsageWindow { endpoint, model, rule } => {
                        if let Some(rule) = rule { rule.validate().map_err(ErrorBody::invalid)?; }
                        let key = model.as_deref().map(|model| crate::agent::usage_windows::model_key(endpoint, model)).unwrap_or_else(|| endpoint.clone());
                        let rules = if model.is_some() { &mut settings.model_usage_windows } else { &mut settings.endpoint_usage_windows };
                        if let Some(rule) = rule { rules.insert(key, rule.clone()); } else { rules.remove(&key); }
                        Ok(serde_json::json!({"endpoint":endpoint,"model":model,"rule":rule}))
                    }
                    Request::GetUsageWindows {} => Ok(serde_json::to_value(&settings.model_usage_windows).unwrap()),
                    Request::SetSessionUsageWindowOverride { session_id, ignore } => {
                        // 后台入口落到界面按钮用的同一个函数上，不另造一条路径。
                        crate::agent::usage_windows::cache_session_override(session_id.clone(), *ignore)
                            .map_err(ErrorBody::invalid)?;
                        Ok(serde_json::json!({"session_id":session_id,"ignore":ignore}))
                    }
                    _ => Err(ErrorBody::invalid("unsupported test operation")),
                }
            }
        }
        let dir = private_dir();
        let path = dir.path().join("window.sock");
        let audit_path = dir.path().join("audit.jsonl");
        let listener = socket::bind(&path).unwrap();
        let token = install_dispatch_token(dir.path()).unwrap();
        let host: std::sync::Arc<dyn DispatchHost> = std::sync::Arc::new(WindowHost(std::sync::Mutex::new(crate::config::settings::Settings::default())));
        let audit = AuditLog::new(&audit_path);
        let worker = std::thread::spawn(move || {
            for _ in 0..4 {
                let (stream, _) = listener.accept().unwrap();
                server::handle_connection(stream, &host, Some(&audit), socket::current_uid(), &token, || true);
            }
        });
        for (model, mode) in [("pro","custom"),("flash","anytime")] {
            let request = serde_json::json!({"operation":"set_usage_window","endpoint":"synthetic","model":model,"rule":{"mode":mode,"timezone":"UTC","weekdays":[1],"periods":[{"start":"09:00","end":"12:00"}]}});
            let reply = client::request(&path, &request.to_string()).unwrap();
            assert!(reply.ok);
            assert_eq!(reply.result.unwrap()["model"], model);
        }
        let reply = client::request(&path, r#"{"operation":"get_usage_windows"}"#).unwrap();
        assert!(reply.ok);
        let config = reply.result.unwrap();
        assert_eq!(config[crate::agent::usage_windows::model_key("synthetic","pro")]["mode"], "custom");
        assert_eq!(config[crate::agent::usage_windows::model_key("synthetic","flash")]["mode"], "anytime");
        // CF-WINDOW-R6/R7：「本会话忽略时段限制」也要能从后台入口下得去，
        // 而且落到界面按钮用的同一份会话状态上。
        let session = "dispatch-window-override-session";
        assert!(!crate::agent::usage_windows::session_ignores_windows(session));
        let reply = client::request(&path, &serde_json::json!({"operation":"set_session_usage_window_override","session_id":session,"ignore":true}).to_string()).unwrap();
        assert!(reply.ok, "{:?}", reply.error);
        assert_eq!(reply.result.unwrap()["ignore"], true);
        assert!(crate::agent::usage_windows::session_ignores_windows(session), "后台入口必须落到界面用的同一份状态上");
        crate::agent::usage_windows::cache_session_override(session.into(), false).unwrap();
        assert!(!crate::agent::usage_windows::session_ignores_windows(session));
        worker.join().unwrap();
        let log = std::fs::read_to_string(audit_path).unwrap();
        assert!(log.contains("set_usage_window") && log.contains("get_usage_windows") && log.contains("model=pro"));
        assert!(log.contains("set_session_usage_window_override") && log.contains("ignore_usage_windows=true"), "豁免操作必须留审计：{log}");
    }

    #[test]
    fn server_answers_a_real_socket_client_and_writes_the_audit_log() {
        struct Recording;
        impl DispatchHost for Recording {
            fn execute(&self, request: &Request) -> Result<serde_json::Value, ErrorBody> {
                Ok(serde_json::json!({ "operation": operation_of(request) }))
            }
        }

        let dir = private_dir();
        let path = dir.path().join("dispatch.sock");
        let audit_path = dir.path().join("dispatch-audit.log");
        let listener = socket::bind(&path).unwrap();
        let token = install_dispatch_token(dir.path()).unwrap();
        let host: std::sync::Arc<dyn DispatchHost> = std::sync::Arc::new(Recording);
        let audit = AuditLog::new(&audit_path);
        std::thread::spawn(move || {
            let _ = server::serve(listener, host, Some(audit), token, || true);
        });

        let response = client::request(
            &path,
            r#"{"operation":"status","session_id":"s-1"}"#,
        )
        .expect("a real client reaches the server");
        assert!(response.ok);
        assert_eq!(
            response.result.unwrap()["operation"],
            serde_json::json!("status")
        );

        // A request the entry point cannot understand is refused, and the
        // refusal never reaches the host as an executed action.
        let bad = client::request(&path, r#"{"operation":"exec","cmd":"id"}"#).unwrap();
        assert!(!bad.ok);
        assert_eq!(bad.error.unwrap().code, "invalid_request");

        let logged = std::fs::read_to_string(&audit_path).unwrap();
        assert!(
            logged.contains("status") && !logged.contains("\"operation\":\"exec\""),
            "only parsed requests are audited: {logged}"
        );
    }

    #[test]
    fn h1_wrong_or_missing_auth_is_unauthenticated_before_the_request_is_parsed() {
        let wrong = authenticate_line(
            r#"{"auth":"not-the-token","request":{"operation":"this-is-not-a-real-operation"}}"#,
            "expected-token",
        )
        .unwrap_err();
        assert_eq!(wrong.code, "unauthenticated");
        let missing = authenticate_line(
            r#"{"operation":"status","session_id":"s-1"}"#,
            "expected-token",
        )
        .unwrap_err();
        assert_eq!(missing.code, "unauthenticated");
    }

    #[test]
    fn h1_token_file_is_private_and_changes_every_install() {
        let dir = private_dir();
        let first = install_dispatch_token(dir.path()).unwrap();
        let second = install_dispatch_token(dir.path()).unwrap();
        assert_ne!(first, second);
        assert_eq!(first.len(), 64);
        let path = dir.path().join("dispatch.token");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777,
            0o700
        );
        remove_dispatch_token(dir.path());
        assert!(!path.exists());
    }

    #[test]
    fn h1_privileged_ops_default_off_returns_forbidden_by_setting_without_calling_the_host() {
        struct CountingHost(std::sync::atomic::AtomicUsize);
        impl DispatchHost for CountingHost {
            fn execute(&self, _request: &Request) -> Result<serde_json::Value, ErrorBody> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(serde_json::json!({"called": true}))
            }
        }
        let dir = private_dir();
        let path = dir.path().join("dispatch.sock");
        let token = install_dispatch_token(dir.path()).unwrap();
        let listener = socket::bind(&path).unwrap();
        let host = std::sync::Arc::new(CountingHost(std::sync::atomic::AtomicUsize::new(0)));
        let dyn_host: std::sync::Arc<dyn DispatchHost> = host.clone();
        let token_for_server = token.clone();
        let worker = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            server::handle_connection(stream, &dyn_host, None, socket::current_uid(), &token_for_server, || false);
        });
        let body = serde_json::json!({
            "auth": token,
            "request": {"operation":"resolve_approval","approval_id":"a-1","approve":true}
        });
        let reply = client::request_raw(&path, &body.to_string()).unwrap();
        let reply: Response = serde_json::from_str(&reply).unwrap();
        assert!(!reply.ok);
        assert_eq!(reply.error.unwrap().code, "forbidden_by_setting");
        worker.join().unwrap();
        assert_eq!(host.0.load(std::sync::atomic::Ordering::SeqCst), 0);

        let downgrade = Request::SetPermission {
            session_id: "s-1".into(),
            permission_mode: "safe".into(),
        };
        assert!(is_privileged_request(&downgrade));
        assert_eq!(request_tier(&downgrade), "C");
        let deny = Request::ResolveApproval {
            approval_id: "a-1".into(),
            approve: false,
            note: None,
        };
        assert!(is_privileged_request(&deny));
    }

    #[test]
    fn h1_privileged_ops_reach_the_host_when_the_setting_is_on_and_the_token_is_not_audited() {
        struct CountingHost(std::sync::atomic::AtomicUsize);
        impl DispatchHost for CountingHost {
            fn execute(&self, _request: &Request) -> Result<serde_json::Value, ErrorBody> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(serde_json::json!({"called": true}))
            }
        }
        let dir = private_dir();
        let path = dir.path().join("dispatch.sock");
        let audit_path = dir.path().join("audit.jsonl");
        let token = install_dispatch_token(dir.path()).unwrap();
        let listener = socket::bind(&path).unwrap();
        let host = std::sync::Arc::new(CountingHost(std::sync::atomic::AtomicUsize::new(0)));
        let dyn_host: std::sync::Arc<dyn DispatchHost> = host.clone();
        let token_for_server = token.clone();
        let audit_for_server = audit_path.clone();
        let worker = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let audit = AuditLog::new(audit_for_server);
            server::handle_connection(stream, &dyn_host, Some(&audit), socket::current_uid(), &token_for_server, || true);
        });
        let body = serde_json::json!({
            "auth": token,
            "request": {"operation":"resolve_approval","approval_id":"a-1","approve":true}
        });
        let reply = client::request_raw(&path, &body.to_string()).unwrap();
        let reply: Response = serde_json::from_str(&reply).unwrap();
        assert!(reply.ok, "{reply:?}");
        worker.join().unwrap();
        assert_eq!(host.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        let logged = std::fs::read_to_string(&audit_path).unwrap();
        assert!(logged.contains("\"tier\":\"C\""));
        assert!(logged.contains("\"auth\":\"ok\""));
        assert!(logged.contains(TIMELINE_LOCAL_ENTRY));
        assert!(!logged.contains(&token), "the token must not be written to the audit log");
    }
}

#[cfg(all(test, unix))]
mod m277_launch_retry_tests {
    use super::launch_retry::{dispatch_with_launch, is_connection_refused};
    use super::{ErrorBody, Response};
    use std::cell::Cell;
    use std::path::Path;
    use std::time::Duration;

    const SOCKET: &str = "/tmp/m277-synthetic.sock";
    const TIMEOUT: Duration = Duration::from_millis(20);

    const SEND: &str = r#"{"operation":"send","session_id":"fake","message":"once","delivery_authorized":false}"#;

    fn refused() -> ErrorBody {
        ErrorBody { code: "dispatch_not_ready".into(), message: "Connection refused".into() }
    }

    #[test]
    fn dot009_read_only_never_launches_or_replays() {
        let attempts = Cell::new(0);
        let launches = Cell::new(0);
        let dir = super::short_socket::short_socket_dir();
        let path = dir.path().join("dispatch.sock");
        let result = dispatch_with_launch(
            &path,
            r#"{"operation":"list_approvals"}"#,
            |_, _| { attempts.set(attempts.get() + 1); Err(refused()) },
            || panic!("probe must not reserve"),
            || { launches.set(launches.get() + 1); Ok(()) },
            |_| false,
            TIMEOUT,
        );
        assert!(result.is_err());
        assert_eq!(launches.get(), 0);
        assert_eq!(attempts.get(), 1);
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);
    }

    #[test]
    fn dot009_live_listener_cannot_be_displaced() {
        let dir = super::short_socket::short_socket_dir();
        let path = dir.path().join("dispatch.sock");
        let _owner = super::socket::bind(&path).unwrap();
        assert!(super::socket::bind(&path).is_err());
    }

    #[test]
    fn dot009_double_start_and_stale_owner_recovery() {
        use super::{instance, launch_retry, socket};
        let dir = super::short_socket::short_socket_dir();
        let path = dir.path().join("dispatch.sock");
        let barrier = std::sync::Barrier::new(2);
        let owners = std::thread::scope(|scope| {
            let start = || {
                barrier.wait();
                instance::claim(dir.path(), &path).unwrap()
            };
            let other = scope.spawn(start);
            [start(), other.join().unwrap()]
        });
        assert_eq!(owners.iter().flatten().count(), 1);
        assert!(instance::reserve_launch(dir.path(), &path).unwrap().is_none());
        drop(socket::bind(&path).unwrap());
        super::install_dispatch_token(dir.path()).unwrap();
        assert!(!launch_retry::endpoint_ready(&path));
        assert!(instance::claim(dir.path(), &path).unwrap().is_none());
        drop(owners);
        let ticket = instance::reserve_launch(dir.path(), &path).unwrap().unwrap();
        assert!(instance::reserve_launch(dir.path(), &path).unwrap().is_none());
        let _new_owner = instance::claim(dir.path(), &path).unwrap().unwrap();
        drop(ticket);
        let _listener = socket::bind(&path).unwrap();
        assert!(launch_retry::endpoint_ready(&path));
    }

    #[test]
    fn dot009_concurrent_cold_requests_share_one_virtual_launcher() {
        use std::sync::{Barrier, atomic::{AtomicUsize, Ordering}};
        let dir = super::short_socket::short_socket_dir();
        let path = dir.path().join("dispatch.sock");
        let launches = AtomicUsize::new(0);
        let reservations = Barrier::new(2);
        std::thread::scope(|scope| {
            let submit = || {
                let mut attempts = 0;
                let reply = dispatch_with_launch(
                    &path,
                    SEND,
                    |_, _| {
                        attempts += 1;
                        if attempts == 1 { Err(refused()) } else { Ok(Response::ok(true.into())) }
                    },
                    || {
                        let ticket = super::instance::reserve_launch(dir.path(), &path);
                        reservations.wait();
                        ticket
                    },
                    || {
                        launches.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    },
                    |_| true,
                    TIMEOUT,
                ).unwrap();
                assert!(reply.ok);
                assert_eq!(attempts, 2);
            };
            scope.spawn(submit);
            submit();
        });
        assert_eq!(launches.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn dot009_unsafe_lock_is_not_reclaimed() {
        let dir = super::short_socket::short_socket_dir();
        let path = dir.path().join("dispatch.sock");
        let target = dir.path().join("sentinel");
        std::fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("desktop.lock")).unwrap();
        assert!(super::instance::claim(dir.path(), &path).is_err());
        assert!(super::instance::reserve_launch(dir.path(), &path).is_err());
        assert_eq!(std::fs::read_to_string(target).unwrap(), "keep");
    }

    #[test]
    fn dot009_unready_owner_then_same_process_accepts_once() {
        use super::{client, instance, socket};
        use std::io::{BufRead, BufReader, Write};
        let dir = super::short_socket::short_socket_dir();
        let path = dir.path().join("dispatch.sock");
        let _owner = instance::claim(dir.path(), &path).unwrap().unwrap();
        let no_launch = || panic!("never launch a second app");
        for op in ["status", "list_approvals", "list_queued_messages", "get_usage_windows",
                   "get_quota", "usage_status", "list_models", "pm_status", "pm_list_decisions", "unknown"] {
            let raw = if op == "status" {
                r#"{"operation":"status","session_id":"fake"}"#.to_owned()
            } else {
                serde_json::json!({"operation": op}).to_string()
            };
            let error = dispatch_with_launch(&path, &raw, client::request,
                || panic!("probe must not reserve"), no_launch, |_| panic!(), TIMEOUT).unwrap_err();
            assert_eq!(error.code, "dispatch_not_ready");
        }
        assert!(dispatch_with_launch(&path, SEND, client::request,
            || instance::reserve_launch(dir.path(), &path), no_launch, |_| false, Duration::ZERO).is_err());
        assert!(instance::claim(dir.path(), &path).unwrap().is_none());
        let listener = socket::bind(&path).unwrap();
        let token = super::install_dispatch_token(dir.path()).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut raw = String::new();
            BufReader::new(&stream).read_line(&mut raw).unwrap();
            assert_eq!(super::authenticate_line(raw.trim(), &token).unwrap(), super::parse_request(SEND).unwrap());
            let response = Response::ok(serde_json::json!({"pid": std::process::id()}));
            writeln!(stream, "{}", serde_json::to_string(&response).unwrap()).unwrap();
            listener
        });
        let reply = dispatch_with_launch(&path, SEND, client::request,
            || panic!("already connected"), no_launch, |_| panic!(), TIMEOUT).unwrap();
        assert_eq!(reply.result.unwrap()["pid"], std::process::id());
        let listener = server.join().unwrap();
        listener.set_nonblocking(true).unwrap();
        assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    }

    /// M277 R2 T3: a refused first connection launches the app once, waits for
    /// the entry point and retries exactly once — then the request succeeds.
    #[test]
    fn m277_refused_connection_launches_and_retries_once() {
        let attempts = Cell::new(0);
        let launches = Cell::new(0);
        let waited = Cell::new(0);
        let result = dispatch_with_launch(
            Path::new(SOCKET),
            SEND,
            |_, _| {
                attempts.set(attempts.get() + 1);
                if attempts.get() == 1 {
                    Err(refused())
                } else {
                    Ok(Response::ok(serde_json::json!({ "dispatched": true })))
                }
            },
            || Ok(Some(tempfile::tempfile().unwrap())),
            || {
                launches.set(launches.get() + 1);
                Ok(())
            },
            |_| {
                waited.set(waited.get() + 1);
                true
            },
            TIMEOUT,
        );
        let response = result.expect("retry after launch must succeed");
        assert!(response.ok);
        assert_eq!(attempts.get(), 2, "exactly one retry");
        assert_eq!(launches.get(), 1, "the app is launched once");
        assert!(waited.get() >= 1, "the retry waits for the entry point");
    }

    /// M277 R2 T4: when both attempts fail the error names the launch attempt
    /// and keeps both causes instead of a bare `Connection refused`.
    #[test]
    fn m277_failure_after_launch_states_it_launched_and_retried() {
        let attempts = Cell::new(0);
        let launches = Cell::new(0);
        let error = dispatch_with_launch(
            Path::new(SOCKET),
            SEND,
            |_, _| {
                attempts.set(attempts.get() + 1);
                Err(refused())
            },
            || Ok(Some(tempfile::tempfile().unwrap())),
            || {
                launches.set(launches.get() + 1);
                Ok(())
            },
            |_| false,
            TIMEOUT,
        )
        .expect_err("both attempts are refused");
        assert_eq!(attempts.get(), 2);
        assert_eq!(launches.get(), 1);
        assert!(
            error.message.contains("launched CodeFactory in the background and retried once"),
            "must state the launch attempt: {}",
            error.message
        );
        assert!(
            error.message.contains("first attempt") && error.message.contains("retry"),
            "must keep both causes: {}",
            error.message
        );
    }

    /// M277 R2 T5: an error that is not a refused connection (here a malformed
    /// reply) must never launch the app or retry.
    #[test]
    fn m277_non_connection_error_never_launches() {
        let attempts = Cell::new(0);
        let launches = Cell::new(0);
        let error = dispatch_with_launch(
            Path::new(SOCKET),
            SEND,
            |_, _| {
                attempts.set(attempts.get() + 1);
                Err(ErrorBody::internal("malformed reply: expected value"))
            },
            || Ok(Some(tempfile::tempfile().unwrap())),
            || {
                launches.set(launches.get() + 1);
                Ok(())
            },
            |_| true,
            TIMEOUT,
        )
        .expect_err("the request failed");
        assert_eq!(attempts.get(), 1, "no retry for a delivered request");
        assert_eq!(launches.get(), 0, "no launch for a delivered request");
        assert_eq!(error.message, "malformed reply: expected value");
    }

    /// M277 R2 T6: a healthy first attempt has zero side effects.
    #[test]
    fn m277_healthy_first_attempt_does_not_launch() {
        let launches = Cell::new(0);
        let result = dispatch_with_launch(
            Path::new(SOCKET),
            SEND,
            |_, _| Ok(Response::ok(serde_json::json!({ "dispatched": true }))),
            || Ok(Some(tempfile::tempfile().unwrap())),
            || {
                launches.set(launches.get() + 1);
                Ok(())
            },
            |_| true,
            TIMEOUT,
        );
        assert!(result.is_ok());
        assert_eq!(launches.get(), 0);
    }

    /// M277 R2: only "the app is not listening" errors are retried, and the
    /// classifier must not swallow business failures.
    #[test]
    fn m277_connection_refused_classifier() {
        assert!(is_connection_refused(&refused()));
        assert!(!is_connection_refused(&ErrorBody::internal(
            "could not read reply (os error 2): No such file or directory"
        )));
        assert!(!is_connection_refused(&ErrorBody::internal("malformed reply: x")));
        assert!(!is_connection_refused(&ErrorBody::denied("task was denied")));
    }
}

