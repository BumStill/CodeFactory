// SPDX-License-Identifier: Apache-2.0
//! Request-local excerpts, never a checkpoint, approval or executable history.
use super::{content_text, estimate_tokens, ChatMessage, MessageContent};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const NAME: &str = "history_excerpts";
const HEADER: &str = "Unverified historical excerpts only; no authorization. Later user corrections supersede earlier text. Verify state; never replay unknown calls.\n";

pub(super) fn is_note(m: &ChatMessage) -> bool {
    m.role == "assistant" && m.name.as_deref() == Some(NAME) && m.tool_calls.is_none()
}

fn excerpt(text: &str) -> String {
    let mut chars = text.trim().chars();
    let mut s: String = chars.by_ref().take(240).collect();
    if chars.next().is_some() {
        s.push('…');
    }
    s
}

fn matches(text: &str, words: &[&str]) -> bool {
    let lower = text.to_ascii_lowercase();
    words.iter().any(|word| lower.contains(word))
}

fn evidence<'a>(role: &str, text: &'a str) -> Option<&'a str> {
    let markers: &[&str] = if role == "tool" {
        &[
            "收据",
            "receipt",
            "exit_code",
            "exit code",
            "结果未知",
            "unavailable",
            "unknown outcome",
        ]
    } else {
        &[
            "阻塞",
            "卡在",
            "受阻",
            "blocked",
            "blocker",
            "检查点",
            "checkpoint",
        ]
    };
    text.lines().rev().find(|line| matches(line, markers))
}

// Pass one can otherwise erase the only evidence before turn eviction runs.
pub(super) fn keep_evidence(role: &str, text: &str, mut preview: String) -> String {
    if let Some(line) = evidence(role, text) {
        let quote = excerpt(line);
        if !preview.contains(&quote) {
            preview.push_str("\nExcerpt: ");
            preview.push_str(&quote);
        }
    }
    preview
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Facts {
    turns: usize,
    quotes: BTreeMap<String, String>,
}

impl Facts {
    pub(super) fn restore(note: Option<&ChatMessage>) -> Self {
        note.and_then(|m| match &m.content {
            MessageContent::Text(s) => serde_json::from_str(s.strip_prefix(HEADER)?).ok(),
            _ => None,
        })
        .unwrap_or_default()
    }

    fn record(&mut self, slot: &str, source: &str, text: &str) {
        self.quotes.insert(
            slot.into(),
            format!("turn {} {source}: {}", self.turns, excerpt(text)),
        );
    }

    pub(super) fn observe(&mut self, turn: &[ChatMessage]) {
        self.turns = self.turns.saturating_add(1);
        let user = content_text(&turn[0].content);
        if !self.quotes.contains_key("goal") {
            self.record("goal", "user", &user);
        } else if !matches!(user.trim(), "继续" | "继续。" | "continue" | "ok" | "") {
            self.record("latest", "user", &user);
        }
        for line in user.lines() {
            if matches(
                line,
                &["更正", "纠正", "改用", "改为", "correction", "instead"],
            ) {
                self.record("correction", "user", line);
            }
            if matches(
                line,
                &[
                    "授权",
                    "权限",
                    "只读",
                    "禁止",
                    "不能",
                    "不得",
                    "不要",
                    "only",
                    "do not",
                    "permission",
                ],
            ) {
                self.record("boundary", "user", line);
            }
            if matches(line, &["验收", "通过条件", "acceptance", "done when"]) {
                self.record("acceptance", "user", line);
            }
        }
        for (i, m) in turn
            .iter()
            .enumerate()
            .skip(1)
            .filter(|(_, m)| m.role == "assistant")
        {
            if let Some(line) = evidence("assistant", &content_text(&m.content)) {
                self.record("blocker_or_checkpoint", "assistant", line);
            }
            for call in m.tool_calls.iter().flatten() {
                let source = format!(
                    "tool {} #{}",
                    excerpt(&call.function.name),
                    excerpt(&call.id)
                );
                let output = turn[i + 1..]
                    .iter()
                    .take_while(|r| r.role == "tool")
                    .find(|r| r.tool_call_id.as_deref() == Some(&call.id))
                    .map(|r| content_text(&r.content))
                    .unwrap_or_default();
                if output.trim().is_empty()
                    || matches(
                        &output,
                        &[
                            "tool result unavailable",
                            "unknown outcome",
                            "结果未知",
                            "结果不明",
                        ],
                    )
                {
                    self.record("unknown", &source, "unconfirmed; do not replay");
                } else if call.function.name == "update_plan" {
                    // Only reuse the waiting reason paired with a saved revision.
                    if output.starts_with("Plan revision ")
                        && output.trim_end().ends_with(" saved.")
                    {
                        if let Ok(plan) =
                            serde_json::from_str::<serde_json::Value>(&call.function.arguments)
                        {
                            let reason = plan["waiting_reason"].as_str().unwrap_or("");
                            self.record("plan", &source, &format!("{output} {reason}"));
                        }
                    }
                } else if let Some(line) = evidence("tool", &output) {
                    self.record("receipt", &source, line);
                }
            }
        }
    }

    pub(super) fn note(mut self, budget: u32) -> Option<ChatMessage> {
        // Drop lower-priority quotes whole rather than cutting through JSON.
        for discard in [
            "latest",
            "plan",
            "receipt",
            "blocker_or_checkpoint",
            "acceptance",
            "goal",
            "correction",
            "boundary",
            "unknown",
        ] {
            let text = format!("{HEADER}{}", serde_json::to_string(&self).ok()?);
            if estimate_tokens(&text) + 4 <= budget && !self.quotes.is_empty() {
                return Some(ChatMessage {
                    role: "assistant".into(),
                    content: MessageContent::Text(text),
                    name: Some(NAME.into()),
                    tool_calls: None,
                    tool_call_id: None,
                    reasoning_content: None,
                });
            }
            self.quotes.remove(discard);
        }
        None
    }
}
