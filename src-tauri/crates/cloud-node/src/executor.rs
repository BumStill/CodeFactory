use async_trait::async_trait;
use codefactory_agent_loop::{
    events::CollectingEventSink,
    journal::{NullBudget, NullPersistence},
    run::{run_agent_loop, FinalizationPolicy, LoopInputs, LoopServices, RunConfig, TurnCapability},
    services::{AllowAllContextCompaction, AllowAllPermissions, ContextPolicy, NoOpCompactor, NoOpFactChecker, NoOpHooks, NoSteering},
    tool::{ToolBackend, ToolCtx, ToolError, ToolInvocationResult},
    transport::{ModelResponse, ModelTransport, RoundOptions, TransportError},
    types::{ChatMessage, MessageContent, ToolCall, ToolDefinition},
};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::Mutex;

use crate::{CloudError, ModelRouter};

struct CloudTransport<R: ModelRouter> { router: Arc<Mutex<R>> }

#[async_trait]
impl<R: ModelRouter + 'static> ModelTransport for CloudTransport<R> {
    async fn complete(&self, messages: &[ChatMessage], _tools: &[ToolDefinition], _opts: &RoundOptions) -> Result<ModelResponse, TransportError> {
        let prompt = messages.iter().rev().find_map(|message| match &message.content { MessageContent::Text(text) if message.role == "user" => Some(text.as_str()), _ => None }).unwrap_or_default();
        self.router.lock().await.complete(prompt).await.map(|reply| ModelResponse { text: reply.text, ..Default::default() }).map_err(|error| match error { CloudError::QuotaExhausted { .. } => TransportError::Fatal(error.to_string()), _ => TransportError::Retryable(error.to_string()) })
    }
}

struct NoCloudTools;
#[async_trait]
impl ToolBackend for NoCloudTools {
    async fn list_schemas(&self) -> Vec<ToolDefinition> { Vec::new() }
    async fn execute(&self, _call: &ToolCall, _args: &serde_json::Value, _ctx: &ToolCtx) -> Result<ToolInvocationResult, ToolError> { Err(ToolError { message: "no tool schema was advertised".into() }) }
}

struct CloudContext;
#[async_trait]
impl ContextPolicy for CloudContext {
    async fn context_window(&self, _estimated_tokens: u32) -> (u32, u32) { (64_000, 64_000) }
    async fn supports_vision(&self) -> bool { false }
    async fn round_reasoning_effort(&self) -> String { String::new() }
}

pub(crate) async fn execute<R: ModelRouter + 'static>(router: Arc<Mutex<R>>, session_id: &str, cwd: PathBuf, prompt: &str) -> Result<String, CloudError> {
    let inputs = LoopInputs {
        messages: vec![ChatMessage { role: "user".into(), content: MessageContent::Text(prompt.into()), tool_calls: None, tool_call_id: None, name: None, reasoning_content: None }],
        system_prompt: "You are CodeFactory cloud node. Use business wording and complete the member's task inside their workspace.".into(),
        tool_defs: Vec::new(), completion_instruction: prompt.into(), fact_check_instruction: prompt.into(), audit_session_id: session_id.into(), root_turn_id: None, mutation_permit: None, knowledge_library_ids: None, cancel: None,
    };
    let config = RunConfig {
        finalization: FinalizationPolicy::ReleaseWithWarning, turn_capability: TurnCapability::Implement, gate_benchmark: false, progress_window: 8, recovery_limit: 0, max_iterations: 1, wall_budget_applies: false, context_compression: false, overload_backoff: false, overload_retry_delays: [Duration::ZERO, Duration::ZERO], inspection_budget: false, replay_rejected_draft: false, tool_heartbeat_interval: None, long_tool_wait_threshold: Duration::from_secs(60), tool_amplification_threshold: None,
        session_id: session_id.into(), endpoint_name: "cloud-router".into(), model_id: "automatic".into(), base_url: String::new(), usage_run_id: session_id.into(), surface: "cloud_node".into(), task_id: None, anonymous: true, is_chatgpt: false, cwd,
    };
    let services = LoopServices {
        transport: Arc::new(CloudTransport { router }), tools: Arc::new(NoCloudTools), persistence: Arc::new(NullPersistence), events: Arc::new(CollectingEventSink::new()), budget: Arc::new(NullBudget), compactor: Arc::new(NoOpCompactor), context_compaction_gate: Arc::new(AllowAllContextCompaction), permission: Arc::new(AllowAllPermissions), hooks: Arc::new(NoOpHooks), context_policy: Arc::new(CloudContext), fact_checker: Arc::new(NoOpFactChecker), steer: Arc::new(NoSteering),
    };
    run_agent_loop(inputs, config, services).await.map(|outcome| outcome.final_text).map_err(|error| {
        let message = error.to_string();
        if let Some(recovery) = message.strip_prefix("model quota exhausted; expected recovery ") {
            CloudError::QuotaExhausted { recovery: recovery.to_owned() }
        } else {
            CloudError::Provider(message)
        }
    })
}
