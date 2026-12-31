// SPDX-License-Identifier: Apache-2.0
//! Wire types shared by the desktop agent loop and the headless sidecar.
//!
//! Moved here verbatim from `src/openrouter/types.rs` (keystone slice 4.1) so
//! the tauri-free shared loop crate owns them. `crate::openrouter::types`
//! re-exports this module, so every existing `crate::openrouter::types::*` path
//! keeps compiling. Behaviour and serde representation are unchanged.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: MessageContent,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Reasoning trace from "thinking-mode" models (DeepSeek reasoner family,
    /// Claude extended-thinking, etc.). When this field is present on an
    /// assistant message that's being replayed, the provider requires us
    /// to echo it back verbatim — omitting it triggers HTTP 400.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Parts(Vec<ContentPart>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContentPart {
    pub r#type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// OpenAI-compatible image content. When `type == "image_url"`, this
    /// carries `{"url": "data:image/png;base64,..."}`. OpenRouter, OpenAI,
    /// most providers honour this format directly.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_url: Option<ImageUrl>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageUrl {
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub r#type: String,
    pub function: FunctionCall,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolDefinition>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<serde_json::Value>,
    pub stream: bool,
    pub temperature: f32,
    pub max_tokens: u32,
    /// OpenAI-standard streaming usage-reporting toggle. Supported by
    /// OpenRouter, DeepSeek, OpenAI, Together, Fireworks, etc. Avoid the
    /// OpenRouter-only `usage: { include: true }` field — providers like
    /// DeepSeek reject unknown top-level fields with HTTP 400.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_options: Option<StreamOptions>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StreamOptions {
    pub include_usage: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub r#type: String,
    pub function: FunctionDefinition,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionDefinition {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

// ── Streaming types ──────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct StreamChunk {
    pub choices: Vec<StreamChoice>,
    #[serde(default)]
    pub usage: Option<Usage>,
}

#[derive(Debug, Deserialize)]
pub struct StreamChoice {
    pub delta: Delta,
    pub finish_reason: Option<String>,
    // Choice index from the wire (always 0 for our single-completion requests);
    // deserialized for wire fidelity, not consumed.
    #[allow(dead_code)]
    pub index: u32,
}

#[derive(Debug, Deserialize, Default)]
pub struct Delta {
    // Role marker ("assistant") sent on the first delta; we assume assistant, so
    // it's deserialized but unused.
    #[allow(dead_code)]
    pub role: Option<String>,
    pub content: Option<String>,
    pub tool_calls: Option<Vec<ToolCallDelta>>,
    /// Streamed reasoning trace (DeepSeek `deepseek-reasoner` etc.).
    /// Accumulated separately from `content` and persisted/replayed on
    /// subsequent turns.
    pub reasoning_content: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ToolCallDelta {
    pub index: u32,
    pub id: Option<String>,
    // Always "function" on the wire; deserialized but unused.
    #[allow(dead_code)]
    pub r#type: Option<String>,
    pub function: Option<FunctionDelta>,
}

#[derive(Debug, Deserialize, Default)]
pub struct FunctionDelta {
    pub name: Option<String>,
    pub arguments: Option<ArgumentDelta>,
}

/// Compatible gateways can send a complete object instead of JSON text.
/// Keep that distinction until the stream has checked for conflicting chunks.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum ArgumentDelta {
    Fragment(String),
    Complete(serde_json::Map<String, serde_json::Value>),
}

#[derive(Debug, Deserialize)]
#[serde(from = "RawUsage")]
pub struct Usage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    // Provider's prompt+completion sum; we track the two components separately,
    // so the total is deserialized but unused.
    #[allow(dead_code)]
    pub total_tokens: u32,
    /// OpenRouter includes actual request cost in the final usage chunk.
    /// Direct providers and subscription endpoints commonly omit it.
    pub cost: Option<f64>,
    pub prompt_tokens_details: Option<PromptTokenDetails>,
    pub completion_tokens_details: Option<CompletionTokenDetails>,
}

#[derive(Debug, Deserialize)]
struct RawUsage {
    prompt_tokens: u32,
    completion_tokens: u32,
    #[serde(default)]
    total_tokens: Option<serde_json::Value>,
    #[serde(default)]
    cost: Option<f64>,
    #[serde(default)]
    prompt_tokens_details: Option<serde_json::Value>,
    #[serde(default)]
    prompt_cache_hit_tokens: Option<serde_json::Value>,
    #[serde(default)]
    completion_tokens_details: Option<serde_json::Value>,
}

fn parse_optional_u32(value: Option<&serde_json::Value>) -> Option<u32> {
    value
        .and_then(|v| v.as_u64())
        .map(|n| n.min(u32::MAX as u64) as u32)
}

impl From<RawUsage> for Usage {
    fn from(raw: RawUsage) -> Self {
        let cached_tokens = parse_optional_u32(
            raw.prompt_tokens_details
                .as_ref()
                .and_then(|details| details.get("cached_tokens")),
        )
        .or_else(|| parse_optional_u32(raw.prompt_cache_hit_tokens.as_ref()));
        let reasoning_tokens = parse_optional_u32(
            raw.completion_tokens_details
                .as_ref()
                .and_then(|details| details.get("reasoning_tokens")),
        );
        Self {
            prompt_tokens: raw.prompt_tokens,
            completion_tokens: raw.completion_tokens,
            total_tokens: parse_optional_u32(raw.total_tokens.as_ref())
                .unwrap_or_else(|| raw.prompt_tokens.saturating_add(raw.completion_tokens)),
            cost: raw.cost,
            prompt_tokens_details: cached_tokens
                .map(|cached_tokens| PromptTokenDetails { cached_tokens }),
            completion_tokens_details: reasoning_tokens
                .map(|reasoning_tokens| CompletionTokenDetails { reasoning_tokens }),
        }
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct PromptTokenDetails {
    #[serde(default)]
    pub cached_tokens: u32,
}

#[derive(Debug, Deserialize, Default)]
pub struct CompletionTokenDetails {
    #[serde(default)]
    pub reasoning_tokens: u32,
}

// ── Model list ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub context_length: u32,
    #[serde(default)]
    pub pricing: Option<ModelPricing>,
    #[serde(default)]
    pub supported_parameters: Option<Vec<String>>,
    /// True when this entry came from `Endpoint.custom_models` rather than
    /// the remote `/models` API. The frontend uses this to label / highlight.
    #[serde(default)]
    pub is_custom: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelPricing {
    pub prompt: String,
    pub completion: String,
}

#[derive(Debug, Deserialize)]
pub struct ModelsResponse {
    pub data: Vec<ModelInfo>,
}

// ── Events sent to frontend via Tauri emit ───────────────────────────────────

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NextActionOwner {
    #[default]
    System,
    External,
    User,
}

impl NextActionOwner {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::External => "external",
            Self::User => "user",
        }
    }

    /// Old or malformed persisted state stays system-owned. Ownership must
    /// never be inferred from the user-facing waiting reason.
    pub fn from_persisted(value: &str) -> Self {
        match value {
            "external" => Self::External,
            "user" => Self::User,
            _ => Self::System,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlanStepEvent {
    pub id: String,
    pub title: String,
    pub kind: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_job_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEvent {
    /// Local chat-only transcript. Never model output, steering or another turn.
    LoginSaveMessage {
        id: String,
        #[serde(default)]
        is_prompt: bool,
        content: String,
    },
    TextDelta {
        content: String,
    },
    PlanUpdated {
        root_turn_id: String,
        revision: i64,
        steps: Vec<PlanStepEvent>,
        explanation: Option<String>,
        waiting_reason: Option<String>,
        next_action_owner: NextActionOwner,
        change_reason: Option<String>,
        created_at: i64,
    },
    TurnActivityUpdated {
        // Objective fields are optional so headless/legacy producers keep the
        // transport event contract while the desktop projects durable state.
        root_turn_id: String,
        revision: i64,
        phase: String,
        status: String,
        recent_activity_kind: String,
        recent_activity_label: String,
        waiting_reason: Option<String>,
        updated_at: i64,
        terminal_reason: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        objective_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        objective_status: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        recovery_owner: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        next_observation_at: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        last_progress_at: Option<i64>,
    },
    ToolCallStart {
        id: String,
        name: String,
        args: serde_json::Value,
    },
    ToolCallArgsDelta {
        index: u32,
        chunk: String,
    },
    ToolCallEnd {
        index: u32,
    },
    ToolResult {
        tool_call_id: String,
        content: String,
        is_error: bool,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        metadata: Option<serde_json::Value>,
    },
    PermissionRequest {
        /// Opaque, single-use durable permission intent. This is the only key
        /// accepted by the response IPC; provider tool_call_id is correlation
        /// data for the visible tool card, never authorization authority.
        intent_id: String,
        tool_call_id: String,
        tool_name: String,
        args: serde_json::Value,
        expires_at: i64,
    },
    /// Already recorded usage for an interrupted run. Display only: this
    /// neither records a second bill nor signals successful completion.
    InterruptedUsage {
        input_tokens: u32,
        output_tokens: u32,
    },
    Done {
        input_tokens: u32,
        output_tokens: u32,
    },
    /// The desktop has durably settled the transport result into the exact
    /// Objective/run-control identity and released the session's single-runner
    /// admission lock. `Done`/`Error` only close provider transport; callers
    /// must wait for this event before starting a queued turn.
    TurnSettled {
        run_instance_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        root_turn_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        objective_id: Option<String>,
        status: String,
    },
    /// Snapshot of how much of the model's context window the last prompt
    /// occupied. Emitted after every assistant turn (whenever we get a
    /// `prompt_tokens` reading back from the provider).
    ContextUsage {
        used_tokens: u32,
        limit_tokens: u32,
        max_limit_tokens: u32,
    },
    /// Notification that the older half of the conversation was compressed
    /// to fit the window. Frontend can toast this so the user knows why a
    /// previous tool result now shows "[elided]".
    ContextCompressed {
        elided_count: usize,
        tokens_freed: u32,
    },
    /// The provider request hit a transient transport or gateway failure and
    /// is being retried in-place instead of failing the user-visible turn.
    TransportRetry {
        label: String,
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        reason: String,
    },
    /// The completion gate acted on this turn: `kind: "recovery"` — it
    /// rejected the model's tool-call-free final response and injected a
    /// recovery instruction (the turn continues); `kind: "ready"` — evidence
    /// is satisfied and a final coverage-audit instruction was injected.
    /// Emitted as an internal stream boundary so the frontend can discard
    /// rejected drafts and verification chatter before the final user answer.
    CompletionGateAction {
        kind: String,
        detail: String,
    },
    /// The journal committed the message and stopped its turn without
    /// sending this input to the model. Never include the attachment text.
    SteerRejected {
        message_id: String,
        client_message_id: Option<String>,
        root_turn_id: String,
    },
    /// Mid-run user input reached the model. Emitted at the round boundary
    /// where it was actually applied, not when it was typed — the frontend
    /// shows it as pending until this lands, so a turn that ends first can
    /// never leave a delivered-looking message that the model never saw.
    SteerApplied {
        message_id: Option<String>,
        content: String,
    },
    Error {
        message: String,
    },
    /// A recoverable product/runtime failure with a stable machine code.
    /// The legacy Error variant remains for compatibility.
    RuntimeError {
        code: String,
        message: String,
        endpoint_id: Option<String>,
        recoverable: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steer_rejection_is_a_distinct_identity_only_receipt() {
        for client in [Some("client"), None] {
            let event = StreamEvent::SteerRejected {
                message_id: "persisted".into(),
                client_message_id: client.map(str::to_owned),
                root_turn_id: "root".into(),
            };
            assert_eq!(serde_json::to_value(event).unwrap(), serde_json::json!({
                "type": "steer_rejected", "message_id": "persisted",
                "client_message_id": client, "root_turn_id": "root"
            }));
        }
    }

    #[test]
    fn next_action_owner_uses_the_wire_contract_and_fails_safe_when_persisted() {
        assert_eq!(
            serde_json::to_value(NextActionOwner::External).unwrap(),
            serde_json::json!("external"),
        );
        assert_eq!(
            NextActionOwner::from_persisted("unexpected"),
            NextActionOwner::System,
        );
        assert_eq!(
            NextActionOwner::from_persisted("system"),
            NextActionOwner::System,
        );
    }

    #[test]
    fn usage_distinguishes_absent_explicit_zero_and_deepseek_cached_tokens() {
        let absent: Usage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 1000,
            "completion_tokens": 200,
            "total_tokens": 1200
        }))
        .unwrap();
        assert!(absent.prompt_tokens_details.is_none());
        assert!(absent.completion_tokens_details.is_none());

        let empty_details: Usage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 1000,
            "completion_tokens": 200,
            "total_tokens": 1200,
            "prompt_tokens_details": {},
            "completion_tokens_details": {}
        }))
        .unwrap();
        assert!(
            empty_details.prompt_tokens_details.is_none(),
            "empty prompt_tokens_details must not fabricate cached_tokens=0"
        );
        assert!(
            empty_details.completion_tokens_details.is_none(),
            "empty completion_tokens_details must not fabricate reasoning_tokens=0"
        );

        let null_cached: Usage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 1000,
            "completion_tokens": 200,
            "total_tokens": 1200,
            "prompt_tokens_details": { "cached_tokens": null },
            "prompt_cache_hit_tokens": null,
            "completion_tokens_details": { "reasoning_tokens": null }
        }))
        .unwrap();
        assert!(null_cached.prompt_tokens_details.is_none());
        assert!(null_cached.completion_tokens_details.is_none());

        let explicit_zero: Usage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 1000,
            "completion_tokens": 200,
            "total_tokens": 1200,
            "prompt_tokens_details": { "cached_tokens": 0 },
            "completion_tokens_details": { "reasoning_tokens": 0 }
        }))
        .unwrap();
        assert_eq!(
            explicit_zero.prompt_tokens_details.as_ref().map(|d| d.cached_tokens),
            Some(0)
        );
        assert_eq!(
            explicit_zero.completion_tokens_details.as_ref().map(|d| d.reasoning_tokens),
            Some(0)
        );

        let deepseek_hit: Usage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 2000,
            "completion_tokens": 300,
            "total_tokens": 2300,
            "prompt_cache_hit_tokens": 1500,
            "prompt_cache_miss_tokens": 500
        }))
        .unwrap();
        assert_eq!(
            deepseek_hit.prompt_tokens_details.as_ref().map(|d| d.cached_tokens),
            Some(1500)
        );

        let deepseek_zero: Usage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 2000,
            "completion_tokens": 300,
            "total_tokens": 2300,
            "prompt_cache_hit_tokens": 0,
            "prompt_cache_miss_tokens": 2000
        }))
        .unwrap();
        assert_eq!(
            deepseek_zero.prompt_tokens_details.as_ref().map(|d| d.cached_tokens),
            Some(0)
        );

        let empty_details_with_deepseek: Usage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 2000,
            "completion_tokens": 300,
            "total_tokens": 2300,
            "prompt_tokens_details": {},
            "prompt_cache_hit_tokens": 640
        }))
        .unwrap();
        assert_eq!(
            empty_details_with_deepseek.prompt_tokens_details.as_ref().map(|d| d.cached_tokens),
            Some(640)
        );

        let both_present: Usage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 2000,
            "completion_tokens": 300,
            "total_tokens": 2300,
            "prompt_tokens_details": { "cached_tokens": 800 },
            "prompt_cache_hit_tokens": 640
        }))
        .unwrap();
        assert_eq!(
            both_present.prompt_tokens_details.as_ref().map(|d| d.cached_tokens),
            Some(800)
        );

        let explicit_zero_precedence: Usage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 2000,
            "completion_tokens": 300,
            "total_tokens": 2300,
            "prompt_tokens_details": { "cached_tokens": 0 },
            "prompt_cache_hit_tokens": 640
        }))
        .unwrap();
        assert_eq!(
            explicit_zero_precedence
                .prompt_tokens_details
                .as_ref()
                .map(|d| d.cached_tokens),
            Some(0)
        );

        let missing_and_null_total: Usage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 120,
            "completion_tokens": 30
        }))
        .unwrap();
        assert_eq!(missing_and_null_total.total_tokens, 150);

        let malformed_optional_fields: Usage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 1000,
            "completion_tokens": 200,
            "total_tokens": u64::from(u32::MAX) + 50,
            "prompt_tokens_details": { "cached_tokens": -1 },
            "prompt_cache_hit_tokens": "12",
            "completion_tokens_details": { "reasoning_tokens": 12.5 }
        }))
        .unwrap();
        assert_eq!(malformed_optional_fields.total_tokens, u32::MAX);
        assert!(malformed_optional_fields.prompt_tokens_details.is_none());
        assert!(malformed_optional_fields.completion_tokens_details.is_none());

        let non_object_details_falls_back: Usage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 1000,
            "completion_tokens": 200,
            "total_tokens": null,
            "prompt_tokens_details": "unexpected",
            "prompt_cache_hit_tokens": u64::from(u32::MAX) + 7,
            "completion_tokens_details": [1, 2, 3]
        }))
        .unwrap();
        assert_eq!(non_object_details_falls_back.total_tokens, 1200);
        assert_eq!(
            non_object_details_falls_back
                .prompt_tokens_details
                .as_ref()
                .map(|d| d.cached_tokens),
            Some(u32::MAX)
        );
        assert!(non_object_details_falls_back
            .completion_tokens_details
            .is_none());
    }
}
