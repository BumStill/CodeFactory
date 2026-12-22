// SPDX-License-Identifier: Apache-2.0
//
// Ownership contract for the compact composer controls. Model, reasoning,
// permission and context all describe the next turn, so they belong to the
// composer and must never be duplicated in the workspace header.

import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, within } from "@testing-library/react";

const mocks = vi.hoisted(() => ({
  invoke: vi.fn().mockResolvedValue(undefined),
  loadTasks: vi.fn().mockResolvedValue(undefined),
  subscribe: vi.fn().mockResolvedValue(() => {}),
}));

vi.mock("../../lib/tauri", async (original) => {
  const real = (await original()) as Record<string, unknown>;
  return { ...real, invoke: mocks.invoke };
});
vi.mock("@tauri-apps/plugin-dialog", () => ({ open: vi.fn() }));

const fakeChatState = {
  sessions: [] as unknown[],
  activeSession: { id: "s1", kind: "project", cwd: "/Users/x/proj", title: "proj" },
  activeDraft: null,
  messages: [] as unknown[],
  streaming: false,
  queue: [] as unknown[],
  activeModel: "anthropic/claude-opus-4-7",
  selectSession: vi.fn(),
  sendMessage: vi.fn(),
  sendOrQueue: vi.fn(),
  removeFromQueue: vi.fn(),
  cancelStream: vi.fn(),
  pendingPermission: null,
  respondPermission: vi.fn(),
  updateActiveSessionModel: vi.fn(),
  createSession: vi.fn(),
  loadSessions: vi.fn(),
  inputTokenTotal: 0,
  outputTokenTotal: 0,
};
const fakeChatRuntime = {
  messages: fakeChatState.messages,
  streaming: fakeChatState.streaming,
  queue: fakeChatState.queue,
  inputTokenTotal: 0,
  outputTokenTotal: 0,
  pendingPermission: null,
  contextUsage: null,
  compressionToast: null,
};
vi.mock("../../stores/chat", () => ({
  useChatStore: Object.assign(
    <T,>(selector?: (state: typeof fakeChatState) => T): T | typeof fakeChatState =>
      selector ? selector(fakeChatState) : fakeChatState,
    { setState: vi.fn(), getState: () => fakeChatState },
  ),
  activeRuntime: () => fakeChatRuntime,
}));

vi.mock("../../components/ModelPicker", () => ({
  ModelPicker: () => (
    <div>
      <button aria-label="选择下一回合模型">模型</button>
      <span data-testid="model-panel-reasoning-owner" />
    </div>
  ),
}));
vi.mock("../../components/ReasoningEffortPicker", () => ({
  ReasoningEffortPicker: () => (
    <select aria-label="下一回合思考强度" defaultValue="medium">
      <option value="medium">思考·中</option>
    </select>
  ),
}));
vi.mock("../../components/PermissionModePicker", () => ({
  PermissionModePicker: () => (
    <select aria-label="会话权限" defaultValue="standard">
      <option value="standard">标准</option>
    </select>
  ),
}));
vi.mock("../../components/GitStatusBar", () => ({
  GitStatusBar: ({ cwd }: { cwd: string | null }) => (
    <button aria-label="Git 状态" data-cwd={cwd ?? ""}>Git</button>
  ),
}));
vi.mock("../../components/CheckpointsPanel", () => ({ CheckpointsPanel: () => null }));
vi.mock("../../components/WorkspaceDeliveryStatus", () => ({ WorkspaceDeliveryStatus: () => null }));
vi.mock("../../components/MessageList", () => ({ MessageList: () => null }));
vi.mock("../../components/MessageInput", () => ({
  MessageInput: ({ toolbar }: { toolbar?: React.ReactNode }) => (
    <div data-testid="message-input">
      <div role="toolbar" aria-label="输入工具" className="flex min-w-0 max-w-full flex-wrap overflow-x-clip">
        {toolbar}
      </div>
    </div>
  ),
}));
vi.mock("../../components/PermissionDialog", () => ({ PermissionDialog: () => null }));
vi.mock("../../components/ContextUsageBar", () => ({
  ContextUsageBar: () => <button aria-label="打开上下文与用量详情" data-testid="context-usage-ring" />,
}));
vi.mock("../../stores/settings", () => ({
  useSettingsStore: Object.assign(
    () => ({
      settings: { theme: "dark", permissions: { full_access: false } },
      setTheme: vi.fn(),
    }),
    { getState: () => ({ settings: { remote_postmortem_enabled: false } }) },
  ),
}));

vi.mock("../../stores/tasks", () => ({
  useTasksStore: Object.assign(
    <T,>(selector?: (state: Record<string, unknown>) => T): T | Record<string, unknown> =>
      selector ? selector({
        running: {},
        tasks: {},
        executionLog: {},
        loadTasks: vi.fn().mockResolvedValue(undefined),
        subscribe: vi.fn().mockResolvedValue(() => {}),
        start: vi.fn(),
        cancel: vi.fn(),
        retryFailedTasks: vi.fn(),
      }) : {
        running: {},
        tasks: {},
        executionLog: {},
        loadTasks: vi.fn().mockResolvedValue(undefined),
        subscribe: vi.fn().mockResolvedValue(() => {}),
        start: vi.fn(),
        cancel: vi.fn(),
        retryFailedTasks: vi.fn(),
      },
    { setState: vi.fn(), getState: () => ({
      running: {},
      tasks: {},
      executionLog: {},
      loadTasks: vi.fn().mockResolvedValue(undefined),
      subscribe: vi.fn().mockResolvedValue(() => {}),
      start: vi.fn(),
      cancel: vi.fn(),
      retryFailedTasks: vi.fn(),
    }) },
  ),
}));

vi.mock("../../stores/learning", () => ({
  useLearningStore: Object.assign(
    <T,>(selector?: (state: Record<string, unknown>) => T): T | Record<string, unknown> =>
      selector ? selector({ events: {}, loading: {} }) : { events: {}, loading: {} },
    { setState: vi.fn(), getState: () => ({ events: {}, loading: {} }) },
  ),
}));

describe("composer runtime control ownership", () => {
  beforeEach(() => {
    mocks.invoke.mockReset().mockImplementation((command: string) => {
      if (command === "list_browser_sessions" || command === "get_turn_timing_profile") {
        return new Promise(() => {});
      }
      return Promise.resolve(undefined);
    });
    mocks.loadTasks.mockReset().mockResolvedValue(undefined);
    mocks.subscribe.mockReset().mockResolvedValue(() => {});
  });

  it("keeps the usage ring above the card within 2px of its right edge at 1280px", async () => {
    const { WorkspacePage } = await import("./WorkspacePage");
    render(<WorkspacePage sessionId="s1" onNewConversation={() => {}} onOpenSettings={() => {}} onOpenSession={() => {}} />);
    const ring = screen.getByTestId("context-usage-ring");
    const input = screen.getByTestId("message-input");
    const row = ring.parentElement!;
    expect(row).toHaveClass("flex", "justify-end");
    expect(row.nextElementSibling).toBe(input);
    const column = input.parentElement!;
    expect(column).toHaveClass("mx-auto", "w-full");
    // jsdom has no layout: model the centered 752px input inside the 64vw reading column.
    const readingWidth = 1280 * 0.64;
    const width = column.classList.contains("max-w-[min(752px,var(--reading-column))]")
      ? Math.min(752, readingWidth) : readingWidth;
    for (const scale of [1, 1.25, 1.5]) {
      const right = (x: number) => Math.round(x * scale) / scale;
      expect(Math.abs(right(width) - right((width + Math.min(width, 752)) / 2))).toBeLessThanOrEqual(2);
    }
  });

  it("keeps one compact utility toolbar and does not mount a standalone reasoning trigger", async () => {
    const { WorkspacePage } = await import("./WorkspacePage");
    const { container } = render(
      <WorkspacePage
        sessionId="s1"
        onNewConversation={() => {}}
        onOpenSettings={() => {}}
        onOpenSession={() => {}}
      />,
    );
    const shell = container.querySelector('[data-testid="workspace-composer-shell"]');
    expect(shell).not.toBeNull();
    const composer = within(shell as HTMLElement);
    const header = within(container.querySelector('header[aria-label="会话工具栏"]') as HTMLElement);

    const toolbar = composer.getByRole("toolbar", { name: "输入工具" });
    expect(composer.getAllByRole("toolbar", { name: "输入工具" })).toHaveLength(1);
    expect(toolbar).toHaveClass("min-w-0", "max-w-full", "flex-wrap");
    expect(toolbar.className).toMatch(/overflow-(?:x-)?(?:hidden|clip)/);
    expect(within(toolbar).getByRole("button", { name: "选择下一回合模型" })).toBeInTheDocument();
    expect(composer.queryByRole("combobox", { name: "下一回合思考强度" })).not.toBeInTheDocument();
    expect(composer.getByTestId("model-panel-reasoning-owner")).toBeInTheDocument();
    expect(composer.getByRole("combobox", { name: "会话权限" })).toBeInTheDocument();
    expect(composer.getByRole("button", { name: "打开上下文与用量详情" })).toBeInTheDocument();

    expect(header.queryByRole("button", { name: "选择下一回合模型" })).not.toBeInTheDocument();
    expect(header.queryByRole("combobox", { name: "下一回合思考强度" })).not.toBeInTheDocument();
    expect(header.queryByRole("combobox", { name: "会话权限" })).not.toBeInTheDocument();
    expect(screen.getAllByRole("button", { name: "选择下一回合模型" })).toHaveLength(1);
    expect(screen.queryByRole("combobox", { name: "下一回合思考强度" })).not.toBeInTheDocument();
    expect(screen.getAllByRole("combobox", { name: "会话权限" })).toHaveLength(1);
  });

  it("shows and uses the Objective managed worktree instead of the source checkout", async () => {
    mocks.invoke.mockImplementation((command: string) => {
      if (command === "get_session_execution_workspace") {
        return Promise.resolve({
          objective_id: "objective-1",
          worktree_path: "/Users/x/managed/objective-1",
          branch_name: "codefactory/objective-abc",
          base_ref: "origin/main",
          base_sha: "abc123",
          state: "active",
          failure_code: null,
          failure_detail: null,
        });
      }
      if (command === "list_browser_sessions" || command === "get_turn_timing_profile") {
        return new Promise(() => {});
      }
      return Promise.resolve(undefined);
    });
    const { WorkspacePage } = await import("./WorkspacePage");

    render(
      <WorkspacePage
        sessionId="s1"
        onNewConversation={() => {}}
        onOpenSettings={() => {}}
        onOpenSession={() => {}}
      />,
    );

    const menu = screen.getByRole("button", { name: "更多会话操作" });
    fireEvent.click(menu);
    fireEvent.click(screen.getByRole("button", { name: "工作区信息" }));
    expect(await screen.findByTestId("execution-workspace-badge")).toHaveTextContent(
      "受管 worktree",
    );
    expect(screen.getByRole("button", { name: "Git 状态" })).toHaveAttribute(
      "data-cwd",
      "/Users/x/managed/objective-1",
    );
    expect(screen.getByText("codefactory/objective-abc")).toBeVisible();
    expect(screen.getByText("/Users/x/managed/objective-1")).toBeVisible();
  });
});
