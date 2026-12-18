// SPDX-License-Identifier: Apache-2.0
import { fireEvent, render, screen } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { Update } from "@tauri-apps/plugin-updater";
import { useUpdaterStore, type UpdateSafetyStatus } from "../stores/updater";
import { UpdateStatusPill } from "./UpdateStatusPill";

const update = { version: "1.79.1" } as Update;

describe("UpdateStatusPill", () => {
  beforeEach(() => {
    useUpdaterStore.setState({ ...useUpdaterStore.getInitialState(), install: vi.fn(), checkNow: vi.fn() });
  });

  it("does not add a permanent version row when up to date", () => {
    useUpdaterStore.setState({ phase: { kind: "up_to_date", checkedAt: 1 } });
    render(<UpdateStatusPill />);
    expect(screen.queryByRole("button")).toBeNull();
  });

  it("opens the panel without installing or polling, including in the narrow header", () => {
    useUpdaterStore.setState({ phase: { kind: "available", checkedAt: 1, update } });
    render(<UpdateStatusPill compact />);
    const button = screen.getByRole("button", { name: /有新版本/ });
    fireEvent.click(button);
    expect(button).toHaveAttribute("aria-expanded", "true");
    expect(useUpdaterStore.getState().install).not.toHaveBeenCalled();
    expect(useUpdaterStore.getState().checkNow).not.toHaveBeenCalled();
  });

  it("describes automatic polling after a failed check without exposing the raw error", () => {
    useUpdaterStore.setState({ phase: { kind: "error", message: "network unavailable", checkedAt: 1 } });
    render(<UpdateStatusPill />);
    const pill = screen.getByRole("button", { name: /检查失败/ });
    expect(pill.title).toContain("自动");
    expect(pill.title).not.toContain("network unavailable");
  });

  it("shows active leases without claiming the package is downloaded", () => {
    const blockers = {
      active_chat_turns: 0, active_task_schedulers: 0, active_delivery_leases: 0, active_objective_leases: 2,
      pending_permissions: 0, managed_browser_sessions: 0, terminal_sessions: 0,
      objective_blocker_owners: ["objective-supervisor:chat"], update_install_state: "queued",
    } as UpdateSafetyStatus;
    useUpdaterStore.setState({ phase: { kind: "waiting_for_safe_restart", update, blockers, checkedAt: 1, safetyCheckError: null } });
    render(<UpdateStatusPill />);
    const pill = screen.getByRole("button", { name: /空闲时更新.*2 项进行中/ });
    expect(pill.title).toContain("自动");
    expect(pill.title).not.toContain("已下载");
  });

  it("describes an unknown install as observe-only instead of promising replay", () => {
    const blockers = { update_install_state: "observe_only" } as UpdateSafetyStatus;
    useUpdaterStore.setState({ phase: { kind: "waiting_for_safe_restart", update, blockers, checkedAt: 1, safetyCheckError: null } });
    render(<UpdateStatusPill />);
    const pill = screen.getByRole("button", { name: /正在核对更新/ });
    expect(pill.title).toContain("不会重复安装");
    expect(pill.title).not.toContain("自动安装");
  });
});
