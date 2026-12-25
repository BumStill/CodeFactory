// SPDX-License-Identifier: Apache-2.0
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";

const root = new URL("../", import.meta.url);

async function source(path) {
  return (await readFile(new URL(path, root), "utf8")).replace(/\r\n/g, "\n");
}

test("the formal binary dispatches to the canonical unattended module first", async () => {
  const [main, lib] = await Promise.all([
    source("src-tauri/src/main.rs"),
    source("src-tauri/src/lib.rs"),
  ]);
  assert.ok(
    main.startsWith(`// SPDX-License-Identifier: Apache-2.0
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    if codefactory_lib::unattended_smoke_cli::run() {
        return;
    }
`),
    "main must dispatch directly before any mutable smoke wrapper runs",
  );
  assert.ok(
    lib.startsWith("// SPDX-License-Identifier: Apache-2.0\npub mod unattended_smoke_cli;\n"),
    "the canonical module must be the first unconditional library declaration",
  );
  assert.ok(
    !lib.includes("run_unattended_long_task_smoke_cli"),
    "the library must not retain a mutable unattended wrapper",
  );
  const cli = await source("src-tauri/src/unattended_smoke_cli.rs");
  assert.ok(cli.includes('"--unattended-long-task-smoke"'));
  assert.ok(cli.includes("runtime.block_on(driver::run_parent())"));
  assert.ok(cli.includes("runtime.block_on(driver::run_worker("));
});

test("the canonical CLI owns explicit driver and cleanup module paths", async () => {
  const [cli, smoke, agent] = await Promise.all([
    source("src-tauri/src/unattended_smoke_cli.rs"),
    source("src-tauri/src/agent/unattended_smoke.rs"),
    source("src-tauri/src/agent/mod.rs"),
  ]);
  assert.ok(cli.startsWith(`// SPDX-License-Identifier: Apache-2.0
#[cfg(not(test))]
#[path = "agent/unattended_smoke.rs"]
mod driver;
`));
  assert.ok(!agent.includes("mod unattended_smoke;"));
  assert.ok(smoke.includes('#[path = "scenario_case_observation.rs"]\nmod scenario_case_observation;'));
  assert.ok(smoke.includes('#[path = "../util/process_tree.rs"]\nmod smoke_process_tree;'));
  assert.ok(!smoke.includes("crate::util::process_tree::"));
  assert.ok(!smoke.includes("super::"));
});

test("required Windows CI executes the cross-process contract", async () => {
  const ci = await source(".github/workflows/ci.yml");
  for (const required of [
    "cargo nextest archive --locked -p codefactory -p codefactory-agent-core",
    "Unattended long-task cross-process smoke",
    "--unattended-long-task-smoke",
    "user_message_count",
    "human_prompt_count",
    "process_restart_observed",
    "side_effect_receipt_count",
  ]) {
    assert.ok(ci.includes(required), `required CI is missing ${required}`);
  }
});

test("the formal smoke owns the capability-reactivation oracle", async () => {
  const [smoke, observation, processTree, failureVerifier, cli] = await Promise.all([
    source("src-tauri/src/agent/unattended_smoke.rs"),
    source("src-tauri/src/agent/scenario_case_observation.rs"),
    source("src-tauri/src/util/process_tree.rs"),
    source("scripts/verify-unattended-failure-receipt.mjs"),
    source("src-tauri/src/unattended_smoke_cli.rs"),
  ]);
  for (const required of [
    "reclassify_synthetic_technical_handbacks",
    "seed_legacy_suspended_objective",
    "durable_state_snapshot",
    "legacy_incident_converged_to_failed",
    "legacy_convergence_provider_requests",
    "convergence_notice_count",
    "incident_status",
    "session_order_preserved",
    "second_restart_mutations",
    "replay_call_link_count",
    "provider_requests_after_resume",
    "capability_revision",
    "executed_recovery_attempts",
  ]) {
    assert.ok(smoke.includes(required), `formal smoke is missing ${required}`);
  }
  for (const required of [
    "observation_schema_version",
    "case_id",
    "scenario_ids",
    "supervisor_hard_kill_issued",
    "worker_reaped",
    "replacement_process_distinct",
    "descendant_process_count",
    "cleanup_attempted",
    "orphan_sweep_performed",
    "leaked_resource_count",
  ]) {
    assert.ok(
      observation.includes(required),
      `raw E2E-001 observation is missing ${required}`,
    );
  }
  const writeReceipt = cli.indexOf("std::fs::write(&output");
  const propagateFailure = cli.indexOf("if let Some(error) = outcome.error");
  assert.ok(writeReceipt >= 0, "the formal binary must persist its raw receipt");
  assert.ok(
    propagateFailure > writeReceipt,
    "a failed smoke must persist structured cleanup evidence before exiting",
  );
  for (const required of [
    "isolate_std_process_tree",
    "StdProcessTree",
    "libc::kill(-self.process_group_id, libc::SIGKILL)",
    "JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE",
    "QueryInformationJobObject",
    "std_process_tree_sweep_reaps_a_detached_descendant",
  ]) {
    assert.ok(
      processTree.includes(required),
      `formal worker process-tree cleanup is missing ${required}`,
    );
  }
  for (const required of [
    'assert.equal(result.status, 1',
    "cleanup_attempted: false",
    "orphan_sweep_performed: false",
    'process.platform === "win32" ? 0 : 1',
    "leaked_resource_count: expectedLeak",
    "cleanup_ok: false",
  ]) {
    assert.ok(
      failureVerifier.includes(required),
      `formal failure receipt verifier is missing ${required}`,
    );
  }
});

test("nightly repeats every historical scenario on a real Windows process", async () => {
  const nightly = await source(
    ".github/workflows/unattended-long-task-nightly.yml",
  );
  for (const required of [
    "schedule:",
    "windows-latest",
    "cargo test --manifest-path src-tauri/Cargo.toml --workspace",
    "--unattended-long-task-smoke",
    "HLT-001",
    "HLT-002",
    "HLT-003",
    "HLT-004",
    "CXD-001",
    "CXD-002",
    "Upload unattended receipt",
  ]) {
    assert.ok(nightly.includes(required), `nightly is missing ${required}`);
  }
});

test("the exact Windows release executable repeats the same contract", async () => {
  const release = await source(".github/workflows/release.yml");
  assert.ok(
    release.includes("Verify Windows release executable unattended long task"),
    "release must repeat the contract against the exact executable",
  );
  assert.ok(
    release.includes("--unattended-long-task-smoke"),
    "release must invoke the unattended smoke flag",
  );
});

test("history-derived scenarios use the unified synthetic registry", async () => {
  const [catalog, redirect, agent, delivery, deliveryRun, deliveryTool, objective, toolBackend, chat, thinDerive, thinRestart, trajectory, skills, loop, ci, nightly, release, commandEnv, processTree, backgroundTasks, bashTool] = await Promise.all([
    source("docs/testing/scenario-registry.json"),
    source("docs/testing/history-derived-long-task-scenarios.json"),
    source("src-tauri/src/agent/mod.rs"),
    source("src-tauri/src/agent/delivery.rs"),
    source("src-tauri/src/agent/delivery_run.rs"),
    source("src-tauri/src/tools/delivery.rs"),
    source("src-tauri/src/agent/objective.rs"),
    source("src-tauri/src/agent/tool_backend.rs"),
    source("src-tauri/src/commands/chat.rs"),
    source("src-tauri/src/agent/thin_derive.rs"),
    source("src-tauri/src/agent/thin_restart.rs"),
    source("src-tauri/src/trajectory.rs"),
    source("src-tauri/src/commands/skills.rs"),
    source("src-tauri/crates/agent-loop/src/run.rs"),
    source(".github/workflows/ci.yml"),
    source(".github/workflows/unattended-long-task-nightly.yml"),
    source(".github/workflows/release.yml"),
    source("src-tauri/src/util/command_env.rs"),
    source("src-tauri/src/util/process_tree.rs"),
    source("src-tauri/src/agent/background_tasks.rs"),
    source("src-tauri/src/tools/bash.rs"),
  ]);
  const parsed = JSON.parse(catalog);
  const legacy = JSON.parse(redirect);
  assert.equal(parsed.schema_version, 2);
  assert.equal(parsed.source_policy, "aggregate-shapes-only");
  assert.equal(parsed.gate_policy.mode, "all-registered-targets-hard-gated");
  assert.deepEqual(parsed.gate_policy.target_bindings.rust.stages, ["pull_request"]);
  assert.deepEqual(
    parsed.gate_policy.target_bindings.binary.workflow_stages[".github/workflows/release.yml"],
    ["release_artifact"],
  );
  assert.equal(legacy.status, "redirect");
  assert.equal(legacy.canonical_registry, "scenario-registry.json");
  assert.ok(parsed.scenarios.some((item) => item.id === "HLT-001"));
  assert.ok(parsed.scenarios.some((item) => item.id === "HLT-002"));
  assert.ok(parsed.scenarios.some((item) => item.id === "CXD-001"));
  assert.ok(parsed.scenarios.some((item) => item.id === "CXD-002"));
  assert.ok(
    parsed.scenarios.every(
      (item) =>
        !Object.hasOwn(item, "session_id") &&
        !Object.hasOwn(item, "content") &&
        !Object.hasOwn(item, "local_user_path"),
    ),
  );
  assert.ok(
    parsed.scenarios.every(
      (item) => Array.isArray(item.automated_by) && item.automated_by.length > 0,
    ),
    "every scenario must name an executable automation target",
  );
  const thinDelivery = await source("src-tauri/src/tools/delivery_thin.rs");
  // M164 adds real quota-admission and durable-wake tests in these modules.
  const modelAvailability = await source("src-tauri/src/agent/failover.rs");
  const thinState = await source("src-tauri/src/agent/thin_state.rs");
  const dispatch = await source("src-tauri/src/agent/dispatch.rs");
  const executionWorkspace = await source("src-tauri/src/agent/execution_workspace.rs");
  const implementation = `${dispatch}\n${executionWorkspace}\n${modelAvailability}\n${thinState}\n${thinDelivery}\n${agent}\n${delivery}\n${deliveryRun}\n${deliveryTool}\n${objective}\n${toolBackend}\n${chat}\n${thinDerive}\n${thinRestart}\n${trajectory}\n${skills}\n${loop}\n${ci}\n${nightly}\n${release}\n${commandEnv}\n${processTree}\n${backgroundTasks}\n${bashTool}`;
  for (const scenario of parsed.scenarios.filter((item) => legacy.scenario_ids.includes(item.id))) {
    for (const automation of scenario.automated_by) {
      const target = automation.slice(automation.indexOf(":") + 1);
      if (automation.startsWith("path:")) {
        assert.ok((await source(target)).trim().length > 0, `${scenario.id} points at empty automation ${automation}`);
        continue;
      }
      assert.ok(
        implementation.includes(target),
        `${scenario.id} points at missing automation ${automation}`,
      );
    }
  }
});
