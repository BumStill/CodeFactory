// SPDX-License-Identifier: Apache-2.0
//! CF-DOT-027C-WIN: real thin loop, routed HTTP transport and SQLite.
//! Only the provider responses and the browser action are synthetic.
use super::super::RoutedDesktopModelTransport;
use super::{cm, openai_candidate, serve_captured_responses, test_client, OPENAI_OK};
use crate::agent::{
    context_policy::DesktopContextPolicy,
    failover::{ActiveRouteState, EndpointHealthRegistry, RouteCandidatePlan},
    permission_gateway::DesktopPermissionGateway,
    persistence::SqlitePersistence,
};
use crate::openrouter::types::{ToolCall, ToolDefinition};
use codefactory_agent_loop::{
    events::{CollectingEventSink, EventSink},
    run::{
        run_agent_loop, FinalizationPolicy, LoopInputs, LoopServices, RunConfig, StopReason,
        TurnCapability,
    },
    services::{AllowAllContextCompaction, NoOpCompactor, NoOpFactChecker, NoOpHooks, NoSteering},
    tool::{ToolBackend, ToolCtx, ToolError, ToolExecutionStatus, ToolInvocationResult},
    types::StreamEvent,
};
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

struct Browser {
    body: String,
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl ToolBackend for Browser {
    async fn thin_mode(&self, _: &str) -> bool {
        true
    }
    async fn list_schemas(&self) -> Vec<ToolDefinition> {
        vec![crate::tools::browser_session::definition()]
    }
    async fn execute(
        &self,
        call: &ToolCall,
        args: &Value,
        _: &ToolCtx,
    ) -> Result<ToolInvocationResult, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(call.function.name, "browser_session");
        assert_eq!(call.id, "read-1");
        assert_eq!(
            args,
            &json!({"action":"open","url":"https://fixture.invalid/page"})
        );
        Ok(ToolInvocationResult {
            content: self.body.clone(),
            is_error: false,
            status: ToolExecutionStatus::Done,
            command: "browser_session open".into(),
            kind: codefactory_agent_core::ToolKind::ReadOnly,
            return_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
            error: None,
            metadata: None,
            next_working_directory: None,
            duration_ms: 1,
        })
    }
}

struct Sink {
    events: CollectingEventSink,
    stop_on_retry: bool,
    cancel: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl EventSink for Sink {
    fn emit(&self, event: StreamEvent) {
        if self.stop_on_retry && matches!(&event, StreamEvent::TransportRetry { .. }) {
            self.cancel.store(true, Ordering::SeqCst);
        }
        self.events.emit(event);
    }
}

const EMPTY: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
const EOF: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":null}]}\n\n";
const PARTIAL: &str =
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"o\"},\"finish_reason\":null}]}\n\n";

fn calls(items: &[(&str, &str)], metered: bool) -> String {
    let tools: Vec<_> = items
        .iter()
        .enumerate()
        .map(|(index, (id, args))| {
            json!({
                "index": index, "id": id, "type": "function",
                "function": {"name": "browser_session", "arguments": args}
            })
        })
        .collect();
    let mut frame =
        json!({"choices":[{"index":0,"delta":{"tool_calls":tools},"finish_reason":"tool_calls"}]});
    if metered {
        frame["usage"] = json!({"prompt_tokens":11,"completion_tokens":3,"total_tokens":14});
    }
    format!("data: {frame}\n\ndata: [DONE]\n\n")
}

#[test]
fn dot027c_browser_replay_respects_action_arguments_and_tab_changes() {
    use super::super::same_recovery_action;
    use codefactory_agent_loop::transport::CompletedTools;

    let read = json!({"action":"read","session_id":"s","target":"tab"});
    let with_note = json!({"action":"read","session_id":"s","target":"tab","description":"again"});
    for (field, value) in [
        ("session_id", "other"), ("url", "https://fixture.invalid/another"),
        ("target", "other"), ("action", "snapshot"), ("query", "other"),
        ("text", ""), ("expected_url", "https://fixture.invalid/expected"), ("path", "file"),
    ] {
        let mut changed = read.clone();
        changed[field] = json!(value);
        assert!(!same_recovery_action("browser_session", &read, &changed, true), "{field}");
    }
    assert!(!same_recovery_action("browser_session", &json!({}), &json!({"description":"x"}), true));
    assert!(!same_recovery_action("other", &read, &with_note, true));
    let call = |id: &str, args: &Value| ToolCall {
        id: id.to_string(),
        r#type: "function".into(),
        function: crate::openrouter::types::FunctionCall {
            name: "browser_session".into(),
            arguments: args.to_string(),
        },
    };
    let retry = call("retry", &with_note);
    let mut done = CompletedTools::default();
    done.remember(&call("first", &read), &read);
    assert!(done.contains_with_recency(&retry, same_recovery_action));
    let select = json!({"action":"select_tab","session_id":"s","target":"next"});
    done.remember(&call("select", &select), &select);
    assert!(!done.contains_with_recency(&retry, same_recovery_action));
    assert!(done.contains_with_recency(&call("first", &select), same_recovery_action));
    assert!(done.contains_with_recency(&call("new", &read), same_recovery_action));
}

#[test]
fn dot027c_browser_replay_only_creation_ignores_returned_session_id() {
    use super::super::same_recovery_action;

    for action in ["open", "attach"] {
        let original = json!({"action":action,"url":"https://fixture.invalid/page"});
        let mut echoed = original.clone();
        echoed["session_id"] = json!("codefactory-returned");
        assert!(same_recovery_action("browser_session", &original, &echoed, true), "{action}");
        echoed["url"] = json!("https://fixture.invalid/other");
        assert!(!same_recovery_action("browser_session", &original, &echoed, true));
    }
    for action in ["read", "click", "close", "select_tab", "find", "fill", "press"] {
        let a = json!({"action":action,"session_id":"first"});
        let b = json!({"action":action,"session_id":"second"});
        assert!(!same_recovery_action("browser_session", &a, &b, true), "{action}");
    }
}

#[tokio::test]
async fn dot027c_win_browser_followup() {
    use StopReason::{Cancelled, FailedInternal, Finished};
    // The capture server serves static bodies. Reordering JSON keys must not
    // turn a replay into a different operation. Mixed batches are atomic.
    static FRAMES: std::sync::LazyLock<[String; 8]> = std::sync::LazyLock::new(|| {
        let page = r#"{"action":"open","url":"https://fixture.invalid/page"}"#;
        let reversed = r#"{"url":"https://fixture.invalid/page","action":"open"}"#;
        let extra = r#"{"action":"open","url":"https://fixture.invalid/page","description":"read page"}"#;
        let nullable = r#"{"action":"open","url":"https://fixture.invalid/page","target":null}"#;
        let echoed = r#"{"action":"open","url":"https://fixture.invalid/page","session_id":"codefactory-returned"}"#;
        let other = r#"{"action":"open","url":"https://fixture.invalid/other"}"#;
        [
            calls(&[("read-1", page)], false),
            calls(&[("read-1", page)], true),
            calls(&[("read-1", other)], false),
            calls(&[("new-id", reversed)], false),
            calls(&[("fresh", other), ("new-id", reversed)], false),
            calls(&[("read-2", extra)], false),
            calls(&[("read-2", nullable)], false),
            calls(&[("read-2", echoed)], false),
        ]
    });
    let [open, metered, same_id, reordered, mixed, extra, nullable, echoed] = FRAMES.each_ref().map(String::as_str);
    let ok = OPENAI_OK.2;
    for (name, stream, expected) in [
        ("empty", vec![open, EMPTY, ok], Finished),
        ("eof-prefix", vec![open, PARTIAL, ok], Finished),
        ("same-id", vec![open, EOF, same_id, ok], Finished),
        ("new-id", vec![open, EMPTY, reordered, ok], Finished),
        ("mixed", vec![open, EMPTY, mixed, ok], Finished),
        ("extra description", vec![open, EOF, extra, ok], Finished),
        ("nullable option", vec![open, EOF, nullable, ok], Finished),
        ("echoed session", vec![open, EOF, echoed, ok], Finished),
        (
            "replay-exhausted",
            vec![open, EMPTY, reordered, same_id],
            FailedInternal,
        ),
        (
            "empty-exhausted",
            vec![open, EMPTY, EMPTY, EMPTY],
            FailedInternal,
        ),
        (
            "reported-usage",
            vec![metered, EOF, EOF, EOF],
            FailedInternal,
        ),
        ("cancel", vec![open, EMPTY], Cancelled),
    ] {
        tokio::time::timeout(
            Duration::from_secs(30),
            Box::pin(check_case(name, stream.into_iter().map(sse).collect(), expected)),
        )
        .await
        .expect(name);
    }
}

type Response = (&'static str, &'static str, &'static str);

fn sse(body: &'static str) -> Response {
    ("200 OK", "text/event-stream", body)
}

#[tokio::test]
async fn dot027c_browser_permission_denial() {
    static OPEN: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        calls(&[("read-1", r#"{"action":"open","url":"https://fixture.invalid/page"}"#)], false)
    });
    let open = sse(&OPEN);
    let auth = ("401 Unauthorized", "application/json", r#"{"error":"private-detail"}"#);
    let denied = ("403 Forbidden", "application/json", r#"{"error":"private-detail"}"#);
    let event = sse("data: {\"error\":{\"code\":\"permission_denied\",\"message\":\"private-detail\"}}\n\n");
    for (name, stream) in [
        ("auth-401", vec![open, auth]),
        ("auth-403", vec![open, denied]),
        ("auth-recovery", vec![open, sse(EOF), denied]),
        ("auth-event", vec![open, event]),
    ] {
        tokio::time::timeout(
            Duration::from_secs(30),
            Box::pin(check_case(name, stream, StopReason::FailedInternal)),
        ).await.expect(name);
    }
    let quoted = ("403 Forbidden", "application/json", r#"{"error":"HTTP 401 Unauthorized"}"#);
    let busy = ("503 Service Unavailable", "application/json", r#"{"error":"HTTP 403 Forbidden"}"#);
    let limited = ("429 Too Many Requests", "application/json", r#"{"error":"HTTP 403 Forbidden"}"#);
    for (name, response) in [
        ("fallback", denied), ("fallback", quoted), ("busy", busy), ("limited", limited),
    ] {
        tokio::time::timeout(
            Duration::from_secs(30),
            Box::pin(check_case(name, vec![open, response, OPENAI_OK], StopReason::Finished)),
        ).await.expect(name);
    }
}

async fn check_case(name: &str, stream: Vec<Response>, expected: StopReason) {
    let dir = tempfile::tempdir().unwrap();
    let db = crate::storage::db::connect("sqlite::memory:")
        .await
        .unwrap();
    let n = stream.len();
    let (url, hits, captures) = serve_captured_responses(stream);
    let id = uuid::Uuid::new_v4().to_string();
    let root = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO sessions(id,title,cwd,model_id,permission_mode,created_at,updated_at,delivery_mode)
         VALUES (?,'fixture',?,'synthetic-model','trusted',1,1,'thin')",
    ).bind(&id).bind(dir.path().to_str().unwrap()).execute(&db).await.unwrap();
    let instruction = "Read the page and reply ok.";
    sqlx::query(
        "INSERT INTO messages(id,session_id,role,content,created_at) VALUES (?,?,'user',?,2)",
    )
    .bind(&root)
    .bind(&id)
    .bind(instruction)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at)
         VALUES (?,?,'working','active',1,1)",
    )
    .bind(&root)
    .bind(&id)
    .execute(&db)
    .await
    .unwrap();
    let tools = Arc::new(Browser {
        body: format!("SYNTHETIC_BODY {}", uuid::Uuid::new_v4()),
        calls: AtomicUsize::new(0),
    });
    let sink = Arc::new(Sink {
        events: CollectingEventSink::new(),
        stop_on_retry: expected == StopReason::Cancelled,
        cancel: Arc::new(AtomicBool::new(false)),
    });
    // Use the app-independent desktop services directly. The Windows test
    // executable must not pull in Tauri's AppHandle through AgentLoop (#166).
    let route = openai_candidate("synthetic-endpoint", "synthetic-model", url.clone());
    let mut plan = RouteCandidatePlan::new(route);
    if matches!(name, "fallback" | "auth-recovery" | "auth-401") {
        plan.push_fallback(openai_candidate("secondary", "fallback-model", url.clone()));
    }
    let route_state = ActiveRouteState::from_plan_with_health(
        plan,
        EndpointHealthRegistry::new(Duration::from_secs(120)),
    );
    let settings = Arc::new(tokio::sync::RwLock::new(Default::default()));
    route_state.attach_usage_settings(settings.clone());
    let cancel = Some(sink.cancel.clone());
    let inputs = LoopInputs {
        messages: vec![cm("user", instruction)],
        system_prompt: "Synthetic fixture".into(),
        tool_defs: tools.list_schemas().await,
        completion_instruction: instruction.into(),
        fact_check_instruction: instruction.into(),
        audit_session_id: id.clone(),
        root_turn_id: Some(root.clone()),
        mutation_permit: None,
        knowledge_library_ids: None,
        cancel: cancel.clone(),
    };
    let config = RunConfig {
        finalization: FinalizationPolicy::ReleaseWithWarning,
        turn_capability: TurnCapability::Implement,
        gate_benchmark: false,
        progress_window: 8,
        recovery_limit: 0,
        max_iterations: 6,
        wall_budget_applies: false,
        context_compression: false,
        overload_backoff: false,
        overload_retry_delays: [Duration::ZERO; 2],
        inspection_budget: false,
        replay_rejected_draft: false,
        tool_heartbeat_interval: None,
        long_tool_wait_threshold: Duration::from_secs(60),
        tool_amplification_threshold: None,
        session_id: id.clone(),
        endpoint_name: "synthetic-endpoint".into(),
        model_id: "synthetic-model".into(),
        base_url: url,
        usage_run_id: uuid::Uuid::new_v4().to_string(),
        surface: "interactive".into(),
        task_id: None,
        anonymous: false,
        is_chatgpt: false,
        cwd: dir.path().to_owned(),
    };
    let svc = LoopServices {
        transport: Arc::new(RoutedDesktopModelTransport {
            http: test_client(),
            events: sink.clone(),
            session_id: id.clone(),
            route_state: route_state.clone(),
            cancel: cancel.clone(),
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            db: db.clone(),
            root_turn_id: Some(root.clone()),
            mutation_permit: None,
            context_authorization: None,
            anonymous: false,
            durable_provider_required: true,
        }),
        tools: tools.clone(),
        persistence: Arc::new(SqlitePersistence {
            db: db.clone(),
            session_id: id.clone(),
            anonymous: false,
        }),
        events: sink.clone(),
        budget: Arc::new(codefactory_agent_loop::journal::NullBudget),
        compactor: Arc::new(NoOpCompactor),
        context_compaction_gate: Arc::new(AllowAllContextCompaction),
        permission: Arc::new(DesktopPermissionGateway {
            settings: settings.clone(),
            db: db.clone(),
            session_id: id.clone(),
            root_turn_id: Some(root.clone()),
            task_id: None,
            mutation_permit: None,
            anonymous: false,
            events: sink.clone(),
            pending_permissions: Default::default(),
            cancel,
            browser_read_granted: false,
            browser_act_granted: AtomicBool::new(false),
        }),
        hooks: Arc::new(NoOpHooks),
        context_policy: Arc::new(DesktopContextPolicy {
            settings,
            db: db.clone(),
            session_id: id.clone(),
            route_state,
            expand_context_window: false,
        }),
        fact_checker: Arc::new(NoOpFactChecker),
        steer: Arc::new(NoSteering),
    };
    let outcome = Box::pin(run_agent_loop(inputs, config, svc)).await.unwrap();
    assert_eq!(outcome.stop_reason, expected, "{name}");
    assert_eq!(hits.load(Ordering::SeqCst), n, "{name}");
    assert_eq!(
        tools.calls.load(Ordering::SeqCst),
        1,
        "{name}: browser executed twice"
    );
    let events = sink.events.events();
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, StreamEvent::TransportRetry { .. }))
            .count(),
        if sink.stop_on_retry { 1 } else if name == "fallback" { 0 } else { n - 2 },
        "{name}"
    );
    let receipts: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::ToolResult {
                tool_call_id,
                content,
                status,
                is_error,
                ..
            } => Some((
                tool_call_id.as_str(),
                content.as_str(),
                status.as_str(),
                *is_error,
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        receipts,
        [("read-1", tools.body.as_str(), "done", false)],
        "{name}"
    );
    let notices: Vec<String> = sqlx::query_scalar(
        "SELECT content FROM messages WHERE role='system' AND completion_state='turn_notice'",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    let usage: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT input_tokens,output_tokens FROM model_usage_events WHERE session_id=?",
    )
    .bind(&id)
    .fetch_all(&db)
    .await
    .unwrap();
    let reported = if name == "reported-usage" {
        vec![(11, 3)]
    } else {
        vec![]
    };
    assert_eq!(
        usage, reported,
        "{name} must not invent or double count usage"
    );
    let shown: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            StreamEvent::InterruptedUsage {
                input_tokens,
                output_tokens,
            } => Some((*input_tokens as i64, *output_tokens as i64)),
            _ => None,
        })
        .collect();
    assert_eq!(shown, reported, "{name}");
    if expected == StopReason::FailedInternal {
        assert!(
            !events.iter().any(|e| matches!(e, StreamEvent::Done { .. })),
            "{name}"
        );
        let terminal = events.iter().position(|event| matches!(event,
            StreamEvent::TurnActivityUpdated { root_turn_id, terminal_reason: Some(reason), .. }
                if root_turn_id == &root && reason == "model_output_incomplete"
        )).expect(name);
        let reason: String = sqlx::query_scalar(
            "SELECT terminal_reason FROM chat_turn_state
             WHERE session_id=? AND root_turn_id=? AND status='failed_internal' AND completed_at IS NOT NULL",
        ).bind(&id).bind(&root).fetch_one(&db).await.unwrap();
        assert_eq!(reason, "model_output_incomplete", "{name}");
        let visible: Vec<_> = events[..terminal]
            .iter()
            .filter_map(|e| match e {
                StreamEvent::CompletionGateAction { kind, detail } if kind == "turn_notice" => {
                    Some(detail.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(notices.len(), 1, "{name}");
        assert!(notices[0].contains("模型"), "{name}");
        assert_eq!(visible, notices, "{name}");
        if name.starts_with("auth-") {
            assert!(notices[0].contains("凭据或访问权限"), "{name}");
            assert!(!notices[0].contains("private-detail"), "{name}");
        }
    } else {
        if name == "fallback" {
            assert_eq!(notices.len(), 1);
            assert!(notices[0].contains("fallback-model"));
            assert!(!notices[0].contains("private-detail"));
        } else {
            assert!(notices.is_empty(), "{name}");
        }
        if expected == StopReason::Finished {
            assert_eq!(outcome.final_text, "ok", "{name}");
            let text: String = events
                .iter()
                .filter_map(|e| match e {
                    StreamEvent::TextDelta { content } => Some(content.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(text, "ok", "{name}");
        }
    }
    let requests = captures.lock().unwrap();
    assert!(!requests[0].contains(&tools.body));
    for (i, capture) in requests[1..].iter().enumerate() {
        let req: Value = serde_json::from_str(capture.split_once("\r\n\r\n").unwrap().1).unwrap();
        let model = if name == "fallback" && i == 1 { "fallback-model" } else { "synthetic-model" };
        assert_eq!(req["model"], model);
        let results: Vec<_> = req["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "tool")
            .collect();
        assert_eq!(results.len(), 1, "{name}");
        assert_eq!(results[0]["tool_call_id"], "read-1");
        assert!(results[0]["content"].to_string().contains(&tools.body));
    }
}
