// SPDX-License-Identifier: Apache-2.0
//! Silent, bounded model generation for app-owned metadata.
//!
//! This deliberately reuses the full desktop provider transport so OpenAI-
//! compatible, Anthropic, and ChatGPT subscription sessions keep the same wire
//! behavior. It accepts exactly one resolved route: metadata generation must
//! never fail over to a Provider the user did not select for that session.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use codefactory_agent_loop::transport::{ModelTransport, RoundOptions};
use reqwest::Client;

use super::events::CollectingEventSink;
use super::failover::RouteCandidate;
use super::model_transport::DesktopModelTransport;
use crate::config::settings::ApiStyle;
use crate::openrouter::types::{ChatMessage, Usage};

pub(crate) struct InternalTextOutput {
    pub(crate) text: String,
    /// Hidden reasoning trace when the route answered with one. Thinking routes
    /// can leave `text` empty and put the whole answer here, so the title path
    /// reads this field instead of declaring the attempt invalid.
    pub(crate) reasoning: Option<String>,
    pub(crate) usage: Option<Usage>,
    pub(crate) endpoint_name: String,
    pub(crate) model_id: String,
    pub(crate) base_url: String,
    pub(crate) is_chatgpt: bool,
}

#[derive(Clone, Copy)]
enum KeyUse {
    Title,
    Auxiliary,
}

async fn credential_for_route(
    route: &RouteCandidate,
    usage: KeyUse,
    interactive: impl std::future::Future<Output = Result<Option<String>, crate::credential_broker::CredentialError>>,
) -> Result<String, String> {
    if matches!(route.api_style, ApiStyle::Chatgpt) {
        return Ok(String::new());
    }
    if let Some(secret) = route.legacy_inline_api_key.as_ref() {
        return Ok(secret.clone());
    }
    let Some(key_ref) = route.credential_ref.as_deref() else {
        return Err(format!(
            "AUTH_MISSING: {} has no configured credential reference",
            route.endpoint_name
        ));
    };
    // A title is automatic, including its retry. A denied passive probe must
    // neither launch a broker read nor poison the foreground sender's slot.
    let result = if cfg!(target_os = "macos") && matches!(usage, KeyUse::Title) {
        if let Some(key) = crate::secrets::cached_openai(&route.endpoint_name, &route.base_url, key_ref) {
            Ok(Some(key))
        } else {
            crate::commands::models::catalog_key(key_ref.to_owned()).await
        }
    } else {
        interactive.await
    };
    match result {
        Ok(Some(secret)) if !secret.trim().is_empty() => Ok(secret),
        Ok(_) => Err(format!(
            "AUTH_MISSING: {} has no configured credential",
            route.endpoint_name
        )),
        Err(error) => Err(format!(
            "CREDENTIAL_ACCESS_REQUIRED: {} ({:?})",
            route.endpoint_name, error.kind
        )),
    }
}

// Keep credential resolution and the single transport under the same deadline.
async fn bounded_request<T, F>(
    deadline: Duration,
    credential: impl std::future::Future<Output = Result<String, String>>,
    request: impl FnOnce(String) -> F,
) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, String>>,
{
    tokio::time::timeout(deadline, async move { request(credential.await?).await })
        .await
        .map_err(|_| "SESSION_TITLE_TIMEOUT".to_string())?
}

pub(crate) async fn generate_bounded_text(
    route: RouteCandidate,
    session_id: &str,
    messages: Vec<ChatMessage>,
    max_output_tokens: u32,
    deadline: Duration,
) -> Result<InternalTextOutput, String> {
    generate_with_key_use(route, session_id, messages, max_output_tokens, deadline, KeyUse::Auxiliary).await
}

pub(crate) async fn generate_bounded_title(
    route: RouteCandidate,
    session_id: &str,
    messages: Vec<ChatMessage>,
    max_output_tokens: u32,
    deadline: Duration,
) -> Result<InternalTextOutput, String> {
    generate_with_key_use(route, session_id, messages, max_output_tokens, deadline, KeyUse::Title).await
}

async fn generate_with_key_use(
    route: RouteCandidate,
    session_id: &str,
    messages: Vec<ChatMessage>,
    max_output_tokens: u32,
    deadline: Duration,
    usage: KeyUse,
) -> Result<InternalTextOutput, String> {
    if !route.has_usable_credential() {
        return Err("模型尚未配置凭据，系统自动重试/自愈，暂不发送辅助模型请求".into());
    }
    let config = crate::config::settings::load();
    if let Some(cause) = route.unavailable_cause(&config, super::usage_windows::now_ms(), super::usage_windows::session_ignores_windows(session_id)) {
        return Err(format!("{}；系统自动重试/自愈，辅助调用暂缓", cause.sentence()));
    }
    let route_for_request = route.clone();
    let session_id = session_id.to_string();
    let credential = credential_for_route(&route, usage, async {
        crate::credential_broker::CredentialBroker::global().for_endpoint(
            &route.endpoint_name, &route.base_url, route.credential_ref.as_deref().unwrap_or_default(),
        ).await
    });
    let response = bounded_request(deadline, credential, |api_key| async move {
        let transport = DesktopModelTransport {
            http: Client::new(),
            events: Arc::new(CollectingEventSink::new()),
            model_id: route_for_request.model_id.clone(),
            session_id,
            base_url: route_for_request.base_url.clone(),
            api_key,
            api_style: route_for_request.api_style.clone(),
            cancel: None,
            max_output_tokens: Some(max_output_tokens),
            billing: None,
            // App-owned metadata is not a chat turn: paying for (and being
            // truncated by) hidden reasoning is what made every title request
            // through a thinking route return an empty answer.
            thinking_disabled: true,
            interactive_save: false,
            single_http_attempt: false,
            retry_response_body: crate::http_util::RetryResponseBody::Redact,
            provider_attempt: None,
            // U33: metadata sidecars never fall back on an endpoint, so the
            // per-round tool-call latch is inert here — but the field is part of
            // the shared transport shape.
            round_side_effect_started: Arc::new(AtomicBool::new(false)),
        };
        let options = RoundOptions {
            require_tool: false,
            reasoning_effort: "low".into(),
            ..RoundOptions::default()
        };
        transport
            .complete(&messages, &[], &options)
            .await
            .map_err(|error| error.to_string())
    }).await?;
    Ok(InternalTextOutput {
        text: response.text,
        reasoning: response.reasoning,
        usage: response.usage,
        endpoint_name: route.endpoint_name,
        model_id: route.model_id,
        base_url: route.base_url,
        is_chatgpt: matches!(route.api_style, ApiStyle::Chatgpt),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openrouter::types::MessageContent;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;

    fn route(base_url: String) -> RouteCandidate {
        RouteCandidate {
            endpoint_name: "fixture".into(),
            model_id: "fixture-model".into(),
            base_url,
            credential_ref: None,
            legacy_inline_api_key: Some("fixture-key".into()),
            supports_vision: false,
            api_style: ApiStyle::Openai,
        }
    }

    fn message(role: &str, content: &str) -> ChatMessage {
        ChatMessage {
            role: role.into(),
            content: MessageContent::Text(content.into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        }
    }

    fn read_http_request(socket: &mut TcpStream) -> String {
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut request = Vec::new();
        loop {
            let mut chunk = [0_u8; 4096];
            let read = socket.read(&mut chunk).unwrap();
            if read == 0 {
                break;
            }
            request.extend_from_slice(&chunk[..read]);
            let Some(header_end) = request.windows(4).position(|part| part == b"\r\n\r\n") else {
                continue;
            };
            let headers = String::from_utf8_lossy(&request[..header_end]);
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            if request.len() >= header_end + 4 + content_length {
                break;
            }
        }
        String::from_utf8_lossy(&request).into_owned()
    }

    #[tokio::test]
    async fn chatgpt_metadata_generation_uses_subscription_auth_path() {
        let route = RouteCandidate {
            endpoint_name: "chatgpt".into(),
            model_id: "gpt-test".into(),
            base_url: crate::codex_auth::CHATGPT_BASE_URL.into(),
            credential_ref: None,
            legacy_inline_api_key: None,
            supports_vision: false,
            api_style: ApiStyle::Chatgpt,
        };
        assert_eq!(credential_for_route(&route, KeyUse::Auxiliary, async { unreachable!() }).await.unwrap(), "");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn dot026ct_cold_title_never_enters_the_interactive_broker() {
        let mut route = route("https://api.openai.com/v1".into());
        route.endpoint_name = "openai".into();
        route.credential_ref = Some("codefactory.endpoint.openai".into());
        route.legacy_inline_api_key = None;
        let probe = || credential_for_route(&route, KeyUse::Title, async {
            panic!("automatic title reached the interactive broker")
        });
        {
            let fixture = crate::secrets::quiet_fixture::Guard::new(None);
            let error = probe().await.unwrap_err();
            assert!(error.starts_with("CREDENTIAL_ACCESS_REQUIRED:"));
            assert_eq!(fixture.reads(), 1);
        }
        {
            let fixture = crate::secrets::quiet_fixture::Guard::new(Some("synthetic-passive".into()));
            assert_eq!(probe().await.unwrap(), "synthetic-passive");
            assert_eq!(fixture.reads(), 1);
        }
        {
            let fixture = crate::secrets::quiet_fixture::Guard::device_hit("synthetic-bound".into());
            assert_eq!(probe().await.unwrap(), "synthetic-bound");
            assert_eq!(fixture.reads(), 0);
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn dot026ct_title_denial_never_waits_for_or_cancels_an_interactive_lookup() {
        let mut route = route("https://example.invalid/v1".into());
        route.credential_ref = Some("synthetic-ref".into());
        route.legacy_inline_api_key = None;
        let fixture = crate::secrets::quiet_fixture::Guard::new(None);
        let (send, recv) = tokio::sync::oneshot::channel();
        let sender = credential_for_route(&route, KeyUse::Auxiliary, async {
            Ok(Some(recv.await.unwrap()))
        });
        tokio::pin!(sender);
        assert!(futures_util::poll!(&mut sender).is_pending());
        let probe = || credential_for_route(&route, KeyUse::Title, async { unreachable!() });
        let (one, two) = tokio::join!(probe(), probe());
        assert!(one.is_err() && two.is_err());
        assert_eq!(fixture.reads(), 2);
        send.send("foreground".to_owned()).unwrap();
        assert_eq!(sender.await.unwrap(), "foreground");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn dot026ct_denial_timeout_and_cancellation_leave_title_requests_retryable() {
        use crate::secrets::quiet_fixture::Guard;
        let mut route = route("https://example.invalid/v1".into());
        route.credential_ref = Some("synthetic-ref".into());
        route.legacy_inline_api_key = None;
        let probe = || credential_for_route(&route, KeyUse::Title, async { unreachable!() });
        let deadline = Duration::from_secs(1);
        {
            let _fixture = Guard::new(None);
            let denied = bounded_request::<(), _>(deadline, probe(), |_| async {
                panic!("denied credential must not start a model request")
            }).await;
            assert!(denied.unwrap_err().starts_with("CREDENTIAL_ACCESS_REQUIRED:"));
        }

        let fixture = Guard::new(Some("synthetic-recovered".into()));
        let never = |_| std::future::pending::<Result<(), String>>();
        let timeout = bounded_request(Duration::ZERO, probe(), never).await.unwrap_err();
        assert_eq!(timeout, "SESSION_TITLE_TIMEOUT");
        let (send, recv) = tokio::sync::oneshot::channel::<()>();
        let mut request = Box::pin(bounded_request(deadline, probe(), |_| async move {
            recv.await.map_err(|_| "closed".to_owned())
        }));
        assert!(futures_util::poll!(&mut request).is_pending());
        drop(request);
        assert!(send.is_closed(), "cancellation dropped the pending transport");
        let title = bounded_request(deadline, probe(), |key| async move {
            assert_eq!(key, "synthetic-recovered");
            Ok("fixture title")
        }).await.unwrap();
        assert_eq!(title, "fixture title");
        assert_eq!(fixture.reads(), 3);
    }

    #[tokio::test]
    async fn bounded_generation_keeps_the_route_and_output_ceiling() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let (request_tx, request_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            request_tx.send(read_http_request(&mut socket)).unwrap();
            let body = concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"会话自动命名优化\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":8,\"total_tokens\":20}}\n\n",
                "data: [DONE]\n\n"
            );
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });

        let output = generate_bounded_text(
            route(base_url),
            "session-title-test",
            vec![message("user", "总结这个任务")],
            64,
            Duration::from_secs(2),
        )
        .await
        .unwrap();

        assert_eq!(output.text, "会话自动命名优化");
        assert_eq!(output.endpoint_name, "fixture");
        assert_eq!(output.model_id, "fixture-model");
        let usage = output.usage.unwrap();
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (12, 8));
        let request = request_rx.recv().unwrap();
        assert!(request.contains("\"max_tokens\":64"), "{request}");
        assert!(request.contains("\"model\":\"fixture-model\""), "{request}");
    }

    #[tokio::test]
    async fn bounded_generation_does_not_invent_a_completion_summary() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let _request = read_http_request(&mut socket);
            let body = concat!(
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":0,\"total_tokens\":4}}\n\n",
                "data: [DONE]\n\n"
            );
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });

        let error = generate_bounded_text(
            route(base_url),
            "empty-title-test",
            vec![message("user", "总结")],
            64,
            Duration::from_secs(2),
        )
        .await
        .err().expect("empty metadata must not become a successful invented summary");

        assert!(error.contains("MODEL_OUTPUT_EMPTY"), "{error}");
    }

    #[tokio::test]
    async fn max_tokens_adaptation_preserves_the_metadata_ceiling() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let (request_tx, request_rx) = mpsc::channel();
        std::thread::spawn(move || {
            for attempt in 0..2 {
                let (mut socket, _) = listener.accept().unwrap();
                request_tx.send(read_http_request(&mut socket)).unwrap();
                if attempt == 0 {
                    let body = r#"{"error":{"message":"use max_completion_tokens instead"}}"#;
                    write!(
                        socket,
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .unwrap();
                } else {
                    let body = concat!(
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"会话命名\"},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n"
                    );
                    write!(
                        socket,
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .unwrap();
                }
            }
        });

        let output = generate_bounded_text(
            route(base_url),
            "adapt-title-test",
            vec![message("user", "总结")],
            64,
            Duration::from_secs(3),
        )
        .await
        .unwrap();
        assert_eq!(output.text, "会话命名");
        let first = request_rx.recv().unwrap();
        let second = request_rx.recv().unwrap();
        assert!(first.contains("\"max_tokens\":64"), "{first}");
        assert!(second.contains("\"max_completion_tokens\":64"), "{second}");
        assert!(!second.contains("\"max_tokens\":"), "{second}");
    }

    #[tokio::test]
    async fn anthropic_metadata_request_keeps_its_output_ceiling() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let (request_tx, request_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            request_tx.send(read_http_request(&mut socket)).unwrap();
            let body = concat!(
                "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5}}}\n\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"会话命名\"}}\n\n",
                "data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":4}}\n\n",
                "data: {\"type\":\"message_stop\"}\n\n"
            );
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });
        let anthropic_route = RouteCandidate {
            endpoint_name: "anthropic-fixture".into(),
            model_id: "claude-test".into(),
            base_url,
            credential_ref: None,
            legacy_inline_api_key: Some("fixture-key".into()),
            supports_vision: false,
            api_style: ApiStyle::Anthropic,
        };

        let output = generate_bounded_text(
            anthropic_route,
            "anthropic-title-test",
            vec![message("user", "总结")],
            64,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        assert_eq!(output.text, "会话命名");
        let request = request_rx.recv().unwrap();
        assert!(request.contains("\"max_tokens\":64"), "{request}");
        assert!(request.contains("\"model\":\"claude-test\""), "{request}");
        assert!(request.contains("\"temperature\":0.2"), "{request}");
    }

    #[tokio::test]
    async fn anthropic_metadata_rejects_a_partial_stream_without_message_stop() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let _request = read_http_request(&mut socket);
            let body = concat!(
                "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5}}}\n\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"会话\"}}\n\n"
            );
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });
        let anthropic_route = RouteCandidate {
            endpoint_name: "anthropic-fixture".into(),
            model_id: "claude-test".into(),
            base_url,
            credential_ref: None,
            legacy_inline_api_key: Some("fixture-key".into()),
            supports_vision: false,
            api_style: ApiStyle::Anthropic,
        };

        let error = match generate_bounded_text(
            anthropic_route,
            "anthropic-partial-title-test",
            vec![message("user", "总结")],
            64,
            Duration::from_secs(2),
        )
        .await
        {
            Ok(_) => panic!("partial Anthropic output must not become a persisted title"),
            Err(error) => error,
        };

        assert!(error.contains("without message_stop"), "{error}");
    }
}
