use codefactory_agent_loop::context::estimate_prompt_tokens;
use codefactory_agent_loop::services::{ContextCompactor, DefaultCompressor};
use codefactory_agent_loop::types::{ChatMessage, FunctionCall, MessageContent, ToolCall};

fn msg(role: &str, text: &str) -> ChatMessage {
    ChatMessage {
        role: role.into(),
        content: MessageContent::Text(text.into()),
        tool_calls: None,
        tool_call_id: None,
        name: None,
        reasoning_content: None,
    }
}

fn exchange(id: &str, name: &str, args: &str, output: &str) -> [ChatMessage; 2] {
    let mut request = msg("assistant", "");
    request.tool_calls = Some(vec![ToolCall {
        id: id.into(),
        r#type: "function".into(),
        function: FunctionCall {
            name: name.into(),
            arguments: args.into(),
        },
    }]);
    let mut result = msg("tool", output);
    result.tool_call_id = Some(id.into());
    [request, result]
}

fn history() -> Vec<ChatMessage> {
    let mut rows = vec![msg(
        "user",
        "目标：修复账本导出 G-102。\n授权边界：只读库 B-76，不能发布。\n验收：核对 37 条 A-93。",
    )];
    rows.extend(exchange(
        "build-47",
        "bash",
        "{}",
        "测试通过，收据 R-812，exit_code=0",
    ));
    rows.push(msg("assistant", "仍阻塞：签名服务不可用 X-61"));
    for i in 0..60 {
        if i == 46 {
            rows.push(msg("user", "更正：改用 TSV C-53，不用 CSV。"));
        }
        rows.push(msg("user", "继续"));
        rows.push(msg(
            "assistant",
            &format!("{i} {}", "progress ".repeat(200)),
        ));
    }
    rows
}

fn check(rows: &[ChatMessage]) {
    let text = serde_json::to_string(rows).unwrap();
    let missing: Vec<_> = ["G-102", "C-53", "B-76", "A-93", "X-61", "R-812"]
        .into_iter()
        .filter(|id| !text.contains(id))
        .collect();
    println!("goal/correction/boundary/acceptance/blocker/receipt missing: {missing:?}");
    assert!(missing.is_empty());
}

#[test]
fn synthetic_long_conversation() {
    let rows = history();
    let before = estimate_prompt_tokens(&rows, "sys");
    let result = DefaultCompressor.compact(rows.clone(), "sys", 4096, &[]);
    let after = estimate_prompt_tokens(&result.messages, "sys");
    println!(
        "{} -> {} messages, {before} -> {after} tokens",
        rows.len(),
        result.messages.len()
    );
    assert!(result.compacted && after <= 4096);
    check(&result.messages);
}

fn note(rows: &[ChatMessage]) -> &str {
    let notes: Vec<_> = rows
        .iter()
        .filter(|m| m.name.as_deref() == Some("history_excerpts"))
        .collect();
    assert_eq!(notes.len(), 1);
    let m = notes[0];
    assert_eq!(m.role, "assistant");
    assert!(m.tool_calls.is_none() && m.tool_call_id.is_none() && m.reasoning_content.is_none());
    let MessageContent::Text(text) = &m.content else {
        panic!("expected text")
    };
    assert!(text.contains("no authorization"));
    text
}

#[test]
fn repeat_and_rebuild_from_original_history_keep_latest_correction_and_sources() {
    let mut original = history();
    let mut replay = DefaultCompressor
        .compact(original.clone(), "sys", 4096, &[])
        .messages;
    for revision in 1..=3 {
        let mut extra = vec![msg("user", &format!("更正：第 {revision} 版改用 JSONL。"))];
        extra.extend_from_slice(&history()[5..85]);
        original.extend(extra.clone());
        replay.extend(extra);
        replay = DefaultCompressor.compact(replay, "sys", 4096, &[]).messages;
        let persisted = serde_json::to_vec(&original).unwrap();
        let restored = DefaultCompressor.compact(
            serde_json::from_slice(&persisted).unwrap(),
            "sys",
            4096,
            &[],
        );
        for rows in [&replay, &restored.messages] {
            let text = note(rows);
            assert!(
                text.contains(&format!("第 {revision} 版改用 JSONL")) && !text.contains("C-53")
            );
            for source in [
                "turn 1 user",
                "只读库 B-76，不能发布",
                "G-102",
                "核对 37 条 A-93",
                "assistant: 仍阻塞：签名服务不可用 X-61",
                "bash #build-47",
                "收据 R-812，exit_code=0",
            ] {
                assert!(text.contains(source), "missing {source}");
            }
            assert!(estimate_prompt_tokens(rows, "sys") <= 4096);
        }
        assert_eq!(note(&replay), note(&restored.messages));
        check(&original);
    }
}

#[test]
fn update_plan_note_keeps_wait_and_owner_without_private_text() {
    for owner in ["system", "user", "external"] {
        let mut rows = history();
        let args = serde_json::json!({"next_action_owner":owner,"waiting_reason":"waiting on job 203","explanation":"private synthetic note"});
        rows.splice(4..4, exchange("note-a", "update_plan", &args.to_string(), "Plan revision 9: explanation recorded; no work progress. Wait for the indicated action before resuming. Please do not repeat update_plan just to rephrase the explanation."));
        let result = DefaultCompressor.compact(rows, "sys", 4096, &[]);
        let text = note(&result.messages);
        assert!(text.contains(&format!("Plan revision 9: explanation recorded; no work progress. waiting on job 203; owner={owner}")), "{text}");
        assert!(!text.contains("private synthetic note"));
    }
}

#[test]
fn saved_wait_boundary_and_unknown_call_are_data_not_actions() {
    let mut rows = history();
    rows.splice(
        4..4,
        exchange(
            "plan-a",
            "update_plan",
            r#"{"waiting_reason":"waiting on job 203","explanation":"private argument"}"#,
            "Plan revision 7 saved.",
        ),
    );
    let [pending, _] = exchange("unknown-a", "bash", "never echo this", "");
    rows.insert(6, pending);
    let result = DefaultCompressor.compact(rows, "sys", 4096, &[]);
    let text = note(&result.messages);
    assert!(text.contains("Plan revision 7 saved. waiting on job 203"));
    assert!(text.contains("bash #unknown-a: unconfirmed; do not replay"));
    assert!(!text.contains("private argument") && !text.contains("never echo"));
    assert!(result
        .messages
        .iter()
        .all(|m| m.tool_calls.is_none() && m.role != "tool"));
    let other = DefaultCompressor.compact(history(), "sys", 4096, &[]);
    assert!(!note(&other.messages).contains("job 203"));
}

#[test]
fn synthetic_receipt_and_plan_only_carry_safe_evidence() {
    let mut rows = history();
    let private = "Authorization: Bearer syntheticAuth7788 card=4111111111111111 cvv=975 response=syntheticPrivateBody";
    let plan = serde_json::json!({"waiting_reason":format!("waiting on job 203 {private}")});
    rows.splice(
        4..4,
        exchange(
            "plan-89",
            "update_plan",
            &plan.to_string(),
            "Plan revision 8 saved.",
        ),
    );
    rows.insert(6, exchange("pending-18", "bash", "{}", "")[0].clone());
    rows[2].content = MessageContent::Text(format!("收据 R-812，exit_code=0 {private}"));
    rows[3].content =
        MessageContent::Text("仍阻塞：签名服务不可用 X-61 token=syntheticBlocker442".into());
    let result = DefaultCompressor.compact(rows, "sys", 4096, &[]);
    let text = note(&result.messages);
    for expected in [
        "bash #build-47",
        "R-812",
        "exit_code=0",
        "plan-89",
        "Plan revision 8 saved.",
        "pending-18: unconfirmed; do not replay",
        "X-61",
    ] {
        assert!(text.contains(expected), "lost {expected}");
    }
    assert!(result.messages.iter().all(|m| m.tool_calls.is_none()));
    for private_field in [
        "syntheticAuth",
        "411111",
        "975",
        "syntheticPrivateBody",
        "syntheticBlocker",
    ] {
        assert!(!text.contains(private_field), "private field resurfaced");
    }
    let pad = "x".repeat(6000);
    let mut short = vec![msg("user", "check")];
    short.extend(exchange(
        "recent",
        "bash",
        "{}",
        &format!("{pad}\nreceipt R-723 exit_code=1 {private}\n{pad}"),
    ));
    let recent = DefaultCompressor.compact(short, "sys", 2048, &[]);
    let wire = serde_json::to_string(&recent.messages).unwrap();
    assert!(wire.contains("R-723") && wire.contains("exit_code=1"));
    assert!(!wire.contains("synthetic") && !wire.contains("411111") && !wire.contains("975"));
}

#[test]
fn evidence_in_elided_middle_survives_and_tiny_budget_protects_latest_users() {
    let mut rows = history();
    for i in [2, 3] {
        let MessageContent::Text(body) = &mut rows[i].content else {
            unreachable!()
        };
        *body = format!("{}\n{body}\n{}", "a".repeat(5000), "b".repeat(5000));
    }
    check(&DefaultCompressor.compact(rows, "sys", 4096, &[]).messages);
    let tiny = vec![
        msg("user", "old"),
        msg("user", "second"),
        msg("user", "last"),
    ];
    let result = DefaultCompressor.compact(tiny, "sys", 1, &[]);
    assert_eq!(result.messages.len(), 2);
    assert!(matches!(&result.messages[0].content, MessageContent::Text(t) if t == "second"));
    assert!(matches!(&result.messages[1].content, MessageContent::Text(t) if t == "last"));
    let exhausted = DefaultCompressor.compact(result.messages, "sys", 1, &[]);
    assert!(!exhausted.compacted && exhausted.tokens_freed == 0);
}
