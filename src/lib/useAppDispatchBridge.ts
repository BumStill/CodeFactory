// SPDX-License-Identifier: Apache-2.0
import { useChatStore } from "../stores/chat";
import type { Session } from "./tauri";
import { invoke } from "./tauri";
import { useDesktopDispatchBridge } from "./useDesktopDispatchBridge";
import { getUsageWindows, setUsageWindow, setSessionUsageWindowOverride } from "./modelUsageWindows";
import { getQuota, setQuotaCap } from "./subscriptionQuota";
import { dispatchSend, dispatchSetModel, dispatchSetPermission, dispatchStatus, dispatchStop } from "./dispatchActions";
import type { DurableDispatchReceipt } from "./dispatchActions";
import { markPermissionResponse } from "../stores/chatEvents";
import type { DispatchApproval } from "./desktopDispatch";

/** M83: app-owned receiver; no composer ref or page lifetime dependency. */
export function useAppDispatchBridge(showWorkspace: () => void): void {
  useDesktopDispatchBridge({ handlers: {
    getUsageWindows, setUsageWindow, setSessionUsageWindowOverride, getQuota, setQuotaCap,
    createAndSend: async ({ subscriptionOnly, clientRequestId, project, message, model, permissionMode, deliveryAuthorized, releaseUrgency }) => {
      if (subscriptionOnly && (!clientRequestId || model != null)) {
        throw new Error("subscription_only requires client_request_id and forbids model overrides");
      }
      const selected = model ? await dispatchSetModel({ model }) : null;
      const store = useChatStore.getState();
      // M200/R3: a keyed dispatch must be durable before it is sent, so a
      // repeated request reuses the same session instead of creating another.
      let session: Session;
      let rootTurnId: string | undefined;
      if (clientRequestId) {
        let reused: boolean;
        [session, rootTurnId, reused] = await invoke<[Session, string, boolean]>("materialize_dispatch_session", {
          clientRequestId, cwd: project, modelId: subscriptionOnly ? "" : (selected?.model ?? store.activeModel), firstMessage: message,
          ...(subscriptionOnly ? { subscriptionOnly: true } : {}),
        });
        if (reused) {
          const receipt = await invoke<DurableDispatchReceipt | null>("dispatch_delivery_receipt", {
            sessionId: session.id, rootTurnId, message,
          });
          if (!receipt?.turn_exists || receipt.session_id !== session.id ||
              receipt.root_turn_id !== rootTurnId || receipt.status !== "started") {
            throw new Error("DRAFT_MATERIALIZATION_RECEIPT_UNCONFIRMED");
          }
          return { session_id: session.id, model: session.model_id, status: receipt.status,
            next_at: receipt.next_at, delivery: { status: "delivered", into: "new_turn" } };
        }
        await store.loadSessions();
        await store.selectSession(session.id);
      } else {
        session = await store.createSession(project, selected?.model ?? store.activeModel);
      }
      if (permissionMode) await dispatchSetPermission({ sessionId: session.id, mode: permissionMode });
      // The durable row already IS the first message, so keyed dispatch resumes it.
      const receipt = await dispatchSend({ sessionId: session.id, message, mode: "steer", rootTurnId, deliveryAuthorized, releaseUrgency });
      return { ...receipt, model: session.model_id };
    },
    send: dispatchSend,
    setPermission: dispatchSetPermission,
    setModel: dispatchSetModel,
    switchSession: async ({ sessionId }) => {
      await useChatStore.getState().selectSession(sessionId);
      showWorkspace();
      return { session_id: sessionId };
    },
    stop: dispatchStop,
    cleanBuildCache: () => invoke("build_cache_cleanup"),
    listApprovals: async () => invoke<DispatchApproval[]>("list_pending_approvals"),
    listQueuedMessages: async ({ sessionId }) => invoke("list_queued_dispatch_message_history", {
      sessionId: sessionId ?? null,
    }),
    pmSend: async ({ project, requestId, message }) => invoke("pm_send", { project, requestId, message }),
    pmStatus: async ({ project }) => invoke("pm_status", { project }),
    pmListDecisions: async ({ project }) => invoke("pm_list_decisions", { project }),
    resolveApproval: async ({ approvalId, approve, note }) => {
      // Snapshot the original request, never the currently selected session.
      const matches = Object.entries(useChatStore.getState().runtime)
        .filter(([, runtime]) => runtime.pendingPermission?.intentId === approvalId);
      const [sessionId, original] = matches.length === 1 ? matches[0] : [];
      const pending = original?.pendingPermission;
      // M265: 判定和说明走同一次调用 —— 拒绝的理由不需要再另发一条消息。
      await invoke(
        "respond_to_permission",
        note ? { intentId: approvalId, allow: approve, note } : { intentId: approvalId, allow: approve },
      );
      if (sessionId && pending) {
        useChatStore.setState((state) => {
          const current = state.runtime[sessionId];
          // A result, replacement prompt or session removal may have won the race.
          if (current?.pendingPermission !== pending || pending.intentId !== approvalId) return state;
          return { runtime: { ...state.runtime, [sessionId]: {
            ...current,
            ...markPermissionResponse(current, pending.toolCallId, approve),
            revision: current.revision + 1,
          } } };
        });
      }
      return { approval_id: approvalId, approved: approve, note: note ?? null };
    },
    closeObjective: async ({ sessionId, outcome, objectiveId }) => {
      const result = await invoke("close_objective", { sessionId, outcome, objectiveId });
      await useChatStore.getState().loadSessions();
      return result;
    },
    status: dispatchStatus,
  } });
}
