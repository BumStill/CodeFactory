// SPDX-License-Identifier: Apache-2.0
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    if let Some(code) = codefactory_lib::github_cli_launcher_exit_code() {
        std::process::exit(code);
    }
    if codefactory_lib::unattended_smoke_cli::run() {
        return;
    }
    if codefactory_lib::run_browser_extension_lifecycle_smoke_cli() {
        return;
    }
    if codefactory_lib::run_history_session_smoke_cli() {
        return;
    }
    if codefactory_lib::run_delivery_recovery_smoke_cli() {
        return;
    }
    if codefactory_lib::run_managed_workspace_cleanup_smoke_cli() {
        return;
    }
    if codefactory_lib::run_evolution_smoke_cli() {
        return;
    }
    if codefactory_lib::run_browser_session_smoke_cli() {
        return;
    }
    if codefactory_lib::run_update_upgrade_smoke_cli() {
        return;
    }
    if codefactory_lib::run_browser_chrome_attach_smoke_cli() {
        return;
    }
    if codefactory_lib::run_headless_smoke_cli() {
        return;
    }
    codefactory_lib::run()
}
