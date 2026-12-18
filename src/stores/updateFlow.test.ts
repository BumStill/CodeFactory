// SPDX-License-Identifier: Apache-2.0
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Update } from "@tauri-apps/plugin-updater";
import { downloadPercent, useUpdaterStore as store } from "./updater";
const { ipc, save } = vi.hoisted(() => ({ ipc: vi.fn(), save: vi.fn() }));
vi.mock("../lib/tauri", () => ({ invoke: ipc }));
vi.mock("../lib/updateWorkspace", () => ({ saveUpdateWorkspace: save }));
const target = { version:"2.0.0", rawJson:{build_git_sha:"e".repeat(40)} } as unknown as Update;
const idle = {
  locked:false, safe_to_restart:true, restart_reserved:false, pending_permissions:0, terminal_sessions:0,
  managed_browser_sessions:0, active_chat_turns:0, active_task_schedulers:0, active_delivery_leases:0,
  active_objective_leases:0, objective_blocker_owners:[], update_install_state:null,
};
const busy = {...idle, active_chat_turns:1, safe_to_restart:false, force_token:"A"};
const commands = () => ipc.mock.calls.map(a=>a[0]);
describe("CF-DOT-038 单次升级决定",()=>{
  beforeEach(()=>{
    vi.useFakeTimers();
    store.setState({...store.getInitialState(),phase:{kind:"available",update:target,checkedAt:Date.now()},panelOpen:true},true);
    ipc.mockReset().mockImplementation(async command=>command==="preview_update_install"?idle:null);
    save.mockReset().mockResolvedValue(undefined);
  });
  afterEach(()=>{vi.clearAllTimers();vi.useRealTimers()});
  it("不画虚假满格，也不把最后一个包提前当成完成",()=>{
    for(const total of [null,0,-1,NaN,Infinity,1])expect(downloadPercent(8,total)).toBeNull();
    expect(downloadPercent(1,1024)).toBe(0);
    expect(downloadPercent(999,1000)).toBe(99);
    expect(downloadPercent(1000,1000)).toBe(99);
  });
  it("任务结束自动保存并提交，同一目标不重复下载或弹重启确认",async()=>{
    let running=true;
    ipc.mockImplementation(async c=>c==="preview_update_install"?(running?busy:idle):null);
    await Promise.all([store.getState().install(),store.getState().install()]);
    expect(commands()).toContain("prepare_update_install");
    expect(commands()).not.toContain("reserve_update_install");
    store.getState().setPanelOpen(false);
    running=false;await vi.advanceTimersByTimeAsync(5100);
    expect(commands().filter(c=>c==="prepare_update_install")).toHaveLength(1);
    expect(commands().filter(c=>c==="reserve_update_install")).toHaveLength(1);
    expect(save).toHaveBeenCalledTimes(1);
    expect(store.getState().panelOpen).toBe(false);
  });
  it("不因关闭面板而中断工作，重新确认绑定最新令牌",async()=>{
    ipc.mockImplementation(async c=>c==="preview_update_install"?busy:null);
    await store.getState().prepareForce();
    expect(store.getState().confirmingForce).toBe(true);
    store.getState().setPanelOpen(false);
    await store.getState().forceInstall();
    expect(commands()).not.toContain("force_update_install");
    store.getState().setPanelOpen(true);
    await store.getState().prepareForce();
    ipc.mockImplementation(async c=>c==="preview_update_install"?{...busy, force_token:"B"}:null);
    await store.getState().forceInstall();
    expect(commands()).not.toContain("force_update_install");
    expect(store.getState().preparationError).toBeTruthy();
  });
  it("强制动作在校验和确认后只执行一次，结束前仍无安装许可",async()=>{
    ipc.mockImplementation(async c=>c==="preview_update_install"?busy:null);
    await store.getState().prepareForce();
    expect(commands()).not.toContain("force_update_install");
    await Promise.all([store.getState().forceInstall(),store.getState().forceInstall()]);
    expect(commands().filter(c=>c==="force_update_install")).toHaveLength(1);
    expect(ipc).toHaveBeenCalledWith("force_update_install",expect.objectContaining({forceToken:"A"}));
    expect(commands()).not.toContain("reserve_update_install");
  });
  it("保存失败或设备锁定不得安装",async()=>{
    save.mockRejectedValue(new Error("failed"));
    await store.getState().install();
    expect(commands()).not.toContain("reserve_update_install");
    expect(store.getState().preparationError).toBeTruthy();
    save.mockResolvedValue(undefined);
    ipc.mockImplementation(async c=>c==="preview_update_install"?{...idle,locked:true}:null);
    await vi.advanceTimersByTimeAsync(5500);
    expect(commands()).not.toContain("reserve_update_install");
  });
  it("取消后丢弃迟到的校验结果",async()=>{
    let finish!:()=>void;
    ipc.mockImplementation(c=>c==="prepare_update_install"?new Promise<void>(r=>finish=r):idle);
    const pending=store.getState().install();
    await vi.advanceTimersByTimeAsync(0);
    await store.getState().cancelInstall();
    finish();await pending;
    expect(commands()).not.toContain("reserve_update_install");
    expect(store.getState().phase.kind).toBe("available");
  });
  it("网络恢复后沿用原安装决定，收起不影响恢复",async()=>{
    ipc.mockRejectedValueOnce(new Error("network"));
    await store.getState().install();
    expect(commands()).not.toContain("reserve_update_install");
    store.getState().setPanelOpen(false);
    await vi.advanceTimersByTimeAsync(5500);
    expect(commands().filter(c=>c==="prepare_update_install")).toHaveLength(2);
    expect(commands().filter(c=>c==="reserve_update_install")).toHaveLength(1);
  });
  it("用户可取消待恢复的下载",async()=>{
    ipc.mockRejectedValueOnce(new Error("network"));
    await store.getState().install();
    expect(store.getState().safeRetryHandle).not.toBeNull();
    await store.getState().cancelInstall();
    await vi.advanceTimersByTimeAsync(120000);
    expect(commands().filter(c=>c==="prepare_update_install")).toHaveLength(1);
    expect(commands()).not.toContain("reserve_update_install");
  });
  it("校验失败直接隔离，不能自动安装或中断",async()=>{
    ipc.mockRejectedValueOnce(new Error("invalid signature"));
    await store.getState().prepareForce();
    await vi.advanceTimersByTimeAsync(120000);
    expect(commands()).toEqual(["prepare_update_install"]);
    expect(store.getState().preparationError).toContain("未通过验证");
  });
  it("安装许可申请时新工作到达，退回等待再保存，绝不重复下载",async()=>{
    let active=true;
    ipc.mockImplementation(async c=>c==="reserve_update_install"?active?busy:{...idle,update_install_state:"queued"}:idle);
    await store.getState().install();
    expect(store.getState().committed).toBe(false);
    active=false;
    await vi.advanceTimersByTimeAsync(5500);
    expect(save).toHaveBeenCalledTimes(2);
    expect(commands().filter(c=>c==="prepare_update_install")).toHaveLength(1);
    expect(store.getState().committed).toBe(true);
  });
});
