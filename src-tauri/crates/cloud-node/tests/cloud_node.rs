use codefactory_cloud_node::{
    ApprovalDecision, CloudNode, EventEnvelope, FakeModelRouter, FeishuEvent, MemberValidity,
    OutboundMessage, ToolAction,
};
use std::time::Duration;
use tempfile::TempDir;

async fn node() -> (TempDir, CloudNode<FakeModelRouter>) {
    let root = tempfile::tempdir().unwrap();
    let node = CloudNode::open_for_test(root.path(), "admin-open-id", FakeModelRouter::default())
        .await
        .unwrap();
    (root, node)
}

#[tokio::test]
async fn visitor_approval_then_member_conversation_uses_persistent_session() {
    let (_root, mut node) = node().await;
    let visitor = FeishuEvent::private_message("evt-1", "visitor-1", "hello from visitor");
    let output = node.handle_verified(EventEnvelope::test_signed(visitor)).await.unwrap();
    assert_eq!(output[0], OutboundMessage::text_to("visitor-1", "not activated, the admin has been notified"));
    assert!(matches!(&output[1], OutboundMessage::ApprovalCard { to, requester, .. } if to == "admin-open-id" && requester == "visitor-1"));

    let denied = node.handle_verified(EventEnvelope::test_signed(FeishuEvent::approval(
        "evt-2", "someone-else", "visitor-1", ApprovalDecision::Approve(MemberValidity::Permanent),
    ))).await.unwrap();
    assert!(denied.iter().any(|message| matches!(message, OutboundMessage::Text { text, .. } if text.contains("only the admin"))));

    node.handle_verified(EventEnvelope::test_signed(FeishuEvent::approval(
        "evt-3", "admin-open-id", "visitor-1", ApprovalDecision::Approve(MemberValidity::Permanent),
    ))).await.unwrap();
    let result = node.handle_verified(EventEnvelope::test_signed(FeishuEvent::private_message(
        "evt-4", "visitor-1", "do the work",
    ))).await.unwrap();
    assert!(result.iter().any(|message| matches!(message, OutboundMessage::Text { text, .. } if text == "completed: do the work")));
    assert_eq!(node.session_count("visitor-1").await.unwrap(), 1);
}

#[tokio::test]
async fn duplicate_event_notifies_once_and_groups_require_mentions() {
    let (_root, mut node) = node().await;
    let event = EventEnvelope::test_signed(FeishuEvent::private_message("duplicate", "visitor", "hello"));
    assert_eq!(node.handle_verified(event.clone()).await.unwrap().len(), 2);
    assert!(node.handle_verified(event).await.unwrap().is_empty());
    let group = FeishuEvent::group_message("group", "visitor", "hello", false);
    assert!(node.handle_verified(EventEnvelope::test_signed(group)).await.unwrap().is_empty());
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
    node.model_mut().exhausted = true;
    let output = node.handle_verified(EventEnvelope::test_signed(FeishuEvent::private_message(
        "quota", "member", "work",
    ))).await.unwrap();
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
