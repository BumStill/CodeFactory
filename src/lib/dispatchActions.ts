// SPDX-License-Identifier: Apache-2.0
//
// CF-HDE-R0 / R7 / R8 / R9 / R10 —— 本地派单入口第二阶段：业务动作。
//
// 第二阶段真机实测暴露的头号缺陷是**作用对象错**：带 session_id 的 send / stop
// 落到了"界面当前显示的那个会话"上。旧实现是"先 onOpenSession(sessionId)，再让
// 输入框把消息发出去"——切会话是异步的，输入框还绑在上一个会话上，于是 14:30
// 发给 5bb60a3a 的修复指令（带 delivery_authorized=true）落进了 be9674c5，
// 14:42 发给 5bb60a3a 的 stop 停掉了 40704077。跨会话投递还带着交付授权，这是
// 安全边界缺陷，不是体验问题。
//
// 这一层因此彻底不碰"界面显示哪个会话"：每个动作都以 session_id 为主语，直接调
// store 里**按会话寻址**的那条路径（`sendMessage(content, id)` / `cancelStream(id)`
// / 会话自己的 queue）。界面显示谁与这里无关；定位不到就 `not_found`，绝不退回
// 当前会话。
//
// 第二个缺陷是**送达撒谎**（R7）：旧 `send` 无条件回 ok。现在每次都回报
// "已送达并开始处理"还是"已排队、排在什么之后"，并且在有界时间内拿不到"这一轮
// 真的开始了"的证据时回 `delivery_failed`。

import { invoke } from "./tauri";
import { enqueueWithPosition, useChatStore, type SessionRuntime } from "../stores/chat";
import { useSettingsStore } from "../stores/settings";
import { deliveryReferenceFromMessages } from "./deliveryReference";
import { DispatchRequestError } from "./dispatchErrors";
import { sessionTurnState, summarizeReply, type SessionTurnState } from "./sessionTurnState";
import { currentTurnOwnership, rootTurnIdForMessage } from "./turnOwnership";
import type { DispatchSendMode } from "./desktopDispatch";
import { tauriQueuedSendPort } from "./queuedSend";
import type { ModelInfo, PermissionMode, Session } from "./tauri";

/** 有界等待：拿不到"这一轮真的开始了"的证据就不算送达（R7）。 */
export const DISPATCH_DELIVERY_TIMEOUT_MS = 4_000;

/** `queued` 的 `ahead`：排在**当前这一轮**之后。 */
export const DISPATCH_DELIVERY_AHEAD_CURRENT_RUN = "current_run";

/**
 * CF-STOP-R4（M63，v1.84.0）：插话的"真的被读到"确认窗口。
 *
 * 当前这一轮卡在工具调用里时，模型要等下一次调用才读得到插话——而那一刻可能
 * 永远不来（停止、或者在交付工具里等锁）。所以 `steerRun` 返回（=消息进了这个
 * 会话的插话队列）**不等于**送达；只有这一轮把它读走（`steer_applied` 清掉待
 * 处理标记）才算 `delivered`。
 */
export const DISPATCH_STEER_APPLIED_TIMEOUT_MS = 4_000;

/**
 * 插话已交出、但这一轮还没读到时的如实说明（M261）。
 *
 * 它不再只是"内存里排着"：接受到的那一刻就已经落库（`pending_steer_messages`），
 * 所以可以明确说清什么时候送达——本回合下一次模型调用之前；回合若先结束/被停止，
 * 下一个回合的 inbox 会把它捡回来。旧文案只说"当前步骤结束后读取"，在回合一直
 * 卡在审批或工具里时等于什么都没承诺。
 */
export const DISPATCH_STEER_PENDING_NOTE =
  "已持久化，等当前步骤结束后读取（本回合下一次模型调用前送达）";

export interface DispatchDeliveryReceipt {
  status: "delivered" | "queued";
  /** `delivered` 时：进了新一轮，还是插进了当前这一轮。 */
  into?: "new_turn" | "current_run";
  /** `queued` 时：排在第几位（1 = 下一个）。 */
  queue_position?: number;
  /** `queued` 时：排在什么之后。 */
  ahead?: string;
  /** 补充说明（例如"当前工具调用返回后读取"）：不给客户端猜的余地。 */
  note?: string;
}

export interface DispatchSendResult {
  session_id: string;
  status?: "started";
  next_at?: number | null;
  delivery: DispatchDeliveryReceipt;
}

export interface DurableDispatchReceipt {
  session_id: string;
  root_turn_id: string;
  status: "started";
  next_at: number | null;
  turn_exists: boolean;
}

export function receiptResult(receipt: DurableDispatchReceipt): DispatchSendResult {
  return { session_id: receipt.session_id, status: receipt.status, next_at: receipt.next_at,
    delivery: { status: "delivered", into: "new_turn" } };
}

export interface DispatchStatusResult {
  session_id: string;
  title: string;
  cwd: string;
  permission_mode: PermissionMode | undefined;
  model: string;
  /** 与真实执行一致的状态（R9）：在模型调用就不会说"等待重试"。 */
  objective_state: SessionTurnState["objectiveState"];
  running: boolean;
  waiting_permission: boolean;
  /** 最近一条助理回复的摘要（截断），没有则 null。 */
  latest_reply: string | null;
  /** 交付记录里的 PR 号，没有则 null。 */
  pr_number: number | null;
  /** 最近一次模型调用的上下文大小（token），未知则 null。 */
  context_tokens: number | null;
}

/**
 * 按 session_id 定位会话。定位不到**永远**抛 `not_found`：绝不退回当前会话。
 */
function requireSession(sessionId: string): Session {
  const store = useChatStore.getState();
  const session =
    store.activeSession?.id === sessionId
      ? store.activeSession
      : store.sessions.find((candidate) => candidate.id === sessionId);
  if (!session) {
    throw new DispatchRequestError("not_found", `unknown session ${sessionId}`);
  }
  return session;
}

function runtimeOf(sessionId: string): SessionRuntime | undefined {
  return useChatStore.getState().runtime[sessionId];
}

/** 这个会话此刻真实的回合状态（服务器权威标志 + 未释放的进行中回合）。 */
export function sessionTurnStateOf(session: Session): SessionTurnState {
  const runtime = runtimeOf(session.id);
  return sessionTurnState({
    streaming: runtime?.streaming ?? false,
    sessionIsRunning: session.is_running === true,
    messages: runtime?.messages ?? [],
    waitingPermission: runtime?.pendingPermission != null,
  });
}

async function withDeadline<T>(work: Promise<T>, timeoutMs: number, message: string): Promise<T> {
  if (!Number.isFinite(timeoutMs) || timeoutMs <= 0) return work;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeout = new Promise<never>((_, reject) => {
    timer = setTimeout(
      () => reject(new DispatchRequestError("delivery_failed", message)),
      timeoutMs,
    );
  });
  try {
    return await Promise.race([work, timeout]);
  } finally {
    if (timer) clearTimeout(timer);
  }
}

/**
 * 一次发送到底发生了什么（R7）。只认两件事：新的一轮真的追加了（并且没有被
 * 后端拒绝），或者消息确实进了**这个会话**的待发队列。其余一律是失败。
 */
function classifyDelivery(input: {
  after: SessionRuntime | undefined;
  message: string;
  sinceMs: number;
  rootTurnId: string;
}): DispatchDeliveryReceipt | null {
  const after = input.after;
  if (!after) return null;
  const text = input.message.trim();
  const appended = after.messages.filter(
    (message) =>
      message.role === "user" && message.id === input.rootTurnId && message.content.trim() === text && message.createdAt >= input.sinceMs,
  );
  const user = appended[appended.length - 1];
  if (!user) return null;
  // 后端明确拒绝过这一轮：气泡还在，但带着失败证据。`presentChatInvocationError`
  // 是界面唯一的那份失败呈现，它要么写 `runtimeError`/`failureEvidence`，要么把
  // 内容写成 `Error: …`——哪一种是哪种都算"这一轮没起来"，不能报 ok。
  const replies = after.messages.filter(
    (message) => message.role === "assistant" && message.rootTurnId === user.id,
  );
  if (!replies.some((reply) => reply.startupAcknowledged)) return null;
  // A command acknowledgement can precede a rejection on another bubble of this root.
  if (replies.some((reply) => reply.runtimeError || reply.failureEvidence ||
    ["failed", "cancelled"].includes(reply.turnActivity?.objectiveStatus ?? "") ||
    /^\s*Error:/i.test(reply.content))) {
    return null;
  }
  return { status: "delivered", into: "new_turn" };
}

/**
 * CF-STOP-R4：这一轮里还挂着"已交出、还没被读到"的同类插话有几条。
 *
 * 它是 M63 的幂等闸门：同一条消息在还没被读走之前又送一次，只会多出一条永远
 * 不会被区分开的重复行——所以第二次不再交出去，而是如实回报它已经在队列里。
 */
function pendingSteerCount(sessionId: string, content: string): number {
  const text = content.trim();
  return (runtimeOf(sessionId)?.messages ?? []).filter(
    (message) => message.steerPending && message.content.trim() === text,
  ).length;
}

/** 只认本次插话的回执。拒绝和正常送达都会清除待处理标记。 */
async function waitForSteerApplied(
  sessionId: string,
  clientMessageId: string,
  timeoutMs: number,
): Promise<boolean> {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    const runtime = runtimeOf(sessionId);
    const message = runtime?.messages.find((m) => m.steerClientMessageId === clientMessageId);
    if (message?.steerRejected) {
      throw new DispatchRequestError("delivery_failed", `session ${sessionId} rejected the interjection`);
    }
    if (message && !message.steerPending) return true;
    if (!runtime?.streaming || Date.now() >= deadline) return false;
    await new Promise((resolve) => setTimeout(resolve, 25));
  }
}

/**
 * CF-HDE-R8：运行中的会话往哪送。
 *   * `steer`（默认）= 界面按 Enter —— 插话引导当前执行；
 *   * `queue` = 界面按 ⌘/Ctrl+Enter —— 这一轮结束之后再发。
 * 空闲会话下两种都是"立即开始新的一轮"。
 */
export async function dispatchSend(
  input: { sessionId: string; message: string; mode: DispatchSendMode; rootTurnId?: string; deliveryAuthorized?: boolean; releaseUrgency?: "default" | "immediate" | "hold" },
  options: { timeoutMs?: number; steerAppliedTimeoutMs?: number } = {},
): Promise<DispatchSendResult> {
  const session = requireSession(input.sessionId);
  if (input.releaseUrgency !== undefined) {
    await invoke("update_session_release_urgency", { sessionId: session.id, urgency: input.releaseUrgency });
  }
  if (input.deliveryAuthorized !== undefined) {
    await invoke("update_session_delivery_authorized", {
      sessionId: session.id, authorized: input.deliveryAuthorized,
    });
  }
  const timeoutMs = options.timeoutMs ?? DISPATCH_DELIVERY_TIMEOUT_MS;
  const steerAppliedTimeoutMs =
    options.steerAppliedTimeoutMs ?? DISPATCH_STEER_APPLIED_TIMEOUT_MS;
  const before = runtimeOf(session.id);
  const state = sessionTurnStateOf(session);
  let running = state.running;
  if (input.mode === "queue" || state.running || before?.streaming) {
    const backendRunning = await withDeadline(
      invoke<boolean>("is_chat_running", { sessionId: session.id }),
      timeoutMs,
      `session ${session.id}'s run ownership could not be checked`,
    );
    if (typeof backendRunning === "boolean") running = backendRunning;
    if (backendRunning === false && (state.running || before?.streaming)) {
      // M80: do not queue behind a stopped provider or stale streaming bucket.
      useChatStore.setState((store) => ({
        runtime: {
          ...store.runtime,
          [session.id]: { ...store.runtime[session.id], streaming: false },
        },
        sessions: store.sessions.map((item) => item.id === session.id ? { ...item, is_running: false } : item),
        activeSession: store.activeSession?.id === session.id
          ? { ...store.activeSession, is_running: false } : store.activeSession,
      }));
    }
  }

  if (running) {
    if (input.mode === "queue") {
      // M236: `queued` is only reported after the row is committed, so this
      // await is what makes the dispatch answer a durability promise.
      const queued = await enqueueWithPosition(session.id, input.message);
      if (typeof queued === "string") {
        throw new DispatchRequestError(
          "delivery_failed",
          queued === "full"
            ? `session ${session.id}'s queue is full`
            : `session ${session.id} could not accept a queued message`,
        );
      }
      return {
        session_id: session.id,
        delivery: {
          status: "queued",
          queue_position: queued.position ?? 1,
          ahead: DISPATCH_DELIVERY_AHEAD_CURRENT_RUN,
        },
      };
    }
    // CF-STOP-R4（M63）：同一条消息不能因为停止后又续跑而落两遍。这一轮里已经
    // 交出去、还没被读到的同类插话不再送第二次（后端按客户端消息 id 也会拒绝）。
    const alreadyPending = pendingSteerCount(session.id, input.message);
    const clientMessageId = alreadyPending === 0 ? crypto.randomUUID() : undefined;
    if (clientMessageId) {
      await withDeadline(
        useChatStore.getState().steerRun(input.message, session.id, clientMessageId),
        timeoutMs,
        `session ${session.id} did not accept the interjection in time`,
      );
    }
    // `steerRun` 成功只说明消息进了这个会话的插话队列。送达的证据是这一轮把它
    // 读走（`steer_applied`）；拿不到就如实说"排在当前这一轮、当前工具返回后读取"。
    if (clientMessageId && await waitForSteerApplied(session.id, clientMessageId, steerAppliedTimeoutMs)) {
      return {
        session_id: session.id,
        delivery: { status: "delivered", into: "current_run" },
      };
    }
    return {
      session_id: session.id,
      delivery: {
        status: "queued",
        queue_position: Math.max(pendingSteerCount(session.id, input.message), 1),
        ahead: DISPATCH_DELIVERY_AHEAD_CURRENT_RUN,
        note: DISPATCH_STEER_PENDING_NOTE,
      },
    };
  }

  // 空闲（或只剩一个已经结算的旧回合残留）：现在就开新的一轮。
  const sinceMs = Date.now();
  // Exact root identity distinguishes a durable acceptance from an optimistic bubble.
  const rootTurnId = input.rootTurnId ?? crypto.randomUUID();
  const queuedRow = input.mode === "queue"
    ? await tauriQueuedSendPort.enqueue(session.id, input.message.trim(), rootTurnId, rootTurnId)
    : null;
  const queuePosition = queuedRow?.position ?? 1;
  if (queuePosition > 1) {
    return { session_id: session.id, delivery: { status: "queued", queue_position: queuePosition } };
  }
  const content = queuedRow?.content ?? input.message;
  // An idle queue dispatch is already durable before the direct start.
  // If another owner wins, sendMessage may restore a local busy draft.
  // Retire only the copy introduced by this attempt, even after a timeout.
  const start = async () => {
    const prior = runtimeOf(session.id)?.queue;
    try {
      await useChatStore.getState().sendMessage(content, session.id, rootTurnId);
    } finally {
      if (queuedRow) {
        useChatStore.setState((s) => {
          const rt = s.runtime[session.id];
          if (!rt) return {};
          const queue = rt.queue.filter((m) => m.durable || prior?.includes(m) ||
            m.id !== rootTurnId || m.rootTurnId !== rootTurnId ||
            m.clientMessageId !== rootTurnId || m.content !== content);
          if (queue.length === rt.queue.length) return {};
          return { runtime: { ...s.runtime, [session.id]: { ...rt, queue, revision: rt.revision + 1 } } };
        });
      }
    }
  };
  let sendError: unknown;
  try {
    await withDeadline(
      start(),
      timeoutMs,
      `session ${session.id} did not start a new turn in time`,
    );
  } catch (error) { sendError = error; }
  const durable = await withDeadline(invoke<DurableDispatchReceipt | null>("dispatch_delivery_receipt", {
    sessionId: session.id, rootTurnId, message: content,
  }), timeoutMs, `session ${session.id}'s durable receipt could not be checked`);
  if (durable) return receiptResult(durable);
  if (queuedRow) {
    const current = await tauriQueuedSendPort.status(session.id, queuedRow.id);
    if (current?.status === "delivered") {
      return { session_id: session.id, delivery: { status: "delivered", into: "new_turn" } };
    }
    if (current?.status === "queued" || current?.status === "delivering") {
      // The claim can race the background consumer; the exact row is still owed.
      const receipt = classifyDelivery({ rootTurnId, after: runtimeOf(session.id), message: content, sinceMs });
      return { session_id: session.id, delivery: receipt ?? { status: "queued", queue_position: current.position ?? 1 } };
    }
  }
  if (sendError) throw sendError;
  const receipt = classifyDelivery({
    rootTurnId,
    after: runtimeOf(session.id),
    message: input.message,
    sinceMs,
  });
  if (!receipt) {
    throw new DispatchRequestError(
      "delivery_failed",
      `session ${session.id} did not start a new turn`,
    );
  }
  return { session_id: session.id, delivery: receipt };
}

/**
 * CF-HDE-R0：停止的是 session_id 指定的会话。省略 session_id 时仍是"当前会话"
 * （这是文档承诺的默认值）；给了却定位不到，就是 not_found。
 */
export async function dispatchStop(input: {
  sessionId?: string;
}): Promise<{ stopped: boolean; session_id: string }> {
  const store = useChatStore.getState();
  const id = input.sessionId ? requireSession(input.sessionId).id : store.activeSession?.id;
  if (!id) throw new DispatchRequestError("not_found", "no session is open to stop");
  if (!(await store.cancelStream(id))) {
    throw new DispatchRequestError("internal", "Could not stop the session. Check its status before retrying.");
  }
  return { stopped: true, session_id: id };
}

/** CF-HDE-R0：改的是 session_id 指定的会话的权限模式，界面不会被切走。 */
export async function dispatchSetPermission(input: {
  sessionId: string;
  mode: PermissionMode;
}): Promise<{ session_id: string; permission_mode: PermissionMode | undefined }> {
  const session = requireSession(input.sessionId);
  const updated = await useChatStore.getState().updateSessionPermissionMode(session.id, input.mode);
  return { session_id: updated.id, permission_mode: updated.permission_mode };
}

async function resolveConfiguredModel(modelId: string): Promise<{ endpoint: string; model: ModelInfo }> {
  const settings = useSettingsStore.getState().settings;
  if (!settings) {
    throw new DispatchRequestError("invalid_request", "settings are not loaded");
  }
  const endpointNames = Object.keys(settings.endpoints ?? {});
  const preferred = settings.default_endpoint?.trim();
  const ordered = preferred
    ? [preferred, ...endpointNames.filter((name) => name !== preferred)]
    : endpointNames;
  const unavailable: string[] = [];
  for (const endpoint of ordered) {
    try {
      const models = await invoke<ModelInfo[]>("list_models", { endpointName: endpoint });
      const model = Array.isArray(models) ? models.find((candidate) => candidate.id === modelId) : undefined;
      if (model) return { endpoint, model };
    } catch {
      unavailable.push(endpoint);
    }
  }
  const detail = unavailable.length > 0 ? `; unavailable endpoints: ${unavailable.join(", ")}` : "";
  throw new DispatchRequestError(
    "invalid_request",
    `no configured endpoint serves ${modelId}${detail}; refusing to substitute another model`,
  );
}

/**
 * CF-MSP-R1/R2：模型 ID 先解析为唯一的已配置端点，再原子地写入配套配置。
 * 带 session_id 时端点与模型一起更新；省略时端点 active_model、全局默认和草稿投影一致。
 */
export async function dispatchSetModel(input: {
  sessionId?: string;
  model: string;
}): Promise<
  | { scope: "session"; session_id: string; model: string; endpoint: string | null }
  | { scope: "default"; model: string; endpoint: string }
> {
  const session = input.sessionId ? requireSession(input.sessionId) : null;
  const resolved = await resolveConfiguredModel(input.model);
  if (session) {
    if (session.kind === "anonymous" || session.kind === "quick") {
      const updated: Session = {
        ...session,
        endpoint_id: resolved.endpoint,
        model_id: input.model,
      };
      useChatStore.setState((state) => ({
        sessions: state.sessions.map((item) => (item.id === updated.id ? updated : item)),
        activeSession: state.activeSession?.id === updated.id ? updated : state.activeSession,
        activeModel: state.activeSession?.id === updated.id ? updated.model_id : state.activeModel,
      }));
      return { scope: "session", session_id: updated.id, model: updated.model_id, endpoint: updated.endpoint_id ?? null };
    }
    const updated = await invoke<Session>("update_session_model_config", {
      sessionId: session.id,
      endpointId: resolved.endpoint,
      modelId: input.model,
      policy: session.model_policy ?? "prefer",
    });
    useChatStore.setState((state) => ({
      sessions: state.sessions.map((item) => (item.id === updated.id ? updated : item)),
      activeSession: state.activeSession?.id === updated.id ? updated : state.activeSession,
      activeModel: state.activeSession?.id === updated.id ? updated.model_id : state.activeModel,
    }));
    return {
      scope: "session",
      session_id: updated.id,
      model: updated.model_id,
      endpoint: updated.endpoint_id ?? null,
    };
  }

  const settings = useSettingsStore.getState().settings!;
  await invoke("set_endpoint_active_model", {
    endpointName: resolved.endpoint,
    modelId: input.model,
  });
  await useSettingsStore.getState().save({
    ...settings,
    default_endpoint: resolved.endpoint,
    default_model: input.model,
    endpoints: {
      ...settings.endpoints,
      [resolved.endpoint]: {
        ...settings.endpoints[resolved.endpoint],
        active_model: input.model,
      },
    },
  });
  useChatStore.getState().setModel(input.model);
  return { scope: "default", model: input.model, endpoint: resolved.endpoint };
}

/**
 * CF-HDE-R9：状态必须可信且够用。objective_state / latest_reply / pr_number /
 * context_tokens 都来自库内事实（消息投影、交付记录、上下文用量），并与 R11 的
 * 界面提示同源。
 */
// A steer establishes a reply boundary, not necessarily a new execution root.
// Anchor to the latest input and its first projection, never to a late tail row.
function dispatchReply(messages: SessionRuntime["messages"]): string | null {
  let index = messages.length - 1;
  while (index >= 0 && messages[index].role !== "user") index--;
  const user = messages[index];
  if (user?.steerPending || index === messages.length - 1) return null;
  const tail = messages.slice(index + 1);
  const explicit = user && rootTurnIdForMessage(user);
  const roots = tail.map(rootTurnIdForMessage);
  let root = explicit ?? user?.id;
  if (user && !explicit && !roots.includes(user.id)) {
    const previous = currentTurnOwnership(messages.slice(0, index));
    if (!previous.released && roots[0] === previous.rootTurnId) root = roots[0] ?? user.id;
  }
  for (let i = tail.length - 1; i >= 0; i--) {
    if (tail[i].role !== "assistant" || (root && roots[i] && roots[i] !== root)) continue;
    const summary = summarizeReply(tail[i].content);
    if (summary) return summary;
  }
  return null;
}

export async function dispatchStatus(input: { sessionId: string }): Promise<DispatchStatusResult> {
  const session = requireSession(input.sessionId);
  // Like queue-mode send, check ownership even with a cold runtime after restart.
  const running = await withDeadline(
    invoke<boolean>("is_chat_running", { sessionId: session.id }),
    DISPATCH_DELIVERY_TIMEOUT_MS,
    `session ${session.id}'s run ownership could not be checked`,
  );
  if (typeof running !== "boolean") throw new Error("Invalid run ownership response");
  const runtime = runtimeOf(session.id);
  const messages = runtime?.messages ?? [];
  const reference = deliveryReferenceFromMessages(messages);
  const state = sessionTurnState({
    streaming: false, // A cached stream cannot override an explicit ownership result.
    sessionIsRunning: running,
    messages,
    waitingPermission: runtime?.pendingPermission != null,
    contextTokens: runtime?.contextUsage?.used ?? null,
    prNumber: reference?.prNumber ?? null,
  });
  return {
    session_id: session.id,
    title: session.title,
    cwd: session.cwd,
    permission_mode: session.permission_mode,
    model: session.model_id,
    objective_state: state.objectiveState,
    running: state.running,
    waiting_permission: state.waitingPermission,
    latest_reply: dispatchReply(messages),
    pr_number: state.prNumber,
    context_tokens: state.contextTokens,
  };
}

/** 待发队列上限由 store 的 `QUEUE_MAX` 决定；入口只回报"排在第几位"，不复制上限。 */
