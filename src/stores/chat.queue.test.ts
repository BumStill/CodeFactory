// SPDX-License-Identifier: Apache-2.0
//
// Message-queue regression tests. These exercise the USER FLOW, not the
// hook's internal state — per AGENTS.md, "单元测试通过 ≠ 用户体验正确".
// We model real interactions: typing while streaming, removing queued
// items, drain on done. The queue now lives in the ACTIVE session's
// per-session runtime bucket (multiple sessions can stream concurrently).
//
// Scope limit: the actual send_message Tauri call is mocked. What we
// verify is the queue STATE MACHINE (sendOrQueue → enqueue → drain
// auto-fire) — the IPC contract is covered separately in Rust tests.

import { describe, it, expect, vi, beforeEach } from "vitest";
import {
  superviseQueuedDeliveryCycle,
  useChatStore,
  QUEUE_MAX,
  freshRuntime,
  resumePendingQueuedDelivery,
  type SessionRuntime,
} from "./chat";
import { reduceChatStreamEvent } from "./chatEvents";

const streamMock = vi.hoisted(() => ({
  handler: undefined as ((event: unknown) => void) | undefined,
  onStream: vi.fn(),
  onSessionUpdated: vi.fn(async () => () => {}),
}));
const invokeMock = vi.hoisted(() => vi.fn());
import {
  installQueuedDispatch,
  queuedDispatchCommand,
  resetQueuedDispatch,
  queuedRows,
} from "../lib/queuedDispatchTestBackend";
vi.mock("../lib/tauri", () => ({
  invoke: invokeMock,
  onStream: streamMock.onStream,
  onSessionUpdated: streamMock.onSessionUpdated,
  sendMessageAnonymous: vi.fn(async () => {}),
}));

const SID = "s1";

function resetStore() {
  useChatStore.setState({
    sessions: [],
    activeSession: {
      id: SID,
      title: "t",
      cwd: "/proj",
      model_id: "m",
      created_at: 0,
      updated_at: 0,
      total_input_tokens: 0,
      total_output_tokens: 0,
    },
    runtime: { [SID]: freshRuntime() },
    _unlisten: {},
    _unlistenSessionUpdated: {},
    _streamingMsgId: {},
  });
}

/** Merge a patch into the active session's runtime bucket. */
function seed(patch: Partial<SessionRuntime>) {
  useChatStore.setState((s) => ({
    runtime: { ...s.runtime, [SID]: { ...(s.runtime[SID] ?? freshRuntime()), ...patch } },
  }));
}
/** The active session's queue. */
function q() {
  return useChatStore.getState().runtime[SID]?.queue ?? [];
}

function settle(
  status: "completed" | "cancelled" | "waiting_system" | "waiting_user" | "failed_setup" = "completed",
) {
  const rootTurnId = [...(useChatStore.getState().runtime[SID]?.messages ?? [])]
    .reverse()
    .find((message) => message.role === "assistant")?.rootTurnId;
  expect(rootTurnId).toBeTruthy();
  streamMock.handler?.({
    type: "turn_settled",
    run_instance_id: "run-1",
    root_turn_id: rootTurnId,
    objective_id: "objective-1",
    status,
  });
}

describe("chat message queue (per-session)", () => {
  beforeEach(() => {
    resetStore();
    resetQueuedDispatch();
    invokeMock.mockReset();
    // M236: queueing is durable — route the queue commands at a real backend.
    installQueuedDispatch(invokeMock);
    streamMock.handler = undefined;
    streamMock.onStream.mockReset();
    streamMock.onStream.mockImplementation(async (_sessionId, handler) => {
      streamMock.handler = handler;
      return () => {};
    });
  });

  it("sendOrQueue fires immediately when idle", async () => {
    const result = await useChatStore.getState().sendOrQueue("hello");
    expect(result).toBe("sent");
    expect(q()).toHaveLength(0);
    // send_message was called via the underlying sendMessage path.
    expect(invokeMock).toHaveBeenCalledWith("send_message", expect.objectContaining({ content: "hello" }));
  });

  it("sendOrQueue enqueues while streaming, returns 'queued'", async () => {
    seed({ streaming: true });
    const result = await useChatStore.getState().sendOrQueue("queued one");
    expect(result).toBe("queued");
    expect(q()).toHaveLength(1);
    expect(q()[0].content).toBe("queued one");
    // No send call yet — we deferred.
    expect(invokeMock).not.toHaveBeenCalledWith("send_message", expect.anything());
  });

  it("enforces QUEUE_MAX, returning 'full' on overflow", async () => {
    seed({ streaming: true });
    for (let i = 0; i < QUEUE_MAX; i++) {
      const r = await useChatStore.getState().sendOrQueue(`msg ${i}`);
      expect(r).toBe("queued");
    }
    const overflow = await useChatStore.getState().sendOrQueue("nope");
    expect(overflow).toBe("full");
    expect(q()).toHaveLength(QUEUE_MAX);
  });

  it("048-B: after background acceptance the sixth send uses the freed slot exactly once", async () => {
    seed({ streaming: true });
    const send = useChatStore.getState().sendOrQueue;
    for (let i = 0; i < QUEUE_MAX; i++) await send(`m${i}`);
    const [head] = q();
    queuedDispatchCommand("mark_queued_dispatch_message_delivered", { sessionId: SID, id: head.id });
    expect(await send("sixth")).toBe("queued");
    expect(q().map((m) => m.content)).toEqual(["m1", "m2", "m3", "m4", "sixth"]);
    expect(queuedRows().filter((r) => r.content === "sixth")).toHaveLength(1);
    expect(await send("seventh")).toBe("full");
  });

  it("048-B: a restored row and its late enqueue receipt share one slot", async () => {
    seed({ streaming: true });
    let finish!: () => void;
    const gate = new Promise<void>((resolve) => { finish = resolve; });
    invokeMock.mockImplementationOnce(async (cmd, args) => {
      const saved = queuedDispatchCommand(cmd, args).value;
      await gate;
      return saved;
    });
    const pending = useChatStore.getState().enqueueMessage(SID, "same");
    await superviseQueuedDeliveryCycle();
    expect(q().map((m) => m.id)).toEqual([queuedRows()[0].id]);
    finish();
    expect(await pending).toBe("queued");
    expect(q().map((m) => m.id)).toEqual([queuedRows()[0].id]);
  });

  it("048-B: an empty durable queue retires only persisted entries after a lost ack", async () => {
    const local = { id: "draft", content: "same", enqueuedAt: 0, rootTurnId: "local" };
    seed({ streaming: true, queue: [local] });
    await useChatStore.getState().enqueueMessage(SID, "same");
    queuedDispatchCommand("mark_queued_dispatch_message_delivered", { sessionId: SID, id: queuedRows()[0].id });
    await superviseQueuedDeliveryCycle();
    expect(q()).toEqual([local]);
    expect(invokeMock).not.toHaveBeenCalledWith("send_message", expect.anything());
  });

  it("048-B: a concurrent refresh cannot mask a freed slot alongside a local draft", async () => {
    const local = { id: "draft", content: "same", enqueuedAt: 0 };
    seed({ streaming: true, queue: [local] });
    const enqueue = useChatStore.getState().enqueueMessage;
    for (let i = 0; i < 4; i++) await enqueue(SID, "same");
    queuedDispatchCommand("mark_queued_dispatch_message_delivered", { sessionId: SID, id: queuedRows()[0].id });
    let finish!: () => void;
    const gate = new Promise<void>((resolve) => { finish = resolve; });
    invokeMock.mockImplementation(async (cmd, args) => {
      const result = queuedDispatchCommand(cmd, args);
      if (cmd === "list_queued_dispatch_messages") await gate;
      return result.value;
    });
    const pending = enqueue(SID, "last");
    const scan = superviseQueuedDeliveryCycle();
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === "list_sessions_with_queued_dispatch_messages")).toBe(true));
    finish();
    await scan;
    expect(await pending).toBe("queued");
    expect(q()).toContain(local);
    expect(q()).toHaveLength(QUEUE_MAX);
  });

  it("048-B: a late background enqueue stays behind the older visible row", async () => {
    seed({ streaming: true });
    await useChatStore.getState().enqueueMessage(SID, "first");
    queuedDispatchCommand("enqueue_queued_dispatch_message", { sessionId: SID, content: "second" });
    await superviseQueuedDeliveryCycle();
    expect(q().map((m) => m.content)).toEqual(["first", "second"]);
  });

  it("048-B: a failed read is not an empty queue", async () => {
    seed({ streaming: true });
    await useChatStore.getState().enqueueMessage(SID, "keep");
    invokeMock.mockResolvedValueOnce([]).mockRejectedValueOnce(new Error("read interrupted"));
    await superviseQueuedDeliveryCycle();
    expect(q().map((m) => m.content)).toEqual(["keep"]);
  });

  it("048-B: a stale empty read cannot drop a later enqueue", async () => {
    seed({ streaming: true });
    const enqueue = useChatStore.getState().enqueueMessage;
    await enqueue(SID, "original");
    const [row] = queuedRows();
    let start!: () => void;
    const started = new Promise<void>((resolve) => { start = resolve; });
    let finish!: () => void;
    const gate = new Promise<void>((resolve) => { finish = resolve; });
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === "list_queued_dispatch_messages") {
        queuedDispatchCommand("mark_queued_dispatch_message_delivered", { sessionId: SID, id: row.id });
        start();
        await gate;
        return [];
      }
      return queuedDispatchCommand(cmd, args).value;
    });
    const scan = superviseQueuedDeliveryCycle();
    await started;
    await enqueue(SID, "next");
    finish();
    await scan;
    expect(q().map((m) => m.content)).toEqual(["next"]);
  });

  it("ignores empty/whitespace input without enqueueing", async () => {
    seed({ streaming: true });
    await useChatStore.getState().sendOrQueue("   ");
    await useChatStore.getState().sendOrQueue("");
    expect(q()).toHaveLength(0);
  });

  it("removeFromQueue drops the right entry; clearQueue empties everything", async () => {
    seed({ streaming: true });
    await useChatStore.getState().sendOrQueue("a");
    await useChatStore.getState().sendOrQueue("b");
    await useChatStore.getState().sendOrQueue("c");
    const middle = q()[1].id;
    useChatStore.getState().removeFromQueue(middle);
    const contents = q().map((x) => x.content);
    expect(contents).toEqual(["a", "c"]);
    useChatStore.getState().clearQueue();
    expect(q()).toHaveLength(0);
  });


  it("drains the next queued message only after an interrupted turn is durably settled", async () => {
    await useChatStore.getState().sendMessage("first turn", SID);
    await useChatStore.getState().sendOrQueue("queued after stop");
    expect(q().map((x) => x.content)).toEqual(["queued after stop"]);

    invokeMock.mockClear();
    await useChatStore.getState().cancelStream();

    expect(invokeMock).toHaveBeenCalledWith("cancel_chat", { sessionId: SID });
    expect(q()).toHaveLength(1);
    expect(useChatStore.getState().runtime[SID]?.streaming).toBe(true);

    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(invokeMock).not.toHaveBeenCalledWith("send_message", expect.anything());

    streamMock.handler?.({ type: "done", input_tokens: 0, output_tokens: 0 });
    expect(q()).toHaveLength(1);
    expect(useChatStore.getState().runtime[SID]?.streaming).toBe(true);
    expect(invokeMock).not.toHaveBeenCalledWith("send_message", expect.anything());

    settle("cancelled");
    // M236: the drain is a durable claim + send handshake, so the mirror is
    // updated on the next tick rather than synchronously.
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(q()).toHaveLength(0);
    expect(invokeMock).toHaveBeenCalledWith(
      "send_message",
      expect.objectContaining({ sessionId: SID, content: "queued after stop" }),
    );
  });

  it("M291: dispatch queue survives renderer restart, waits behind a running turn, then delivers once", async () => {
    seed({
      streaming: true,
      messages: [
        { id: "running-root", role: "user", content: "current", createdAt: 1 },
        { id: "running-assistant", role: "assistant", content: "", rootTurnId: "running-root", createdAt: 2 },
      ],
    });
    const queued = await useChatStore.getState().enqueueMessage(SID, "after restart");
    expect(queued).toBe("queued");
    const durableId = queuedRows()[0].clientMessageId;

    // Rebuild the renderer store while preserving the durable backend rows.
    resetStore();
    seed({ streaming: true });
    await superviseQueuedDeliveryCycle();
    expect(q().map((item) => item.clientMessageId)).toEqual([durableId]);
    expect(invokeMock).not.toHaveBeenCalledWith(
      "send_message",
      expect.objectContaining({ content: "after restart" }),
    );

    seed({ streaming: false });
    await superviseQueuedDeliveryCycle();
    await superviseQueuedDeliveryCycle();
    expect(invokeMock.mock.calls.filter(([command, args]) =>
      command === "send_message" && (args as { content?: string })?.content === "after restart",
    )).toHaveLength(1);
    expect(queuedRows()[0].status).toBe("delivered");
  });

  it.each(["onStream", "onSessionUpdated"] as const)(
    "048-B retries the same unsent row after %s rejects before invocation",
    async (listener) => {
      await useChatStore.getState().enqueueMessage(SID, "result-ready");
      const { id, rootTurnId } = queuedRows()[0];
      streamMock[listener].mockRejectedValueOnce(new Error("listener unavailable"));
      const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
      try {
        await superviseQueuedDeliveryCycle();
        expect(invokeMock).not.toHaveBeenCalledWith("send_message", expect.anything());
        expect(invokeMock).toHaveBeenCalledWith("mark_queued_dispatch_message_failed",
          expect.objectContaining({ sessionId: SID, id, attempts: 1, beforeSend: true }));
        expect(queuedRows()[0]).toMatchObject({ id, status: "queued", attempts: 1, failureReason: null });
        expect(q().map((m) => m.id)).toEqual([id]);
        expect(useChatStore.getState().runtime[SID]).toMatchObject({ streaming: false, messages: [] });
        resetStore();
        await superviseQueuedDeliveryCycle();
        await superviseQueuedDeliveryCycle();
        const sends = invokeMock.mock.calls.filter(([command]) => command === "send_message");
        expect(sends).toHaveLength(1);
        expect(sends[0][1]).toMatchObject({ rootTurnId, content: "result-ready", queueClaim: { id, attempts: 2 } });
        expect(queuedRows()[0]).toMatchObject({ status: "delivered", attempts: 2 });
        expect(q()).toEqual([]);
      } finally {
        warn.mockRestore();
      }
    },
  );

  it.each([false, true])("048-B carries the original claim through listener failure=%s", async (fail) => {
    await useChatStore.getState().enqueueMessage(SID, "after handoff");
    const held = { id: queuedRows()[0].id, attempts: 2 };
    queuedDispatchCommand("claim_next_queued_dispatch_message", { sessionId: SID });
    queuedDispatchCommand("mark_queued_dispatch_message_failed", {
      sessionId: SID, id: held.id, attempts: 1, beforeSend: true,
    });
    if (fail) streamMock.onStream.mockRejectedValueOnce(new Error("listener closed"));
    resetStore();
    await superviseQueuedDeliveryCycle();
    if (fail) {
      expect(useChatStore.getState().runtime[SID].streaming).toBe(false);
      expect(useChatStore.getState().runtime[SID].messages).toEqual([]);
      expect(invokeMock).toHaveBeenCalledWith("mark_queued_dispatch_message_failed",
        expect.objectContaining({ sessionId: SID, ...held, reason: expect.stringContaining("listener closed") }));
      expect(queuedRows()[0]).toMatchObject({ ...held, status: "queued" });
    } else {
      expect(invokeMock).toHaveBeenCalledWith("send_message",
        expect.objectContaining({ sessionId: SID, queueClaim: held, content: "after handoff" }));
      expect(invokeMock).toHaveBeenCalledWith("mark_queued_dispatch_message_delivered",
        { sessionId: SID, ...held });
    }
  });

  it.each([
    "queued dispatch claim expired",
    "queued user message was already delivered",
    "stopped worker dispatch",
  ])("048-B avoids a phantom turn on %s", async (reason) => {
    await useChatStore.getState().enqueueMessage(SID, "existing");
    const id = queuedRows()[0].id;
    const installed = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
      if (command === "send_message") throw new Error("CHAT_RUN_BUSY: " + reason);
      if (command === "mark_queued_dispatch_message_delivered" && reason !== "queued user message was already delivered") {
        throw new Error("queued dispatch claim expired");
      }
      return installed(command, args);
    });
    resetStore();
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      await superviseQueuedDeliveryCycle();
      expect(q().map((row) => row.id)).toEqual(reason === "queued dispatch claim expired" ? [id] : []);
      expect(useChatStore.getState().runtime[SID].streaming).toBe(false);
      expect(useChatStore.getState().runtime[SID].messages).toEqual([]);
    } finally {
      warn.mockRestore();
    }
  });

  it("048-B keeps a committed message and a newer stream if a direct send loses the claim", async () => {
    const saved = { id: "root", role: "user" as const, content: "saved", createdAt: 1 };
    const next = { id: "next", role: "assistant" as const, content: "answering", createdAt: 2 };
    const installed = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
      if (command === "send_message") {
        seed({ messages: [saved, next], streaming: true });
        useChatStore.setState({ _streamingMsgId: { [SID]: next.id } });
        throw new Error("CHAT_RUN_BUSY: queued dispatch claim expired");
      }
      return installed(command, args);
    });
    await useChatStore.getState().sendMessage("saved", SID, "root");
    const state = useChatStore.getState();
    expect(state.runtime[SID].messages).toEqual([saved, next]);
    expect(state._streamingMsgId[SID]).toBe(next.id);
    expect(state.runtime[SID].streaming).toBe(true);
    expect(q()).toEqual([]);
  });

  it("M291: one supervision cycle starts an idle queued message", async () => {
    seed({ streaming: true });
    await useChatStore.getState().sendOrQueue("supervised message");
    resetStore();

    await superviseQueuedDeliveryCycle();

    expect(invokeMock).toHaveBeenCalledWith(
      "send_message",
      expect.objectContaining({ sessionId: SID, content: "supervised message" }),
    );
  });

  it("PM-1d: refreshes a backend-created PM session before deciding its queued target is unavailable", async () => {
    seed({ streaming: true });
    await useChatStore.getState().sendOrQueue("backend-created PM task");
    const backendSession = useChatStore.getState().activeSession!;
    useChatStore.setState({ sessions: [], activeSession: null, runtime: {} });

    const installed = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((async (command: string, args?: Record<string, unknown>) => {
      if (command === "list_sessions") return [backendSession];
      return (installed as (c: string, a?: Record<string, unknown>) => unknown)(command, args);
    }) as never);

    await superviseQueuedDeliveryCycle();

    expect(invokeMock).toHaveBeenCalledWith("list_sessions");
    expect(invokeMock).toHaveBeenCalledWith(
      "send_message",
      expect.objectContaining({ sessionId: SID, content: "backend-created PM task" }),
    );
    expect(queuedRows()[0]).toMatchObject({ status: "delivered", failureReason: null });
  });

  it("PM-1d: loads a backend-created worker by id when the sidebar list excludes child sessions", async () => {
    seed({ streaming: true });
    await useChatStore.getState().sendOrQueue("backend-created worker task");
    const backendSession = useChatStore.getState().activeSession!;
    useChatStore.setState({ sessions: [], activeSession: null, runtime: {} });

    const installed = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((async (command: string, args?: Record<string, unknown>) => {
      if (command === "list_sessions") return [];
      if (command === "find_session") return backendSession;
      return (installed as (c: string, a?: Record<string, unknown>) => unknown)(command, args);
    }) as never);

    await superviseQueuedDeliveryCycle();

    expect(invokeMock).toHaveBeenCalledWith("find_session", { sessionId: SID });
    expect(invokeMock).toHaveBeenCalledWith(
      "send_message",
      expect.objectContaining({ sessionId: SID, content: "backend-created worker task" }),
    );
    expect(queuedRows()[0]).toMatchObject({ status: "delivered", failureReason: null });
  });

  it("PM-1d: keeps queued backend delivery when the session refresh bridge fails", async () => {
    seed({ streaming: true });
    await useChatStore.getState().sendOrQueue("retry backend PM task");
    useChatStore.setState({ sessions: [], activeSession: null, runtime: {} });
    const installed = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((async (command: string, args?: Record<string, unknown>) => {
      if (command === "list_sessions") throw new Error("session bridge unavailable");
      return (installed as (c: string, a?: Record<string, unknown>) => unknown)(command, args);
    }) as never);
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});

    await superviseQueuedDeliveryCycle();

    expect(queuedRows()[0]).toMatchObject({ status: "queued", failureReason: null });
    expect(warn).toHaveBeenCalledWith(expect.stringContaining("rows kept"), expect.any(Error));
    warn.mockRestore();
  });

  it("M291: a deleted session keeps a visible failed queue record", async () => {
    seed({ streaming: true });
    await useChatStore.getState().sendOrQueue("cannot disappear");

    await useChatStore.getState().deleteSession(SID);

    expect(queuedRows()[0]).toMatchObject({
      status: "failed",
      failureReason: "session was deleted before delivery",
    });
    expect(invokeMock).toHaveBeenCalledWith(
      "list_queued_dispatch_message_history",
      { sessionId: SID },
    );
  });

  // M236 recovery contract: restoration runs on paths nobody awaits (startup,
  // session open, settlement), so a rejection there becomes an unhandled one
  // and the user sees a broken app with no explanation. These two cases pin
  // the "best effort, never silent, never lossy" behaviour of that path.
  it("resumes on a bridge that answers nothing without rejecting", async () => {
    invokeMock.mockImplementation(async () => undefined);
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    await expect(resumePendingQueuedDelivery()).resolves.toBeUndefined();
    expect(warn).not.toHaveBeenCalled();
    expect(q()).toHaveLength(0);
    warn.mockRestore();
  });

  it("keeps the durable row and reports when the claim bridge fails", async () => {
    seed({ streaming: true });
    await useChatStore.getState().sendOrQueue("survive a dead bridge");
    expect(queuedRows()).toHaveLength(1);

    const installed = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((async (command: string, args?: Record<string, unknown>) => {
      if (command === "claim_next_queued_dispatch_message") {
        throw new Error("bridge went away");
      }
      return (installed as (c: string, a?: Record<string, unknown>) => unknown)(command, args);
    }) as never);
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});

    seed({ streaming: false });
    await expect(resumePendingQueuedDelivery()).resolves.toBeUndefined();

    expect(warn).toHaveBeenCalledWith(
      expect.stringContaining("rows kept"),
      expect.any(Error),
    );
    // Neither lost nor duplicated: the message is still owed.
    expect(queuedRows()).toHaveLength(1);
    expect(queuedRows()[0].status).toBe("queued");
    expect(q().map((item) => item.content)).toEqual(["survive a dead bridge"]);
    warn.mockRestore();
  });

  it("only turn_settled flips streaming and clears a pending permission", () => {
    const before: SessionRuntime = {
      ...freshRuntime(),
      streaming: true,
      pendingPermission: {
        intentId: "intent-tool-1",
        toolCallId: "tool-1",
        toolName: "bash",
        args: { command: "git status" },
      },
    };
    const afterTransportDone = reduceChatStreamEvent(
      before,
      { type: "done", input_tokens: 10, output_tokens: 20 },
      "msg-1",
    );
    expect(afterTransportDone.streaming).toBe(true);
    expect(afterTransportDone.pendingPermission?.toolCallId).toBe("tool-1");
    expect(afterTransportDone.inputTokenTotal).toBe(10);
    expect(afterTransportDone.outputTokenTotal).toBe(20);

    const afterSettlement = reduceChatStreamEvent(
      afterTransportDone,
      {
        type: "turn_settled",
        run_instance_id: "run-1",
        root_turn_id: "root-1",
        objective_id: "objective-1",
        status: "completed",
      },
      "msg-1",
    );
    expect(afterSettlement.streaming).toBe(false);
    expect(afterSettlement.pendingPermission).toBeNull();
  });

  it("rolls back CHAT_RUN_BUSY bubbles and restores the rejected content to the queue", async () => {
    invokeMock.mockRejectedValueOnce(new Error("CHAT_RUN_BUSY: run already owns this session"));

    await useChatStore.getState().sendMessage("do not lose me", SID);

    const runtime = useChatStore.getState().runtime[SID];
    // CHAT_RUN_BUSY proves another backend run still owns the session. Keep
    // waiting for that run's settlement instead of declaring the chat idle.
    expect(runtime?.streaming).toBe(true);
    expect(runtime?.messages).toEqual([]);
    expect(runtime?.queue.map((item) => item.content)).toEqual(["do not lose me"]);
    const firstRootTurnId = runtime?.queue[0]?.rootTurnId;
    expect(firstRootTurnId).toMatch(
      /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i,
    );
    expect(invokeMock).toHaveBeenCalledWith("send_message", {
      sessionId: SID,
      content: "do not lose me",
      rootTurnId: firstRootTurnId,
    });
    expect(useChatStore.getState()._streamingMsgId[SID]).toBeUndefined();
  });

  it("binds an idle and queued persisted message to one stable root identity", async () => {
    await useChatStore.getState().sendMessage("stable idle root", SID);
    const idleArgs = invokeMock.mock.calls.find(([cmd]) => cmd === "send_message")?.[1] as
      | Record<string, unknown>
      | undefined;
    expect(idleArgs?.rootTurnId).toBe(
      useChatStore.getState().runtime[SID]?.messages.find((message) => message.role === "user")?.id,
    );

    seed({ streaming: true, queue: [] });
    await useChatStore.getState().sendOrQueue("stable queued root");
    const queued = useChatStore.getState().runtime[SID]?.queue[0];
    expect(queued?.rootTurnId).toMatch(
      /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i,
    );
  });

  it("keeps permission state and reports a typed recovery when stop IPC fails", async () => {
    await useChatStore.getState().sendMessage("long turn", SID);
    seed({
      pendingPermission: {
        intentId: "intent-tool-stop",
        toolCallId: "tool-stop",
        toolName: "bash",
        args: { command: "sleep 10" },
      },
    });
    invokeMock.mockRejectedValueOnce(new Error("database unavailable"));

    await useChatStore.getState().cancelStream();

    const runtime = useChatStore.getState().runtime[SID];
    const assistant = runtime?.messages[runtime.messages.length - 1];
    expect(runtime?.streaming).toBe(true);
    expect(runtime?.pendingPermission?.toolCallId).toBe("tool-stop");
    expect(assistant?.content).toContain("停止请求未送达");
    expect(assistant?.runtimeError).toEqual(
      expect.objectContaining({ code: "CHAT_STOP_FAILED", recoverable: true }),
    );
  });

  it("runs postmortem only for completed settlement backed by transport done", async () => {
    seed({
      messages: [{ id: "old", role: "user", content: "earlier", createdAt: 0 }],
    });
    await useChatStore.getState().sendMessage("first attempt", SID);
    invokeMock.mockClear();

    streamMock.handler?.({ type: "error", message: "recoverable transport failure" });
    settle("completed");

    expect(invokeMock).not.toHaveBeenCalledWith("mine_cross_session_patterns", expect.anything());
    expect(invokeMock).not.toHaveBeenCalledWith("run_postmortem", expect.anything());

    await useChatStore.getState().sendMessage("second attempt", SID);
    invokeMock.mockClear();
    streamMock.handler?.({ type: "done", input_tokens: 1, output_tokens: 2 });
    settle("completed");
    // M236: the queue drain (claim → send → confirm) runs before post-mortem.
    await new Promise((resolve) => setTimeout(resolve, 0));

    expect(invokeMock).toHaveBeenCalledWith("mine_cross_session_patterns", { cwd: "/proj" });
  });
});
