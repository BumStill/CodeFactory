// SPDX-License-Identifier: Apache-2.0
//
// 本地派单入口的前端验收：每条 CF-HDE-R6 能力都必须落到一个界面动作上，
// 而 CF-HDE-R2/R3 的反例必须在**到达**那个动作之前就被拒绝。

import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { describe, expect, it, vi } from "vitest";
import { invoke } from "./tauri";
vi.mock("./tauri", () => ({ invoke: vi.fn(async () => ({})) }));

import {
  applyDispatchRequest,
  dispatchReplyArgs,
  DEFAULT_DISPATCH_SEND_MODE,
  DISPATCH_PERMISSION_MODES,
  DISPATCH_REQUEST_EVENT,
  DISPATCH_SEND_MODES,
  type DispatchHandlers,
  type DispatchRequestEvent,
} from "./desktopDispatch";
import { DispatchRequestError } from "./dispatchErrors";

function request(operation: string, body: Record<string, unknown> = {}): DispatchRequestEvent {
  return { request_id: "req-1", operation, request: body };
}

function stubHandlers(): DispatchHandlers & { calls: string[] } {
  const calls: string[] = [];
  const record = (name: string) => async (...args: unknown[]) => {
    calls.push(name);
    return { name, args };
  };
  return {
    calls,
    createAndSend: record("createAndSend") as DispatchHandlers["createAndSend"],
    send: record("send") as DispatchHandlers["send"],
    setPermission: record("setPermission") as DispatchHandlers["setPermission"],
    closeObjective: record("closeObjective") as DispatchHandlers["closeObjective"],
    status: record("status") as DispatchHandlers["status"],
    setModel: record("setModel") as DispatchHandlers["setModel"],
    switchSession: record("switchSession") as DispatchHandlers["switchSession"],
    stop: record("stop") as DispatchHandlers["stop"],
    listApprovals: async () => {
      calls.push("listApprovals");
      return [{ approvalId: "a-1", toolName: "bash", sessionId: "s-1" }];
    },
    resolveApproval: record("resolveApproval") as DispatchHandlers["resolveApproval"],
  };
}

describe("PDH-1 machine-local dispatch", () => {
  it.each([undefined, "C:/synthetic/legacy-repo"])("routes all three PM operations with legacy project %s", async (project) => {
    const pmSend = vi.fn(async () => "receipt");
    const pmStatus = vi.fn(async () => ({ items: [] }));
    const pmListDecisions = vi.fn(async () => []);
    const handlers = { ...stubHandlers(), pmSend, pmStatus, pmListDecisions };
    const body = project === undefined ? {} : { project };
    expect((await applyDispatchRequest(request("pm_send", { ...body, message: "Review the queue" }), handlers)).ok).toBe(true);
    expect(pmSend.mock.calls).toEqual([[{ project, requestId: "req-1", message: "Review the queue" }]]);
    expect((await applyDispatchRequest(request("pm_status", body), handlers)).ok).toBe(true);
    expect(pmStatus.mock.calls).toEqual([[{ project }]]);
    expect((await applyDispatchRequest(request("pm_list_decisions", body), handlers)).ok).toBe(true);
    expect(pmListDecisions.mock.calls).toEqual([[{ project }]]);
  });

  it("rejects a malformed legacy project before calling the PM handler", async () => {
    const pmSend = vi.fn(async () => "receipt");
    const result = await applyDispatchRequest(request("pm_send", { project: 42, message: "Review the queue" }), { ...stubHandlers(), pmSend });
    expect(result.ok).toBe(false);
    expect(pmSend).not.toHaveBeenCalled();
  });
});

describe("M137 release urgency", () => {
  it.each(["create_and_send", "send"])("%s forwards every supported urgency and rejects invalid values", async (operation) => {
    for (const release_urgency of ["immediate", "default", "hold"]) {
      const handler = vi.fn(async () => null);
      const handlers = { ...stubHandlers(), createAndSend: handler, send: handler };
      const result = await applyDispatchRequest(request(operation, { project: "/synthetic/project", session_id: "synthetic-session", message: "go", delivery_authorized: true, release_urgency }), handlers);
      expect(result.ok).toBe(true);
      expect(handler).toHaveBeenCalledWith(expect.objectContaining({ releaseUrgency: release_urgency }));
    }
    for (const release_urgency of ["soon", "", null, 42]) {
      const handler = vi.fn(async () => null);
      const result = await applyDispatchRequest(request(operation, { project: "/synthetic/project", session_id: "synthetic-session", message: "go", delivery_authorized: true, release_urgency }), { ...stubHandlers(), createAndSend: handler, send: handler });
      expect(result.ok).toBe(false);
      expect(handler).not.toHaveBeenCalled();
    }
  });
});

describe("本地派单入口的前端路由", () => {
  it("每条 CF-HDE-R6 能力都能在后台被调到（不需要菜单、坐标点击或解锁）", async () => {
    const handlers = stubHandlers();
    const cases: [DispatchRequestEvent, string][] = [
      [request("set_model", { session_id: "s-1", model: "deepseek/v4" }), "setModel"],
      [request("set_model", { model: "deepseek/v4" }), "setModel"],
      [request("switch_session", { session_id: "s-2" }), "switchSession"],
      [request("stop", {}), "stop"],
      [request("list_approvals"), "listApprovals"],
      [request("resolve_approval", { approval_id: "a-1", approve: true }), "resolveApproval"],
      [request("close_objective", { session_id: "s-1", outcome: "accepted" }), "closeObjective"],
    ];
    for (const [event, expected] of cases) {
      const outcome = await applyDispatchRequest(event, handlers);
      expect(outcome.ok, `${event.operation} 应该成功`).toBe(true);
      expect(handlers.calls[handlers.calls.length - 1]).toBe(expected);
    }
  });

  // CF-CLOSEOUT / M84：结案是一条**显式**的验收决定。派单入口不能替用户猜，
  // 除了 "accepted" 之外的 outcome 必须在到达处理器之前被拒绝。
  it("结案只接受明确 accepted，其它 outcome 在前端就被拒绝", async () => {
    const handlers = stubHandlers();
    for (const outcome of ["failed", "cancelled", "accepted "]) {
      const result = await applyDispatchRequest(
        request("close_objective", { session_id: "s-1", outcome }),
        handlers,
      );
      expect(result.ok, `outcome=${outcome} 必须被拒绝`).toBe(false);
    }
    expect(handlers.calls).not.toContain("closeObjective");
    const accepted = await applyDispatchRequest(
      request("close_objective", { session_id: "s-1", outcome: "accepted" }),
      handlers,
    );
    expect(accepted.ok).toBe(true);
    expect(handlers.calls[handlers.calls.length - 1]).toBe("closeObjective");
  });

  it("同一会话有多条待验收记录时，派单入口把显式 objective_id 传给处理器", async () => {
    const seen: Array<{ sessionId: string; outcome: string; objectiveId?: string }> = [];
    const handlers: DispatchHandlers = {
      ...stubHandlers(),
      closeObjective: async (input) => {
        seen.push(input);
        return { ok: true };
      },
    };
    const withId = await applyDispatchRequest(
      request("close_objective", {
        session_id: "s-1",
        outcome: "accepted",
        objective_id: "objective-3749ff64",
      }),
      handlers,
    );
    expect(withId.ok).toBe(true);
    expect(seen[0]).toEqual({
      sessionId: "s-1",
      outcome: "accepted",
      objectiveId: "objective-3749ff64",
    });

    const without = await applyDispatchRequest(
      request("close_objective", { session_id: "s-1", outcome: "accepted" }),
      handlers,
    );
    expect(without.ok).toBe(true);
    expect(seen[1]).toEqual({ sessionId: "s-1", outcome: "accepted", objectiveId: undefined });

    const blank = await applyDispatchRequest(
      request("close_objective", {
        session_id: "s-1",
        outcome: "accepted",
        objective_id: "   ",
      }),
      handlers,
    );
    expect(blank.ok).toBe(false);
    if (!blank.ok) expect(blank.error.message).toContain("objective_id");
    expect(seen).toHaveLength(2);
  });

  it("没有结案处理器的旧版接收端会明确报错，而不是静默成功", async () => {
    const { closeObjective: _omitted, ...withoutClose } = stubHandlers();
    const result = await applyDispatchRequest(
      request("close_objective", { session_id: "s-1", outcome: "accepted" }),
      withoutClose,
    );
    expect(result.ok).toBe(false);
    if (!result.ok) expect(result.error.message).toContain("close_objective");
  });

  it("创建并发送、发送、设置权限、查询状态都走各自的处理器", async () => {
    const handlers = stubHandlers();
    expect(
      (
        await applyDispatchRequest(
          request("create_and_send", {
            project: "/tmp/p",
            message: "fix #590",
            model: "deepseek/v4",
            permission_mode: "trusted",
            delivery_authorized: true,
          }),
          handlers,
        )
      ).ok,
    ).toBe(true);
    expect(handlers.calls[handlers.calls.length - 1]).toBe("createAndSend");

    expect(
      (await applyDispatchRequest(
        request("send", { session_id: "s-1", message: "go", delivery_authorized: false }),
        handlers,
      )).ok,
    ).toBe(true);
    expect(handlers.calls[handlers.calls.length - 1]).toBe("send");

    expect(
      (
        await applyDispatchRequest(
          request("set_permission", { session_id: "s-1", permission_mode: "trusted" }),
          handlers,
        )
      ).ok,
    ).toBe(true);
    expect(handlers.calls[handlers.calls.length - 1]).toBe("setPermission");

    expect(
      (await applyDispatchRequest(request("status", { session_id: "s-1" }), handlers)).ok,
    ).toBe(true);
    expect(handlers.calls[handlers.calls.length - 1]).toBe("status");
  });

  it("M286 list_models 复用 Tauri 目录命令并默认 openai 端点", async () => {
    const handlers = stubHandlers();
    const invokeMock = vi.mocked(invoke);
    invokeMock.mockResolvedValueOnce([{ id: "gpt-6.1-terra", pricing: { prompt: "0.5", completion: "2" } }]);
    const outcome = await applyDispatchRequest(request("list_models"), handlers);
    expect(outcome).toEqual({ ok: true, result: [{ id: "gpt-6.1-terra", pricing: { prompt: "0.5", completion: "2" } }] });
    expect(invokeMock).toHaveBeenCalledWith("list_models", { endpointName: "openai" });
    invokeMock.mockResolvedValueOnce([]);
    const explicit = await applyDispatchRequest(request("list_models", { endpoint: "openai-secondary" }), handlers);
    expect(explicit.ok).toBe(true);
    expect(invokeMock).toHaveBeenLastCalledWith("list_models", { endpointName: "openai-secondary" });
    const bad = await applyDispatchRequest(request("list_models", { endpoint: " " }), handlers);
    expect(bad.ok).toBe(false);
  });

  it("交付授权缺失时请求被拒绝，且不会碰到任何界面动作（M48）", async () => {
    const handlers = stubHandlers();
    const outcome = await applyDispatchRequest(
      request("send", { session_id: "s-1", message: "open a PR and merge it" }),
      handlers,
    );
    expect(outcome.ok).toBe(false);
    if (!outcome.ok) expect(outcome.error.code).toBe("invalid_request");
    expect(handlers.calls).toHaveLength(0);
  });

  it("审批不带隐式默认值：approve 必须是显式布尔", async () => {
    const handlers = stubHandlers();
    const outcome = await applyDispatchRequest(
      request("resolve_approval", { approval_id: "a-1" }),
      handlers,
    );
    expect(outcome.ok).toBe(false);
    expect(handlers.calls).toHaveLength(0);
  });

  it("拒绝的审批原样转达为拒绝，不会变成放行", async () => {
    const handlers = stubHandlers();
    const resolve = vi.fn(async () => ({}));
    const outcome = await applyDispatchRequest(
      request("resolve_approval", { approval_id: "a-1", approve: false }),
      { ...handlers, resolveApproval: resolve },
    );
    expect(outcome.ok).toBe(true);
    expect(resolve).toHaveBeenCalledWith({ approvalId: "a-1", approve: false });
  });

  it("未知动作被拒绝而不是猜一个最接近的动作", async () => {
    const handlers = stubHandlers();
    for (const event of [
      request("exec", { cmd: "id" }),
      request("focus_main_display"),
      request("tcp://127.0.0.1:1234"),
    ]) {
      const outcome = await applyDispatchRequest(event, handlers);
      expect(outcome.ok, `${event.operation} 不能被接受`).toBe(false);
    }
    expect(handlers.calls).toHaveLength(0);
  });

  it("非法权限模式 / 空字段在到达界面动作之前被拒绝", async () => {
    const handlers = stubHandlers();
    const bad = [
      request("set_permission", { session_id: "s-1", permission_mode: "godmode" }),
      request("set_permission", { session_id: "", permission_mode: "trusted" }),
      request("send", { session_id: "s-1", message: "  ", delivery_authorized: false }),
      request("set_model", { model: "" }),
    ];
    for (const event of bad) {
      const outcome = await applyDispatchRequest(event, handlers);
      expect(outcome.ok, JSON.stringify(event)).toBe(false);
    }
    expect(handlers.calls).toHaveLength(0);
  });

  it("处理器抛错时返回结构化失败，绝不谎报成功", async () => {
    const handlers = stubHandlers();
    const outcome = await applyDispatchRequest(request("status", { session_id: "s-1" }), {
      ...handlers,
      status: async () => {
        throw new Error("session not found");
      },
    });
    expect(outcome.ok).toBe(false);
    if (!outcome.ok) {
      expect(outcome.error.code).toBe("internal");
      expect(outcome.error.message).toBe("The app could not complete this request.");
    }
  });

  it("回给原生侧的应答形状与 dispatch_reply 的参数一致", () => {
    expect(dispatchReplyArgs("req-1", { ok: true, result: { pr_number: 590 } })).toEqual({
      requestId: "req-1",
      ok: true,
      result: { pr_number: 590 },
    });
    expect(
      dispatchReplyArgs("req-2", {
        ok: false,
        error: { code: "invalid_request", message: "nope" },
      }),
    ).toEqual({
      requestId: "req-2",
      ok: false,
      error: { code: "invalid_request", message: "nope" },
    });
  });
});

describe("CF-HDE-R0 / R7：结构化失败原样上报", () => {
  it("会话定位不到时回复 not_found，而不是塌成 internal", async () => {
    const handlers = stubHandlers();
    handlers.send = async () => {
      throw new DispatchRequestError("not_found", "unknown session s-9");
    };
    const outcome = await applyDispatchRequest(
      request("send", { session_id: "s-9", message: "go", delivery_authorized: false }),
      handlers,
    );
    expect(outcome).toEqual({
      ok: false,
      error: { code: "not_found", message: "unknown session s-9" },
    });
  });

  it("送达失败时回复 delivery_failed，绝不回 ok", async () => {
    const handlers = stubHandlers();
    handlers.send = async () => {
      throw new DispatchRequestError("delivery_failed", "session s-1 did not start a new turn");
    };
    const outcome = await applyDispatchRequest(
      request("send", { session_id: "s-1", message: "go", delivery_authorized: false }),
      handlers,
    );
    expect(outcome.ok).toBe(false);
    expect(outcome.ok ? null : outcome.error.code).toBe("delivery_failed");
  });
});

describe("CF-HDE-R8：send 的方向（steer / queue）", () => {
  it("省略 mode 时默认 steer（界面不加修饰键按 Enter 的语义）", async () => {
    const handlers = stubHandlers();
    await applyDispatchRequest(
      request("send", { session_id: "s-1", message: "go", delivery_authorized: false }),
      handlers,
    );
    const call = handlers.calls.find((name) => name === "send");
    expect(call).toBe("send");
    expect(DEFAULT_DISPATCH_SEND_MODE).toBe("steer");
  });

  it("显式 mode 只有两个合法取值，猜错方向会被拒绝", async () => {
    const handlers = stubHandlers();
    for (const mode of DISPATCH_SEND_MODES) {
      const outcome = await applyDispatchRequest(
        request("send", { session_id: "s-1", message: "go", delivery_authorized: false, mode }),
        handlers,
      );
      expect(outcome.ok, `mode=${mode} 应该被接受`).toBe(true);
    }
    const bad = await applyDispatchRequest(
      request("send", { session_id: "s-1", message: "go", delivery_authorized: false, mode: "shout" }),
      handlers,
    );
    expect(bad.ok).toBe(false);
    expect(bad.ok ? null : bad.error.code).toBe("invalid_request");
  });
});

describe("与原生侧逐字对齐（跨语言交叉断言）", () => {
  const rust = readFileSync(
    resolve(process.cwd(), "src-tauri/src/headless_dispatch.rs"),
    "utf8",
  );

  it("事件名和权限模式两边一致", () => {
    expect(rust).toContain(`"${DISPATCH_REQUEST_EVENT}"`);
    for (const mode of DISPATCH_PERMISSION_MODES) {
      expect(rust).toContain(`"${mode}"`);
    }
  });

  it("每个操作名都在原生协议里存在", () => {
    for (const operation of [
      "create_and_send",
      "send",
      "set_permission",
      "status",
      "set_model",
      "switch_session",
      "stop",
      "list_approvals",
      "resolve_approval",
      "focus_main_display",
    ]) {
      expect(rust, `${operation} 在原生侧不存在`).toContain(`"${operation}"`);
    }
  });

  it("交付授权在原生侧同样是必需字段（没有 serde 默认值）", () => {
    expect(rust).toContain("delivery_authorized: bool");
    expect(rust).not.toContain("delivery_authorized: bool =");
    expect(rust).toContain("deny_unknown_fields");
  });
});
