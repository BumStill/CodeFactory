use async_trait::async_trait;
use codefactory_cloud_node::{
    ApprovalDecision, CloudNode, EventEnvelope, FakeModelRouter, FeishuEvent, FeishuGateway,
    MemberValidity, OutboundMessage, ToolAction,
};
use std::{path::PathBuf, sync::{Arc, Mutex}, time::Duration};
use tempfile::TempDir;

#[derive(Default)]
struct RecordingGateway { sent: Arc<Mutex<Vec<OutboundMessage>>>, downloaded: Arc<Mutex<Vec<PathBuf>>> }

#[async_trait]
impl FeishuGateway for RecordingGateway {
    async fn send(&self, message: &OutboundMessage) -> Result<(), String> {
        self.sent.lock().unwrap().push(message.clone());
        Ok(())
    }
    async fn download_attachment(&self, _message_id: &str, _file_key: &str, destination: &std::path::Path) -> Result<(), String> {
        std::fs::write(destination, b"synthetic attachment").map_err(|error| error.to_string())?;
        self.downloaded.lock().unwrap().push(destination.to_path_buf());
        Ok(())
    }
}

async fn node() -> (TempDir, CloudNode<FakeModelRouter>) {
    let root = tempfile::tempdir().unwrap();
    let node = CloudNode::open_for_test(root.path(), "admin-open-id", FakeModelRouter::default()).await.unwrap();
    (root, node)
}

#[tokio::test]
async fn visitor_approval_then_member_conversation_uses_persistent_session() {
    let (_root, mut node) = node().await;
    let visitor = FeishuEvent::private_message("evt-1", "visitor-1", "hello from visitor");
    let output = node.handle_verified(EventEnvelope::test_signed(visitor)).await.unwrap();
    assert_eq!(output[0], OutboundMessage::text_to("visitor-1", "not activated, the admin has been notified"));
    assert!(matches!(&output[1], OutboundMessage::ApprovalCard { to, requester, .. } if to == "admin-open-id" && requester == "visitor-1"));
    let denied = node.handle_verified(EventEnvelope::test_signed(FeishuEvent::approval("evt-2", "someone-else", "visitor-1", ApprovalDecision::Approve(MemberValidity::Permanent)))).await.unwrap();
    assert!(denied.iter().any(|message| matches!(message, OutboundMessage::Text { text, .. } if text.contains("only the admin"))));
    node.handle_verified(EventEnvelope::test_signed(FeishuEvent::approval("evt-3", "admin-open-id", "visitor-1", ApprovalDecision::Approve(MemberValidity::Permanent)))).await.unwrap();
    let result = node.handle_verified(EventEnvelope::test_signed(FeishuEvent::private_message("evt-4", "visitor-1", "do the work"))).await.unwrap();
    assert!(result.iter().any(|message| matches!(message, OutboundMessage::Text { text, .. } if text == "completed: do the work")));
    assert_eq!(node.session_count("visitor-1").await.unwrap(), 1);
}

#[tokio::test]
async fn duplicate_event_notifies_once_and_groups_require_mentions() {
    let (_root, mut node) = node().await;
    let event = EventEnvelope::test_signed(FeishuEvent::private_message("duplicate", "visitor", "hello"));
    assert_eq!(node.handle_verified(event.clone()).await.unwrap().len(), 2);
    assert!(node.handle_verified(event).await.unwrap().is_empty());
    assert!(node.handle_verified(EventEnvelope::test_signed(FeishuEvent::group_message("group", "visitor", "hello", false))).await.unwrap().is_empty());
}

#[tokio::test]
async fn permission_boundary_and_workspace_isolation_are_tool_layer_enforced() {
    let (_root, node) = node().await;
    node.add_member_for_test("member-a").await.unwrap();
    node.add_member_for_test("member-b").await.unwrap();
    let a = node.workspace_for("member-a").await.unwrap();
    let b = node.workspace_for("member-b").await.unwrap();
    assert_ne!(a, b);
    assert!(a.starts_with(node.data_root()));
    assert!(node.execute_tool("member-a", ToolAction::ReadFile(b.join("secret.txt"))).await.is_err());
    assert!(node.execute_tool("member-a", ToolAction::GitPush).await.is_err());
    assert!(node.execute_tool("member-a", ToolAction::OutboundMessage).await.is_err());
}

#[tokio::test]
async fn quota_exhaustion_is_terminal_and_usage_is_recorded() {
    let (_root, mut node) = node().await;
    node.add_member_for_test("member").await.unwrap();
    node.set_model_exhausted_for_test(true).await;
    let output = node.handle_verified(EventEnvelope::test_signed(FeishuEvent::private_message("quota", "member", "work"))).await.unwrap();
    assert!(output.iter().any(|message| matches!(message, OutboundMessage::Text { text, .. } if text.contains("used up") && text.contains("recover"))));
    assert_eq!(node.task_state("quota").await.unwrap().as_deref(), Some("quota_exhausted"));
    assert_eq!(node.today_usage("member").await.unwrap(), 1);
}

#[tokio::test]
async fn restart_marks_unfinished_terminal_and_deactivation_aborts_running_task() {
    let (root, node) = node().await;
    node.add_member_for_test("member").await.unwrap();
    node.seed_running_task("old-task", "member").await.unwrap();
    drop(node);
    let mut restarted = CloudNode::open_for_test(root.path(), "admin-open-id", FakeModelRouter::default()).await.unwrap();
    assert_eq!(restarted.task_state("old-task").await.unwrap().as_deref(), Some("interrupted"));
    restarted.seed_running_task("active-task", "member").await.unwrap();
    restarted.deactivate_member("member").await.unwrap();
    assert_eq!(restarted.task_state("active-task").await.unwrap().as_deref(), Some("aborted"));
}

#[tokio::test]
async fn reconnect_backoff_is_bounded_and_audited() {
    let (_root, node) = node().await;
    assert_eq!(node.record_disconnect(1).await.unwrap(), Duration::from_secs(1));
    assert_eq!(node.record_disconnect(10).await.unwrap(), Duration::from_secs(60));
    assert!(node.audit_kinds().await.unwrap().contains(&"feishu_reconnect".to_string()));
}

#[tokio::test]
async fn outbound_messages_and_attachments_use_gateway_and_member_workspace() {
    let (_root, node) = node().await;
    node.add_member_for_test("member").await.unwrap();
    let gateway = RecordingGateway::default();
    let output = OutboundMessage::text_to("member", "done");
    node.deliver(&gateway, &[output.clone()]).await.unwrap();
    assert_eq!(gateway.sent.lock().unwrap().as_slice(), &[output]);
    let attachment = node.download_attachment(&gateway, "member", "message-1", "file-key", "report.xlsx").await.unwrap();
    assert!(attachment.starts_with(node.workspace_for("member").await.unwrap()));
    assert_eq!(std::fs::read(&attachment).unwrap(), b"synthetic attachment");
}

#[tokio::test]
async fn durable_queue_survives_restart_reports_position_and_drains_in_order() {
    let (root, node) = node().await;
    node.add_member_for_test("member").await.unwrap();
    assert_eq!(node.enqueue("queue-1", "member", "first").await.unwrap(), 1);
    assert_eq!(node.enqueue("queue-2", "member", "second").await.unwrap(), 2);
    drop(node);
    let restarted = CloudNode::open_for_test(root.path(), "admin-open-id", FakeModelRouter::default()).await.unwrap();
    let first = restarted.dequeue().await.unwrap().unwrap();
    let second = restarted.dequeue().await.unwrap().unwrap();
    assert_eq!((first.event_id.as_str(), first.prompt.as_str()), ("queue-1", "first"));
    assert_eq!((second.event_id.as_str(), second.prompt.as_str()), ("queue-2", "second"));
}

#[test]
fn cloud_executor_is_bound_to_shared_agent_loop_crate() {
    assert_eq!(codefactory_cloud_node::shared_loop_contract(), "codefactory-agent-loop");
}
