// SPDX-License-Identifier: Apache-2.0
import { fireEvent, render, screen } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { Update } from "@tauri-apps/plugin-updater";
import { useUpdaterStore, type UpdateSafetyStatus } from "../stores/updater";
import { UpdaterBanner } from "./UpdaterBanner";

const update = { version: "99.5.0" } as Update;
const blockers: UpdateSafetyStatus = {
  safe_to_restart: false, restart_reserved: false,
  active_chat_turns: 1, active_task_schedulers: 0, active_delivery_leases: 0, active_objective_leases: 0,
  pending_permissions: 0, managed_browser_sessions: 0, terminal_sessions: 1, objective_blocker_owners: [],
  active_sessions: [{ id: "a", title: "检查安装包" }], update_install_state: "queued",
};

describe("UpdateBlockerChoice", () => {
  beforeEach(() => {
    useUpdaterStore.setState({
      ...useUpdaterStore.getInitialState(), initialize: vi.fn(), install: vi.fn(), forceInstall: vi.fn(), prepareForce: vi.fn(),
      cancelInstall: vi.fn(), phase: { kind: "available", update, checkedAt: 1 }, panelOpen: true, safety: blockers,
    });
  });

  it("names the running work and only prepares a package before confirmation", () => {
    render(<UpdaterBanner />);
    fireEvent.click(screen.getByText("查看任务"));
    expect(screen.getByText("检查安装包")).toBeVisible();
    expect(screen.getByText("1 个终端正在运行命令")).toBeVisible();
    expect(screen.getByRole("button", { name: "空闲时更新" })).toBeVisible();
    fireEvent.click(screen.getByRole("button", { name: /强制升级/ }));
    expect(useUpdaterStore.getState().prepareForce).toHaveBeenCalledTimes(1);
    expect(useUpdaterStore.getState().forceInstall).not.toHaveBeenCalled();
  });

  it("separates interruption from scheduling and focuses cancel by default", () => {
    useUpdaterStore.setState({ safety: { ...blockers, force_token: "valid" }, confirmingForce: true, prepared: true });
    render(<UpdaterBanner />);
    expect(screen.getByText("检查安装包")).toBeVisible();
    expect(screen.getByRole("button", { name: "取消" })).toHaveFocus();
    expect(screen.getByText(/终端正在运行命令/)).toBeVisible();
    expect(screen.getByText(/仍需等待/)).toBeVisible();
    expect(useUpdaterStore.getState().forceInstall).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: /中断 1 项任务并升级/ }));
    expect(useUpdaterStore.getState().forceInstall).toHaveBeenCalledTimes(1);
  });

  it("never offers an interruption without a current safety token", () => {
    useUpdaterStore.setState({ prepared: true, confirmingForce: true });
    render(<UpdaterBanner />);
    expect(screen.queryByRole("button", { name: /中断.*并升级/ })).toBeNull();
    expect(useUpdaterStore.getState().forceInstall).not.toHaveBeenCalled();
  });

  it("still allows forcing after choosing to wait and closing leaves the schedule intact", () => {
    useUpdaterStore.setState({
      phase: { kind: "waiting_for_safe_restart", update, blockers: { ...blockers, force_token: "valid" }, checkedAt: 1, safetyCheckError: null },
      prepared: true,
    });
    render(<UpdaterBanner />);
    expect(screen.getByRole("button", { name: /强制升级/ })).toBeVisible();
    fireEvent.click(screen.getByRole("button", { name: "收起" }));
    expect(useUpdaterStore.getState().cancelInstall).not.toHaveBeenCalled();
    expect(useUpdaterStore.getState().forceInstall).not.toHaveBeenCalled();
  });

  it("does not claim that approvals and terminal work can be forcibly stopped", () => {
    useUpdaterStore.setState({ safety: { ...blockers, active_chat_turns: 0, active_sessions: [], pending_permissions: 1 } });
    render(<UpdaterBanner />);
    expect(screen.queryByRole("button", { name: /强制升级/ })).toBeNull();
    expect(screen.getByText(/无法安全中断/)).toBeVisible();
  });

  it("shows progress instead of asking twice after forcing", () => {
    useUpdaterStore.setState({
      phase: { kind: "waiting_for_safe_restart", update, blockers, checkedAt: 1, safetyCheckError: null }, forceRequested: true,
    });
    render(<UpdaterBanner />);
    expect(screen.getByText("正在停止任务")).toBeVisible();
    expect(screen.queryByRole("button", { name: /升级|取消/ })).toBeNull();
  });
});
