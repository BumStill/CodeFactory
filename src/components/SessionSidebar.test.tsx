// SPDX-License-Identifier: Apache-2.0
//
// Interaction tests for the Workspace SessionSidebar: one recency-ordered
// list where a folder only becomes a group after it holds a second
// conversation, plus the two rules the old sidebar broke:
//   - "+" always starts a BLANK conversation, never resumes one
//   - clicking a FOLDER expands it; only a conversation row opens history
// jsdom — no real Tauri backend, so the chat store is mocked.

import { describe, it, expect, vi, beforeEach } from "vitest";
import { act, render, screen, fireEvent, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";

const mocks = vi.hoisted(() => ({
  loadSessions: vi.fn(),
  deleteSession: vi.fn(),
  renameSession: vi.fn(),
}));

const mk = (over: Record<string, unknown>) => ({
  id: "x", title: "", cwd: "/x", model_id: "m", created_at: 1, updated_at: 1,
  total_input_tokens: 0, total_output_tokens: 0, kind: "project", ...over,
});

// Two conversations in one project, one in another, plus a standalone task.
const fakeChatState: { sessions: ReturnType<typeof mk>[] } & Record<string, unknown> = {
  sessions: [
    mk({ id: "p1a", title: "CodeFactory 主线", cwd: "/code/CodeFactory", updated_at: 400 }),
    mk({ id: "q1", title: "改图脚本", cwd: "/home/.codefactory/quick/q1", updated_at: 300, kind: "quick" }),
    mk({ id: "p1b", title: "CodeFactory 旧会话", cwd: "/code/CodeFactory", updated_at: 200 }),
    mk({ id: "p2", title: "记账 app", cwd: "/code/ledger", updated_at: 100 }),
  ],
  runtime: {},
  activeModel: "anthropic/claude-opus-4-7",
  draftSession: null,
  loadSessions: mocks.loadSessions,
  deleteSession: mocks.deleteSession,
  renameSession: mocks.renameSession,
};

vi.mock("../stores/chat", () => ({
  useChatStore: Object.assign(
    <T,>(selector?: (s: typeof fakeChatState) => T): T | typeof fakeChatState =>
      selector ? selector(fakeChatState) : fakeChatState,
    { setState: vi.fn(), getState: () => fakeChatState },
  ),
}));
vi.mock("../lib/tauri", async (orig) => ({ ...((await orig()) as Record<string, unknown>) }));
vi.mock("@tauri-apps/plugin-dialog", () => ({ open: vi.fn() }));

import { readFileSync } from "node:fs";
import { SessionSidebar } from "./SessionSidebar";

const receiptFor = (state = "running") => ({ root_turn_id: "root", state, expires_at: Date.now() + 5000 });
const noop = () => {};
const openProjectView = () => fireEvent.click(screen.getByRole("button", { name: "按项目查看会话" }));

function expectNoNestedInteractive(root: HTMLElement) {
  const interactive = root.querySelectorAll<HTMLElement>("button, [role='button']");
  for (const control of interactive) {
    expect(
      control.querySelector(
        "button, [role='button'], input, select, textarea, a[href], [tabindex]:not([tabindex='-1'])",
      ),
    ).toBeNull();
  }
}

describe("SessionSidebar", () => {
  beforeEach(() => {
    Object.values(mocks).forEach((m) => m.mockReset());
    mocks.loadSessions.mockResolvedValue(undefined);
  });

  it.each(["light", "dark"])("keeps status metadata above 4.5:1 in %s", theme => {
    const previous = fakeChatState.sessions;
    const tokens = readFileSync("src/styles/design-tokens.css", "utf8");
    const luminance = (key: string) => {
      const hex = [...tokens.matchAll(new RegExp(`--${key}:\\s*#([0-9a-f]{6})`, "gi"))][theme === "light" ? 0 : 1][1];
      return [0.2126, 0.7152, 0.0722].reduce((sum, weight, i) => {
        const c = parseInt(hex.slice(i * 2, i * 2 + 2), 16) / 255;
        return sum + weight * (c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4);
      }, 0);
    };
    try {
      const states = ["waiting_user", "interrupted", "running"];
      fakeChatState.sessions = states.map(id => mk({ id, title: id, sidebar_receipt: receiptFor(id) }));
      const { rerender, container } = render(<></>);
      for (const selected of states) {
        rerender(<SessionSidebar currentSessionId={selected} onOpenSession={noop} onNewConversation={noop} />);
        const rows = container.querySelectorAll<HTMLElement>("[data-session-row]");
        expect(rows).toHaveLength(3);
        rows.forEach(row => {
          const meta = row.querySelector("[data-session-meta]")!;
          const fg = luminance(meta.className.match(/var\(--(\w+)\)/)![1]);
          for (const key of row.dataset.sessionRow === selected ? ["sel"] : ["side", "hover"]) {
            const bg = luminance(key);
            expect((Math.max(fg, bg) + 0.05) / (Math.min(fg, bg) + 0.05), `${meta.textContent} on ${key}`).toBeGreaterThanOrEqual(4.5);
          }
        });
      }
    } finally { fakeChatState.sessions = previous; }
  });

  it("keeps only the current model wait static, never treating it as approval or execution", async () => {
    const previous = fakeChatState.sessions;
    const ipc = await import("../lib/tauri");
    const now = Date.now();
    const ids = ["current", "no-reset", "expired", "old", "orphan"];
    const before = fakeChatState.runtime;
    const invoke = vi.spyOn(ipc, "invoke").mockImplementation(async (_, args) => {
      const id = (args as {sessionId: string}).sessionId;
      return { status: "waiting", kind: "model", actor: id === "no-reset" ? "user" : "system",
        on: "模型不可用", until: id === "no-reset" ? null : id === "expired" ? now - 1 : now + 60000,
        started_at: id === "old" ? now - 30000 : now - 1000 };
    });
    fakeChatState.sessions = ids.map(id => mk({ id, title: id, updated_at: now }));
    fakeChatState.runtime = Object.fromEntries(ids.map(id => [id, { messages: [
      { id: "root", role: "user", content: "", createdAt: now - 5000 },
      { id: "answer", role: "assistant", rootTurnId: "root", content: "", createdAt: now - 4000,
        turnActivity: { rootTurnId: "root", objectiveStatus: id === "orphan" ? "legacy_orphan" : "waiting_system" } },
    ] }]));
    try {
      const { container } = render(<SessionSidebar currentSessionId="current" onOpenSession={noop} onNewConversation={noop} />);
      await act(async () => { fireEvent.focus(window); });
      expect(screen.queryAllByText("等模型").map(el => el.closest("[data-session-row]")?.getAttribute("data-session-row"))).toEqual(["current", "no-reset"]);
      expect(container.querySelector(".animate-spin")).toBeNull();
      expect(screen.queryByText("需要你")).toBeNull();
      expect(screen.queryByText("进行中")).toBeNull();
    } finally { invoke.mockRestore(); fakeChatState.runtime = before; fakeChatState.sessions = previous; }
  });

  it("requires current receipts for one real run among four false positives", () => {
    const previous = fakeChatState.sessions;
    const runtime = fakeChatState.runtime;
    const now = Date.now();
    const receipt = { root_turn_id: "r", state: "running", expires_at: now + 5000 };
    const ids = ["live", "missing", "expired", "other", "system"];
    fakeChatState.sessions = ids.map((id, i) => mk({ id, title: id, is_running: true,
      sidebar_receipt: [receipt, null, { ...receipt, expires_at: now - 1 }, { ...receipt, root_turn_id: "old" }, null][i] }));
    fakeChatState.runtime = Object.fromEntries(ids.map(id => [id, { streaming: true, messages: [
      { id: "r", role: "user", content: "", createdAt: 1 },
      { id: "a", role: "assistant", rootTurnId: "r", createdAt: 2, content: "",
        turnActivity: { rootTurnId: "r", objectiveStatus: id === "system" ? "waiting_system" : "active" } },
    ] }]));
    try {
      const { container } = render(<SessionSidebar currentSessionId="other" onOpenSession={noop} onNewConversation={noop} />);
      expect(container.querySelectorAll(".animate-spin")).toHaveLength(1);
      expect(within(screen.getByRole("region", { name: "进行中" })).getByText("live")).toBeVisible();
      expect(screen.queryByRole("region", { name: "需要你" })).toBeNull();
      expect(within(screen.getByRole("region", { name: "更早" })).getAllByRole("button", { name: /^打开会话/ })).toHaveLength(4);
    } finally { fakeChatState.sessions = previous; fakeChatState.runtime = runtime; }
  });

  it("shows parked waiting as static and offers explicit closeout", async () => {
    const previousRuntime = fakeChatState.runtime;
    fakeChatState.runtime = { q1: { streaming: true, messages: [
      { id: "root", role: "user", content: "synthetic", createdAt: 1 },
      { id: "a", role: "assistant", content: "", createdAt: 2,
        turnActivity: { objectiveStatus: "waiting_system", nextObservationAt: null, label: "PR #184 已合并，等你确认验收" } },
    ] } };
    try {
      render(<SessionSidebar currentSessionId="q1" onOpenSession={noop} onNewConversation={noop} />);
      expect(screen.queryByLabelText("运行中")).not.toBeInTheDocument();
      expect(screen.queryByRole("region", { name: "需要你" })).toBeNull();
      expect(screen.queryByLabelText("等待确认")).toBeNull();
      const row = screen.getByText("改图脚本").closest("li")!;
      fireEvent.click(within(row).getByLabelText("更多操作"));
      expect(within(row).getByRole("button", { name: "确认验收 / 结案" })).toBeInTheDocument();
    } finally { fakeChatState.runtime = previousRuntime; }
  });

  it("groups each session exactly once by action, then local calendar day", () => {
    const previousSessions = fakeChatState.sessions;
    const previousRuntime = fakeChatState.runtime;
    const now = new Date();
    const day = (offset: number) => new Date(now.getFullYear(), now.getMonth(), now.getDate() + offset).getTime();
    fakeChatState.sessions = [
      mk({ id: "old", title: "旧记录", updated_at: day(-4) }),
      mk({ id: "today", title: "今日记录", updated_at: day(0) }),
      mk({ id: "active", title: "运行任务", sidebar_receipt: receiptFor(), updated_at: day(-5) }),
      mk({ id: "confirm", title: "审批任务", sidebar_receipt: receiptFor("waiting_user"), updated_at: day(-5) }),
      mk({ id: "yesterday", title: "昨日记录", updated_at: day(-1) }),
    ];
    fakeChatState.runtime = { confirm: { pendingPermission: { intentId: "synthetic" } } };
    try {
      render(<SessionSidebar currentSessionId="today" onOpenSession={noop} onNewConversation={noop} />);
      const groups = screen.getAllByRole("region");
      expect(groups.map((group) => group.getAttribute("aria-label"))).toEqual(["需要你", "进行中", "今天", "昨天", "更早"]);
      expect(groups.map((group) => within(group).getAllByRole("button", { name: /^打开会话/ }).length)).toEqual([1, 1, 1, 1, 1]);
      expect(within(groups[0]).getByText("等待确认")).toBeInTheDocument();
      expect(within(groups[1]).getByText("运行任务")).toBeInTheDocument();
    } finally {
      fakeChatState.sessions = previousSessions;
      fakeChatState.runtime = previousRuntime;
    }
  });

  it("keeps the project view without imposed project classification sections", () => {
    render(
      <SessionSidebar currentSessionId="p1a" onOpenSession={noop} onNewConversation={noop} />,
    );

    openProjectView();
    // A folder used twice became a group; everything else stays a plain row.
    expect(screen.getByText("CodeFactory")).toBeInTheDocument();
    expect(screen.getByText("改图脚本")).toBeInTheDocument();
    expect(screen.getByText("记账 app")).toBeInTheDocument();
    // No "项目 / 独立任务" headers telling the user to classify anything.
    expect(screen.queryByText("项目")).not.toBeInTheDocument();
    expect(screen.queryByText("独立任务")).not.toBeInTheDocument();
  });

  it("shows only the update time without current evidence, even with a recorded PR", () => {
    const previousRuntime = fakeChatState.runtime;
    fakeChatState.runtime = { p1a: { messages: [{ id: "receipt", role: "assistant", content: "", createdAt: 1,
      toolCalls: [{ name: "deliver_changes", status: "done", result: "分支: test/sidebar\nPR #1212" }],
    }] } };
    try {
      render(<SessionSidebar currentSessionId="p1a" onOpenSession={noop} onNewConversation={noop} />);
      expect(within(screen.getByRole("button", { name: /^打开会话 CodeFactory 主线/ })).getByText(new Date(400).toLocaleDateString())).toBeVisible();
      expect(within(screen.getByRole("button", { name: /^打开会话 改图脚本/ })).getByText(new Date(300).toLocaleDateString())).toBeVisible();
    } finally { fakeChatState.runtime = previousRuntime; }
  });

  it("filters conversations by title or project path", () => {
    render(
      <SessionSidebar currentSessionId="p1a" onOpenSession={noop} onNewConversation={noop} />,
    );

    const search = screen.getByRole("searchbox", { name: "搜索会话" });
    fireEvent.change(search, { target: { value: "ledger" } });
    expect(screen.getByText("记账 app")).toBeInTheDocument();
    expect(screen.queryByText("改图脚本")).not.toBeInTheDocument();

    fireEvent.change(search, { target: { value: "旧会话" } });
    expect(screen.getByText("CodeFactory 旧会话")).toBeInTheDocument();
    expect(screen.queryByText("记账 app")).not.toBeInTheDocument();
  });

  it("does not restore an unverified permission prompt from local state", () => {
    fakeChatState.runtime = {
      q1: {
        streaming: true,
        pendingPermission: { intentId: "intent-tc-1", toolCallId: "tc-1", toolName: "bash", args: {} },
      },
    };
    try {
      render(
        <SessionSidebar currentSessionId="p1a" onOpenSession={noop} onNewConversation={noop} />,
      );
      expect(screen.queryByLabelText("等待确认")).toBeNull();
      expect(screen.queryByLabelText("运行中")).not.toBeInTheDocument();
    } finally {
      fakeChatState.runtime = {};
    }
  });

  it("restores the running indicator from durable session activity after reload", () => {
    const previousSessions = fakeChatState.sessions;
    fakeChatState.sessions = fakeChatState.sessions.map((session) =>
      session.id === "q1" ? { ...session, is_running: true, sidebar_receipt: receiptFor() } : session,
    );
    try {
      render(
        <SessionSidebar currentSessionId="p1a" onOpenSession={noop} onNewConversation={noop} />,
      );

      expect(screen.getByLabelText("运行中")).toBeInTheDocument();
    } finally {
      fakeChatState.sessions = previousSessions;
    }
  });

  // CF-HDE-R11（M53）：转圈与顶部提示同源。一个已经结算的回合留下的 `streaming`
  // 残留不再让这一行永远转下去；真正在跑（服务器说在跑）时仍然转。
  it("does not keep spinning on a settled turn's leftover streaming flag", () => {
    const previousRuntime = fakeChatState.runtime;
    fakeChatState.runtime = {
      q1: {
        streaming: true,
        messages: [
          { id: "root", role: "user", content: "旧任务", createdAt: 1 },
          {
            id: "assistant",
            role: "assistant",
            content: "结束了",
            rootTurnId: "root",
            createdAt: 2,
            turnSettledAt: 3,
            turnActivity: { objectiveStatus: "failed", terminalReason: "exhausted" },
          },
        ],
      },
    };
    try {
      render(
        <SessionSidebar currentSessionId="p1a" onOpenSession={noop} onNewConversation={noop} />,
      );
      expect(screen.queryByLabelText("运行中")).not.toBeInTheDocument();
    } finally {
      fakeChatState.runtime = previousRuntime;
    }
  });

  it("does not treat streaming and an active objective alone as a running receipt", () => {
    const previousRuntime = fakeChatState.runtime;
    fakeChatState.runtime = {
      q1: {
        streaming: true,
        messages: [
          { id: "root", role: "user", content: "在跑", createdAt: 1 },
          {
            id: "assistant",
            role: "assistant",
            content: "正在做",
            rootTurnId: "root",
            createdAt: 2,
            turnActivity: { objectiveStatus: "active", rootTurnId: "root" },
          },
        ],
      },
    };
    try {
      render(
        <SessionSidebar currentSessionId="p1a" onOpenSession={noop} onNewConversation={noop} />,
      );
      expect(screen.queryByLabelText("运行中")).toBeNull();
    } finally {
      fakeChatState.runtime = previousRuntime;
    }
  });

  it("surfaces running activity when its project is collapsed", () => {
    const previousSessions = fakeChatState.sessions;
    fakeChatState.sessions = fakeChatState.sessions.map((session) =>
      session.id === "p1a" ? { ...session, is_running: true, sidebar_receipt: receiptFor() } : session,
    );
    try {
      render(
        <SessionSidebar currentSessionId="q1" onOpenSession={noop} onNewConversation={noop} />,
      );

      openProjectView();
      expect(screen.getByLabelText("项目内有会话运行中")).toBeInTheDocument();
    } finally {
      fakeChatState.sessions = previousSessions;
    }
  });

  it("clears durable running activity without remounting the sidebar", () => {
    const previousSessions = fakeChatState.sessions;
    fakeChatState.sessions = fakeChatState.sessions.map((session) =>
      session.id === "q1" ? { ...session, is_running: true, sidebar_receipt: receiptFor() } : session,
    );
    const sidebar = () => (
      <SessionSidebar currentSessionId="p1a" onOpenSession={noop} onNewConversation={noop} />
    );
    try {
      const { rerender } = render(sidebar());
      expect(screen.getByLabelText("运行中")).toBeInTheDocument();

      fakeChatState.sessions = fakeChatState.sessions.map((session) =>
        session.id === "q1" ? { ...session, is_running: false, sidebar_receipt: null } : session,
      );
      rerender(sidebar());

      expect(screen.queryByLabelText("运行中")).not.toBeInTheDocument();
    } finally {
      fakeChatState.sessions = previousSessions;
    }
  });

  it("preserves focus and selection across approved receipt groups and expires after wake", () => {
    vi.useFakeTimers();
    const previous = fakeChatState.sessions;
    const onOpen = vi.fn();
    const view = () => <SessionSidebar currentSessionId="p1a" onOpenSession={onOpen} onNewConversation={noop} />;
    const update = (state: string) => {
      fakeChatState.sessions = previous.map(row => row.id === "q1" ? { ...row, sidebar_receipt: receiptFor(state) } : row);
    };
    update("running");
    const { rerender, unmount } = render(view());
    const button = () => screen.getByRole("button", { name: /^打开会话 改图脚本/ });
    try {
      button().focus();
      const row = button().closest("[data-session-row]")!;
      expect(row).toHaveAttribute("data-session-row", "q1");
      expect(row).toHaveClass("h-10");
      expect(row.querySelector("[data-session-title]")).toHaveClass("text-reading", "leading-[22px]");
      expect(row.querySelector("[data-session-meta]")).toHaveClass("text-label", "max-w-[35%]", "truncate");
      expect(within(button()).getByText("运行中")).toBeVisible();
      update("waiting_user");
      rerender(view());
      expect(button()).toHaveFocus();
      expect(within(screen.getByRole("region", { name: "需要你" })).getByText("等待确认")).toBeVisible();
      expect(button().querySelector(".lucide-pause")).toBeTruthy();
      expect(onOpen).not.toHaveBeenCalled();
      fireEvent.click(button());
      expect(onOpen).toHaveBeenCalledWith("q1");
      update("interrupted");
      rerender(view());
      expect(button()).toHaveFocus();
      const interrupted = within(button()).getByRole("img", { name: "已中断" });
      expect(interrupted).toHaveClass("size-3", "shrink-0");
      expect(interrupted.firstElementChild).toHaveClass("size-[10px]", "rounded-[1.5px]", "bg-[var(--bad)]");
      expect(interrupted).not.toHaveAttribute("tabindex");
      expect(within(screen.getByRole("region", { name: "更早" })).getByText("已中断")).toBeVisible();
      expect(screen.getByRole("button", { name: /^打开会话 CodeFactory 主线/ })).toHaveAttribute("aria-current", "page");
      update("running");
      rerender(view());
      vi.setSystemTime(Date.now() + 6000);
      fireEvent(document, new Event("visibilitychange"));
      expect(mocks.loadSessions).toHaveBeenCalledTimes(2);
      expect(screen.queryByText("运行中")).toBeNull();
      expect(screen.queryByRole("region", { name: "进行中" })).toBeNull();
      expect(button()).toHaveFocus();
      expect(onOpen).toHaveBeenCalledTimes(1);
    } finally { unmount(); fakeChatState.sessions = previous; vi.useRealTimers(); }
  });

  it("refreshes durable session activity while the sidebar is visible", () => {
    vi.useFakeTimers();
    const { unmount } = render(
      <SessionSidebar currentSessionId="p1a" onOpenSession={noop} onNewConversation={noop} />,
    );
    try {
      expect(mocks.loadSessions).toHaveBeenCalledTimes(1);
      act(() => vi.advanceTimersByTime(2_000));
      expect(mocks.loadSessions).toHaveBeenCalledTimes(2);
    } finally {
      unmount();
      vi.useRealTimers();
    }
  });

  it("leaves a folder used once as an ordinary row, not a group", () => {
    const onOpen = vi.fn();
    render(
      <SessionSidebar currentSessionId="p1a" onOpenSession={onOpen} onNewConversation={noop} />,
    );

    // /code/ledger holds a single conversation → the conversation itself is the
    // row (the folder is only a subtitle), with nothing to expand and no
    // per-folder action yet. Clicking it opens that conversation directly.
    expect(screen.queryByLabelText("在 ledger 里新建会话")).not.toBeInTheDocument();
    // R4 起无障碍名称是「打开会话 标题(短id,相对时间)」——同名会话靠短 id 区分。
    const row = screen.getByRole("button", { name: /^打开会话 记账 app\(/ });
    expect(row).not.toHaveAttribute("aria-expanded");

    fireEvent.click(screen.getByText("记账 app"));
    expect(onOpen).toHaveBeenCalledWith("p2");
  });

  it("grows a group as soon as a folder holds a second conversation", () => {
    fakeChatState.sessions = [
      ...fakeChatState.sessions,
      mk({ id: "p2b", title: "记账 app 续", cwd: "/code/ledger", updated_at: 90 }),
    ];
    try {
      render(
        <SessionSidebar currentSessionId="p1a" onOpenSession={noop} onNewConversation={noop} />,
      );

      openProjectView();
      expect(screen.getByText("ledger")).toBeInTheDocument();
      expect(screen.getByLabelText("在 ledger 里新建会话")).toBeInTheDocument();
    } finally {
      fakeChatState.sessions = fakeChatState.sessions.filter((s) => s.id !== "p2b");
    }
  });

  it("expands the folder holding the open conversation", () => {
    render(
      <SessionSidebar currentSessionId="p1a" onOpenSession={noop} onNewConversation={noop} />,
    );

    openProjectView();
    expect(screen.getByText("CodeFactory 主线")).toBeInTheDocument();
    expect(screen.getByText("CodeFactory 旧会话")).toBeInTheDocument();
  });

  it("keeps an expanded project open when switching to another conversation", () => {
    const { rerender } = render(
      <SessionSidebar currentSessionId="p1a" onOpenSession={noop} onNewConversation={noop} />,
    );

    openProjectView();
    expect(screen.getByText("CodeFactory 主线")).toBeInTheDocument();
    expect(screen.getByText("CodeFactory 旧会话")).toBeInTheDocument();

    rerender(
      <SessionSidebar currentSessionId="q1" onOpenSession={noop} onNewConversation={noop} />,
    );

    expect(screen.getByText("CodeFactory 主线")).toBeInTheDocument();
    expect(screen.getByText("CodeFactory 旧会话")).toBeInTheDocument();
  });

  it("clicking a folder expands it instead of opening a conversation", () => {
    const onOpen = vi.fn();
    render(
      <SessionSidebar currentSessionId="q1" onOpenSession={onOpen} onNewConversation={noop} />,
    );

    openProjectView();
    // CodeFactory holds two conversations, so it is a collapsed group here.
    expect(screen.queryByText("CodeFactory 主线")).not.toBeInTheDocument();
    fireEvent.click(screen.getByText("CodeFactory"));

    expect(onOpen).not.toHaveBeenCalled();
    expect(screen.getByText("CodeFactory 主线")).toBeInTheDocument();
  });

  it("opens history only when a conversation row is clicked", () => {
    const onOpen = vi.fn();
    render(
      <SessionSidebar currentSessionId="p1a" onOpenSession={onOpen} onNewConversation={noop} />,
    );

    fireEvent.click(screen.getByText("CodeFactory 旧会话"));

    expect(onOpen).toHaveBeenCalledWith("p1b");
  });

  it("marks the current conversation active via aria-current", () => {
    render(
      <SessionSidebar currentSessionId="q1" onOpenSession={noop} onNewConversation={noop} />,
    );

    expect(screen.getByRole("button", { name: /^打开会话 改图脚本\(/ })).toHaveAttribute(
      "aria-current",
      "page",
    );
  });

  it("keeps project and session actions as sibling native controls", async () => {
    const user = userEvent.setup();
    const { container } = render(
      <SessionSidebar currentSessionId="q1" onOpenSession={noop} onNewConversation={noop} />,
    );

    openProjectView();
    const projectToggle = screen.getByRole("button", { name: "展开项目 CodeFactory" });
    const projectNew = screen.getByRole("button", { name: "在 CodeFactory 里新建会话" });
    expect(projectToggle.parentElement).toBe(projectNew.parentElement);
    expect(projectToggle).not.toContainElement(projectNew);
    expectNoNestedInteractive(container);

    await user.click(projectToggle);
    const sessionOpen = screen.getByRole("button", { name: /^打开会话 CodeFactory 主线\(/ });
    const sessionRow = sessionOpen.closest<HTMLElement>("[data-session-row]");
    expect(sessionRow).not.toBeNull();
    const sessionMenu = within(sessionRow!).getByRole("button", { name: "更多操作" });
    expect(sessionOpen).not.toContainElement(sessionMenu);
    expect(sessionOpen.closest("[data-session-row]")).toBe(
      sessionMenu.closest("[data-session-row]"),
    );

    await user.click(sessionMenu);
    await user.click(within(sessionRow!).getByRole("button", { name: "删除" }));
    expect(within(sessionRow!).getByRole("button", { name: "确认删除" })).toBeInTheDocument();
    expectNoNestedInteractive(container);
  });

  it("supports native keyboard activation for project, session, rename, and delete controls", async () => {
    const user = userEvent.setup();
    const onOpen = vi.fn();
    render(
      <SessionSidebar currentSessionId="q1" onOpenSession={onOpen} onNewConversation={noop} />,
    );

    openProjectView();
    const projectToggle = screen.getByRole("button", { name: "展开项目 CodeFactory" });
    projectToggle.focus();
    await user.keyboard("{Enter}");
    expect(screen.getByText("CodeFactory 主线")).toBeInTheDocument();
    expect(onOpen).not.toHaveBeenCalled();

    const collapseProject = screen.getByRole("button", { name: "收起项目 CodeFactory" });
    collapseProject.focus();
    await user.keyboard(" ");
    expect(screen.queryByText("CodeFactory 主线")).not.toBeInTheDocument();

    const sessionOpen = screen.getByRole("button", { name: /^打开会话 改图脚本\(/ });
    sessionOpen.focus();
    await user.keyboard("{Enter}");
    expect(onOpen).toHaveBeenCalledWith("q1");

    const sessionRow = sessionOpen.closest<HTMLElement>("[data-session-row]")!;
    const menu = within(sessionRow).getByRole("button", { name: "更多操作" });
    menu.focus();
    await user.keyboard("{Enter}");
    const rename = within(sessionRow).getByRole("button", { name: "重命名" });
    rename.focus();
    await user.keyboard("{Enter}");

    const input = within(sessionRow).getByRole("textbox", { name: "重命名会话" });
    await user.clear(input);
    await user.type(input, "新的会话标题{Enter}");
    expect(mocks.renameSession).toHaveBeenCalledWith("q1", "新的会话标题");

    const reopenedMenu = within(sessionRow).getByRole("button", { name: "更多操作" });
    reopenedMenu.focus();
    await user.keyboard("{Enter}");
    const remove = within(sessionRow).getByRole("button", { name: "删除" });
    remove.focus();
    await user.keyboard("{Enter}");
    const confirm = within(sessionRow).getByRole("button", { name: "确认删除" });
    confirm.focus();
    await user.keyboard("{Enter}");
    expect(mocks.deleteSession).toHaveBeenCalledWith("q1");
  });

  it("starts a blank conversation from + 新建 with no project attached", () => {
    const onNew = vi.fn();
    render(
      <SessionSidebar currentSessionId="p1a" onOpenSession={noop} onNewConversation={onNew} />,
    );

    fireEvent.click(screen.getByRole("button", { name: "新建会话" }));

    expect(onNew).toHaveBeenCalledWith(null);
  });

  it("starts a blank conversation scoped to a folder from its group action", () => {
    const onNew = vi.fn();
    const onOpen = vi.fn();
    render(
      <SessionSidebar currentSessionId="p1a" onOpenSession={onOpen} onNewConversation={onNew} />,
    );

    openProjectView();
    fireEvent.click(screen.getByLabelText("在 CodeFactory 里新建会话"));

    // New conversation in that folder — emphatically NOT its latest session.
    expect(onNew).toHaveBeenCalledWith("/code/CodeFactory");
    expect(onOpen).not.toHaveBeenCalled();
  });

  it("reveals rename/delete from a low-emphasis row action", () => {
    render(
      <SessionSidebar currentSessionId="p1a" onOpenSession={noop} onNewConversation={noop} />,
    );

    expect(screen.queryByText("重命名")).not.toBeInTheDocument();
    fireEvent.click(screen.getAllByLabelText("更多操作")[0]);
    expect(screen.getByText("重命名")).toBeInTheDocument();
    expect(screen.getByText("删除")).toBeInTheDocument();
  });

  it("double-clicking a conversation title opens an inline rename input", () => {
    render(
      <SessionSidebar currentSessionId="p1a" onOpenSession={noop} onNewConversation={noop} />,
    );

    fireEvent.doubleClick(screen.getByText("CodeFactory 主线"));

    expect(screen.getByDisplayValue("CodeFactory 主线")).toBeInTheDocument();
  });

  it("applies scrollbar-auto-hide to the list for hover-only scrollbar visibility", () => {
    const { container } = render(
      <SessionSidebar currentSessionId="p1a" onOpenSession={noop} onNewConversation={noop} />,
    );

    const list = container.querySelector(".scrollbar-auto-hide");
    expect(list).not.toBeNull();
    expect(list!).toHaveClass("overflow-y-auto");
  });
});
