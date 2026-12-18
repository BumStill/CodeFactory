// SPDX-License-Identifier: Apache-2.0
import { act, fireEvent, render, screen } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { Update } from "@tauri-apps/plugin-updater";
import { useUpdaterStore, type UpdateSafetyStatus } from "../stores/updater";
import { UpdateStatusPill } from "./UpdateStatusPill";
import { UpdaterBanner } from "./UpdaterBanner";

const update = { version: "99.5.0", body: "### 修复启动崩溃\n\n- **更稳定**（CF-DOT-123）\n---\n### Install\n隐藏安装步骤" } as Update;
const idle: UpdateSafetyStatus = {
  safe_to_restart: true, restart_reserved: false,
  active_chat_turns: 0, active_task_schedulers: 0, active_delivery_leases: 0, active_objective_leases: 0,
  pending_permissions: 0, managed_browser_sessions: 0, terminal_sessions: 0, objective_blocker_owners: [],
  update_install_state: "queued",
};
function waiting(blockers: UpdateSafetyStatus | null, safetyCheckError: string | null = null) {
  useUpdaterStore.setState({ phase: { kind: "waiting_for_safe_restart", update, blockers, safetyCheckError, checkedAt: Date.now() } });
}

describe("UpdaterBanner", () => {
  beforeEach(() => {
    useUpdaterStore.setState({
      ...useUpdaterStore.getInitialState(), initialize: vi.fn(), install: vi.fn(), dismiss: vi.fn(), retryInstall: vi.fn(),
      phase: { kind: "available", checkedAt: 1, update }, safety: idle, panelOpen: true,
    }, true);
  });

  it("keeps release notes in a compact disclosure with Markdown and explicit actions", () => {
    useUpdaterStore.setState({ panelOpen: false });
    render(<><UpdateStatusPill /><UpdaterBanner /></>);
    expect(screen.queryByRole("dialog")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: /有新版本/ }));
    expect(screen.getByRole("heading", { name: "修复启动崩溃" })).toBeVisible();
    expect(screen.getByText("更稳定").tagName).toBe("STRONG");
    expect(document.body).not.toHaveTextContent(/CF-DOT|隐藏安装步骤/);
    expect(useUpdaterStore.getState().install).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "更新并重启" }));
    expect(useUpdaterStore.getState().install).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole("button", { name: "稍后" }));
    expect(useUpdaterStore.getState().dismiss).toHaveBeenCalledTimes(1);
  });

  it("describes queued work and reopens via the same entry without installing again", () => {
    waiting({ ...idle, active_objective_leases: 2 });
    render(<><UpdateStatusPill /><UpdaterBanner /></>);
    expect(screen.getByText("2 个后台任务正在运行")).toBeVisible();
    expect(document.body).not.toHaveTextContent("已下载");
    fireEvent.click(screen.getByRole("button", { name: "收起" }));
    expect(screen.queryByRole("dialog")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: /空闲时更新/ }));
    expect(screen.getByRole("dialog")).toBeVisible();
    expect(useUpdaterStore.getState().install).not.toHaveBeenCalled();
  });

  it("does not claim zero executions or offer a second decision after admission", () => {
    waiting(idle);
    useUpdaterStore.setState({ committed: true });
    render(<UpdaterBanner />);
    expect(screen.getByRole("dialog")).toBeVisible();
    expect(document.body).not.toHaveTextContent(/0 项|强制升级|取消安排|立即重启/);
    act(() => useUpdaterStore.setState({ phase: { kind: "ready" } }));
    expect(screen.getByText(/正在重启/)).toBeVisible();
    expect(screen.getAllByRole("button")).toHaveLength(1);
  });

  it("offers a way out of a stall once without revealing raw diagnostics or trapping the user", () => {
    waiting(null, "update target cannot replace old target");
    useUpdaterStore.setState({ panelOpen: false, updateMinimized: true });
    render(<UpdaterBanner />);
    expect(screen.getByText("更新没有开始")).toBeVisible();
    expect(document.body).not.toHaveTextContent(/本地执行仍在运行|cannot replace/);
    expect(screen.getByRole("button", { name: "手动下载" })).toBeVisible();
    fireEvent.click(screen.getByRole("button", { name: "重试" }));
    expect(useUpdaterStore.getState().retryInstall).toHaveBeenCalledTimes(1);
    fireEvent.keyDown(document, { key: "Escape" });
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("exposes bytes before total, floors the true first frame and never flashes 100% before verification", () => {
    useUpdaterStore.setState({ phase: { kind: "downloading", update, received: 32768, total: null } });
    render(<><UpdaterBanner /><UpdateStatusPill /></>);
    expect(screen.queryByRole("progressbar")).toBeNull();
    expect(document.body).not.toHaveTextContent("%");
    expect(document.body).toHaveTextContent("KB");
    const sample = (received: number) => act(() => useUpdaterStore.setState({
      phase: { kind: "downloading", update, received, total: 100000 },
    }));
    sample(32768);
    expect(screen.getByRole("progressbar")).toHaveAttribute("value", "32");
    sample(100000);
    expect(screen.getByRole("progressbar")).toHaveAttribute("value", "99");
    act(() => useUpdaterStore.setState({ phase: { kind: "verifying", update } }));
    expect(screen.queryByRole("progressbar")).toBeNull();
    expect(document.body).not.toHaveTextContent("%");
    expect(screen.getByText("正在校验更新包")).toBeVisible();
  });

  it("keeps explicit cancellation separate from hiding a transfer", () => {
    useUpdaterStore.setState({
      phase: { kind: "preparing", update }, cancelInstall: vi.fn(), downloadIntent: "force",
    });
    render(<><UpdaterBanner /><UpdateStatusPill /></>);
    expect(screen.getByText(/需你确认才会中断任务/)).toBeVisible();
    fireEvent.click(screen.getByRole("button", { name:"收起" }));
    expect(useUpdaterStore.getState().cancelInstall).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name:"准备下载" }));
    fireEvent.click(screen.getByRole("button", { name:"取消更新" }));
    expect(useUpdaterStore.getState().cancelInstall).toHaveBeenCalledTimes(1);
  });

  it("displays a short-lived success only for a matched install and actual restore", () => {
    vi.useFakeTimers();
    try {
      const receipt = {
        id: "fixture", objective_id: null, target_version: "99.5.0", target_build: "sha",
        state: "applied" as const, recovery_replay_count: 0, observed_at: Date.now(),
      };
      useUpdaterStore.setState({ panelOpen: false, phase: {kind:"up_to_date", checkedAt:1}, currentVersion: "99.5.0" });
      render(<UpdaterBanner />);
      fireEvent(window, new Event("beike:update-restored"));
      expect(screen.queryByRole("status")).toBeNull();
      act(() => useUpdaterStore.setState({ lastInstall: receipt }));
      expect(screen.queryByRole("status")).toBeNull();
      fireEvent(window, new Event("beike:update-restored"));
      expect(screen.getByRole("status")).toHaveTextContent("已更新到 99.5.0，会话和草稿已恢复");
      act(() => vi.advanceTimersByTime(3200));
      expect(screen.queryByRole("status")).toBeNull();
    } finally { vi.useRealTimers(); }
  });

  it("hides all mutation actions as soon as confirmed interruption starts", () => {
    useUpdaterStore.setState({ stopping: true });
    render(<UpdaterBanner />);
    expect(screen.getByText("正在保存工作并停止任务")).toBeVisible();
    expect(screen.getAllByRole("button")).toHaveLength(1);
    expect(screen.getByRole("button", { name: "关闭更新面板" })).toBeVisible();
  });

  it("never retries installation while the receipt is unresolved, even after the stall timeout", () => {
    waiting({ ...idle, update_install_state: "still_unknown" });
    useUpdaterStore.setState({ waitingSince: Date.now() - 120_000, recheckInstall: vi.fn() });
    render(<UpdaterBanner />);
    expect(screen.getByText(/不会重复安装/)).toBeVisible();
    expect(screen.queryByRole("button", { name: /重试|强制|更新并重启/ })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name:"重新核对" }));
    expect(useUpdaterStore.getState().recheckInstall).toHaveBeenCalledTimes(1);
    expect(useUpdaterStore.getState().retryInstall).not.toHaveBeenCalled();
  });
});
