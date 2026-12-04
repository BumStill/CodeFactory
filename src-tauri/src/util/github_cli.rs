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
const TOTAL_LIMIT: usize = 1_000;
const BACKGROUND_LIMIT: usize = 45;

// User-requested verification is not an autonomous observation.
pub(crate) fn is_local_deferral(message: &str) -> bool {
    message.ends_with("GitHub CLI hourly budget exhausted")
        || message.ends_with("GitHub CLI background budget exhausted")
        || message.ends_with("GitHub quota reserved for delivery (remaining < 500)")
}

fn is_background(caller: &str) -> bool {
    caller != "verification_cli"
}

#[derive(Default)]
struct Budget {
    calls: VecDeque<(Instant, &'static str, bool)>,
    totals: HashMap<&'static str, u64>,
    last_warning: HashMap<&'static str, Instant>,
}

impl Budget {
    fn admit(&mut self, now: Instant, caller: &'static str, critical: bool, scarce: bool) -> Result<u64, &'static str> {
        while self.calls.front().is_some_and(|(at, _, _)| now.saturating_duration_since(*at) >= WINDOW) {
            self.calls.pop_front();
        }
        if !critical && scarce { return Err("GitHub quota reserved for delivery (remaining < 500)"); }
        if !critical && self.calls.len() >= TOTAL_LIMIT { return Err("GitHub CLI hourly budget exhausted"); }
        if !critical && is_background(caller) && self.calls.iter().filter(|(_, caller, critical)| !critical && is_background(caller)).count() >= BACKGROUND_LIMIT {
            return Err("GitHub CLI background budget exhausted");
        }
        self.calls.push_back((now, caller, critical));
        let count = self.totals.entry(caller).or_default();
        *count += 1;
        Ok(*count)
    }
}

/// Reserve immediately before executing a managed GitHub CLI invocation.
/// Never log args: they may contain credentials or unpublished data.
pub(crate) fn admit(caller: &'static str, critical: bool) -> Result<(), String> {
    static BUDGET: OnceLock<Mutex<Budget>> = OnceLock::new();
    let now_secs = chrono::Utc::now().timestamp();
    let scarce = crate::agent::delivery::github_api_budget::rate_limit_snapshot()
        .is_some_and(|snapshot| snapshot.remaining < 500 && snapshot.reset_at.is_none_or(|reset| reset > now_secs));
    let mut budget = BUDGET.get_or_init(|| Mutex::new(Budget::default())).lock()
        .map_err(|_| "GitHub CLI budget unavailable".to_owned())?;
    let now = Instant::now();
    match budget.admit(now, caller, critical, scarce) {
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

/// Last quota snapshot from the delivery observer. Shell audit never spawns
/// a second GitHub CLI process, including when no snapshot is available.
pub fn cached_quota() -> Option<(u32, u32)> {
    quota_for_footer(crate::agent::delivery::github_api_budget::rate_limit_snapshot())
}

pub(crate) fn delivery_resume_at(now: i64) -> Option<i64> {
    quota_resume_at(crate::agent::delivery::github_api_budget::rate_limit_snapshot()?, now)
}

fn quota_resume_at(snapshot: crate::agent::delivery::github_api_budget::RateLimitSnapshot, now: i64) -> Option<i64> {
    if snapshot.limit <= 0 || snapshot.remaining >= 100 { return None; }
    snapshot.reset_at.filter(|&reset| reset > now).map(|reset| reset.saturating_add(1))
}

fn quota_for_footer(snapshot: Option<crate::agent::delivery::github_api_budget::RateLimitSnapshot>) -> Option<(u32, u32)> {
    let snapshot = snapshot?;
    Some((snapshot.remaining.try_into().ok()?, snapshot.limit.try_into().ok()?))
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
    fn m315_shell_quota_footer_does_not_probe_when_no_snapshot_exists() {
        assert_eq!(quota_for_footer(None), None);
        assert_eq!(quota_for_footer(Some(crate::agent::delivery::github_api_budget::RateLimitSnapshot { remaining: 487, limit: 5000, reset_at: None })), Some((487, 5000)));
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
        assert_eq!(budget.totals.get("poll"), Some(&45));
        for _ in 0..200 { run(&mut budget, now, true, true); }
        assert_eq!(budget.totals.get("delivery"), Some(&200));
        run(&mut budget, now + WINDOW, false, false);
        assert_eq!(executed, 246);
    }

    #[test]
    fn m315b_delivery_admitted_after_local_saturation() {
        let now = Instant::now();
        let mut budget = Budget::default();
        for _ in 0..1000 {
            let _ = budget.admit(now, "poll", false, false);
        }
        for _ in 0..1000 {
            let _ = budget.admit(now, "delivery", true, false);
        }
        assert!(budget.admit(now, "delivery", true, false).is_ok());
    }

    #[test]
    fn m315b_background_defers_until_window_expires() {
        let now = Instant::now();
        let mut budget = Budget::default();
        for _ in 0..45 {
            assert!(budget.admit(now, "workspace_pr_batch", false, false).is_ok());
        }
        assert!(budget.admit(now, "thin_pr_observer", false, false).is_err());
        for _ in 45..1000 {
            assert!(budget.admit(now, "verification_cli", false, false).is_ok());
        }
        assert!(budget.admit(now, "verification_cli", false, false).is_err());
        assert!(budget.admit(now, "delivery", true, false).is_ok());
        assert!(budget.admit(now + WINDOW, "thin_pr_observer", false, false).is_ok());
    }

    #[test]
    fn m315b_quota_wait_uses_future_reset_only_below_100() {
        let mut snapshot = crate::agent::delivery::github_api_budget::RateLimitSnapshot { remaining: 99, limit: 5000, reset_at: Some(380) };
        assert_eq!(quota_resume_at(snapshot, 100), Some(381));
        assert_eq!(quota_resume_at(snapshot, 380), None);
        snapshot.remaining = 100;
        assert_eq!(quota_resume_at(snapshot, 100), None);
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
