// SPDX-License-Identifier: Apache-2.0
//
// Regression cover for the bug this workspace layout exists to kill: picking a
// project used to drop the user into that project's PREVIOUS conversation.
//
// These run against the real chat store (only the Tauri bridge is mocked), so
// they cover the seam where it actually broke — the empty-state welcome screen
// called selectSession directly, loading history and leaving the shell's idea
// of "the open session" pointing somewhere else entirely.
import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";

const mocks = vi.hoisted(() => ({
  invoke: vi.fn(),
  openDialog: vi.fn(),
  onStream: vi.fn(),
  onSessionUpdated: vi.fn(),
}));

vi.mock("../../stores/tasks", () => ({
  useTasksStore: (selector?: (s: Record<string, unknown>) => unknown) => {
    const state = {
      tasks: {},
      running: {},
      executionLog: {},
      loadTasks: vi.fn(async () => {}),
      subscribe: vi.fn(async () => () => {}),
    };
    return selector ? selector(state) : state;
  },
}));
vi.mock("../../stores/settings", () => ({
  useSettingsStore: Object.assign((selector?: (s: Record<string, unknown>) => unknown) => {
    const state = {
      settings: { theme: "dark", permissions: { full_access: false } },
      setTheme: vi.fn(),
      save: vi.fn(),
    };
    return selector ? selector(state) : state;
  }, { getState: () => ({ settings: null }) }),
}));
vi.mock("../../stores/git", () => ({
  useGitStore: (selector?: (s: Record<string, unknown>) => unknown) => {
    const state = { status: null, load: vi.fn() };
    return selector ? selector(state) : state;
  },
}));
vi.mock("../../components/ModelPicker", () => ({ ModelPicker: () => null }));
vi.mock("../../components/ReasoningEffortPicker", () => ({ ReasoningEffortPicker: () => null }));
vi.mock("../../components/GitStatusBar", () => ({ GitStatusBar: () => null }));
vi.mock("../../components/GitChangesPanel", () => ({ GitChangesPanel: () => null }));
vi.mock("../../components/GitHistoryPanel", () => ({ GitHistoryPanel: () => null }));
vi.mock("../../components/RemoteGitPanel", () => ({ RemoteGitPanel: () => null }));
vi.mock("../../components/WorkspaceDeliveryStatus", () => ({ WorkspaceDeliveryStatus: () => null }));
vi.mock("../../components/WelcomeUsageCard", () => ({ WelcomeUsageCard: () => null }));
vi.mock("../../components/MessageInput", () => ({
  MessageInput: ({ toolbar }: { toolbar?: React.ReactNode }) => <div>输入框{toolbar}</div>,
}));
vi.mock("../../components/ContextUsageBar", () => ({ ContextUsageBar: () => null }));
vi.mock("../../components/PermissionDialog", () => ({ PermissionDialog: () => null }));
vi.mock("../../components/QueueBadge", () => ({ QueueBadge: () => null }));
vi.mock("../../lib/tauri", async (orig) => ({
  ...((await orig()) as object),
  invoke: mocks.invoke,
  onStream: mocks.onStream,
  onSessionUpdated: mocks.onSessionUpdated,
}));
vi.mock("@tauri-apps/plugin-dialog", () => ({ open: mocks.openDialog }));

import { WorkspacePage } from "./WorkspacePage";
import { freshRuntime, useChatStore, openSessionId } from "../../stores/chat";

const projectSession = {
  id: "s-old",
  title: "上一次的对话",
  cwd: "/code/ledger",
  model_id: "m",
  created_at: 1,
  updated_at: 1,
  total_input_tokens: 0,
  total_output_tokens: 0,
  kind: "project" as const,
};

const HISTORY_LINE = "这是历史消息";

/** Mirrors the app shell: the open-session id is derived from the store. */
function Shell() {
  const sessionId = useChatStore(openSessionId);
  const beginDraft = useChatStore((s) => s.beginDraft);
  const selectSession = useChatStore((s) => s.selectSession);
  if (!sessionId) return null;
  return (
    <WorkspacePage
      sessionId={sessionId}
      onNewConversation={(cwd) => beginDraft({ cwd: cwd ?? null })}
      onOpenSettings={() => {}}
      onOpenSession={(id) => void selectSession(id)}
    />
  );
}

describe("picking a project never opens its history", () => {
  /** What `list_sessions` returns — the sidebar refetches on mount, so tests
   *  that need a second conversation in the folder must seed it here. */
  let listed: (typeof projectSession)[] = [];

  beforeEach(() => {
    listed = [projectSession];
    Object.values(mocks).forEach((m) => m.mockReset());
    mocks.onStream.mockResolvedValue(() => {});
    mocks.onSessionUpdated.mockResolvedValue(() => {});
    mocks.invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "list_sessions") return Promise.resolve(listed);
      if (cmd === "get_session") {
        return args?.sessionId === projectSession.id
          ? Promise.resolve(projectSession)
          : Promise.reject(new Error(`no such session: ${String(args?.sessionId)}`));
      }
      if (cmd === "get_message_page") {
        return Promise.resolve({
          messages: [
            { id: "m1", session_id: "s-old", role: "user", content: HISTORY_LINE, created_at: 1 },
          ],
          next_before_rowid: null,
          has_more: false,
          truncated: false,
        });
      }
      if (cmd === "is_chat_running") return Promise.resolve(false);
      return Promise.resolve(null);
    });
    useChatStore.setState({
      sessions: [projectSession],
      activeSession: null,
      draftSession: null,
      runtime: {},
      activeModel: "m",
      _unlisten: {},
      _unlistenSessionUpdated: {},
      _streamingMsgId: {},
      _draftMaterialization: null,
      _selectionRequestId: 0,
    });
    useChatStore.getState().beginDraft();
  });

  it("shows a per-session permission mode selector in the conversation toolbar", () => {
    useChatStore.setState({
      activeSession: { ...projectSession, permission_mode: "standard" },
      draftSession: null,
      runtime: { [projectSession.id]: { ...useChatStore.getState().runtime[projectSession.id], messages: [], streaming: false, queue: [], pendingPermission: null } as never },
    });

    render(
      <WorkspacePage
        sessionId="s-old"
        onNewConversation={() => {}}
        onOpenSettings={() => {}}
        onOpenSession={() => {}}
      />,
    );

    expect(screen.getByRole("button", { name: /会话权限.*标准/ })).toBeInTheDocument();
  });

  it("never asks the user to classify the work before starting it", async () => {
    render(<Shell />);
    await screen.findByRole("main", { name: "会话窗口" });

    // A blank conversation is immediately usable: no project/quick choice, no
    // required directory, just one quiet line offering a folder if wanted.
    expect(screen.queryByText("快速任务")).not.toBeInTheDocument();
    expect(screen.getByText("没有指定目录，不会碰任何代码。")).toBeInTheDocument();
    expect(screen.getByText("要在某个目录里干活？")).toBeInTheDocument();
    expect(screen.queryByText(HISTORY_LINE)).not.toBeInTheDocument();
    expect(mocks.invoke).not.toHaveBeenCalledWith("get_message_page", expect.anything());
  });

  it("keeps the blank draft when a project is picked from the composer scope bar", async () => {
    render(<Shell />);

    fireEvent.click(await screen.findByRole("button", { name: /选择项目/ }));
    const menu = await screen.findByRole("menu", { name: "项目选择" });
    fireEvent.click(within(menu).getByTitle("/code/ledger"));

    await waitFor(() => {
      expect(useChatStore.getState().draftSession?.cwd).toBe("/code/ledger");
    });
    expect(useChatStore.getState().activeSession).toBeNull();
    expect(screen.queryByText(HISTORY_LINE)).not.toBeInTheDocument();
  });

  it("starts a NEW conversation from a folder's sidebar + action", async () => {
    // A second conversation in the folder is what grows it into a group.
    listed = [projectSession, { ...projectSession, id: "s-older", updated_at: 0 }];
    useChatStore.setState({ sessions: listed });
    render(<Shell />);

    fireEvent.click(screen.getByRole("button", { name: "按项目查看会话" }));
    fireEvent.click(await screen.findByLabelText("在 ledger 里新建会话"));

    await waitFor(() => {
      expect(useChatStore.getState().draftSession?.cwd).toBe("/code/ledger");
    });
    expect(useChatStore.getState().activeSession).toBeNull();
    expect(screen.queryByText(HISTORY_LINE)).not.toBeInTheDocument();
  });

  it("resumes history only from an explicit conversation row, and the shell follows", async () => {
    render(<Shell />);

    // A folder used once is the conversation row itself — click it to resume.
    const rail = await screen.findByRole("complementary", { name: "会话列表" });
    fireEvent.click(within(rail).getByText("上一次的对话"));

    await screen.findByText(HISTORY_LINE);
    const state = useChatStore.getState();
    expect(state.activeSession?.id).toBe(projectSession.id);
    expect(state.draftSession).toBeNull();
    // The shell's session id is derived, so it cannot drift from the chat pane.
    expect(openSessionId(state)).toBe(projectSession.id);
  });
});

describe("CF-DOT-046 小贝的统一任务面板", () => {
  const router = { ...projectSession, kind: "project_pm" as const, title: "小贝" };
  const schedule = {
    ack_message_id: "a", frequency: "weekdays", time: "09:00", timezone: "Asia/Shanghai",
    next_at: Date.UTC(2026, 11, 24, 1), enabled: true,
    records: [{ at: Date.UTC(2026, 11, 23, 1), delivered: true, report: "合成周报正文" }],
  };
  const report = { id: "r", title: "每周进展", status: "pending", detail: "等待下次执行", schedule, worker_session_id: null };
  const once = { id: "o", title: "检查安装包", status: "running", detail: "校验签名", project: "示例项目", schedule: null, worker_session_id: "worker" };
  const exec = vi.fn();
  const opened = vi.fn();
  function mount(session: typeof router | typeof projectSession = router, placeholder = false) {
    useChatStore.setState({
      sessions: [session], activeSession: session, draftSession: null, activeModel: "m",
      runtime: { [session.id]: freshRuntime([
        { id: "u", role: "user", content: "工作日 9 点发周报", createdAt: 1 },
        placeholder ? { id: "placeholder", role: "assistant", rootTurnId: "u", content: "", createdAt: 2, turnSettledAt: 3 }
          : { id: "a", role: "assistant", content: "已设置周报，每个工作日推送。", createdAt: 2, completionState: "final" },
      ]) },
    });
    return render(<WorkspacePage sessionId={session.id} onOpenSession={opened} onOpenSettings={() => {}} onNewConversation={() => {}} />);
  }
  beforeEach(() => {
    exec.mockReset().mockResolvedValue([once, report]);
    opened.mockReset();
    mocks.invoke.mockReset().mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === "list_sessions") return [useChatStore.getState().activeSession];
      if (cmd === "pm_task_list" || cmd === "pm_task_change") return exec(cmd, args);
      return null;
    });
  });
  const button = (name: string | RegExp) => screen.getByRole("button", { name });
  const pane = () => within(screen.getByTestId("workspace-auxiliary-pane"));

  it("does not expose the PM panel or fetch PM data from a project session", () => {
    mount(projectSession);
    expect(screen.queryByRole("button", { name: "任务" })).not.toBeInTheDocument();
    expect(exec).not.toHaveBeenCalled();
  });

  it("combines status and type, returns to filtered rows and opens the worker", async () => {
    exec.mockResolvedValue([once, { ...report, status: "running" }]);
    mount();
    fireEvent.click(button("任务"));
    await pane().findByText("检查安装包");
    expect(exec).toHaveBeenCalledWith("pm_task_list", { sessionId: router.id });
    fireEvent.click(button("进行中"));
    fireEvent.change(screen.getByLabelText("任务类型"), { target: { value: "scheduled" } });
    expect(pane().queryByText("检查安装包")).toBeNull();
    expect(pane().getAllByText("每周进展")).toHaveLength(1);
    fireEvent.change(screen.getByLabelText("搜索任务"), { target: { value: "进展" } });
    fireEvent.click(pane().getByText("每周进展"));
    fireEvent.click(button("全部任务"));
    expect(screen.getByLabelText("搜索任务")).toHaveValue("进展");
    expect(screen.getByLabelText("任务类型")).toHaveValue("scheduled");
    expect(button("进行中")).toHaveAttribute("aria-pressed", "true");
    fireEvent.change(screen.getByLabelText("任务类型"), { target: { value: "all" } });
    fireEvent.change(screen.getByLabelText("搜索任务"), { target: { value: "" } });
    fireEvent.click(pane().getByText("检查安装包"));
    expect(pane().getByText("所属项目")).toBeVisible();
    expect(pane().getByText("示例项目")).toBeVisible();
    expect(pane().getByText("负责人")).toBeVisible();
    expect(pane().getByText("当前进度")).toBeVisible();
    fireEvent.click(button("查看执行会话"));
    expect(opened).toHaveBeenCalledWith("worker");
  });

  it("opens a schedule from chat, shows only confirmed state, edits and reads the saved report", async () => {
    mount();
    fireEvent.click(await screen.findByRole("button", { name: /每周进展/ }));
    expect(pane().getByText("每个工作日 09:00")).toBeInTheDocument();
    exec.mockRejectedValueOnce(new Error("write failed"));
    fireEvent.click(button("暂停计划"));
    await pane().findByRole("alert");
    expect(button("暂停计划")).toBeEnabled();
    fireEvent.click(button("修改计划"));
    fireEvent.change(screen.getByLabelText("执行时间"), { target: { value: "10:15" } });
    exec.mockResolvedValue([{ ...report, schedule: { ...schedule, time: "10:15" } }]);
    fireEvent.click(button("保存修改"));
    await pane().findByText("每个工作日 10:15");
    expect(exec).toHaveBeenCalledWith("pm_task_change", {
      sessionId: router.id, taskId: "r", action: "edit", frequency: "weekdays", time: "10:15",
    });
    fireEvent.click(button("查看全部"));
    fireEvent.click(pane().getByText("已送达本对话"));
    expect(pane().getByText("已汇总本周进展")).toBeVisible();
    expect(pane().getByText("已生成报告")).toBeVisible();
    fireEvent.click(button("查看报告"));
    expect(pane().getByText("合成周报正文")).toBeVisible();
  });

  it("hydrates only the matching durable acknowledgment and report once, even after refresh", async () => {
    const plan = { ...schedule, ack_message_id: "ack", records: [
      { at: 4, message_id: "delivered", delivered: true, report: "不可拿列表字段拼接消息" },
    ] };
    exec.mockResolvedValue([{ ...report, schedule: plan }]);
    mocks.invoke.mockImplementation(async (cmd: string, args: unknown) => {
      if (cmd === "pm_task_list") return exec(cmd, args);
      if (cmd === "list_sessions") return [router];
      if (cmd === "get_message_page") return { messages: [
        { id: "ignore", session_id: router.id, role: "assistant", content: "已设置周报，旧确认", created_at: 1 },
        { id: "u", session_id: router.id, role: "user", content: "工作日 9 点发周报", created_at: 1 },
        { id: "ack", session_id: router.id, role: "assistant", content: "已设置周报，最新确认", created_at: 3 },
        { id: "delivered", session_id: router.id, role: "system", completion_state: "turn_notice", content: "数据库中的周报", created_at: 4 },
      ] };
      return null;
    });
    mount(router, true);
    await screen.findByText("数据库中的周报");
    expect(screen.getByText("已设置周报，最新确认")).toBeVisible();
    expect(screen.queryByText("已设置周报，旧确认")).toBeNull();
    expect(screen.queryByText("不可拿列表字段拼接消息")).toBeNull();
    expect(screen.getAllByRole("button", { name: /每周进展/ })).toHaveLength(1);
    fireEvent.click(button("任务"));
    await waitFor(() => expect(exec.mock.calls.length).toBeGreaterThan(1));
    expect(useChatStore.getState().runtime[router.id].messages.map(m => m.id)).toEqual(["u", "ack", "delivered"]);
  });

  it("recovers a transient list failure without a user action", async () => {
    exec.mockRejectedValue(new Error("offline"));
    mount();
    fireEvent.click(button("任务"));
    await pane().findByRole("alert");
    expect(pane().queryByRole("button", { name: "重试" })).toBeNull();
    exec.mockResolvedValue([report]);
    await pane().findByText("每周进展", {}, { timeout: 3000 });
    expect(exec.mock.calls.every(([cmd]) => cmd === "pm_task_list")).toBe(true);
  });

  it("can advance a due delivery without creating another plan", async () => {
    const plan = { ...schedule, records: [{ delivered: false, at: schedule.next_at, report: "", message_id: "" }] };
    exec.mockResolvedValue([{ ...report, status: "attention", detail: "本次周报未送达", schedule: plan }]);
    mount();
    fireEvent.click(await screen.findByRole("button", { name: /每周进展/ }));
    expect(pane().getByText("本次周报未送达")).toBeVisible();
    expect(pane().queryByText("重新设置")).toBeNull();
    exec.mockResolvedValue([report]);
    fireEvent.click(button("补发本次"));
    await pane().findByText("已送达本对话");
    expect(exec.mock.calls.filter(([cmd]) => cmd === "pm_task_change")).toEqual([
      ["pm_task_change", { sessionId: router.id, taskId: report.id, action: "deliver_due", frequency: null, time: null }],
    ]);
  });

  it("preserves a pause on edit and does not start a second plan", async () => {
    const paused = { ...report, status: "paused", schedule: { ...schedule, enabled: false, next_at: null } };
    exec.mockResolvedValue([paused]);
    mount();
    fireEvent.click(await screen.findByRole("button", { name: /每周进展/ }));
    fireEvent.click(button("修改计划"));
    fireEvent.change(screen.getByLabelText("执行时间"), { target: { value: "11:00" } });
    exec.mockResolvedValue([{ ...paused, schedule: { ...paused.schedule, time: "11:00" } }]);
    fireEvent.click(button("保存修改"));
    await pane().findByText("每个工作日 11:00");
    expect(button("恢复计划")).toBeEnabled();
    expect(exec.mock.calls.filter(([cmd]) => cmd === "pm_task_change")).toEqual([
      ["pm_task_change", { sessionId: router.id, taskId: report.id, action: "edit", frequency: "weekdays", time: "11:00" }],
    ]);
  });

  it("ignores an old PM response after opening an ordinary session", async () => {
    let resolvePage!: (page: unknown) => void;
    const page = new Promise(resolve => { resolvePage = resolve; });
    mocks.invoke.mockImplementation(async (cmd: string, args: unknown) => {
      if (cmd === "pm_task_list") return exec(cmd, args);
      if (cmd === "get_message_page") return page;
      if (cmd === "list_sessions") return [router, projectSession];
      return null;
    });
    exec.mockResolvedValue([{ ...report, schedule: { ...schedule, ack_message_id: "later" } }]);
    mount();
    await waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith("get_message_page", expect.objectContaining({ sessionId: router.id })));
    await act(async () => {
      useChatStore.setState({ activeSession: { ...projectSession, id: "worker" }, _selectionRequestId: 1 });
      resolvePage({ messages: [{ id: "later", session_id: router.id, role: "assistant", content: "不可串入", created_at: 3 }] });
      await page;
    });
    expect(screen.queryByText("不可串入")).toBeNull();
    expect(screen.queryByRole("button", { name: "任务" })).toBeNull();
    expect(useChatStore.getState().runtime[router.id].messages.some(m => m.id === "later")).toBe(false);
  });
});
