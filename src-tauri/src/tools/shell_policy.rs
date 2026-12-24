// SPDX-License-Identifier: Apache-2.0

#[path = "inline_interpreter.rs"]
pub(crate) mod inline_interpreter;

pub(crate) const INLINE_APPROVAL_REASON: &str =
    "interpreter input is not proved to be literal output";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellCommandPolicy {
    Allow {
        risk: ShellRisk,
    },
    Ask {
        risk: ShellRisk,
        reason: &'static str,
    },
    Deny {
        reason: &'static str,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellRisk {
    Low,
    High,
}

impl ShellRisk {
    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::High => "high",
        }
    }
}

impl ShellCommandPolicy {
    pub fn risk(&self) -> ShellRisk {
        match self {
            Self::Allow { risk } | Self::Ask { risk, .. } => *risk,
            Self::Deny { .. } => ShellRisk::High,
        }
    }
}

pub fn classify_command(command: &str) -> ShellCommandPolicy {
    let legacy = classify_legacy_command(command);
    if !matches!(legacy, ShellCommandPolicy::Deny { .. }) && inline_interpreter::unproved(command) {
        return ask(INLINE_APPROVAL_REASON);
    }
    legacy
}

pub(crate) fn classify_legacy_command(command: &str) -> ShellCommandPolicy {
    let normalized = normalize(command);
    // M266 R2: destructive phrases are judged where the shell would run them.
    // Quoted data (a search pattern, a message, an argument that merely mentions
    // `git reset --hard`) is not a statement; inline interpreter payloads
    // (`bash -c "…"`, `python -c "…"`) are code and stay in the judged text.
    let judged = shell_judged_text(&normalized);

    if let Some(reason) = merge_block_removal_denial(&normalized) {
        return deny(reason);
    }

    if is_unproved_gh_api_write(&normalized) {
        return ask(
            "GitHub API write cannot prove that protected merge-block labels are untouched",
        );
    }

    if is_direct_playwright_command(&normalized) {
        return deny("direct Playwright CLI is not allowed; use the native browser_session tool so CodeFactory can own and clean up the browser process");
    }

    if is_actorless_pr_wait(&normalized) {
        return deny(
            "this loop waits for a pull request to merge, but nothing here makes that happen — \
             a wait needs an actor that can change the state. Deliver it instead: `deliver_changes` \
             with ceiling=through_merge both waits for CI and performs the merge, so \"waited but \
             nobody merged\" cannot occur. If this PR is not yours to drive, query it once and \
             report the state — do not loop. (Waiting on a CI run is fine: GitHub advances that \
             on its own.)",
        );
    }

    if is_unbounded_github_polling(&normalized) {
        return deny(
            "continuous GitHub polling is not allowed: `--watch` refreshes every 10s until CI ends, \
             so one command can spend hundreds of API requests and exhaust the shared quota \
             (which then breaks releases). Wait for CI through `deliver_changes` with \
             ceiling=through_ci_green — it backs off 10s→60s — or poll once per call, or loop with \
             `sleep 60` or longer",
        );
    }

    // Only a plain argument can be a long option. Keep the original scan for
    // shell syntax, interpreter payloads and ambiguous argument boundaries.
    if let Some(reason) = permanent_denial(
        command,
        &judged,
        &[
            ("rm -rf /", "matches permanent deny 'rm -rf /'"),
            ("format ", "matches permanent deny 'format'"),
            (
                "del /f /s /q c:\\",
                "matches permanent deny 'del /f /s /q c:\\'",
            ),
            ("rd /s /q c:\\", "matches permanent deny 'rd /s /q c:\\'"),
            (
                "reg delete hklm",
                "matches permanent deny 'reg delete hklm'",
            ),
            ("shutdown", "matches permanent deny 'shutdown'"),
        ],
    ) {
        return deny(reason);
    }

    if judged.contains("remove-item") && (judged.contains("-recurse") || judged.contains("-force"))
    {
        return ask("high risk shell command: recursive or forced remove-item");
    }

    if let Some(reason) = contains_any(
        &judged,
        &[
            (
                "git reset --hard",
                "high risk shell command: git reset --hard",
            ),
            ("git clean -", "high risk shell command: git clean"),
            ("rm -rf", "high risk shell command: recursive rm"),
            ("rd /s", "high risk shell command: recursive rd"),
            ("rmdir /s", "high risk shell command: recursive rmdir"),
            ("del /s", "high risk shell command: recursive del"),
            ("reg delete", "high risk shell command: registry delete"),
            (
                "set-executionpolicy",
                "high risk shell command: execution policy change",
            ),
            (
                "invoke-expression",
                "high risk shell command: invoke-expression",
            ),
            ("| iex", "high risk shell command: pipe to iex"),
            ("|iex", "high risk shell command: pipe to iex"),
            ("diskpart", "high risk shell command: diskpart"),
            (
                "bcdedit",
                "high risk shell command: boot configuration edit",
            ),
        ],
    ) {
        return ask(reason);
    }

    // M172-R2: reading a credential and rewriting repository protection are not
    // local, reversible actions, so they keep the confirmation even in trusted
    // mode. `gh pr merge` / `gh release *` are also caught by the remote-delivery
    // gate; they stay listed here so a non-delivery session cannot slip a remote
    // write through as an ordinary shell command.
    if let Some(reason) = contains_any(
        &judged,
        &[
            (
                "--show-token",
                "credential exposure: `--show-token` prints the account token",
            ),
            (
                "gh auth token",
                "credential exposure: `gh auth token` prints the account token",
            ),
            (
                "gh auth login",
                "credential change: `gh auth login` replaces the stored credential",
            ),
            (
                "gh auth logout",
                "credential change: `gh auth logout` removes the stored credential",
            ),
            (
                "gh auth refresh",
                "credential change: `gh auth refresh` rewrites the stored credential",
            ),
            ("gh secret", "repository credential change: `gh secret`"),
            ("gh variable", "repository settings change: `gh variable`"),
            ("gh ruleset", "repository protection change: `gh ruleset`"),
            ("gh repo delete", "remote destroy: `gh repo delete`"),
            ("gh repo archive", "remote state change: `gh repo archive`"),
            ("gh pr merge", "remote write: `gh pr merge`"),
            ("gh pr close", "remote write: `gh pr close`"),
            ("gh pr edit", "remote write: `gh pr edit`"),
            ("gh release create", "remote write: `gh release create`"),
            ("gh release delete", "remote write: `gh release delete`"),
            ("gh release upload", "remote write: `gh release upload`"),
            ("gh release edit", "remote write: `gh release edit`"),
        ],
    ) {
        return ask(reason);
    }

    ShellCommandPolicy::Allow {
        risk: ShellRisk::Low,
    }
}

/// Is this a loop waiting for a pull request to be merged?
///
/// Cadence was only half the defect. On 2026-08-05 a fully cadence-compliant
/// `sleep 180` loop waited 30 minutes on a PR whose CI was long green and whose
/// state was CLEAN — nothing was ever going to merge it, because auto-merge had
/// not been armed. Earlier the same day another wait burned 57 minutes with
/// auto-merge armed but the branch BEHIND, which auto-merge cannot resolve.
///
/// The shape to catch: **observing a state that needs an actor, without one**.
/// A CI run is explicitly NOT this — GitHub advances a run by itself, so waiting
/// on `gh run view` terminates on its own and stays allowed.
fn is_actorless_pr_wait(command: &str) -> bool {
    let loops = command.contains("until ") || command.contains("while ");
    if !loops || !command.contains("gh pr ") {
        return false;
    }
    // "Has it merged yet?" — the question that needs someone to act.
    ["state", "merged", "mergedat", "mergestatestatus"]
        .iter()
        .any(|needle| command.contains(needle))
}

/// Does this command poll GitHub faster than roughly once a minute, without
/// bound?
///
/// Two shapes, both measured in the 2026-08-03/04 trajectory data:
/// - `gh … --watch` / `gh run watch`: self-refreshing every 10s until the run
///   ends. Recorded as ONE tool call, worth 60–96 API requests.
/// - a shell loop around `gh` with a short `sleep`.
///
/// The cadence is what is banned, not the intent: a loop that sleeps ≥60s is
/// allowed, because a gate with no sanctioned alternative just pushes the model
/// onto the next bypass.
fn is_unbounded_github_polling(command: &str) -> bool {
    let touches_gh = command.contains("gh ");
    if !touches_gh {
        return false;
    }
    if command.contains("--watch") || command.contains("gh run watch") {
        return true;
    }
    let loops = command.contains("until ") || command.contains("while ");
    if !loops {
        return false;
    }
    // A loop with no sleep at all is the worst case; with a sleep, judge it.
    match sleep_seconds(command) {
        Some(seconds) => seconds < 60,
        None => true,
    }
}

/// The first `sleep <n>` in the command, in seconds.
fn sleep_seconds(command: &str) -> Option<u32> {
    let rest = command.split("sleep ").nth(1)?;
    let digits: String = rest
        .chars()
        .skip_while(|c| c.is_whitespace())
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

fn is_direct_playwright_command(command: &str) -> bool {
    command.contains("playwright-cli")
        || command.contains("@playwright/cli")
        || command.contains("playwright-core/lib/entry/clidaemon")
        || command.contains("playwright_cli.sh")
}

pub fn audit_footer(cwd: &std::path::Path, exit_code: Option<i32>, risk: ShellRisk) -> String {
    audit_footer_with_quota(cwd, exit_code, risk, None)
}

/// Same footer, plus the GitHub quota line when this command touched `gh`.
///
/// Callers were flying blind: the first sign of exhaustion was a 403, by which
/// point an unrelated release had already failed on a throttled query
/// (2026-08-04). Reading `/rate_limit` is free — GitHub does not count that
/// endpoint against the limit — so the number can simply be shown.
pub fn audit_footer_with_quota(
    cwd: &std::path::Path,
    exit_code: Option<i32>,
    risk: ShellRisk,
    quota: Option<GithubQuota>,
) -> String {
    let exit = exit_code
        .map(|code| code.to_string())
        .unwrap_or_else(|| "terminated".into());
    let mut footer = format!(
        "[shell-audit] cwd={} exit_code={} risk={}",
        cwd.display(),
        exit,
        risk.label()
    );
    if let Some(quota) = quota {
        footer.push_str(&format!(
            "\n[github-quota] {}/{} remaining{}",
            quota.remaining,
            quota.limit,
            if quota.is_low() {
                " — running low; prefer deliver_changes over repeated gh calls"
            } else {
                ""
            }
        ));
    }
    footer
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GithubQuota {
    pub remaining: u32,
    pub limit: u32,
}

impl GithubQuota {
    /// Below 10% is the point where a delivery run (~13 polls) plus its release
    /// verification can still finish, but a second one probably cannot.
    pub fn is_low(self) -> bool {
        self.limit > 0 && self.remaining * 10 < self.limit
    }
}

/// Does this command warrant showing the quota at all?
pub fn touches_github_api(command: &str) -> bool {
    let normalized = normalize(command);
    normalized.contains("gh ") || normalized.contains("api.github.com")
}

fn normalize(command: &str) -> String {
    command.to_lowercase().replace('`', "")
}

const MERGE_BLOCK_DENIAL: &str = "禁止移除 merge-queue: hold；人工合并阻断由人工/编排方解除。";

fn merge_block_removal_denial(command: &str) -> Option<&'static str> {
    let expanded = expand_common_shell_variables(command);
    let decoded = expanded
        .replace("%3a", ":")
        .replace("%20", " ")
        .replace("\\\"", "\"")
        .replace("\\'", "'");
    let semantic = decoded.replace(['\"', '\''], "");
    let protected = semantic.contains("merge-queue: hold");
    if !protected {
        return None;
    }
    let removes_label = semantic.contains("--remove-label")
        || ((semantic.contains("gh api ") || semantic.contains("gh api graphql"))
            && (semantic.contains("-x delete")
                || semantic.contains("--method delete")
                || semantic.contains("removelabelsfromlabelable")));
    removes_label.then_some(MERGE_BLOCK_DENIAL)
}

fn expand_common_shell_variables(command: &str) -> String {
    let mut expanded = command.to_string();
    for segment in command.split([';', '\n']) {
        let assignment = segment.trim();
        let Some((name, raw_value)) = assignment.split_once('=') else {
            continue;
        };
        let name = name.trim().trim_start_matches("export ");
        if name.is_empty()
            || !name
                .chars()
                .all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
        {
            continue;
        }
        let value = raw_value.trim().trim_matches(|ch| ch == '\'' || ch == '"');
        expanded = expanded
            .replace(&format!("${{{name}}}"), value)
            .replace(&format!("${name}"), value);
    }
    expanded
}

fn is_unproved_gh_api_write(command: &str) -> bool {
    if !command.contains("gh api ") {
        return false;
    }
    let expanded = expand_common_shell_variables(command).replace(['\"', '\''], "");
    let explicit_write = [
        "-x post",
        "-x put",
        "-x patch",
        "-x delete",
        "--method post",
        "--method put",
        "--method patch",
        "--method delete",
    ]
    .iter()
    .any(|method| expanded.contains(method));
    let graphql_mutation = expanded.contains("gh api graphql") && expanded.contains("mutation");
    explicit_write || graphql_mutation
}

/// M266 R2: the text the destructive-phrase scans may judge. Quoted spans are
/// replaced by a placeholder because a shell never runs a quoted string — unless
/// the span is the inline payload of an interpreter, which is code and is
/// appended back so `bash -c "git reset --hard"` still asks.
fn shell_judged_text(command: &str) -> String {
    const PAYLOAD_OPTIONS: &[&str] = &[
        "-c", "/c", "-lc", "-ec", "-ic", "-e", "-command", "--eval", "-p",
    ];
    const PAYLOAD_INTERPRETERS: &[&str] = &[
        "bash",
        "sh",
        "zsh",
        "dash",
        "ksh",
        "ash",
        "powershell",
        "pwsh",
        "cmd",
        "python",
        "python3",
        "node",
        "nodejs",
        "perl",
        "ruby",
    ];
    let mut judged = String::with_capacity(command.len());
    let mut payload = String::new();
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '"' && ch != '\'' {
            judged.push(ch);
            continue;
        }
        let quote = ch;
        let mut inner = String::new();
        let mut closed = false;
        for next in chars.by_ref() {
            if next == quote {
                closed = true;
                break;
            }
            inner.push(next);
        }
        if !closed {
            // An unbalanced quote stays visible so the fail-closed scans see it.
            judged.push_str(&inner);
            break;
        }
        let tokens: Vec<String> = judged
            .split_whitespace()
            .map(|word| {
                word.trim_matches(|c: char| matches!(c, ';' | '|' | '&' | '(' | ')'))
                    .to_string()
            })
            .filter(|word| !word.is_empty())
            .collect();
        let payload_option = tokens
            .last()
            .is_some_and(|option| PAYLOAD_OPTIONS.contains(&option.as_str()));
        // Loose on purpose: calling data "code" can only add an approval, never
        // remove one, so an interpreter anywhere in the prefix is enough.
        let interpreter = tokens
            .iter()
            .any(|word| PAYLOAD_INTERPRETERS.contains(&word.as_str()));
        if payload_option && interpreter {
            payload.push_str(&inner);
            payload.push('\n');
            continue;
        }
        // A quoted span with no whitespace is just an argument word, and a shell
        // runs it exactly as if it were unquoted. Re-inline it so `rm "-rf" /`
        // or `git "reset" --hard` cannot hide a destructive phrase; only a
        // multi-word span (a search pattern, a message) is data.
        if !inner.chars().any(char::is_whitespace) {
            judged.push_str(&inner);
            judged.push(' ');
        }
    }
    let joined = if payload.is_empty() {
        judged
    } else {
        format!("{judged}\n{payload}")
    };
    // The phrase lists assume single spaces (`git reset --hard`), so a quoted
    // word that is re-inlined must not leave a doubled gap that hides the match.
    joined.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// M172 regression tests: credential reads and remote writes keep confirmation.
#[cfg(test)]
mod m172_shell_policy_ask {
    use super::{classify_command, ShellCommandPolicy};

    fn asks(command: &str) -> bool {
        matches!(classify_command(command), ShellCommandPolicy::Ask { .. })
    }

    fn allows(command: &str) -> bool {
        matches!(classify_command(command), ShellCommandPolicy::Allow { .. })
    }

    #[test]
    fn m172_credential_exposure_asks() {
        assert!(asks("gh auth status --show-token"));
        assert!(asks("gh auth token"));
        assert!(asks("gh auth login"));
    }

    #[test]
    fn m172_remote_writes_ask() {
        assert!(asks("gh pr merge 12"));
        assert!(asks("gh release delete v1.91.34"));
        assert!(asks("gh repo delete BumStill/example"));
        assert!(asks("gh ruleset list"));
        assert!(asks("gh secret set TOKEN"));
    }

    #[test]
    fn m172_read_only_forge_queries_stay_allowed() {
        assert!(allows("gh auth status"));
        assert!(allows("gh pr view 12"));
        assert!(allows("gh pr checks 12"));
        assert!(allows("git fetch --prune origin main"));
        assert!(allows("git merge-base --is-ancestor origin/main HEAD"));
        assert!(allows("pnpm test"));
    }
}

fn permanent_denial<'a>(raw: &str, judged: &str, needles: &[(&str, &'a str)]) -> Option<&'a str> {
    needles.iter().find_map(|&(needle, reason)| {
        if !judged.contains(needle) {
            return None;
        }
        if needle == "format " && only_long_option_suffixes(raw, judged) {
            return None;
        }
        Some(reason)
    })
}

fn only_long_option_suffixes(raw: &str, judged: &str) -> bool {
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b" -_".contains(&b))
    {
        return false;
    }
    // Reject option terminators, short interpreter flags and malformed options.
    judged.split(' ').enumerate().all(|(index, word)| {
        if !word.starts_with('-') {
            return !word.ends_with("format");
        }
        index > 0
            && word != "--eval"
            && word.strip_prefix("--").is_some_and(|name| {
                (!name.ends_with("format") || name.ends_with("-format"))
                    && name.split('-').all(|part| {
                        !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric())
                    })
            })
    })
}

fn contains_any<'a>(command: &str, needles: &[(&str, &'a str)]) -> Option<&'a str> {
    needles
        .iter()
        .find_map(|(needle, reason)| command.contains(needle).then_some(*reason))
}

fn ask(reason: &'static str) -> ShellCommandPolicy {
    ShellCommandPolicy::Ask {
        risk: ShellRisk::High,
        reason,
    }
}

fn deny(reason: &'static str) -> ShellCommandPolicy {
    ShellCommandPolicy::Deny { reason }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_option_suffix_is_not_a_command() {
        let control = classify_command("cargo test");
        assert!(matches!(control, ShellCommandPolicy::Allow { .. }));
        for input in [
            "cargo test --message-format short",
            "cargo test --message-format=short",
            "report --output-format json",
        ] {
            assert_eq!(classify_command(input), control, "{input}");
        }
    }

    #[test]
    fn format_commands_and_uncertain_boundaries_still_deny() {
        for input in [
            "format X:",
            "echo x | format X:",
            "echo x && format X:",
            "echo x; format X:",
            "cargo format X:",
            "env format X:",
            "sh -c 'format X:'",
            "'format X:",
            "tool --message-format short format disk",
            "tool --message-format short | other",
            "tool --message-format short && other",
            "tool --message-format short\nother",
            "tool --message-format short 'unfinished",
            "tool -- --message-format short",
            "--message-format short",
            "sh -c --message-format short",
        ] {
            assert_eq!(
                classify_command(input),
                ShellCommandPolicy::Deny {
                    reason: "matches permanent deny 'format'"
                },
                "{input}"
            );
        }
    }

    #[test]
    fn sec1043_inline_output_requires_positive_proof() {
        for command in [
            "python3 -c 'print(len(\"sample\"))'",
            "python3 -m timeit",
            "node -e 'console.log(1 + 2)'",
        ] {
            assert!(
                matches!(classify_command(command), ShellCommandPolicy::Ask { .. }),
                "{command}"
            );
        }
        for command in [
            "python3 -c 'print(\"sample\")'",
            "node -e 'console.log(42)'",
            "python3 script.py",
            "grep -n 'python3 -c' README.md",
            "git status --short",
        ] {
            assert!(
                matches!(classify_command(command), ShellCommandPolicy::Allow { .. }),
                "{command}"
            );
        }
    }

    /// R2/R5 for the shell entry: the scan judges executable positions, so a
    /// destructive phrase inside a search pattern is data while the real
    /// command keeps asking. Lives here (not in `trusted_git`) because
    /// `trusted_git.rs` is compiled inside the integration tests, where this
    /// module is not reachable.
    #[test]
    fn m266_shell_safety_ignores_quoted_data_but_keeps_real_commands() {
        let data_samples = [
            r#"grep -rn "git reset --hard HEAD" src-tauri/src | head"#,
            r#"grep -rn "rm -rf /" docs | head"#,
            r#"rg -n 'git clean -fdx' src-tauri/src"#,
        ];
        let mut failures = Vec::new();
        for command in data_samples {
            if let ShellCommandPolicy::Ask { reason, .. } | ShellCommandPolicy::Deny { reason } =
                classify_command(command)
            {
                failures.push(format!("quoted data still asks ({reason}): {command}"));
            }
        }
        let real_samples = [
            "git reset --hard HEAD",
            "git clean -fdx",
            "rm -rf .codefactory-cache",
        ];
        for command in real_samples {
            if matches!(classify_command(command), ShellCommandPolicy::Allow { .. }) {
                failures.push(format!(
                    "real destructive command no longer asks: {command}"
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "M266/R2 shell safety:\n{}",
            failures.join("\n")
        );
    }

    /// R2 fail-closed control: a single quoted word is still an argument word,
    /// so quoting must not be usable to split a destructive phrase apart.
    #[test]
    fn m266_quoted_single_word_does_not_hide_a_destructive_command() {
        let mut failures = Vec::new();
        for command in [
            r#"rm "-rf" /"#,
            r#"rm -rf "/""#,
            r#"git "reset" --hard HEAD"#,
            r#"rm '-rf' .codefactory-cache"#,
        ] {
            if matches!(classify_command(command), ShellCommandPolicy::Allow { .. }) {
                failures.push(format!("quoting split a destructive phrase: {command}"));
            }
        }
        assert!(
            failures.is_empty(),
            "M266/R2 quoted-word bypasses:\n{}",
            failures.join("\n")
        );
    }

    #[test]
    fn m290_hold_removal_is_denied_semantically_while_blocked_is_not_a_human_hold() {
        let denied = [
            r#"gh issue edit 1084 --remove-label \"merge-queue: hold\""#,
            "gh api -X DELETE repos/BumStill/CodeFactory/issues/1090/labels/merge-queue%3A%20hold",
            r#"LABEL='merge-queue: hold'; gh pr edit 1090 --remove-label \"$LABEL\""#,
            r#"METHOD=DELETE; LABEL='merge-queue%3A%20hold'; gh api -X \"$METHOD\" repos/BumStill/CodeFactory/issues/1090/labels/\"$LABEL\""#,
            r#"gh api graphql -f query='mutation { removeLabelsFromLabelable(input:{labelableId:\"PR\",labelIds:[\"merge-queue: hold\"]}) { clientMutationId } }'"#,
        ];
        for command in denied {
            let ShellCommandPolicy::Deny { reason } = classify_command(command) else {
                panic!("M290 command must be denied: {command}");
            };
            assert!(reason.contains("合并阻断由人工/编排方解除"), "{reason}");
        }
        assert!(!matches!(
            classify_command("gh pr edit 1090 --remove-label 'merge-queue: blocked'"),
            ShellCommandPolicy::Deny { .. }
        ));
        assert!(matches!(
            classify_command("gh api --method DELETE repos/BumStill/CodeFactory/issues/1090/labels/merge-queue%3A%20blocked"),
            ShellCommandPolicy::Ask { .. }
        ));
    }

    #[test]
    fn m290_uncertain_gh_api_writes_ask_but_safe_counterexamples_remain_available() {
        for command in [
            "gh api -X POST repos/BumStill/CodeFactory/issues/1090/labels -f labels[]=triage",
            "gh api graphql -f query='mutation { updateIssue(input:{id:\"I\"}) { issue { id } } }'",
        ] {
            assert!(
                matches!(classify_command(command), ShellCommandPolicy::Ask { .. }),
                "{command}"
            );
        }
        for command in [
            "gh pr edit 1090 --add-label 'merge-queue: hold'",
            "gh pr view 1090 --json labels",
            "gh pr edit 1090 --add-label 'merge-queue: armed'",
            "gh pr edit 1090 --remove-label 'merge-queue: armed'",
            "gh api repos/BumStill/CodeFactory/issues/1090/labels",
        ] {
            assert!(
                !matches!(classify_command(command), ShellCommandPolicy::Deny { .. }),
                "{command}"
            );
        }
    }

    #[test]
    fn classifies_recursive_remove_item_as_high_risk_ask() {
        assert_eq!(
            classify_command("Remove-Item -Recurse -Force .\\dist"),
            ShellCommandPolicy::Ask {
                risk: ShellRisk::High,
                reason: "high risk shell command: recursive or forced remove-item",
            }
        );
    }

    #[test]
    fn classifies_shutdown_as_permanent_deny() {
        assert_eq!(
            classify_command("shutdown /s /t 0"),
            ShellCommandPolicy::Deny {
                reason: "matches permanent deny 'shutdown'",
            }
        );
    }

    #[test]
    fn rejects_direct_playwright_cli_in_favor_of_managed_sessions() {
        assert!(matches!(
            classify_command(
                "npx --package @playwright/cli playwright-cli open https://example.com"
            ),
            ShellCommandPolicy::Deny { .. }
        ));
    }

    // 2026-08-03/04: CodeFactory burned its GitHub quota into 403s and the
    // rate limiting then broke an unrelated release (auto-release read a
    // throttled query as "no published release exists"). Trajectory data named
    // the amplifier precisely: `gh ... --watch` prints "Refreshing checks
    // status every 10 seconds" and keeps requesting until CI ends — one 10-16
    // minute CI is 60-96 requests from a single command, recorded as ONE tool
    // call. Thirteen of them in a day is ~1000 requests that nothing accounted
    // for. The managed path (`deliver_changes`) already backs off 10→20→40→60s;
    // only this bypass was unbounded.

    #[test]
    fn watch_style_github_polling_is_denied_with_the_managed_alternative() {
        for command in [
            "gh pr checks 291 --watch",
            "gh pr checks --watch --fail-fast",
            "gh run watch 30873050921",
            "GH_PAGER=cat gh run watch 123",
        ] {
            let policy = classify_command(command);
            let ShellCommandPolicy::Deny { reason } = policy else {
                panic!("{command:?} must be denied, got {policy:?}");
            };
            assert!(
                reason.contains("deliver_changes"),
                "the denial must name the managed alternative: {reason}"
            );
        }
    }

    #[test]
    fn tight_polling_loops_around_gh_are_denied_but_patient_ones_are_not() {
        for command in [
            "until gh pr view 291 --json state; do sleep 30; done",
            "while ! gh pr checks 291; do sleep 45; done",
        ] {
            assert!(
                matches!(classify_command(command), ShellCommandPolicy::Deny { .. }),
                "{command:?} polls faster than once a minute and must be denied"
            );
        }
        // A patient loop over a CI RUN is fine: GitHub itself advances that
        // state, so waiting is guaranteed to terminate.
        assert!(matches!(
            classify_command("until gh run view 123 --json status; do sleep 180; done"),
            ShellCommandPolicy::Allow { .. }
        ));
    }

    #[test]
    fn ordinary_github_and_unrelated_commands_stay_allowed() {
        for command in [
            "gh pr view 291 --json state",
            "gh pr list --limit 10",
            "gh release view v1.77.4",
            "gh api rate_limit",
            // `watch` in another context must not trip the rule.
            "cargo test watch_mode",
            "npm run watch",
            "until cargo build; do sleep 5; done",
        ] {
            assert!(
                matches!(classify_command(command), ShellCommandPolicy::Allow { .. }),
                "{command:?} must stay allowed"
            );
        }
    }

    #[test]
    fn the_quota_line_appears_only_for_github_commands_and_warns_when_low() {
        let cwd = std::path::Path::new("/w");
        // Unrelated command: unchanged footer, no noise.
        let plain = audit_footer(cwd, Some(0), ShellRisk::Low);
        assert!(!plain.contains("github-quota"));

        let healthy = audit_footer_with_quota(
            cwd,
            Some(0),
            ShellRisk::Low,
            Some(GithubQuota {
                remaining: 4800,
                limit: 5000,
            }),
        );
        assert!(healthy.contains("4800/5000 remaining"));
        assert!(
            !healthy.contains("running low"),
            "no false alarm: {healthy}"
        );

        let low = audit_footer_with_quota(
            cwd,
            Some(0),
            ShellRisk::Low,
            Some(GithubQuota {
                remaining: 400,
                limit: 5000,
            }),
        );
        assert!(low.contains("running low"));
        assert!(low.contains("deliver_changes"), "say what to do instead");

        assert!(touches_github_api("gh pr view 1"));
        assert!(touches_github_api("curl https://api.github.com/rate_limit"));
        assert!(!touches_github_api("cargo test"));
    }

    // Cadence was only half the defect. 2026-08-05: a `sleep 180` loop — fully
    // compliant with the cadence rule — waited 30 minutes on PR #323 while its
    // CI had long been green and its state CLEAN. Nothing was ever going to
    // merge it: auto-merge had not been armed. The same day, PR #298 burned 57
    // minutes with auto-merge armed but the branch BEHIND, which auto-merge
    // cannot resolve. Both are the same shape: waiting on a state with no actor
    // able to change it, while "a task is running" masquerades as progress.

    #[test]
    fn waiting_for_a_pr_to_merge_is_denied_however_patient_the_loop() {
        for command in [
            "until [ \"$(gh pr view 323 --json state --jq .state)\" != OPEN ]; do sleep 180; done",
            "while [ \"$(gh pr view 298 --json state --jq .state)\" = OPEN ]; do sleep 300; done",
            "until gh pr view 323 --json mergedAt --jq .mergedAt; do sleep 600; done",
        ] {
            let policy = classify_command(command);
            let ShellCommandPolicy::Deny { reason } = policy else {
                panic!("{command:?} waits for an actor that may not exist, got {policy:?}");
            };
            assert!(
                reason.contains("deliver_changes"),
                "must name the tool that both waits AND merges: {reason}"
            );
            assert!(
                reason.contains("report"),
                "and must leave a path when delivery is not ours to drive: {reason}"
            );
        }
    }

    #[test]
    fn every_denial_leaves_a_way_forward() {
        // The user's standing rule: a gate may never dead-end the work. Each
        // denial has to name something the caller can actually do next.
        for command in [
            "gh pr checks 1 --watch",
            "until gh pr view 1 --json state; do sleep 5; done",
            "until [ \"$(gh pr view 1 --json state --jq .state)\" != OPEN ]; do sleep 300; done",
        ] {
            let ShellCommandPolicy::Deny { reason } = classify_command(command) else {
                panic!("{command:?} should be denied");
            };
            assert!(
                reason.contains("deliver_changes") || reason.contains("sleep 60"),
                "denial without an alternative is a dead end: {reason}"
            );
        }
    }

    #[test]
    fn observing_a_pr_once_is_always_allowed() {
        // Reading state is never the problem — looping on it without an actor
        // is. A single query must stay open so the caller can look and report.
        for command in [
            "gh pr view 323 --json state,mergeStateStatus",
            "gh pr checks 323",
            "gh pr list --state open",
        ] {
            assert!(
                matches!(classify_command(command), ShellCommandPolicy::Allow { .. }),
                "{command:?} is a single observation and must stay allowed"
            );
        }
    }
}

// Ported from draft #1043: classifier boundaries that #1242 shipped without.
#[cfg(test)]
mod interpreter_boundary_regressions {
    use super::*;
    #[test]
    fn literal_data_and_interpreter_boundaries() {
        for command in [
            r#"python3.11 -I -c 'print("git reset --hard")'"#,
            r#"/usr/bin/python3 -c 'print(1); pass # safe'"#,
            r#"grep 'python3 -c evil()' file"#,
        ] {
            assert!(
                matches!(classify_command(command), ShellCommandPolicy::Allow { .. }),
                "{command}"
            );
        }
        for command in [
            "python3 -c '# comment\revil()'",
            "node -e 'console.log(1)' --require ./module.js",
            "node -e 'console.log(1)' -e 'evil()'",
            "deno eval 'Deno.removeSync(path)'",
            "deno eval 'console.log(1)' --import ./module.js",
            "python3 -I",
            "python3 -I -S",
            "bash --norc",
            r#"bash -c 'git "reset" --hard'"#,
            r#"/bin/bash -c "git \"reset\" --hard""#,
            "python3 -m module",
            "python3 -",
            "python3 -c",
            "python3 -X unknown -c 'print(1)'",
            "pwsh -EncodedCommand encoded",
            "bash -c 'eval unknown'",
            "env -i python3 -c 'evil()'",
            "sudo -u root python3 -c 'evil()'",
            r#"python3 -c "print('$PAYLOAD')""#,
            r#"deno eval "console.log('$PAYLOAD')""#,
            r#"python3 "$MODE" "$CODE""#,
            r#"node "$MODE" "$CODE""#,
            "/usr/bin/timeout 1 python3 -c 'evil()'",
            "nice python3 -c 'evil()'",
            "/usr/bin/env.exe python3 -c 'evil()'",
            "ENV python3 -c 'evil()'",
            "setsid python3 -c 'evil()'",
            "busybox sh -c 'evil'",
            "python3 *",
            "PowerShell 'Remove-Item dangerous'",
            "pytho?3 -c 'evil()'",
            "/usr/bin/python[3] -c 'evil()'",
            "powershell 'Remove-Item dangerous'",
            "pwsh 'Invoke-Expression unknown'",
            r#"pyth\on3 -c 'evil()'"#,
            "python3 -c 'unterminated",
            // #1043 allowed these two; main asks (stricter). Keep main's choice.
            r#"node -e 'console.log("git reset --hard")'"#,
            "bash -c 'git status --short'",
        ] {
            assert!(
                !matches!(classify_command(command), ShellCommandPolicy::Allow { .. }),
                "{command}"
            );
        }
        assert!(!matches!(
            classify_command(&" ".repeat(32769)),
            ShellCommandPolicy::Allow { .. }
        ));
    }
    #[test]
    fn inline_invocation_environment_requires_proof() {
        for command in [
            "NODE_OPTIONS='--require ./payload.js' node -e 'console.log(1)'",
            "BASH_ENV=./payload.sh bash -c 'echo ok'",
            "env NODE_OPTIONS='--require ./payload.js' node -e 'console.log(1)'",
            "NODE_OPTIONS='--require ./payload.js'; node -e 'console.log(1)'",
            "export NODE_OPTIONS='--require ./payload.js'; node -e 'console.log(1)'",
            "for BASH_ENV in ./payload.sh; do bash -c 'echo ok'; done",
            "builtin export BASH_ENV=./payload.sh; bash -c 'echo ok'",
        ] {
            assert!(
                !matches!(classify_command(command), ShellCommandPolicy::Allow { .. }),
                "{command}"
            );
        }
        for command in [
            "LANG=C grep 'pattern' file",
            "echo 'NODE_OPTIONS=x'",
            "python3 -c 'print(\"a=b\")'",
            "grep export file; python3 -c 'print(1)'",
        ] {
            assert!(
                matches!(classify_command(command), ShellCommandPolicy::Allow { .. }),
                "{command}"
            );
        }
    }
    #[test]
    fn augmented_environment_and_opaque_shell_code_require_approval() {
        for command in [
            "NODE_OPTIONS+='--require ./payload.js' node -e 'console.log(1)'",
            "BASH_ENV+=./payload.sh bash -c 'echo ok'",
            "NODE_OPTIONS+='--require ./payload.js'; node -e 'console.log(1)'",
            "eval 'python3 -c unknown'",
            "builtin eval 'python3 -c unknown'",
            "trap 'evil()' EXIT",
            "builtin trap 'evil()' EXIT",
        ] {
            assert!(
                !matches!(classify_command(command), ShellCommandPolicy::Allow { .. }),
                "{command}"
            );
        }
    }
    #[test]
    fn inline_companion_environment_is_positively_proved() {
        for command in [
            "printf -v BASH_ENV ./payload.sh; bash -c 'echo ok'",
            "readarray BASH_ENV < payload.txt; bash -c 'echo ok'",
            "mapfile BASH_ENV < payload.txt; bash -c 'echo ok'",
            "getopts a BASH_ENV; bash -c 'echo ok'",
            "unknown_helper; node -e 'console.log(1)'",
        ] {
            assert!(
                !matches!(classify_command(command), ShellCommandPolicy::Allow { .. }),
                "{command}"
            );
        }
        for command in [
            "git status; python3 -c 'print(1)'",
            "printf '%s' ok; node -e 'console.log(1)'",
            "python3 -c 'print(1)' | head -1",
            "LANG=C grep 'pattern' file",
        ] {
            assert!(
                matches!(classify_command(command), ShellCommandPolicy::Allow { .. }),
                "{command}"
            );
        }
    }
    #[test]
    fn unknown_inline_code_never_receives_low_risk_allow() {
        for command in [
            r#"python3 -c 'import subprocess; subprocess.run(["git","reset","--hard"],check=True)'"#,
            r#"python3 -c 'import subprocess; subprocess.run(["g"+"it","re"+"set","--hard"])'"#,
            r#"python3 -c 'from subprocess import run as r; r(["git","reset","--hard"])'"#,
            r#"python3 -c 'getattr(__import__("subprocess"),"run")(["git","reset","--hard"])'"#,
            r#"python3 -c 'm=__import__("sub"+"process");getattr(m,"r"+"un")(["g"+"it","re"+"set","--hard"])'"#,
            r#"python3 -c 'import os; os.system("g"+"it re"+"set --hard")'"#,
            r#"python3 -c 'import subprocess; a="git"; b="reset"; subprocess.run([a,b,"--hard"])'"#,
            r#"python3 -c 'import subprocess; subprocess.run("git "+"reset --hard",shell=True)'"#,
            r#"python3.11 -c 'import os; os.system("git reset --hard")'"#,
            r#"/usr/bin/python3 -c 'import os; os.system("git reset --hard")'"#,
            r#"/bin/bash -c "git reset --hard""#,
        ] {
            assert!(
                !matches!(classify_command(command), ShellCommandPolicy::Allow { .. }),
                "{command}"
            );
        }
    }
}
