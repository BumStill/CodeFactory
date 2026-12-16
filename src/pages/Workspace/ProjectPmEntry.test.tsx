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
    invoke.mockResolvedValue(ready.pm);
    const ui = render(view("a"));
    expect(invoke).not.toHaveBeenCalled();
    await act(async () => { fireEvent.click(entry()); fireEvent.click(entry()); });
    expect(invoke.mock.calls).toEqual([["pm_ensure", { project: cwd, model: "chosen", permissionMode: "standard", concurrencyLimit: 2 }]]);
    context.activeSession = { id: "b", cwd: "/code/B", kind: "project", model_id: "other", permission_mode: "safe" };
    ui.rerender(view("b"));
    await act(async () => { fireEvent.click(entry()); });
    expect(invoke).toHaveBeenLastCalledWith("pm_ensure", expect.objectContaining({ permissionMode: "safe" }));
    expect(open.mock.calls).toEqual([["local-router"], ["local-router"]]);
  });

  it("uses the selected project draft without its text or the previous model", async () => {
    context.draftSession = { id: "d", cwd: "/code/A", modelId: "chosen", anonymous: false, text: "private" };
    invoke.mockResolvedValueOnce(ready.pm);
    render(view("d"));
    await act(async () => { fireEvent.click(entry()); });
    expect(invoke.mock.calls).toEqual([["pm_ensure", { project: "/code/A", model: "chosen", permissionMode: "standard", concurrencyLimit: 2 }]]);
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
