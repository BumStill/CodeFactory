// SPDX-License-Identifier: Apache-2.0
//! GitHub CLI authentication adapter.
//!
//! `gh` owns and persists its credential. CodeFactory only asks it for the
//! active token at the moment a GitHub operation starts; the token is never
//! logged or copied into application settings.

use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(3600);
const TOTAL_LIMIT: usize = 280;
const BACKGROUND_LIMIT: usize = 120;

#[derive(Default)]
struct Budget {
    calls: VecDeque<(Instant, &'static str, bool)>,
    totals: HashMap<&'static str, u64>,
    last_warning: HashMap<&'static str, Instant>,
}

impl Budget {
    #[cfg(test)]
    fn admit(&mut self, now: Instant, caller: &'static str, critical: bool, scarce: bool) -> Result<u64, &'static str> {
        self.admit_many(now, caller, critical, scarce, 1)
    }

    fn admit_many(&mut self, now: Instant, caller: &'static str, critical: bool, scarce: bool, cost: usize) -> Result<u64, &'static str> {
        while self.calls.front().is_some_and(|(at, _, _)| now.saturating_duration_since(*at) >= WINDOW) {
            self.calls.pop_front();
        }
        if !critical && scarce { return Err("GitHub quota reserved for delivery (remaining < 500)"); }
        if self.calls.len().saturating_add(cost) > TOTAL_LIMIT { return Err("GitHub CLI hourly budget exhausted"); }
        if !critical && self.calls.iter().filter(|(_, _, critical)| !critical).count().saturating_add(cost) > BACKGROUND_LIMIT {
            return Err("GitHub CLI background budget exhausted");
        }
        for _ in 0..cost {
            self.calls.push_back((now, caller, critical));
        }
        let count = self.totals.entry(caller).or_default();
        *count += cost as u64;
        Ok(*count)
    }
}

/// Reserve immediately before executing a managed GitHub CLI invocation.
/// Never log args: they may contain credentials or unpublished data.
pub(crate) fn admit(caller: &'static str, critical: bool) -> Result<(), String> {
    admit_many(caller, critical, 1)
}

pub(crate) fn admit_many(caller: &'static str, critical: bool, cost: usize) -> Result<(), String> {
    if cost == 0 { return Ok(()); }
    static BUDGET: OnceLock<Mutex<Budget>> = OnceLock::new();
    let scarce = crate::agent::delivery::github_api_budget::rate_limit_snapshot()
        .is_some_and(|snapshot| snapshot.remaining < 500);
    let mut budget = BUDGET.get_or_init(|| Mutex::new(Budget::default())).lock()
        .map_err(|_| "GitHub CLI budget unavailable".to_owned())?;
    let now = Instant::now();
    match budget.admit_many(now, caller, critical, scarce, cost) {
        Ok(caller_total) => {
            tracing::info!(target: "github_cli_budget", caller, caller_total, hourly_total=budget.calls.len(), "GitHub CLI admitted");
            Ok(())
        }
        Err(reason) => {
            if budget.last_warning.get(caller).is_none_or(|at| now.duration_since(*at) >= Duration::from_secs(60)) {
                budget.last_warning.insert(caller, now);
                tracing::warn!(target: "github_cli_budget", caller, reason, "GitHub CLI deferred");
            }
            Err(reason.into())
        }
    }
}

use std::process::Command;

use crate::util::command_env;
use crate::util::no_window::NoWindow;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct GithubCliAuthStatus {
    pub installed: bool,
    pub authenticated: bool,
}

fn gh_command() -> Command {
    let mut command = Command::new(command_env::resolve_developer_command("gh")).no_window();
    command_env::apply_developer_path_std(&mut command);
    command
}

/// Remaining core API quota for the authenticated user, or `None` when it
/// cannot be read.
///
/// `/rate_limit` is explicitly exempt from GitHub's own rate limit, so asking
/// costs nothing. Best-effort: not knowing must never fail or slow the command
/// the caller actually wanted to run.
pub fn read_core_quota() -> Option<(u32, u32)> {
    admit("shell_quota_probe", true).ok()?;
    let out = gh_command()
        .args([
            "api",
            "rate_limit",
            "--jq",
            ".resources.core.remaining,.resources.core.limit",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines = text.lines();
    let remaining = lines.next()?.trim().parse().ok()?;
    let limit = lines.next()?.trim().parse().ok()?;
    Some((remaining, limit))
}

fn parse_token(success: bool, stdout: &[u8]) -> Option<String> {
    if !success {
        return None;
    }
    let token = String::from_utf8_lossy(stdout).trim().to_owned();
    (!token.is_empty()).then_some(token)
}

/// Read the active token from GitHub CLI's own credential store.
///
/// Deliberately returns only `Option`: callers must never include command
/// output in an error because stdout contains the secret.
pub fn auth_token(hostname: &str) -> Option<String> {
    admit("github_auth_token", true).ok()?;
    let output = gh_command()
        .args(["auth", "token", "--hostname", hostname])
        .output()
        .ok()?;
    parse_token(output.status.success(), &output.stdout)
}

pub fn auth_status(hostname: &str) -> GithubCliAuthStatus {
    let installed = admit("github_auth_status", false).is_ok() && gh_command()
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    let authenticated = installed && auth_token(hostname).is_some();
    GithubCliAuthStatus {
        installed,
        authenticated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn m315_batch_is_reserved_atomically() {
        let mut budget = Budget::default();
        let now = Instant::now();
        assert_eq!(budget.admit_many(now, "shell", false, false, 119), Ok(119));
        assert!(budget.admit_many(now, "shell", false, false, 2).is_err());
        assert_eq!(budget.admit_many(now, "shell", false, false, 1), Ok(120));
    }

    #[test]
    fn m315_budget_reserves_capacity_and_recovers_after_the_window() {
        let now = Instant::now();
        let mut budget = Budget::default();
        let mut executed = 0;
        let mut run = |budget: &mut Budget, at, critical, scarce| {
            if budget.admit(at, if critical { "delivery" } else { "poll" }, critical, scarce).is_ok() {
                executed += 1;
            }
        };
        run(&mut budget, now, false, true);
        for _ in 0..150 { run(&mut budget, now, false, false); }
        assert_eq!(budget.totals.get("poll"), Some(&120));
        for _ in 0..200 { run(&mut budget, now, true, true); }
        assert_eq!(budget.totals.get("delivery"), Some(&160));
        run(&mut budget, now + WINDOW, false, false);
        assert_eq!(executed, 281);
    }

    #[test]
    fn token_parser_requires_success_and_non_empty_output() {
        assert_eq!(
            parse_token(true, b"gho_secret\n"),
            Some("gho_secret".into())
        );
        assert_eq!(parse_token(true, b"  \n"), None);
        assert_eq!(parse_token(false, b"gho_must_not_be_used"), None);
    }

    #[test]
    fn live_cli_adapter_reads_authenticated_token_when_required() {
        if std::env::var_os("CODEFACTORY_EXPECT_GH_AUTH").is_none() {
            return;
        }
        let status = auth_status("github.com");
        assert!(status.installed, "GitHub CLI must be installed");
        assert!(status.authenticated, "GitHub CLI must be authenticated");
        assert!(auth_token("github.com").is_some());
    }
}
