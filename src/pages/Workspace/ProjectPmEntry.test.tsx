// SPDX-License-Identifier: Apache-2.0
import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { ProjectPmEntry } from "./ProjectPmEntry";

const context = vi.hoisted(() => ({ activeSession: null as Record<string, unknown> | null,
  draftSession: null as Record<string, unknown> | null, sessions: [] as Record<string, unknown>[] }));
vi.mock("../../stores/chat", () => ({ useChatStore: { getState: () => context } }));
const invoke = vi.hoisted(() => vi.fn());
vi.mock("../../lib/tauri", () => ({ invoke }));
const open = vi.fn();
const entry = () => screen.getByRole("button", { name: "项目数字人" });
const ready = { pm: { sessionId: "local-router", runtimeAvailable: true } };
const view = (sessionId: string) => <ProjectPmEntry sessionId={sessionId} onOpen={open} />;

beforeEach(() => {
  context.activeSession = context.draftSession = null;
  const data = new Map<string,string>();
  vi.stubGlobal('localStorage', {getItem:(k:string)=>data.get(k)??null,setItem:vi.fn((k:string,v:string)=>data.set(k,v))});
  context.sessions = [];
  invoke.mockReset().mockResolvedValue(ready);
  open.mockReset().mockResolvedValue(undefined);
});

describe("machine-local digital human", () => {
  it("keeps one entry and opens the same history without sending project, draft or model", async () => {
    const ui = render(view("a"));
    const original = entry();
    expect(invoke).not.toHaveBeenCalled();
    for (const id of ["a", "b", "anonymous", "quick", "draft"]) {
      ui.rerender(view(id));
      expect(entry()).toBe(original);
      await act(async () => { fireEvent.click(original); });
    }
    expect(invoke.mock.calls).toEqual(Array(5).fill(["pm_status"]));
    expect(open.mock.calls).toEqual(Array(5).fill(["local-router"]));
    expect(screen.queryByRole("textbox")).toBeNull();
  });

  it.each([null, {}, { pm: { runtimeAvailable: false, sessionId: "x" } },
    { pm: { runtimeAvailable: true, sessionId: " " } }, { pm: { runtimeAvailable: true, sessionId: 4 } }])(
    "explains unavailable state in place and allows retry: %j", async (snapshot) => {
      invoke.mockResolvedValueOnce(snapshot);
      render(view("draft"));
      const button = entry();
      fireEvent.click(button);
      expect(await screen.findByRole("alert")).toHaveTextContent(/未就绪|不可用/);
      expect(open).not.toHaveBeenCalled();
      expect(entry()).toBe(button);
      fireEvent.keyDown(button, { key: "Escape" });
      expect(screen.queryByRole("alert")).toBeNull();
      fireEvent.click(button);
      await waitFor(() => expect(open).toHaveBeenCalledWith("local-router"));
    });

  it("never exposes raw project paths or creates a fallback on lookup/open failure", async () => {
    invoke.mockRejectedValueOnce(new Error("/private/project"));
    open.mockRejectedValueOnce(new Error("C:\\private\\data"));
    render(view("a"));
    for (let i = 0; i < 2; i++) {
      await act(async () => { fireEvent.click(entry()); });
      expect(screen.getByRole("alert")).not.toHaveTextContent("private");
    }
    expect(invoke.mock.calls).toEqual([["pm_status"], ["pm_status"]]);
    expect(open).toHaveBeenCalledTimes(1);
  });

  it.each(["/code/A", "C:\\code\\A", "\\\\server\\share\\A"])("uses only the selected project/model on first use: %s", async (cwd) => {
    context.activeSession = { id: "a", cwd, kind: "project", model_id: "chosen", permission_mode: "trusted" };
    invoke.mockRejectedValueOnce('Router has not been initialized').mockResolvedValueOnce(ready.pm);
    const ui = render(view("a"));
    expect(invoke).not.toHaveBeenCalled();
    await act(async () => { fireEvent.click(entry()); fireEvent.click(entry()); });
    await act(async()=> { fireEvent.click(screen.getByText('稍后设置')); });
    expect(invoke.mock.calls).toEqual([['pm_status'], ["pm_ensure", { project: cwd, model: "chosen", permissionMode: "standard", concurrencyLimit: 2 }]]);
    context.activeSession = { id: "b", cwd: "/code/B", kind: "project", model_id: "other", permission_mode: "safe" };
    ui.rerender(view("b"));
    await act(async () => { fireEvent.click(entry()); });
    expect(invoke).toHaveBeenLastCalledWith('pm_status');
    expect(invoke).toHaveBeenCalledTimes(3);
    expect(open.mock.calls).toEqual([["local-router"], ["local-router"]]);
  });

  it.each(['safe','standard'])('uses the selected project draft without its text or the previous model: %s', async (permissionMode) => {
    context.draftSession = { permissionMode, id: "d", cwd: "/code/A", modelId: "chosen", anonymous: false, text: "private" };
    invoke.mockRejectedValueOnce('Router has not been initialized').mockResolvedValueOnce(ready.pm);
    render(view("d"));
    await act(async () => { fireEvent.click(entry()); });
    await act(async()=> { fireEvent.click(screen.getByText('稍后设置')); });
    expect(invoke.mock.calls).toEqual([['pm_status'], ["pm_ensure", { project: "/code/A", model: "chosen", permissionMode, concurrencyLimit: 2 }]]);
  });

  it.each([{ kind: "anonymous" }, { kind: "quick" }, { kind: "pm_worker" }, { id: "unrelated" }, { cwd: " " }, { model_id: "" }])(
    "never initializes from invalid active context %j", async (override) => {
      context.activeSession = { id: "a", cwd: "/code/A", model_id: "chosen", kind: "project", ...override };
      context.sessions = [{ id: "a", cwd: "/other", kind: "project", model_id: "other" }];
      invoke.mockRejectedValue(new Error("Router has not been initialized"));
      render(view("a"));
      await act(async () => { fireEvent.click(entry()); });
      expect(invoke.mock.calls).toEqual([["pm_status"]]);
      expect(open).not.toHaveBeenCalled();
      expect(screen.getByRole("alert")).toHaveTextContent(/项目.*模型/);
    });

  it.each(['dark','light'])('first use, retry, keyboard edit and restart: %s', async theme => {
    document.documentElement.dataset.theme = theme;
    context.activeSession = {id:'a',cwd:'/code/A',model_id:'chosen'};
    invoke.mockRejectedValueOnce(new Error('Router has not been initialized')).mockResolvedValueOnce(ready.pm);
    const ui=render(view('a'));
    await act(async()=>fireEvent.click(entry()));
    const name=screen.getByLabelText('数字人的名字');
    expect(name).toHaveValue('小贝');
    expect(screen.getByRole('dialog').className).toContain('max-w');
    fireEvent.click(screen.getByLabelText('选用珍珠'));
    fireEvent.change(screen.getByLabelText('怎么称呼你'),{target:{value:'老师'}});
    const fail=vi.mocked(localStorage.setItem).mockImplementationOnce(()=>{throw Error('quota')});
    await act(async()=>fireEvent.click(screen.getByText('保存并开始对话')));
    expect(fail).toHaveBeenCalledOnce();
    expect(screen.getByRole('alert')).toBeTruthy();
    expect(open).not.toHaveBeenCalled();
    await act(async()=>fireEvent.click(screen.getByText('保存并开始对话')));
    expect(open).toHaveBeenCalledWith('local-router');
    const gear=screen.getByLabelText('编辑数字人');
    gear.focus(); fireEvent.click(gear);
    expect(screen.getByLabelText('怎么称呼你')).toHaveValue('老师');
    fireEvent.keyDown(screen.getByLabelText('数字人的名字'),{key:'Escape'});
    expect(gear).toHaveFocus();
    fireEvent.click(gear);
    fireEvent.change(screen.getByLabelText('数字人的名字'),{target:{value:'新名字'}});
    fireEvent.click(screen.getByText('保存'));
    ui.unmount(); context.activeSession=null; render(view('b'));
    await act(async()=>fireEvent.click(screen.getByText('新名字')));
    expect(open.mock.calls).toEqual([['local-router'],['local-router']]);
    expect(invoke.mock.calls.filter(([cmd])=>cmd==='pm_ensure')).toHaveLength(1);
  });

  it('preserves a legacy title across projects without ensuring', async()=>{
    context.sessions=[{kind:'project_pm',id:'local-router',title:'旧名字'}];
    context.activeSession={id:'b',cwd:'/B',model_id:'other'};
    render(view('b'));
    await act(async()=>fireEvent.click(screen.getByText('旧名字')));
    expect(invoke.mock.calls).toEqual([['pm_status']]);
    expect(open).toHaveBeenCalledWith('local-router');
  });

  it('skips and keeps the original session on restart', async()=>{
    context.activeSession={id:'a',cwd:'/A',model_id:'m'};
    invoke.mockRejectedValueOnce(Error('Router has not been initialized')).mockResolvedValueOnce(ready.pm);
    const ui=render(view('a'));
    await act(async()=>fireEvent.click(entry()));
    await act(async()=>fireEvent.click(screen.getByText('稍后设置')));
    ui.unmount(); render(view('a'));
    await act(async()=>fireEvent.click(entry()));
    expect(open.mock.calls).toEqual([['local-router'],['local-router']]);
  });

  it('tracks actual selection, not matching titles or click intent', async () => {
    context.activeSession = {id:'a', kind:'project', title:'项目数字人'};
    const ui = render(view('a'));
    await act(async()=> { fireEvent.click(entry()); });
    expect(entry()).not.toHaveAttribute('aria-current','true');
    context.activeSession = {id:'local-router',kind:'project_pm',title:'改过名'};
    ui.rerender(view('local-router'));
    const renamed = screen.getByRole('button', {name:'改过名'});
    expect(renamed).toHaveAttribute('aria-current','true');
    expect(renamed.parentElement).toHaveClass('h-10','rounded-[10px]','border','bg-[#e2edff]');
    expect(renamed.querySelector('svg')).toHaveAttribute('width','22');
    expect(renamed.querySelector('svg')).toHaveAttribute('height','22');
    const editIcon = screen.getByRole('button', { name: '编辑数字人' }).querySelector('svg');
    expect(editIcon).toHaveAttribute('width', '16');
    expect(editIcon).toHaveAttribute('height', '16');
    context.activeSession = {id:'a',kind:'project',title:'项目数字人'};
    ui.rerender(view('a'));
    expect(entry()).not.toHaveAttribute('aria-current','true');
    expect(entry().querySelector('svg')).toHaveAttribute('width','22');
    expect(entry().parentElement).toHaveClass('border-transparent', 'hover:bg-[color:var(--panel)]');
  });

  it('keeps first setup after creation failure and retries without leaking the raw message', async()=>{
    context.activeSession={id:'a',cwd:'/A',model_id:'m'};
    invoke.mockRejectedValueOnce('Router has not been initialized').mockRejectedValueOnce('/private/error').mockResolvedValueOnce(ready.pm);
    render(view('a'));
    await act(async()=>{fireEvent.click(entry());});
    const save=screen.getByText('保存并开始对话');
    await act(async()=>{fireEvent.click(save);});
    expect(screen.getByRole('alert')).not.toHaveTextContent('private');
    expect(open).not.toHaveBeenCalled();
    expect(localStorage.setItem).not.toHaveBeenCalled();
    await act(async()=>{fireEvent.click(save);});
    expect(open).toHaveBeenCalledWith('local-router');
  });

  it.each(['Router has not been initialized','Router has not been initialized: /private/x'])('does not onboard a known legacy user on raw status failure: %s', async err=>{
    context.activeSession={id:'a',cwd:'/A',model_id:'m'};
    context.sessions=[{id:'local-router',kind:'project_pm',title:'项目数字人'}];
    invoke.mockRejectedValueOnce(err);
    render(view('a'));
    await act(async()=>{fireEvent.click(entry());});
    expect(screen.queryByRole('dialog')).toBeNull();
    expect(screen.getByRole('alert')).not.toHaveTextContent('private');
    await act(async()=>{fireEvent.click(entry());});
    expect(open).toHaveBeenCalledWith('local-router');
    expect(invoke.mock.calls).toEqual([['pm_status'],['pm_status']]);
  });

  it("coalesces clicks and discards a late lookup after project change", async () => {
    let resolve!: (value: typeof ready) => void;
    invoke.mockReturnValueOnce(new Promise((done) => { resolve = done; }));
    const ui = render(view("a"));
    fireEvent.click(entry()); fireEvent.click(entry());
    expect(invoke).toHaveBeenCalledTimes(1);
    ui.rerender(view("b"));
    await act(async () => { resolve(ready); });
    expect(open).not.toHaveBeenCalled();
    await act(async () => { fireEvent.click(entry()); });
    expect(open).toHaveBeenCalledOnce();
  });
});
