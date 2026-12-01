// SPDX-License-Identifier: Apache-2.0
import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import type { Session } from "../../lib/tauri";
import type { DraftSession } from "../../stores/chat";
const state = vi.hoisted(() => ({ sessions: [] as Session[], activeSession: null as Session | null,
  draftSession: null as DraftSession | null, sendMessage: vi.fn(), createSession: vi.fn() }));
vi.mock("../../stores/chat", () => ({ useChatStore: (selector: (s: typeof state) => unknown) => selector(state) }));
import { ProjectPmEntry, type ProjectPmRuntimeCapabilities } from "./ProjectPmEntry";
const availableRuntime: ProjectPmRuntimeCapabilities = { canChat: true, canScheduleWork: true };
const project = (id: string, cwd: string, kind: Session["kind"] = "project"): Session => ({ id, cwd, kind, title: "fixture", model_id: "none", created_at: 1, updated_at: 1, total_input_tokens: 0, total_output_tokens: 0 });
const draft = (id: string, cwd: string | null, anonymous = false): DraftSession => ({ id, cwd, anonymous, modelId: "none", text: "" });
const renderAvailable = (sessionId: string) => render(<ProjectPmEntry sessionId={sessionId} runtimeCapabilities={availableRuntime} />);
const rerenderAvailable = (view: ReturnType<typeof render>, sessionId: string) => view.rerender(<ProjectPmEntry sessionId={sessionId} runtimeCapabilities={availableRuntime} />);
const open = () => fireEvent.click(screen.getByRole("button", { name: "打开当前项目 PM Bot" }));
beforeEach(() => { state.sessions = []; state.activeSession = null; state.draftSession = null; vi.clearAllMocks(); });
describe("Workspace-owned ProjectPmEntry", () => {
  it("hides the entry until the runtime can both chat and schedule work", () => {
    state.sessions = [project("a", "/project/A")];
    const view = render(<ProjectPmEntry sessionId="a" />);
    expect(screen.queryByRole("button", { name: "打开当前项目 PM Bot" })).not.toBeInTheDocument();
    view.rerender(<ProjectPmEntry sessionId="a" runtimeCapabilities={{ canChat: true, canScheduleWork: false }} />);
    expect(screen.queryByRole("button", { name: "打开当前项目 PM Bot" })).not.toBeInTheDocument();
    rerenderAvailable(view, "a");
    expect(screen.getByRole("button", { name: "打开当前项目 PM Bot" })).toBeInTheDocument();
  });
  it("shows the current project conversation without creating work just by opening", () => {
    state.sessions = [project("a", "/project/A")];
    renderAvailable("a"); open();
    expect(screen.getByRole("region", { name: "当前项目 PM Bot" })).toHaveTextContent("/project/A");
    expect(screen.getByRole("textbox", { name: "与项目 PM 对话" })).toBeInTheDocument();
    expect(state.sendMessage).not.toHaveBeenCalled(); expect(state.createSession).not.toHaveBeenCalled();
  });
  it("ignores a stale active session and unrelated draft when selecting the current session", () => {
    state.sessions = [project("a", "/project/A"), project("b", "/project/B")];
    state.activeSession = state.sessions[0]; state.draftSession = draft("other-draft", "/private-draft");
    renderAvailable("b"); open();
    expect(screen.getByText("/project/B")).toBeInTheDocument();
    expect(screen.queryByText("/project/A")).not.toBeInTheDocument(); expect(screen.queryByText("/private-draft")).not.toBeInTheDocument();
  });
  it("uses only the matching nonanonymous project draft", () => {
    state.sessions = [project("a", "/project/A")]; state.activeSession = state.sessions[0];
    state.draftSession = draft("draft-b", "/project/B");
    renderAvailable("draft-b"); open();
    expect(screen.getByText("/project/B")).toBeInTheDocument(); expect(screen.queryByText("/project/A")).not.toBeInTheDocument();
  });
  it.each(["anonymous", "quick"] as const)("hides %s sessions even with a cwd", (kind) => {
    state.sessions = [project("private", "/secret", kind)]; state.activeSession = project("stale", "/other");
    render(<ProjectPmEntry sessionId="private" runtimeCapabilities={availableRuntime} />);
    expect(screen.queryByRole("button", { name: "打开当前项目 PM Bot" })).not.toBeInTheDocument(); expect(screen.queryByText("/secret")).not.toBeInTheDocument();
  });
  it("hides anonymous draft, empty scope and unknown id instead of falling back", () => {
    state.activeSession = project("stale", "/private"); state.draftSession = draft("draft", "/secret", true);
    const view = renderAvailable("draft");
    expect(screen.queryByRole("button")).not.toBeInTheDocument();
    state.draftSession = draft("draft", null); rerenderAvailable(view, "draft");
    expect(screen.queryByRole("button")).not.toBeInTheDocument();
    rerenderAvailable(view, "missing"); expect(screen.queryByRole("button")).not.toBeInTheDocument();
  });
  it("does not let a stale project list expose an active anonymous session with the same id", () => {
    state.sessions = [project("a", "/secret")]; state.activeSession = project("a", "/secret", "anonymous");
    render(<ProjectPmEntry sessionId="a" runtimeCapabilities={availableRuntime} />); expect(screen.queryByRole("button")).not.toBeInTheDocument();
  });
  it("hides conflicting snapshots and unsupported kinds instead of choosing a project", () => {
    state.sessions = [project("a", "/project/A")]; state.activeSession = project("a", "/project/B");
    const view = renderAvailable("a");
    expect(screen.queryByRole("button")).not.toBeInTheDocument();
    state.activeSession = null; state.sessions = [project("a", "/project/A", "future-kind" as Session["kind"])];
    rerenderAvailable(view, "a"); expect(screen.queryByRole("button")).not.toBeInTheDocument();
  });
  it("preserves legacy project kind and accepts an exactly matching newly opened session", () => {
    state.activeSession = { ...project("a", "/project/A"), kind: undefined };
    renderAvailable("a"); open(); expect(screen.getByText("/project/A")).toBeInTheDocument();
  });
  it.each([
    "C:\\Users\\Leo\\project",
    "c:\\Users\\Leo\\project",
    "\\\\server\\share\\project",
    "\\\\?\\C:\\Users\\Leo\\project",
    "\\\\?\\UNC\\server\\share\\project",
  ])("recognizes a valid project session regardless of Windows path shape: %s", (cwd) => {
    state.sessions = [project("windows-project", cwd)];
    renderAvailable("windows-project"); open();
    expect(screen.getByText(cwd)).toBeInTheDocument();
  });
  it("treats equivalent Windows snapshot path forms as the same current project", () => {
    state.sessions = [project("windows-project", "C:\\Users\\Leo\\project")];
    state.activeSession = project("windows-project", "\\\\?\\c:\\Users\\Leo\\project");
    renderAvailable("windows-project"); open();
    expect(screen.getByText("C:\\Users\\Leo\\project")).toBeInTheDocument();
  });
  it("clears an expanded panel when scope becomes anonymous", () => {
    state.sessions = [project("a", "/project/A")];
    const view = renderAvailable("a"); open();
    state.draftSession = draft("private", "/private", true); rerenderAvailable(view, "private");
    expect(screen.queryByRole("region")).not.toBeInTheDocument(); expect(screen.queryByText("/project/A")).not.toBeInTheDocument();
    rerenderAvailable(view, "a"); expect(screen.queryByRole("region")).not.toBeInTheDocument();
  });
  it("resets expanded scope on project changes and returns focus on Escape", () => {
    state.sessions = [project("a", "/project/A"), project("b", "/project/B")];
    const view = renderAvailable("a"); open();
    expect(screen.getByRole("heading", { name: "当前项目 PM Bot" })).toHaveFocus();
    fireEvent.keyDown(screen.getByRole("region"), { key: "Escape" });
    expect(screen.getByRole("button", { name: "打开当前项目 PM Bot" })).toHaveFocus(); expect(screen.queryByRole("region")).not.toBeInTheDocument();
    open(); rerenderAvailable(view, "b");
    expect(screen.queryByRole("region")).not.toBeInTheDocument(); open(); expect(screen.getByText("/project/B")).toBeInTheDocument();
    rerenderAvailable(view, "a"); expect(screen.queryByRole("region")).not.toBeInTheDocument();
  });
});
