// SPDX-License-Identifier: Apache-2.0
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { Update } from "@tauri-apps/plugin-updater";
import { downloadPercent, useUpdaterStore as store } from "./updater";
const { ipc, save, check } = vi.hoisted(() => ({ ipc: vi.fn(), save: vi.fn(), check: vi.fn() }));
vi.mock("@tauri-apps/plugin-updater", async importOriginal => ({
  ...await importOriginal<typeof import("@tauri-apps/plugin-updater")>(), check,
}));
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

describe("CF-DOT-038-R 未开始安装的旧目标", () => {
  const old = new Update({ rid:1, currentVersion:"1.219.2", version:"1.219.3", rawJson:{build_git_sha:"a".repeat(40)} });
  const latest = new Update({ rid:2, currentVersion:"1.219.2", version:"1.219.5", rawJson:{build_git_sha:"b".repeat(40)} });
  const oldStatus = { ...idle, target_version:old.version, target_build:old.rawJson.build_git_sha as string };
  const queued = { ...oldStatus, safe_to_restart:false, update_install_state:"queued" as const };
  const binding = { targetVersion:latest.version, targetBuild:latest.rawJson.build_git_sha };
  beforeEach(() => {
    vi.useFakeTimers();
    store.setState({
      ...store.getInitialState(), currentVersion:"1.219.2", mode:"idle", prepared:true, committed:true,
      phase:{ kind:"waiting_for_safe_restart", update:old, checkedAt:Date.now(), blockers:queued, safetyCheckError:null },
      waitingSince:Date.now()-61_000,
    },true);
    check.mockReset().mockResolvedValue(latest);
    save.mockReset().mockResolvedValue(undefined);
    ipc.mockReset().mockImplementation(async (cmd, args) => {
      if (cmd === "preview_update_install") return args.targetVersion === old.version ? oldStatus : idle;
      if (cmd === "reserve_update_install") return { ...queued, target_version:args.targetVersion, target_build:args.targetBuild };
    });
  });
  afterEach(() => { vi.clearAllTimers(); vi.useRealTimers(); });

  it("重试与轮询并发时只校验一次新包，并重新保存工作区", async () => {
    const { retryInstall, checkNow } = store.getState();
    await Promise.all([retryInstall(), checkNow(), retryInstall()]);
    expect(check).toHaveBeenCalledTimes(1);
    expect(commands()).toEqual(["preview_update_install","prepare_update_install","preview_update_install","reserve_update_install"]);
    expect(ipc).toHaveBeenCalledWith("prepare_update_install",binding);
    expect(save).toHaveBeenCalledWith(binding.targetVersion,binding.targetBuild);
    expect(ipc).toHaveBeenCalledWith("reserve_update_install",{ ...binding, requireIdle:true });
    expect(store.getState().phase).toMatchObject({ update:latest });
  });
  it("十分钟自动重试前刷新目标，五秒安全轮询不重复查清单", async () => {
    store.setState({ waitingSince:Date.now()-596_000 });
    await store.getState().install();
    expect(check).not.toHaveBeenCalled();
    ipc.mockClear();
    await vi.advanceTimersByTimeAsync(11_000);
    expect(check).toHaveBeenCalledTimes(1);
    expect(commands()).not.toContain("retry_update_install");
    expect(ipc).toHaveBeenCalledWith("prepare_update_install",binding);
  });
  it("用户对原版本的安装确认不转授给新版本", async () => {
    store.setState({ mode:"notify" });
    await store.getState().checkNow();
    expect(store.getState().phase).toMatchObject({kind:"available",update:latest});
    expect(commands()).toEqual(["preview_update_install"]);
    expect(save).not.toHaveBeenCalled();
  });
  it.each([
    {restart_reserved:true}, {locked:true}, {locked:undefined}, {update_install_state:"still_unknown"},
    {update_install_state:"queued"}, {update_receipt_id:"pending"}, {update_install_state:"conflict"},
    {update_install_state:"install_permitted"}, {active_objective_leases:1}, {target_version:"1.219.4"},
  ])("新清单返回时原生状态已变化 %j，不能重新提交", async status => {
    ipc.mockResolvedValue({...oldStatus,...status});
    await store.getState().retryInstall();
    expect(commands()).toEqual(["preview_update_install"]);
    expect(store.getState().phase).toMatchObject({update:old});
    expect(save).not.toHaveBeenCalled();
  });
  it("新版本的工作区未能保存时停在安装之前", async () => {
    save.mockRejectedValue(new Error("attachment pending"));
    await store.getState().retryInstall();
    expect(commands()).not.toContain("reserve_update_install");
    expect(store.getState().preparationError).toContain("工作尚未保存");
  });
  it("等待清单期间取消，迟到的新目标不能覆盖取消决定", async () => {
    store.setState({ committed:false });
    let finish!: (value:Update) => void;
    check.mockReturnValueOnce(new Promise<Update>(resolve => { finish=resolve; }));
    const pending = store.getState().retryInstall();
    await store.getState().cancelInstall();
    finish(latest);
    await pending;
    expect(commands()).toEqual(["cancel_update_download"]);
    expect(store.getState().phase).toMatchObject({kind:"available", update:old});
  });
  it.each([{version:"1.219.3"}, {version:"1.219.2"}, {version:"1.220.0-rc.1"}, {rawJson:{build_git_sha:"invalid"}}])(
    "清单 %j 不能替换原目标", async change => {
      check.mockResolvedValue({...latest,...change});
      await store.getState().checkNow();
      expect(commands()).toEqual([]);
      expect(store.getState().phase).toMatchObject({update:old});
    });
  it("定时检查清单超时时保留安全轮询，不申请安装", async () => {
    check.mockRejectedValue(new Error("timeout"));
    await store.getState().checkNow();
    expect(check).toHaveBeenCalledWith({timeout:10_000});
    expect(commands()).toEqual([]);
    expect(store.getState().phase).toMatchObject({update:old});
    expect(store.getState().safeRetryHandle).not.toBeNull();
  });
  it("清单暂不可用时保留原有同版本重试能力", async () => {
    check.mockRejectedValue(new Error("offline"));
    await store.getState().retryInstall();
    expect(commands()).toEqual(["retry_update_install","reserve_update_install"]);
    expect(store.getState().phase).toMatchObject({update:old});
  });
  it("收到不确定回执后仅核对，不为任何目标重试安装", async () => {
    ipc.mockResolvedValue({...oldStatus, update_install_state:"still_unknown", safe_to_restart:false});
    await store.getState().retryInstall();
    await store.getState().retryInstall();
    await vi.advanceTimersByTimeAsync(5100);
    expect(commands()).toEqual(["preview_update_install","observe_update_install"]);
  });
  it("已确认中断工作的授权不跟随新目标", async () => {
    store.setState({forceRequested:true});
    await store.getState().checkNow();
    expect(check).not.toHaveBeenCalled();
    expect(commands()).toEqual([]);
    expect(store.getState().phase).toMatchObject({update:old});
  });
});
