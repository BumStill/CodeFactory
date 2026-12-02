mod gateway;
mod router;

use codefactory_cloud_node::{ApprovalDecision, CloudNode, Config, EventEnvelope, EventKind, FeishuEvent, MemberValidity};
use feishu_ws::{Client, Event, Handler, State};
use gateway::FeishuHttpGateway;
use router::FixedModelRouter;
use serde_json::Value;
use std::{path::PathBuf, sync::Arc};
use tokio::sync::{mpsc, Mutex};

struct Gateway {
    events: mpsc::UnboundedSender<FeishuEvent>,
}

impl Handler for Gateway {
    fn on_event(&self, event: Event) {
        if let Some(parsed) = parse_event(&event) {
            let _ = self.events.send(parsed);
        }
    }

    fn on_state(&self, state: State) {
        eprintln!("{{\"event\":\"feishu_connection_state\",\"state\":{}}}", serde_json::to_string(&format!("{state:?}")).unwrap());
    }
}

fn parse_event(event: &Event) -> Option<FeishuEvent> {
    let event_id = event.payload.pointer("/header/event_id").and_then(Value::as_str).unwrap_or(&event.message_id);
    let open_id = event.payload.pointer("/event/sender/sender_id/open_id").and_then(Value::as_str)
        .or_else(|| event.payload.pointer("/event/operator/open_id").and_then(Value::as_str))?;
    match event.event_type()? {
        "im.message.receive_v1" => {
            let content = event.payload.pointer("/event/message/content").and_then(Value::as_str).unwrap_or_default();
            let text = serde_json::from_str::<Value>(content).ok().and_then(|value| value.get("text").and_then(Value::as_str).map(str::to_owned)).unwrap_or_else(|| content.to_owned());
            let private = event.payload.pointer("/event/message/chat_type").and_then(Value::as_str) == Some("p2p");
            let mentioned = event.payload.pointer("/event/message/mentions").and_then(Value::as_array).is_some_and(|mentions| !mentions.is_empty());
            Some(FeishuEvent { event_id: event_id.into(), open_id: open_id.into(), kind: EventKind::Message { text, private, mentioned } })
        }
        "card.action.trigger" => {
            let requester = event.payload.pointer("/event/action/value/requester").and_then(Value::as_str)?;
            let action = event.payload.pointer("/event/action/value/action").and_then(Value::as_str)?;
            let validity = match event.payload.pointer("/event/action/value/validity").and_then(Value::as_str) { Some("7d") => MemberValidity::Days7, Some("30d") => MemberValidity::Days30, _ => MemberValidity::Permanent };
            let decision = match action { "approve" => ApprovalDecision::Approve(validity), "block" => ApprovalDecision::Block, _ => ApprovalDecision::Reject };
            Some(FeishuEvent::approval(event_id, open_id, requester, decision))
        }
        _ => None,
    }
}

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("{{\"event\":\"cloud_node_stopped\",\"error\":{}}}", serde_json::to_string(&error.to_string()).unwrap());
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let env_file = std::env::args().nth(1).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/etc/codefactory-cloud-node/env"));
    let config = Config::from_env_file(&env_file)?;
    let router = FixedModelRouter::new(config.deepseek.clone(), config.openai.clone())?;
    let node = Arc::new(Mutex::new(CloudNode::open_with_limits(&config.data_root, &config.admin_open_id, router, &config.verification_token, config.groups_enabled, config.command_timeout, config.command_output_limit).await?));
    let gateway = Arc::new(FeishuHttpGateway::new(config.app_id.clone(), config.app_secret.clone()).map_err(std::io::Error::other)?);
    let (sender, mut receiver) = mpsc::unbounded_channel();
    let worker_node = node.clone();
    let worker_gateway = gateway.clone();
    let worker = tokio::spawn(async move {
        while let Some(event) = receiver.recv().await {
            match worker_node.lock().await.handle_verified(EventEnvelope::test_signed(event)).await {
                Ok(messages) => {
                    if let Err(error) = worker_node.lock().await.deliver(worker_gateway.as_ref(), &messages).await {
                        eprintln!("{{\"event\":\"feishu_delivery_failed\",\"error\":{}}}", serde_json::to_string(&error.to_string()).unwrap());
                    }
                },
                Err(error) => eprintln!("{{\"event\":\"feishu_event_failed\",\"error\":{}}}", serde_json::to_string(&error.to_string()).unwrap()),
            }
        }
    });
    let gateway = Gateway { events: sender };
    let client = Client::new(feishu_ws::Config::new(config.app_id, config.app_secret))?;
    client.run(&gateway, async { let _ = tokio::signal::ctrl_c().await; }).await?;
    worker.abort();
    Ok(())
}
