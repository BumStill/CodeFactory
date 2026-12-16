// SPDX-License-Identifier: Apache-2.0
// A turn the system still owns must stay stoppable from the composer. When
// streaming ended but recovery kept the Objective alive, the composer fell back
// to "发送" and the only visible affordance started ANOTHER turn — so the
// 2026-08-13 sessions could not be ended at all, and resumed on every restart.
import { beforeEach, describe, expect, it, vi } from "vitest";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";

type TurnActivity = { objectiveStatus?: string; terminalReason?: string | null; rootTurnId?: string };
type RuntimeMessage = {
  id: string;
  role: string;
  content: string;
  createdAt: number;
  rootTurnId?: string;
  loginSaveReply?: boolean;
  turnSettledAt?: number;
  turnActivity?: TurnActivity;
};

const runtime: {
  messages: RuntimeMessage[];
  streaming: boolean;
  queue: unknown[];
  pendingPermission: null;
  inputTokenTotal: number;
  outputTokenTotal: number;
  contextUsage: null;
  compressionToast: null;
} = {
  messages: [],
  streaming: false,
  queue: [],
  pendingPermission: null,
  inputTokenTotal: 0,
  outputTokenTotal: 0,
  contextUsage: null,
  compressionToast: null,
};

const activeSession = {
  id: "session-1",
  title: "会话",
  cwd: "/repo",
  kind: "project",
  modelId: "model",
  permissionMode: "trusted",
};
const chatState = {
  sessions: [activeSession],
  activeSession,
  draftSession: null,
  activeModel: "model",
  selectSession: vi.fn(),
  sendOrQueue: vi.fn(),
  cancelStream: vi.fn(),
  removeFromQueue: vi.fn(),
  respondPermission: vi.fn(),
  exitAnonymous: vi.fn(),
  renameSession: vi.fn(),
  beginDraft: vi.fn(),
  setDraftProject: vi.fn(),
  setDraftAnonymous: vi.fn(),
  deleteSession: vi.fn(),
  loadSessions: vi.fn(),
};
const invokeMock = vi.hoisted(() => vi.fn<(command: string, args?: unknown) => Promise<unknown>>());
const running = { status: "running", detail: "正在连接模型", started_at: 1 } as const;
const ended = { status: "ended", reason: "会话已结束" } as const;
function backend(view: import("../../lib/turnView").TurnView = ended) {
  invokeMock.mockImplementation(async (command) => command === "turn_view" ? view : false);
}

vi.mock("../../stores/chat", () => ({
  useChatStore: Object.assign(
    <T,>(selector?: (s: typeof chatState) => T): T | typeof chatState => (selector ? selector(chatState) : chatState),
    { getState: () => chatState, setState: vi.fn() },
  ),
  activeRuntime: () => runtime,
}));
vi.mock("../../stores/tasks", () => ({
  useTasksStore: (selector?: (s: {
    tasks: Record<string, unknown[]>;
    running: Record<string, boolean>;
    executionLog: Record<string, unknown[]>;
    loading: Record<string, boolean>;
    error: Record<string, string | null>;
    loadTasks: () => Promise<void>;
    subscribe: () => Promise<() => void>;
  }) => unknown) => {
    // Deliberately NOT running: a chat turn held by system recovery is exactly
    // the case the task-level running flag does not cover.
    const state = {
      tasks: {},
      running: {},
      executionLog: {},
      loading: {},
      error: {},
      loadTasks: vi.fn(async () => {}),
      subscribe: vi.fn(async () => () => {}),
    };
    return selector ? selector(state) : state;
  },
}));
vi.mock("../../stores/settings", () => ({
  useSettingsStore: () => ({ settings: { theme: "dark", permissions: { full_access: false } }, setTheme: vi.fn() }),
}));
vi.mock("../../stores/learning", () => ({
  useLearningStore: (selector: (s: { events: Record<string, unknown[]>; load: () => Promise<void>; subscribe: () => Promise<() => void> }) => unknown) =>
    selector({ events: {}, load: vi.fn(), subscribe: vi.fn(async () => () => {}) }),
}));
vi.mock("../../stores/skills", () => ({ useSkillsStore: () => ({ skills: [], loadSkills: vi.fn() }) }));
vi.mock("../../components/ModelPicker", () => ({ ModelPicker: () => <button aria-label="选择模型">模型：model</button> }));
vi.mock("../../components/ReasoningEffortPicker", () => ({ ReasoningEffortPicker: () => null }));
vi.mock("../../components/GitStatusBar", () => ({ GitStatusBar: () => null }));
vi.mock("../../components/CheckpointsPanel", () => ({ CheckpointsPanel: () => null }));
vi.mock("../../components/ExecutionStream", () => ({ ExecutionStream: () => null }));
vi.mock("../../components/MessageList", () => ({
  MessageList: ({
    turnView,
  }: {
    turnView?: { status: string } | null;
  }) => (
    <div>
      <div data-testid="body-turn-state">{turnView && turnView.status !== "ended" ? "正文运行中" : "正文空闲"}</div>
      <div data-testid="body-turn-execution">
        {turnView?.status === "running" ? "正文执行中" : "正文未执行"}
      </div>
    </div>
  ),
}));
vi.mock("../../components/MessageInput", () => ({
  // Surface the prop that decides whether the composer offers stop or send.
  MessageInput: ({ streaming, onCancel, loginSaveReply }: { streaming: boolean; onCancel: () => void; loginSaveReply?: boolean }) => (
    <button data-testid="composer-mode" data-save-reply={!!loginSaveReply} onClick={onCancel}>
      {streaming ? "停止后续生成" : "发送"}
    </button>
  ),
}));
vi.mock("../../components/ContextUsageBar", () => ({ ContextUsageBar: () => null }));
vi.mock("../../components/PermissionDialog", () => ({ PermissionDialog: () => null }));
vi.mock("../../components/WorkspaceDeliveryStatus", () => ({ WorkspaceDeliveryStatus: () => null }));
vi.mock("../../lib/tauri", async (orig) => ({
  ...((await orig()) as object),
  invoke: invokeMock,
}));
vi.mock("@tauri-apps/plugin-dialog", () => ({ open: vi.fn() }));

import { WorkspacePage } from "./WorkspacePage";

function renderWorkspace() {
  return render(
    <WorkspacePage sessionId="session-1" onNewConversation={() => {}} onOpenSettings={() => {}} onOpenSession={() => {}} />,
  );
}

function assistantMessage(objectiveStatus?: string): RuntimeMessage {
  return {
    id: "assistant-1",
    role: "assistant",
    content: "分析中",
    createdAt: 1,
    ...(objectiveStatus ? { turnActivity: { objectiveStatus } } : {}),
  };
}

describe("authoritative turns stay stoppable", () => {
  beforeEach(() => backend());
  it.each([
    [undefined, undefined, false], ["", "", false], ["old", undefined, false],
    [undefined, "next", false], ["old", "next", false], ["same", "same", true],
  ] as const)("scopes save replies to a known turn: %s → %s", (saved, current, expected) => {
    runtime.streaming = false;
    runtime.messages = [
      { ...assistantMessage(), id: "save", loginSaveReply: true, rootTurnId: saved },
      { ...assistantMessage(), rootTurnId: current, turnSettledAt: 2 },
    ];
    renderWorkspace();
    expect(screen.getByTestId("composer-mode")).toHaveAttribute("data-save-reply", String(expected));
  });

  it("M8 hides Stop for a parked merged delivery", () => {
    runtime.streaming = true;
    runtime.messages = [{ ...assistantMessage("waiting_system"), turnActivity: { objectiveStatus: "waiting_system", terminalReason: "delivery_awaiting_acceptance" } }];
    renderWorkspace();
    expect(screen.getByTestId("composer-mode")).toHaveTextContent("发送");
  });

  it("offers stop for a bounded CI wait even though streaming ended", async () => {
    backend({ status: "waiting", on: "等 CI：PR #12", actor: "system", until: Date.now() + 60000, started_at: Date.now() });
    runtime.streaming = false;
    runtime.messages = [assistantMessage("waiting_system")];

    renderWorkspace();

    await waitFor(() => expect(screen.getByTestId("composer-mode")).toHaveTextContent("停止后续生成"));
  });

  it("keeps offering stop for a live executor between model rounds", async () => {
    backend(running);
    runtime.streaming = false;
    runtime.messages = [assistantMessage("active")];

    renderWorkspace();

    await waitFor(() => expect(screen.getByTestId("composer-mode")).toHaveTextContent("停止后续生成"));
  });

  it("returns to send once the objective reaches a terminal state", () => {
    runtime.streaming = false;
    for (const terminal of ["completed", "cancelled", "legacy_orphan"]) {
      runtime.messages = [assistantMessage(terminal)];
      const view = renderWorkspace();
      expect(screen.getByTestId("composer-mode")).toHaveTextContent("发送");
      view.unmount();
    }
  });

  it("returns to send when recovery hands back even if a stale stream flag remains true", () => {
    runtime.streaming = true;
    runtime.messages = [assistantMessage("waiting_core_input")];

    renderWorkspace();

    expect(screen.getByTestId("composer-mode")).toHaveTextContent("发送");
  });

  it("returns to send for a turn that never carried objective activity", () => {
    runtime.streaming = false;
    runtime.messages = [assistantMessage(undefined)];

    renderWorkspace();

    expect(screen.getByTestId("composer-mode")).toHaveTextContent("发送");
  });

  it("uses the backend session summary when the live objective is outside the loaded page", async () => {
    runtime.streaming = false;
    runtime.messages = [assistantMessage(undefined)];
    backend(running);

    renderWorkspace();

    await waitFor(() =>
      expect(screen.getByTestId("composer-mode")).toHaveTextContent("停止后续生成"),
    );
    expect(screen.getByTestId("body-turn-state")).toHaveTextContent("正文运行中");
    expect(screen.getByTestId("body-turn-execution")).toHaveTextContent("正文执行中");
  });

  it("does not revive a turn with a durable completed receipt after restart", async () => {
    runtime.streaming = false;
    runtime.messages = [{
      ...assistantMessage(undefined),
      turnSettledAt: 10,
    }];
    backend(ended);

    renderWorkspace();

    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("turn_view", {
      sessionId: "session-1",
    }));
    expect(screen.getByTestId("composer-mode")).toHaveTextContent("发送");
    expect(screen.getByTestId("body-turn-state")).toHaveTextContent("正文空闲");
    expect(screen.getByTestId("body-turn-execution")).toHaveTextContent("正文未执行");
  });

  it("uses root-turn settlement across a steer instead of keeping Stop alive", () => {
    runtime.streaming = true;
    runtime.messages = [
      { id: "root-1", role: "user", content: "完成任务", createdAt: 1 },
      {
        id: "assistant-before-steer",
        role: "assistant",
        content: "等待恢复",
        createdAt: 2,
        rootTurnId: "root-1",
        turnActivity: { rootTurnId: "root-1", objectiveStatus: "waiting_system", terminalReason: null },
      },
      { id: "steer-1", role: "user", content: "继续收尾", createdAt: 3 },
      {
        id: "assistant-after-steer",
        role: "assistant",
        content: "系统已登记故障",
        createdAt: 4,
        rootTurnId: "root-1",
        turnSettledAt: 5,
        turnActivity: {
          rootTurnId: "root-1",
          objectiveStatus: "waiting_system",
          terminalReason: "technical_recovery_exhausted",
        },
      },
    ];

    renderWorkspace();

    expect(screen.getByTestId("composer-mode")).toHaveTextContent("发送");
    expect(screen.getByTestId("body-turn-state")).toHaveTextContent("正文空闲");
  });

  it("keeps a genuinely active next root independent from an older incident", async () => {
    backend(running);
    runtime.streaming = false;
    runtime.messages = [
      {
        id: "old-answer",
        role: "assistant",
        content: "旧任务已停止",
        createdAt: 1,
        rootTurnId: "root-1",
        turnSettledAt: 2,
        turnActivity: {
          rootTurnId: "root-1",
          objectiveStatus: "waiting_system",
          terminalReason: "technical_recovery_exhausted",
        },
      },
      { id: "root-2", role: "user", content: "新任务", createdAt: 3 },
      {
        id: "new-answer",
        role: "assistant",
        content: "正在执行",
        createdAt: 4,
        rootTurnId: "root-2",
        turnActivity: { rootTurnId: "root-2", objectiveStatus: "active", terminalReason: null },
      },
    ];

    renderWorkspace();

    await waitFor(() => expect(screen.getByTestId("composer-mode")).toHaveTextContent("停止后续生成"));
    expect(screen.getByTestId("body-turn-state")).toHaveTextContent("正文运行中");
  });

  it("targets the rendered session explicitly when stop is clicked", async () => {
    const user = userEvent.setup();
    runtime.streaming = false;
    runtime.messages = [assistantMessage("waiting_system")];
    backend(running);
    chatState.cancelStream.mockResolvedValueOnce(true);

    renderWorkspace();
    await user.click(screen.getByTestId("composer-mode"));

    expect(chatState.cancelStream).toHaveBeenCalledWith("session-1");
  });
});
