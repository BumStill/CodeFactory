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

type Redact = fn(&str, usize) -> String;

// Never forward an arbitrary tool line. Extract only a short labelled ID and
// numeric exit status, even when the response also contains free-form data.
fn receipt(line: &str) -> String {
    let fields: Vec<_> = line
        .split(|c: char| c.is_whitespace() || ",，;:：=\"{}".contains(c))
        .filter(|s| !s.is_empty())
        .take(128)
        .collect();
    let mut id = None;
    let mut exit = None;
    for (index, pair) in fields.windows(2).enumerate() {
        let value = pair[1];
        match pair[0].to_ascii_lowercase().as_str() {
            "收据" | "receipt" | "receipt_id"
                if value.len() <= 40
                    && value.contains('-')
                    && value.bytes().any(|c| c.is_ascii_digit())
                    && safe_id(value) =>
            {
                id = Some(value)
            }
            "exit_code" => exit = value.parse::<i16>().ok(),
            "code" if index > 0 && fields[index - 1].eq_ignore_ascii_case("exit") => {
                exit = value.parse::<i16>().ok();
            }
            _ => {}
        }
    }
    let mut result = id.map_or_else(
        || "tool result observed".to_owned(),
        |v| format!("收据 {v}"),
    );
    if let Some(code) = exit {
        result.push_str(&format!("，exit_code={code}"));
    }
    result
}

fn safe_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 96
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        && !matches(s, &["sk-", "ghp_", "token", "secret", "password"])
        && s.bytes().filter(u8::is_ascii_digit).count() < 13
}

// The desktop supplies trajectory::redact_text. Payment/response fields are
// not covered by that credential filter; omit the rest of such lines.
fn prose(text: &str, redact: Redact) -> String {
    let clean = redact(text, usize::MAX);
    let lower = clean.to_ascii_lowercase();
    let stop = [
        "authorization",
        "bearer ",
        "token=",
        "token:",
        "api_key",
        "password",
        "credential",
        "cookie",
        "secret",
        "private key",
        "sk-",
        "ghp_",
        "card",
        "cvv",
        "payment",
        "支付",
        "卡号",
        "密码",
        "密钥",
        "response",
        "响应",
        "{",
        "```",
    ]
    .iter()
    .filter_map(|marker| lower.find(marker))
    .min()
    .unwrap_or(clean.len());
    let prefix = &clean[..stop];
    if prefix.bytes().filter(u8::is_ascii_digit).count() >= 13 {
        return "[redacted]".into();
    }
    excerpt(prefix)
}

fn evidence_quote(role: &str, line: &str, redact: Redact) -> String {
    if role == "tool" {
        receipt(&redact(line, usize::MAX))
    } else {
        prose(line, redact)
    }
}

pub(super) fn keep_evidence(role: &str, text: &str, mut preview: String, redact: Redact) -> String {
    if let Some(line) = evidence(role, text) {
        let quote = evidence_quote(role, line, redact);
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

    pub(super) fn observe(&mut self, turn: &[ChatMessage], redact: Redact) {
        self.turns = self.turns.saturating_add(1);
        let user = content_text(&turn[0].content);
        if !self.quotes.contains_key("goal") {
            self.record("goal", "user", &prose(&user, redact));
        } else if !matches!(user.trim(), "继续" | "继续。" | "continue" | "ok" | "") {
            self.record("latest", "user", &prose(&user, redact));
        }
        for line in user.lines() {
            if matches(
                line,
                &["更正", "纠正", "改用", "改为", "correction", "instead"],
            ) {
                self.record("correction", "user", &prose(line, redact));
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
                self.record("boundary", "user", &prose(line, redact));
            }
            if matches(line, &["验收", "通过条件", "acceptance", "done when"]) {
                self.record("acceptance", "user", &prose(line, redact));
            }
        }
        for (i, m) in turn
            .iter()
            .enumerate()
            .skip(1)
            .filter(|(_, m)| m.role == "assistant")
        {
            if let Some(line) = evidence("assistant", &content_text(&m.content)) {
                self.record("blocker_or_checkpoint", "assistant", &prose(line, redact));
            }
            for call in m.tool_calls.iter().flatten() {
                let identifier = |s: &str| {
                    if safe_id(s) {
                        redact(s, 96)
                    } else {
                        "[redacted]".into()
                    }
                };
                let source = format!(
                    "tool {} #{}",
                    identifier(&call.function.name),
                    identifier(&call.id)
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
                    // Never quote waiting_reason; emit only state and a strict numeric job reference.
                    // Historical text is for compacted context only, never gate decisions.
                    let note = output.trim().strip_prefix("Plan revision ").and_then(|s| {
                        let (id, rest) = s.split_once(": explanation recorded; no work progress. ")?;
                        let action = rest.strip_suffix(" Please do not repeat update_plan just to rephrase the explanation.")?;
                        if !matches!(action, "Wait for the indicated action before resuming." | "Report the verified result." | "Continue the current step or start the next pending step.") {
                            return None;
                        }
                        id.parse::<i64>().ok().filter(|n| *n > 0 && n.to_string() == id)
                    });
                    if let Some(revision) = output
                        .trim()
                        .strip_prefix("Plan revision ")
                        .and_then(|s| s.strip_suffix(" saved."))
                        .and_then(|s| s.parse::<u32>().ok())
                        .map(i64::from)
                        .or(note)
                    {
                        let mut status = if note.is_some() {
                            format!(
                                "Plan revision {revision}: explanation recorded; no work progress."
                            )
                        } else {
                            format!("Plan revision {revision} saved.")
                        };
                        if let Ok(plan) =
                            serde_json::from_str::<serde_json::Value>(&call.function.arguments)
                        {
                            if let Some(reason) =
                                plan["waiting_reason"].as_str().filter(|s| !s.is_empty())
                            {
                                status.push_str(" waiting");
                                if let Some(job) = reason
                                    .strip_prefix("waiting on job ")
                                    .and_then(|s| s.parse::<u32>().ok())
                                {
                                    status.push_str(&format!(" on job {job}"));
                                }
                            }
                            if let Some(owner @ ("system" | "user" | "external")) =
                                plan["next_action_owner"].as_str()
                            {
                                status.push_str(&format!("; owner={owner}"));
                            }
                        }
                        self.record("plan", &source, &status);
                    }
                } else if let Some(line) = evidence("tool", &output) {
                    self.record("receipt", &source, &evidence_quote("tool", line, redact));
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
