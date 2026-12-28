// SPDX-License-Identifier: Apache-2.0
import type { StreamEvent } from "../lib/tauri.js";
import { turnPlanFromEvent, type TurnPlan } from "../lib/chatPlan.js";
import {
  currentTurnOwnership,
  SYSTEM_RELEASED_OBJECTIVE_STATUSES,
} from "../lib/turnOwnership.js";

export interface ToolCallState {
  id: string;
  name: string;
  args: string;
  result?: string;
  isError?: boolean;
  metadata?: Record<string, unknown> | null;
  status: "waiting_permission" | "running" | "waiting" | "done" | "blocked" | "error" | "denied" | "cancelled";
}

export interface TurnActivityState {
  rootTurnId: string;
  revision: number;
  phase: string;
  status: string;
  kind: string;
  label: string;
  waitingReason: string | null;
  updatedAt: number;
  terminalReason: string | null;
  objectiveId?: string;
  objectiveStatus?: "active" | "waiting_system" | "waiting_core_input" | "waiting_authorization" | "waiting_business_decision" | "completed" | "failed" | "cancelled" | "legacy_orphan";
  isCurrentObjectiveTurn?: boolean;
  recoveryOwner?: string | null;
  nextObservationAt?: number | null;
  lastProgressAt?: number | null;
}

export interface PendingPermission {
  intentId: string;
  toolCallId: string;
  toolName: string;
  args: unknown;
  expiresAt?: number;
}

export interface UIMessage {
  id: string;
  role: "user" | "assistant" | "tool" | "system";
  content: string;
  /** Frontend root-turn identity retained across live assistant segments.
   * Unlike plan/activity projection, it exists before the first stream event
   * and survives the brief gap created when a steer splits the bubble. */
  rootTurnId?: string;
  /** M173: send_message acknowledged an executor or a durable wake wait. */
  startupAcknowledged?: boolean;
  toolCalls?: ToolCallState[];
  transportRetries?: TransportRetryState[];
  /** Technical route failures retained behind an expandable disclosure when
   * every configured candidate has been exhausted. */
  failureEvidence?: string;
  runtimeError?: {
    code: string;
    endpointId?: string | null;
    recoverable: boolean;
  };
  inputTokens?: number;
  outputTokens?: number;
  createdAt: number;
  /** Wall-clock the turn took, frozen only when the durable run settles.
   * Transport completion/error can still be followed by recovery work. */
  durationMs?: number;
  /** Authoritative root-turn settlement wall clock. Segment duration alone is
   * not terminal evidence: steering and waiting_system can both freeze a
   * segment while the system still owns the turn. */
  turnSettledAt?: number;
  /** Internal completion-review provenance from the DB. Drafts and
   *  injected review instructions are excluded from the chat transcript. */
  completionState?: string;
  /** User-facing runtime warnings/notices retained for this turn. */
  gateActions?: GateActionState[];
  /** Only unacknowledged steers can be retried at settlement. */
  steerPending?: boolean;
  steerClientMessageId?: string;
  /** The original instruction was recorded but never sent to the model. */
  steerRejected?: boolean;
  /** Local save transcript, never a new model turn or history seed. */
  loginSaveReply?: boolean;
  loginSavePromptId?: string;
  /** Turn timeline: narration and tool calls in arrival order. Only built
   *  during live streaming — hydrated history is already interleaved as
   *  separate rows. */
  segments?: TurnSegment[];
  /** Structured execution route for this root turn. It is persisted as a
   * bounded plan-event snapshot and hydrated onto the final assistant row. */
  plan?: TurnPlan;
  /** Single latest runtime snapshot for a turn. Revisions replace each other
   * instead of appending more transcript rows. */
  turnActivity?: TurnActivityState;
  /** Bounded, turn-wide tool evidence attached during history hydration so
   * the result snapshot remains truthful after a session is reopened. */
  turnToolCalls?: ToolCallState[];
  turnToolCallCount?: number;
}

/** One slice of a streaming turn, in arrival order: narration text or a
 *  tool invocation. Preserves the interleaving that a single concatenated
 *  content string loses (the "two blobs" wall-of-text bug). */
export type TurnSegment =
  | { kind: "text"; text: string }
  | { kind: "tool"; toolCallId: string };

export interface GateActionState {
  kind: string;
  detail: string;
}

export interface TransportRetryState {
  label: string;
  attempt: number;
  maxAttempts: number;
  delayMs: number;
  reason: string;
}

const MODEL_ROUTE_EXHAUSTED_PREFIX = "所有可用模型端点均不可用：";

/** CF-WINDOW-R5（M86 返修）：后端用这个 label 把"所有候选都在时段外／超额度，
 *  正在等待"作为 StreamEvent::TransportRetry 发出。前端靠它把等待说明和真正的
 *  连接重试区分开——等待要直接显示在会话里，不能被折叠成"连接不稳定"的日志。
 *  两侧必须是同一个字符串（契约测试盯着 `src-tauri/src/agent/failover.rs`）。 */
export const USAGE_WINDOW_WAIT_LABEL = "模型使用时段等待";

/** U33 / CF-PFB-R12. The upper bound the backend clamps every wait to, in
 *  minutes. Kept in one place so the user-visible promise and the scheduler
 *  bound cannot drift apart. */
export const MAX_WAIT_BEFORE_NEXT_ATTEMPT_MINUTES = 5;

/**
 * U33 / CF-PFB-R12: the user-visible text for "every endpoint is unavailable".
 * The wait has an upper bound, so the sentence names when the next attempt
 * happens instead of leaving the user staring at an indefinite "等待中".
 */
export function modelRouteExhaustedGuidance(now: Date = new Date()): string {
  const nextAttempt = new Date(
    now.getTime() + MAX_WAIT_BEFORE_NEXT_ATTEMPT_MINUTES * 60_000,
  );
  const clock = `${String(nextAttempt.getHours()).padStart(2, "0")}:${String(
    nextAttempt.getMinutes(),
  ).padStart(2, "0")}`;
  return `所有已配置且有凭据的模型端点都暂时不可用。目标与失败证据已保留；系统将按退避策略重新观测可用路由，最迟在 ${clock}（本地时间）之前自动重新尝试，不需要你操作。`;
}

export const MODEL_ROUTE_EXHAUSTED_GUIDANCE = modelRouteExhaustedGuidance();

export function isModelRouteExhaustedError(message: string): boolean {
  return message.startsWith(MODEL_ROUTE_EXHAUSTED_PREFIX);
}

function credentialFailureGuidance(message: string): string | null {
  const details = message.slice(MODEL_ROUTE_EXHAUSTED_PREFIX.length);
  const route = details.split("（", 1)[0]?.trim();
  if (!route) return null;
  if (details.includes("AUTH_MISSING")) {
    return `${route} 当前不可用：尚未配置凭据。请打开模型设置配置该端点的 API Key；保存后系统会从安全检查点恢复。`;
  }
  if (details.includes("CREDENTIAL_ACCESS_REQUIRED")) {
    return `${route} 当前不可用：无法读取已配置凭据，需要一次密钥访问授权。请在模型设置完成授权或重新保存该端点的 API Key；授权完成后系统会从安全检查点恢复。`;
  }
  return null;
}

export function presentChatInvocationError(error: unknown): Pick<
  UIMessage,
  "content" | "failureEvidence"
> {
  const message = String(error).replace(/^Error:\s*/i, "");
  if (/database(?: table)? is locked|sqlite[_ ]?busy/i.test(message)) {
    return { content: "本地数据暂时无法保存，本次操作未完成；已有内容已保留。" };
  }
  if (isModelRouteExhaustedError(message)) {
    return {
      content: credentialFailureGuidance(message) ?? MODEL_ROUTE_EXHAUSTED_GUIDANCE,
      failureEvidence: message,
    };
  }
  return { content: `Error: ${message}` };
}

export interface ContextUsage {
  used: number;
  limit: number;
  maxLimit: number;
}

export interface CompressionToast {
  elidedCount: number;
  tokensFreed: number;
  /** Monotonic id so React shows a new toast even if the values match. */
  id: number;
}

export interface ChatEventState {
  messages: UIMessage[];
  localMessages?: UIMessage[];
  streaming: boolean;
  inputTokenTotal: number;
  outputTokenTotal: number;
  pendingPermission: PendingPermission | null;
  /** Last reported provider-side prompt_tokens / resolved model limit. */
  contextUsage: ContextUsage | null;
  /** Set whenever the backend just elided messages; UI shows a toast. */
  compressionToast: CompressionToast | null;
  /** The current run emitted a successful transport-level `done`. Settlement
   * may arrive later; only a completed settlement with this evidence may
   * trigger post-mortem work. Optional for legacy/test state fixtures. */
  transportDoneSucceeded?: boolean;
}

function updateMessageById(
  messages: UIMessage[],
  msgId: string,
  update: (message: UIMessage) => UIMessage,
): UIMessage[] {
  const tailIndex = messages.length - 1;
  const index =
    tailIndex >= 0 && messages[tailIndex].id === msgId
      ? tailIndex
      : messages.findIndex((message) => message.id === msgId);
  if (index < 0) return messages;
  const next = messages.slice();
  next[index] = update(messages[index]);
  return next;
}

function acknowledgeSteer(
  state: ChatEventState,
  pending: UIMessage,
  messageId: string | null,
  rejected: boolean,
): ChatEventState {
  const record = (message: UIMessage): UIMessage => ({
    ...message,
    id: messageId ?? message.id,
    steerPending: undefined,
    ...(rejected && { steerRejected: true }),
  });
  return {
    ...state,
    messages: updateMessageById(state.messages, pending.id, record),
    ...(state.localMessages && {
      localMessages: updateMessageById(state.localMessages, pending.id, record),
    }),
  };
}

function messageBelongsToRootTurn(message: UIMessage, rootTurnId: string): boolean {
  return (
    message.rootTurnId === rootTurnId ||
    message.turnActivity?.rootTurnId === rootTurnId ||
    message.plan?.rootTurnId === rootTurnId
  );
}

function messageRootTurnId(message: UIMessage): string | null {
  return (
    message.rootTurnId ??
    message.turnActivity?.rootTurnId ??
    message.plan?.rootTurnId ??
    null
  );
}

/**
 * A steer can split one durable root turn into several live assistant bubbles.
 * Terminal receipts belong to the root turn, not whichever bubble happened to
 * be open when the event crossed the bridge. Settle every matching bubble so
 * an older waiting snapshot cannot keep the progress card or Stop button alive.
 */
function updateRootTurnMessages(
  messages: UIMessage[],
  rootTurnId: string | null | undefined,
  fallbackMsgId: string,
  update: (message: UIMessage) => UIMessage,
): UIMessage[] {
  if (!rootTurnId) return updateMessageById(messages, fallbackMsgId, update);
  const matchingAssistantIds = new Set(
    messages
      .filter(
        (message) =>
          message.role === "assistant" && messageBelongsToRootTurn(message, rootTurnId),
      )
      .map((message) => message.id),
  );
  if (matchingAssistantIds.size === 0) {
    return updateMessageById(messages, fallbackMsgId, (message) => {
      const messageRoot = messageRootTurnId(message);
      return messageRoot && messageRoot !== rootTurnId ? message : update(message);
    });
  }
  return messages.map((message) =>
    matchingAssistantIds.has(message.id) ? update(message) : message,
  );
}

const TRANSIENT_TOOL_STATUSES = new Set<ToolCallState["status"]>([
  "waiting_permission",
  "running",
  "waiting",
]);

export function terminalizeTransientTools(message: UIMessage): UIMessage {
  const terminalize = (tool: ToolCallState): ToolCallState =>
    TRANSIENT_TOOL_STATUSES.has(tool.status)
      ? {
          ...tool,
          status: "blocked",
          result: "系统已停止自动恢复，当前步骤未继续执行。",
          isError: false,
        }
      : tool;
  return {
    ...message,
    toolCalls: message.toolCalls?.map(terminalize),
    turnToolCalls: message.turnToolCalls?.map(terminalize),
  };
}

export function reduceChatStreamEvent(
  state: ChatEventState,
  event: StreamEvent,
  msgId: string,
): ChatEventState {
  // A durable settlement is a root-turn watermark, not merely a streaming
  // flag (waiting_system legitimately closes a transport without settling).
  const controlEvent = event.type === "turn_settled" || event.type === "turn_activity_updated";
  if (!controlEvent) {
    let target: UIMessage | undefined;
    for (let index = state.messages.length - 1; index >= 0; index -= 1) {
      if (state.messages[index].id === msgId) { target = state.messages[index]; break; }
    }
    const targetRoot = target ? messageRootTurnId(target) : null;
    const sourceRoot = event.source_root_turn_id ?? targetRoot;
    const closed = state.messages.some((message) =>
      message.turnSettledAt != null &&
      (sourceRoot ? messageRootTurnId(message) === sourceRoot : message.id === msgId),
    );
    if (closed || (event.source_root_turn_id && targetRoot && sourceRoot !== targetRoot)) {
      console.debug("Ignored stream output after turn settlement or from another root", event.type);
      return state;
    }
  }
  switch (event.type) {
    case "plan_updated":
      return {
        ...state,
        messages: updateMessageById(state.messages, msgId, (message) => {
          if (message.plan && message.plan.revision >= event.revision) return message;
          const plan = turnPlanFromEvent(event);
          const waitingHistory = [
            ...(message.plan?.waitingHistory ?? []),
            ...(plan.waitingHistory ?? []),
          ].filter((reason, index, all) => all.indexOf(reason) === index).slice(-10);
          const changeHistory = [
            ...(message.plan?.changeHistory ?? []),
            ...(plan.changeHistory ?? []),
          ].filter((reason, index, all) => all.indexOf(reason) === index).slice(-10);
          return {
            ...message,
            plan: { ...plan, waitingHistory, changeHistory },
          };
        }),
      };

    case "turn_activity_updated": {
      const transportSettled = event.terminal_reason != null;
      const currentRootTurnId = currentTurnOwnership(state.messages).rootTurnId;
      const settlesCurrentTurn =
        !currentRootTurnId || currentRootTurnId === event.root_turn_id;
      const updateActivity = (message: UIMessage): UIMessage => {
        if (
          message.turnActivity &&
          message.turnActivity.revision >= event.revision
        ) {
          return transportSettled ? terminalizeTransientTools(message) : message;
        }
        const projected = {
          ...message,
          turnActivity: {
            rootTurnId: event.root_turn_id,
            revision: event.revision,
            phase: event.phase,
            status: event.status,
            kind: event.recent_activity_kind,
            label: event.recent_activity_label,
            waitingReason: event.waiting_reason ?? null,
            updatedAt: event.updated_at,
            terminalReason: event.terminal_reason ?? null,
            objectiveId: event.objective_id,
            objectiveStatus: event.objective_status,
            isCurrentObjectiveTurn: true,
            recoveryOwner: event.recovery_owner ?? null,
            nextObservationAt: event.next_observation_at ?? null,
            lastProgressAt: event.last_progress_at ?? null,
          },
        };
        return transportSettled
          ? terminalizeTransientTools({ ...projected, turnSettledAt: message.turnSettledAt ?? event.updated_at })
          : projected;
      };
      return {
        ...state,
        ...(transportSettled && settlesCurrentTurn
          ? { streaming: false, pendingPermission: null }
          : {}),
        messages: transportSettled
          ? updateRootTurnMessages(
              state.messages,
              event.root_turn_id,
              msgId,
              updateActivity,
            )
          : updateMessageById(state.messages, msgId, updateActivity),
      };
    }

    case "login_save_message": {
      const index = state.messages.findIndex((m) => m.id === msgId);
      if (index < 0 || state.messages.some((m) => m.id === event.id)) return state;
      const messages = [...state.messages];
      messages.splice(index, 0, {
        id: event.id, role: event.content === "重试" ? "user" : "assistant",
        loginSaveReply: true,
        loginSavePromptId: event.is_prompt ? event.id : undefined,
        content: event.content, createdAt: Date.now(), rootTurnId: messages[index].rootTurnId,
      });
      return { ...state, messages };
    }
    case "text_delta":
      return {
        ...state,
        messages: updateMessageById(state.messages, msgId, (m) => {
          const segments = [...(m.segments ?? [])];
          const tail = segments[segments.length - 1];
          if (tail && tail.kind === "text") {
            segments[segments.length - 1] = { kind: "text", text: tail.text + event.content };
          } else {
            segments.push({ kind: "text", text: event.content });
          }
          return { ...m, content: m.content + event.content, segments };
        }),
      };

    case "tool_call_start":
      // update_plan is a control-plane event. Its user-facing representation
      // is the structured progress card emitted by plan_updated, never a
      // low-level tool card in the transcript.
      if (event.name === "update_plan") return state;
      return {
        ...state,
        messages: updateMessageById(state.messages, msgId, (m) => {
          const withTool = upsertToolCallOnMessage(m, {
            id: event.id,
            name: event.name,
            args: formatToolArgs(event.args),
            status: "running",
          });
          const segments = withTool.segments ?? [];
          // Re-announced ids (permission flow) must not duplicate the segment.
          if (segments.some((s) => s.kind === "tool" && s.toolCallId === event.id)) {
            return withTool;
          }
          return { ...withTool, segments: [...segments, { kind: "tool", toolCallId: event.id }] };
        }),
      };

    case "permission_request": {
      return {
        ...state,
        pendingPermission: {
          intentId: event.intent_id,
          toolCallId: event.tool_call_id,
          toolName: event.tool_name,
          args: event.args,
          expiresAt: event.expires_at,
        },
        messages: upsertToolCall(state.messages, msgId, {
          id: event.tool_call_id,
          name: event.tool_name,
          args: formatToolArgs(event.args),
          status: "waiting_permission",
        }),
      };
    }

    case "tool_result": {
      const nextStatus = event.status;
      return {
        ...state,
        pendingPermission:
          state.pendingPermission?.toolCallId === event.tool_call_id
            ? null
            : state.pendingPermission,
        messages: updateMessageById(state.messages, msgId, (m) => ({
          ...m,
          toolCalls: (m.toolCalls ?? []).map((tc) =>
            tc.id === event.tool_call_id
              ? {
                  ...tc,
                  result: event.content,
                  isError: event.is_error,
                  status: nextStatus,
                  metadata: event.metadata,
                }
              : tc,
          ),
        })),
      };
    }

    case "interrupted_usage":
    case "done": {
      return {
        ...state,
        transportDoneSucceeded: event.type === "done",
        inputTokenTotal: state.inputTokenTotal + event.input_tokens,
        outputTokenTotal: state.outputTokenTotal + event.output_tokens,
        messages: updateMessageById(state.messages, msgId, (message) => ({
          ...message,
          inputTokens: (message.inputTokens ?? 0) + event.input_tokens,
          outputTokens: (message.outputTokens ?? 0) + event.output_tokens,
        })),
      };
    }

    case "error": {
      const modelRoutesExhausted = isModelRouteExhaustedError(event.message);
      return {
        ...state,
        transportDoneSucceeded: false,
        messages: updateMessageById(state.messages, msgId, (m) => {
          if (modelRoutesExhausted) {
            const presentation = presentChatInvocationError(event.message);
            return {
              ...m,
              content: presentation.content,
              failureEvidence: presentation.failureEvidence,
            };
          }
          return {
            ...m,
            content: m.content + `\n\n${presentChatInvocationError(event.message).content}`,
          };
        }),
      };
    }

    case "runtime_error": {
      return {
        ...state,
        transportDoneSucceeded: false,
        messages: updateMessageById(state.messages, msgId, (message) => ({
          ...message,
          content: event.message,
          runtimeError: {
            code: event.code,
            endpointId: event.endpoint_id,
            recoverable: event.recoverable,
          },
        })),
      };
    }

    case "turn_settled": {
      const endedAt = Date.now();
      const currentRootTurnId = currentTurnOwnership(state.messages).rootTurnId;
      const settlesCurrentTurn =
        !event.root_turn_id ||
        !currentRootTurnId ||
        event.root_turn_id === currentRootTurnId;
      return {
        ...state,
        ...(settlesCurrentTurn ? { streaming: false, pendingPermission: null } : {}),
        messages: updateRootTurnMessages(
          state.messages,
          event.root_turn_id,
          msgId,
          (message) => {
            const objectiveStatus = message.turnActivity?.objectiveStatus;
            const waitingUserReleased =
              event.status === "waiting_user" &&
              Boolean(
                objectiveStatus &&
                SYSTEM_RELEASED_OBJECTIVE_STATUSES.includes(objectiveStatus),
              );
            const terminalForTurn =
              event.status === "completed" ||
              event.status === "cancelled" ||
              event.status === "system_incident" ||
              event.status === "objective_failed" ||
              event.status === "failed_setup" ||
              waitingUserReleased;
            const settled = message.durationMs == null
              ? { ...message, durationMs: Math.max(0, endedAt - message.createdAt) }
              : message;
            return terminalForTurn
              ? terminalizeTransientTools({ ...settled, turnSettledAt: endedAt })
              : settled;
          },
        ),
      };
    }

    case "context_usage":
      return {
        ...state,
        contextUsage: {
          used: event.used_tokens,
          limit: event.limit_tokens,
          maxLimit: event.max_limit_tokens ?? event.limit_tokens,
        },
      };

    case "context_compressed":
      return {
        ...state,
        compressionToast: {
          elidedCount: event.elided_count,
          tokensFreed: event.tokens_freed,
          id: Date.now(),
        },
      };

    case "transport_retry":
      return {
        ...state,
        messages: updateMessageById(state.messages, msgId, (m) => ({
          ...m,
          transportRetries: [
            ...(m.transportRetries ?? []),
            {
              label: event.label,
              attempt: event.attempt,
              maxAttempts: event.max_attempts,
              delayMs: event.delay_ms,
              reason: event.reason,
            },
          ],
        })),
      };

    case "steer_rejected": {
      // A rejected attachment has already been journaled. Never infer which
      // retry to suppress from the text, a transport error or settlement.
      if (
        !event.client_message_id?.trim() || !event.message_id?.trim() || !event.root_turn_id?.trim() ||
        currentTurnOwnership(state.messages).rootTurnId !== event.root_turn_id ||
        (event.source_root_turn_id != null && event.source_root_turn_id !== event.root_turn_id) ||
        state.messages.some((m) => m.id === event.message_id)
      ) return state;
      const matches = state.messages.filter((m) =>
        m.role === "user" && m.rootTurnId === event.root_turn_id &&
        m.steerClientMessageId === event.client_message_id,
      );
      if (matches.length !== 1 || !matches[0].steerPending) return state;
      return acknowledgeSteer(state, matches[0], event.message_id, true);
    }

    case "steer_applied": {
      // The original success protocol confirms the oldest exact text match.
      const pending = state.messages.find((m) => m.steerPending && m.content === event.content);
      return pending ? acknowledgeSteer(state, pending, event.message_id, false) : state;
    }

    case "completion_gate_action":
      // The completion gate is a control loop, not a chat participant. Recovery
      // and ready rounds change what the model does next; they change nothing
      // about what the user sees. The steps they produce stay in the timeline
      // like any other work — the last text segment is still the final answer,
      // because a recovery round always runs a tool before speaking again.
      if (event.kind === "recovery" || event.kind === "ready") {
        return state;
      }
      if (event.kind === "warning") {
        return {
          ...state,
          messages: updateMessageById(state.messages, msgId, (m) => ({
            ...m,
            gateActions: [...(m.gateActions ?? []), { kind: "warning", detail: event.detail }],
          })),
        };
      }
      if (event.kind === "turn_notice") {
        return {
          ...state,
          messages: updateMessageById(state.messages, msgId, (m) => ({
            ...m,
            gateActions: [
              ...(m.gateActions ?? []),
              { kind: "turn_notice", detail: event.detail },
            ],
          })),
        };
      }
      return state;

    case "tool_call_args_delta":
    case "tool_call_end":
      return state;
  }

  return state;
}

export function markPermissionResponse(
  state: ChatEventState,
  toolCallId: string,
  allow: boolean,
): ChatEventState {
  return {
    ...state,
    pendingPermission:
      state.pendingPermission?.toolCallId === toolCallId ? null : state.pendingPermission,
    messages: state.messages.map((m) => ({
      ...m,
      toolCalls: m.toolCalls?.map((tc) =>
        tc.id === toolCallId
          ? {
              ...tc,
              status: allow ? "running" : "denied",
              result: allow ? tc.result : "Denied by user",
              isError: allow ? tc.isError : true,
            }
          : tc,
      ),
    })),
  };
}

function upsertToolCall(
  messages: UIMessage[],
  msgId: string,
  toolCall: ToolCallState,
): UIMessage[] {
  return updateMessageById(messages, msgId, (message) =>
    upsertToolCallOnMessage(message, toolCall),
  );
}

function upsertToolCallOnMessage(
  message: UIMessage,
  toolCall: ToolCallState,
): UIMessage {
  const existing = message.toolCalls ?? [];
  const found = existing.some((tc) => tc.id === toolCall.id);
  return {
    ...message,
    toolCalls: found
      ? existing.map((tc) => (tc.id === toolCall.id ? { ...tc, ...toolCall } : tc))
      : [...existing, toolCall],
  };
}

export function formatToolArgs(args: unknown): string {
  if (typeof args === "string") {
    return args;
  }
  try {
    return JSON.stringify(args, null, 2);
  } catch {
    return String(args);
  }
}
