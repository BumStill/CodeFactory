// SPDX-License-Identifier: Apache-2.0
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { Update } from "@tauri-apps/plugin-updater";

const mocks = vi.hoisted(() => ({
  check: vi.fn(),
  download: vi.fn(),
  install: vi.fn(),
  relaunch: vi.fn(),
  getVersion: vi.fn(),
  invoke: vi.fn(),
  listen: vi.fn(),
}));

vi.mock("@tauri-apps/plugin-updater", () => ({ check: mocks.check }));
vi.mock("@tauri-apps/plugin-process", () => ({ relaunch: mocks.relaunch }));
vi.mock("@tauri-apps/api/app", () => ({ getVersion: mocks.getVersion }));
vi.mock("@tauri-apps/api/event", () => ({ listen: mocks.listen }));
vi.mock("../lib/tauri", async (orig) => {
  const real = (await orig()) as Record<string, unknown>;
  return { ...real, invoke: mocks.invoke };
});

import {
  countUpdateBlockers,
  describeUpdateObjectiveBlockers,
  type UpdateSafetyStatus,
  useUpdaterStore,
  canChooseUpdateTiming,
  describeUpdateBlockers,
  isUpdateStalled,
  type UpdaterPhase,
} from "./updater";

const TARGET_BUILD = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

function idleSafety(overrides: Partial<UpdateSafetyStatus> = {}): UpdateSafetyStatus {
  return {
    safe_to_restart: true,
    restart_reserved: true,
    active_chat_turns: 0,
    active_task_schedulers: 0,
    active_delivery_leases: 0,
    active_objective_leases: 0,
    objective_blocker_owners: [],
    pending_permissions: 0,
    managed_browser_sessions: 0,
    terminal_sessions: 0,
    update_install_state: "install_permitted",
    ...overrides,
  };
}

describe("updater safe restart gate", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.clearAllTimers();
    mocks.check.mockReset();
    mocks.download.mockReset().mockResolvedValue(undefined);
    mocks.install.mockReset().mockResolvedValue(undefined);
    mocks.relaunch.mockReset().mockResolvedValue(undefined);
    mocks.getVersion.mockReset().mockResolvedValue("1.79.0");
    mocks.invoke.mockReset();
    mocks.listen.mockReset().mockResolvedValue(() => undefined);
    useUpdaterStore.setState({
      ...useUpdaterStore.getInitialState(),
      phase: { kind: "idle" },
      currentVersion: "1.79.0",
      pollHandle: null,
      safeRetryHandle: null,
      progressListening: false,
      dismissedVersion: null,
    });
  });

  function arrangeLockTest() {
    const binding = { targetVersion: "1.79.1", targetBuild: TARGET_BUILD };
    const update = {
      available: true, version: binding.targetVersion, rawJson: { build_git_sha: TARGET_BUILD },
      download: mocks.download, install: mocks.install,
    };
    mocks.check.mockResolvedValue(update);
    const preview = idleSafety({
      locked: true, safe_to_restart: false, restart_reserved: false, update_install_state: null,
    });
    mocks.invoke.mockImplementation(async (command, args) => {
      if (command === "preview_update_install") return { ...preview };
      if (command === "reserve_update_install") {
        // Model the supervisor only at the bridge boundary, never in the renderer.
        await mocks.install(args.targetVersion, args.targetBuild);
        await mocks.relaunch(args.targetVersion);
        return idleSafety({ update_install_state: "applied", target_version: args.targetVersion });
      }
    });
    const calls = (name: string) => mocks.invoke.mock.calls.filter(([cmd]) => cmd === name);
    function expectDeferred() {
      expect(calls("reserve_update_install")).toHaveLength(0);
      expect(calls("force_update_install")).toHaveLength(0);
      expect(calls("retry_update_install")).toHaveLength(0);
      expect(mocks.install).not.toHaveBeenCalled();
      expect(mocks.relaunch).not.toHaveBeenCalled();
      expect(useUpdaterStore.getState()).toMatchObject({
        currentVersion: "1.79.0", confirmingForce: false,
        phase: { kind: "waiting_for_safe_restart", update, blockers: { ...preview } },
      });
    }
    return { preview, binding, calls, expectDeferred };
  }

  it("CF038 keeps idle approval across a long lock and resumes once after work drains", async () => {
    const { preview, binding, calls, expectDeferred } = arrangeLockTest();
    const store = useUpdaterStore.getState();
    await store.checkNow();
    await store.install();
    await vi.advanceTimersByTimeAsync(75_000);
    expectDeferred();
    expect(calls("preview_update_install").length).toBeGreaterThan(1);
    Object.assign(preview, { locked: false, active_chat_turns: 1 });
    await vi.advanceTimersByTimeAsync(10_000);
    expectDeferred();
    Object.assign(preview, { active_chat_turns: 0, safe_to_restart: true });
    await vi.advanceTimersByTimeAsync(75_000);
    expect(calls("prepare_update_install")).toEqual([["prepare_update_install", binding]]);
    expect(calls("reserve_update_install")).toEqual([["reserve_update_install", { ...binding, requireIdle: true }]]);
    expect(calls("force_update_install")).toHaveLength(0);
    expect(calls("retry_update_install")).toHaveLength(0);
    expect(mocks.install.mock.calls).toEqual([[binding.targetVersion, TARGET_BUILD]]);
    expect(mocks.relaunch.mock.calls).toEqual([[binding.targetVersion]]);
    expect(useUpdaterStore.getState()).toMatchObject({
      currentVersion: binding.targetVersion, phase: { kind: "up_to_date" }, confirmingForce: false,
    });
  });

  it("CF038 rejects a pending force confirmation when locked even with the same token", async () => {
    const { preview, expectDeferred } = arrangeLockTest();
    Object.assign(preview, { locked: false, active_chat_turns: 1, force_token: "old-consent" });
    const store = useUpdaterStore.getState();
    await store.checkNow();
    await store.install();
    useUpdaterStore.setState({ panelOpen: true });
    await store.prepareForce();
    expect(useUpdaterStore.getState().confirmingForce).toBe(true);
    preview.locked = true;
    await store.forceInstall();
    expectDeferred();
    preview.locked = false;
    await vi.advanceTimersByTimeAsync(10_000);
    await store.forceInstall();
    expectDeferred();
  });

  it("counts active Objective leases and exposes their recovery owners", () => {
    const safety = idleSafety({
      safe_to_restart: false,
      restart_reserved: false,
      active_objective_leases: 2,
      objective_blocker_owners: ["objective-supervisor:chat", "objective-supervisor:provider"],
    });

    expect(countUpdateBlockers(safety)).toBe(2);
    expect(describeUpdateObjectiveBlockers(safety)).toBe(
      "2 个目标仍由 objective-supervisor:chat、objective-supervisor:provider 持有",
    );
  });

  it("does not install or relaunch while a local session is executing", async () => {
    const update = {
      available: true,
      version: "1.79.1",
      body: "safe restart gate",
      rawJson: { build_git_sha: TARGET_BUILD },
      download: mocks.download,
      install: mocks.install,
    };
    mocks.check.mockResolvedValue(update);
    mocks.invoke.mockResolvedValue(idleSafety({
      safe_to_restart: false,
      restart_reserved: false,
      active_chat_turns: 1,
    }));

    await useUpdaterStore.getState().checkNow();
    await useUpdaterStore.getState().install();

    expect(mocks.invoke.mock.calls.map(([command]) => command)).not.toContain("reserve_update_install");
    expect(mocks.invoke).toHaveBeenCalledWith("preview_update_install", {
      targetVersion: "1.79.1",
      targetBuild: TARGET_BUILD,
    });
    expect(mocks.download).not.toHaveBeenCalled();
    expect(mocks.install).not.toHaveBeenCalled();
    expect(mocks.relaunch).not.toHaveBeenCalled();
    expect(useUpdaterStore.getState().phase).toMatchObject({
      kind: "waiting_for_safe_restart",
      update,
      blockers: { active_chat_turns: 1 },
    });
  });

  it("waits without reserving during live work or treating a null permit as install authority", async () => {
    const update = {
      available: true,
      version: "1.79.1",
      body: "safe restart gate",
      rawJson: { build_git_sha: TARGET_BUILD },
      download: mocks.download,
      install: mocks.install,
    };
    mocks.check.mockResolvedValue(update);
    mocks.invoke.mockResolvedValue(idleSafety({
      safe_to_restart: false,
      restart_reserved: false,
      active_chat_turns: 1,
      update_objective_id: "objective-update-queued",
      update_install_state: "queued",
    }));

    await useUpdaterStore.getState().checkNow();
    await useUpdaterStore.getState().install();
    expect(useUpdaterStore.getState().phase.kind).toBe("waiting_for_safe_restart");

    expect(mocks.invoke.mock.calls.map(([command]) => command)).not.toContain("reserve_update_install");
    expect(mocks.invoke).toHaveBeenCalledWith("preview_update_install", {
      targetVersion: "1.79.1",
      targetBuild: TARGET_BUILD,
    });
    expect(mocks.download).not.toHaveBeenCalled();
    expect(mocks.install).not.toHaveBeenCalled();
    expect(mocks.relaunch).not.toHaveBeenCalled();
    expect(useUpdaterStore.getState().phase.kind).toBe("waiting_for_safe_restart");
  });

  it("fails closed and retries when the safety snapshot is unavailable", async () => {
    const update = {
      available: true,
      version: "1.79.1",
      body: "safe restart gate",
      rawJson: { build_git_sha: TARGET_BUILD },
      download: mocks.download,
      install: mocks.install,
    };
    mocks.check.mockResolvedValue(update);
    mocks.invoke.mockResolvedValueOnce(undefined).mockRejectedValue(new Error("safety database unavailable"));

    await useUpdaterStore.getState().checkNow();
    await useUpdaterStore.getState().install();

    expect(mocks.install).not.toHaveBeenCalled();
    expect(useUpdaterStore.getState().phase).toMatchObject({
      kind: "waiting_for_safe_restart",
      blockers: null,
      safetyCheckError: "无法核对当前工作状态，稍后将自动重试。",
    });
  });

  it("treats an update as stalled only when nothing real explains the wait", () => {
    const waiting = (blockers: UpdateSafetyStatus | null, checkedAt: number, error: string | null = null) =>
      ({
        kind: "waiting_for_safe_restart",
        update: {} as Update,
        blockers,
        safetyCheckError: error,
        checkedAt,
      }) as UpdaterPhase;
    const idle = idleSafety();
    const busy = idleSafety({ terminal_sessions: 1 });

    expect(isUpdateStalled(waiting(idle, 59_000), 0, false)).toBe(false);
    expect(isUpdateStalled(waiting(idle, 60_000), 0, false)).toBe(true);
    expect(isUpdateStalled(waiting(busy, 600_000), 0, false)).toBe(false);
    expect(isUpdateStalled(waiting(busy, 60_000), 0, true)).toBe(true);
    expect(isUpdateStalled(waiting(null, 1, "database unavailable"), 0, false)).toBe(true);
    expect(isUpdateStalled({ kind: "idle" }, 0, false)).toBe(false);
  });

  it("recovers a stalled update on its own after ten minutes, but never over real work", async () => {
    const update = {
      available: true,
      version: "1.79.1",
      body: "",
      rawJson: { build_git_sha: TARGET_BUILD },
      download: mocks.download,
      install: mocks.install,
    };
    mocks.check.mockResolvedValue(update);
    const commands = () => mocks.invoke.mock.calls.map(([command]) => command);

    mocks.invoke.mockResolvedValue(idleSafety({ terminal_sessions: 1 }));
    await useUpdaterStore.getState().checkNow();
    useUpdaterStore.setState({ waitingSince: Date.now() - 11 * 60_000 });
    await useUpdaterStore.getState().install();
    expect(commands()).not.toContain("retry_update_install");

    mocks.invoke.mockClear();
    mocks.invoke.mockResolvedValue(idleSafety());
    useUpdaterStore.setState({ waitingSince: Date.now() - 9 * 60_000 });
    await useUpdaterStore.getState().install();
    expect(commands()).not.toContain("retry_update_install");

    useUpdaterStore.setState({ waitingSince: Date.now() - 11 * 60_000 });
    await useUpdaterStore.getState().install();
    expect(commands()).toContain("retry_update_install");
    expect(useUpdaterStore.getState().waitingSince).toBeGreaterThan(Date.now() - 60_000);
  });

  it("clears the failed attempt before asking for the update again", async () => {
    const update = {
      available: true,
      version: "1.79.1",
      body: "",
      rawJson: { build_git_sha: TARGET_BUILD },
      download: mocks.download,
      install: mocks.install,
    };
    mocks.check.mockResolvedValue(update);
    mocks.invoke.mockResolvedValue(idleSafety());
    await useUpdaterStore.getState().checkNow();
    await useUpdaterStore.getState().install();
    mocks.invoke.mockClear();

    await useUpdaterStore.getState().retryInstall();

    expect(mocks.invoke.mock.calls.map(([command]) => command)).toEqual([
      "retry_update_install",
      "reserve_update_install",
    ]);
  });

  it("never accepts install_permitted as renderer authority without an exact permit", async () => {
    const update = {
      available: true,
      version: "1.79.1",
      body: "safe restart gate",
      rawJson: { build_git_sha: TARGET_BUILD },
      download: mocks.download,
      install: mocks.install,
    };
    mocks.check.mockResolvedValue(update);
    mocks.invoke.mockResolvedValue(idleSafety());

    await useUpdaterStore.getState().checkNow();
    await useUpdaterStore.getState().install();

    expect(mocks.invoke).toHaveBeenNthCalledWith(3, "reserve_update_install", {
      requireIdle: true,
      targetVersion: "1.79.1",
      targetBuild: TARGET_BUILD,
    });
    expect(mocks.invoke.mock.calls.map(([command]) => command)).toEqual(["prepare_update_install", "preview_update_install", "reserve_update_install"]);
    expect(mocks.download).not.toHaveBeenCalled();
    expect(mocks.install).not.toHaveBeenCalled();
    expect(useUpdaterStore.getState().phase).toMatchObject({
      kind: "waiting_for_safe_restart",
    });
  });

  it("does not replay an install whose durable receipt remains unknown", async () => {
    const update = {
      available: true,
      version: "1.79.1",
      body: "unknown install receipt",
      rawJson: { build_git_sha: TARGET_BUILD },
      download: mocks.download,
      install: mocks.install,
    };
    mocks.check.mockResolvedValue(update);
    mocks.invoke.mockResolvedValue(
      idleSafety({
        update_install_state: "still_unknown",
        update_objective_id: "objective-update-1",
      }),
    );

    await useUpdaterStore.getState().checkNow();
    await useUpdaterStore.getState().install();

    expect(mocks.invoke.mock.calls.map(([command]) => command)).not.toContain("reserve_update_install");
    expect(mocks.invoke).toHaveBeenCalledWith("preview_update_install", {
      targetVersion: "1.79.1",
      targetBuild: TARGET_BUILD,
    });
    expect(mocks.install).not.toHaveBeenCalled();
    expect(mocks.relaunch).not.toHaveBeenCalled();
    expect(useUpdaterStore.getState().phase).toMatchObject({
      kind: "waiting_for_safe_restart",
      blockers: { update_install_state: "still_unknown" },
    });
  });

  it("fails closed when receipt admission is missing from an otherwise green snapshot", async () => {
    const update = {
      available: true,
      version: "1.79.1",
      body: "missing receipt admission",
      rawJson: { build_git_sha: TARGET_BUILD },
      download: mocks.download,
      install: mocks.install,
    };
    mocks.check.mockResolvedValue(update);
    const { update_install_state: _omitted, ...greenWithoutReceipt } = idleSafety();
    mocks.invoke.mockResolvedValue(greenWithoutReceipt);

    await useUpdaterStore.getState().checkNow();
    await useUpdaterStore.getState().install();

    expect(mocks.install).not.toHaveBeenCalled();
    expect(mocks.relaunch).not.toHaveBeenCalled();
    expect(useUpdaterStore.getState().phase.kind).toBe("waiting_for_safe_restart");
  });

  it("fails closed before download when canonical target build identity is missing", async () => {
    const update = {
      available: true,
      version: "1.79.1",
      body: "manifest without build proof",
      rawJson: {},
      download: mocks.download,
      install: mocks.install,
    };
    mocks.check.mockResolvedValue(update);

    await useUpdaterStore.getState().checkNow();
    await useUpdaterStore.getState().install();

    expect(mocks.download).not.toHaveBeenCalled();
    expect(mocks.invoke).not.toHaveBeenCalled();
    expect(useUpdaterStore.getState().phase).toMatchObject({
      kind: "waiting_for_safe_restart",
      safetyCheckError: expect.stringContaining("build_git_sha"),
    });
  });

  it("reconciles a post-restart target version and build before checking again", async () => {
    mocks.invoke.mockResolvedValue({
      state: "applied",
      objective_id: "objective-update-1",
      target_version: "1.79.1",
      target_build: "17901",
    });

    await useUpdaterStore.getState().initialize();

    expect(mocks.invoke).toHaveBeenCalledWith("observe_update_install");
    expect(useUpdaterStore.getState()).toMatchObject({
      currentVersion: "1.79.1",
      phase: { kind: "up_to_date" },
    });
  });

  it("still observes the durable install receipt when frontend version lookup fails", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    mocks.getVersion.mockRejectedValue(new Error("app API unavailable"));
    mocks.invoke.mockResolvedValue({
      state: "applied",
      objective_id: "objective-update-1",
      target_version: "1.79.1",
      target_build: "17901",
    });

    await useUpdaterStore.getState().initialize();

    expect(mocks.invoke).toHaveBeenCalledWith("observe_update_install");
    expect(useUpdaterStore.getState().currentVersion).toBe("1.79.1");
    expect(warn).toHaveBeenCalledWith("[updater] getVersion failed:", expect.any(Error));
    warn.mockRestore();
  });

  it("projects backend download progress instead of leaving a zero-blocker update queued", async () => {
    let progressHandler: ((event: { payload: Record<string, unknown> }) => void) | null = null;
    mocks.invoke.mockResolvedValue(null);
    mocks.listen.mockImplementation(async (_event, handler) => {
      progressHandler = handler;
      return () => undefined;
    });
    const update = {
      available: true,
      version: "1.79.1",
      body: "backend owned download",
      rawJson: { build_git_sha: TARGET_BUILD },
      download: mocks.download,
      install: mocks.install,
    } as unknown as Update;

    await useUpdaterStore.getState().initialize();
    expect(mocks.listen).toHaveBeenCalledWith(
      "update-install-progress",
      expect.any(Function),
    );
    useUpdaterStore.setState({
      phase: {
        kind: "waiting_for_safe_restart",
        update,
        blockers: idleSafety({
          safe_to_restart: false,
          restart_reserved: false,
          update_install_state: "queued",
        }),
        safetyCheckError: null,
        checkedAt: Date.now(),
      },
    });

    expect(progressHandler).not.toBeNull();
    const emitProgress = progressHandler as unknown as (event: {
      payload: Record<string, unknown>;
    }) => void;
    emitProgress({
      payload: {
        target_version: update.version,
        target_build: TARGET_BUILD,
        phase: "downloading",
        received: 8 * 1024 * 1024,
        total: 32 * 1024 * 1024,
      },
    });

    expect(useUpdaterStore.getState().phase).toMatchObject({
      kind: "downloading",
      received: 8 * 1024 * 1024,
      total: 32 * 1024 * 1024,
    });

    emitProgress({
      payload: {
        target_version: update.version,
        target_build: TARGET_BUILD,
        phase: "installing",
        received: 32 * 1024 * 1024,
        total: 32 * 1024 * 1024,
      },
    });
    emitProgress({
      payload: {
        target_version: update.version,
        target_build: TARGET_BUILD,
        phase: "downloading",
        received: 16 * 1024 * 1024,
        total: 32 * 1024 * 1024,
      },
    });

    expect(useUpdaterStore.getState().phase.kind).toBe("installing");
  });
});

describe("M238 update blockers", () => {
  const idle = {
    safe_to_restart: false, restart_reserved: false, active_chat_turns: 0,
    active_task_schedulers: 0, active_delivery_leases: 0, active_objective_leases: 0,
    objective_blocker_owners: [], pending_permissions: 0, managed_browser_sessions: 0,
    terminal_sessions: 0, update_install_state: "queued" as const,
  };

  it("offers a choice only when real work is queued ahead of the update", () => {
    expect(canChooseUpdateTiming(idle)).toBe(false);
    expect(canChooseUpdateTiming({ ...idle, terminal_sessions: 1 })).toBe(true);
    expect(canChooseUpdateTiming({ ...idle, terminal_sessions: 1, update_install_state: "still_unknown" })).toBe(false);
    expect(canChooseUpdateTiming(null)).toBe(false);
  });

  it("names each kind of running work", () => {
    expect(describeUpdateBlockers({ ...idle, active_chat_turns: 2, pending_permissions: 1 }))
      .toEqual(["2 个对话正在回答", "1 个操作在等你批准"]);
  });
});
