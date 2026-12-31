// SPDX-License-Identifier: Apache-2.0
//
// 可运行示例（`scripts/dispatch-task.mjs`）的验收：它必须说对协议、把安全规则
// 挡在连接之前，并把失败如实报出来（CF-HDE-R2/R3/R5）。
//
// 服务端在本进程内起，客户端用子进程跑，所以这里是真实的两条进程、真实的
// Unix socket 往返，而不是把逻辑再实现一遍。

import { test } from "node:test";
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";

const TOKEN = "a".repeat(64);
const SCRIPT = join(process.cwd(), "scripts/dispatch-task.mjs");

/** 跑一次示例脚本，收集退出码和输出。 */
function runExample(requestJson, env) {
  return new Promise((resolve) => {
    const child = spawn(process.execPath, [SCRIPT, requestJson], {
      env: { ...process.env, ...env },
    });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (chunk) => (stdout += chunk));
    child.stderr.on("data", (chunk) => (stderr += chunk));
    child.on("close", (code) => resolve({ code, stdout, stderr }));
  });
}

/** 起一个只关心协议形状的本地 stub 服务端，返回 {dir, connectionCount, close}。 */
function startStubServer(reply) {
  const dir = mkdtempSync(join(tmpdir(), "cf-dispatch-"));
  const socketPath = join(dir, "dispatch.sock");
  let connections = 0;
  const server = createServer((connection) => {
    connections++;
    let buffer = "";
    connection.on("data", (chunk) => {
      buffer += chunk;
      const newline = buffer.indexOf("\n");
      if (newline < 0) return;
      const envelope = JSON.parse(buffer.slice(0, newline));
      connection.end(`${JSON.stringify(envelope.auth === TOKEN && envelope.request
        ? reply(envelope.request)
        : { ok: false, error: { code: "unauthenticated" } })}\n`);
    });
  });
  return new Promise((resolve) => {
    server.listen(socketPath, () => {
      chmodSync(socketPath, 0o600);
      writeFileSync(join(dir, "dispatch.token"), TOKEN, { mode: 0o600 });
      resolve({
        dir,
        connectionCount: () => connections,
        close: () =>
          new Promise((done) => {
            server.close(() => {
              rmSync(dir, { recursive: true, force: true });
              done();
            });
          }),
      });
    });
  });
}

test("交付授权缺失时在连接之前就被拒绝（M48）", async () => {
  const result = await runExample(
    '{"operation":"send","session_id":"s-1","message":"please open a PR and merge it"}',
    { CODEFACTORY_DISPATCH_DIR: join(tmpdir(), "cf-dispatch-absent") },
  );
  assert.equal(result.code, 1);
  assert.match(result.stderr, /delivery_authorized must be explicit/);
});

test("未知操作不会被猜成最接近的那个", async () => {
  const result = await runExample('{"operation":"exec","cmd":"id"}', {
    CODEFACTORY_DISPATCH_DIR: join(tmpdir(), "cf-dispatch-absent"),
  });
  assert.equal(result.code, 1);
  assert.match(result.stderr, /unsupported operation/);
});

test("status_batch 只发送显式会话列表，拒绝空目标和未知字段", async () => {
  const requests = [];
  const server = await startStubServer((request) => {
    requests.push(request);
    return { ok: true, result: { mode: "snapshot", items: [] } };
  });
  try {
    const query = { operation: "status_batch", session_ids: ["s-b", "s-a"] };
    const send = (body) => runExample(JSON.stringify(body), { CODEFACTORY_DISPATCH_DIR: server.dir });
    const reply = await send(query);
    assert.equal(reply.code, 0, reply.stderr);
    assert.equal(JSON.parse(reply.stdout).result.mode, "snapshot");
    for (const extra of [{ session_ids: [] }, { session_ids: [" "] }, { session_ids: [1] }, { cursor: "old" }]) {
      assert.equal((await send({ ...query, ...extra })).code, 1);
    }
    assert.deepEqual(requests, [query]);
  } finally {
    await server.close();
  }
});

test("status_batch 对 1 和 200 个会话原样发送，0 和 201 个会话在连接前拒绝", async () => {
  const requests = [];
  const server = await startStubServer((request) => {
    requests.push(request);
    return { ok: true, result: { mode: "snapshot", items: [] } };
  });
  try {
    for (const [count, valid] of [[0, false], [1, true], [200, true], [201, false]]) {
      const input = {
        operation: "status_batch",
        session_ids: Array.from({ length: count }, (_, i) => `session-${i}`),
      };
      const before = server.connectionCount();
      const reply = await runExample(JSON.stringify(input), { CODEFACTORY_DISPATCH_DIR: server.dir });
      assert.equal(server.connectionCount() - before, valid ? 1 : 0, `数量 ${count} 的连接次数`);
      assert.deepEqual(requests.splice(0), valid ? [input] : [], `数量 ${count} 的请求内容`);
      assert.equal(reply.code, valid ? 0 : 1, `数量 ${count} 的退出码`);
      if (!valid) {
        assert.match(reply.stderr, /^invalid_request:/);
        assert.equal(reply.stdout, "");
      }
    }
  } finally {
    await server.close();
  }
});

test("status_delta 支持无游标、null 游标和字符串游标，拒绝非法游标与未知字段", async () => {
  const requests = [];
  const server = await startStubServer((request) => {
    requests.push(request);
    return request.cursor
      ? { ok: true, result: { mode: "delta", cursor: request.cursor, changed: [] } }
      : { ok: true, result: { mode: "snapshot", resnapshot_reason: "initial", cursor: "ep-1", items: [] } };
  });
  try {
    const send = (body) => runExample(JSON.stringify(body), { CODEFACTORY_DISPATCH_DIR: server.dir });
    const initial = { operation: "status_delta", session_ids: ["s-b", "s-a"] };
    const withNull = { operation: "status_delta", session_ids: ["s-b", "s-a"], cursor: null };
    const withCursor = { operation: "status_delta", session_ids: ["s-b", "s-a"], cursor: "ep-1" };
    const maxCursor = {
      operation: "status_delta",
      session_ids: Array.from({ length: 200 }, (_, i) => `s-${i}`),
      cursor: "x".repeat(128),
    };

    const r1 = await send(initial);
    assert.equal(r1.code, 0, r1.stderr);
    assert.equal(JSON.parse(r1.stdout).result.mode, "snapshot");

    const r2 = await send(withNull);
    assert.equal(r2.code, 0, r2.stderr);
    assert.equal(JSON.parse(r2.stdout).result.mode, "snapshot");

    const r3 = await send(withCursor);
    assert.equal(r3.code, 0, r3.stderr);
    assert.equal(JSON.parse(r3.stdout).result.mode, "delta");

    const r4 = await send(maxCursor);
    assert.equal(r4.code, 0, r4.stderr);
    assert.equal(JSON.parse(r4.stdout).result.mode, "delta");

    for (const bad of [
      { operation: "status_delta" },
      { operation: "status_delta", session_ids: [] },
      { operation: "status_delta", session_ids: [1] },
      { operation: "status_delta", session_ids: Array.from({ length: 201 }, (_, i) => `s-${i}`) },
      { operation: "status_delta", session_ids: [" "] },
      { operation: "status_delta", session_ids: ["s-a"], cursor: "" },
      { operation: "status_delta", session_ids: ["s-a"], cursor: "   " },
      { operation: "status_delta", session_ids: ["s-a"], cursor: " ep-1 " },
      { operation: "status_delta", session_ids: ["s-a"], cursor: "ep 1" },
      { operation: "status_delta", session_ids: ["s-a"], cursor: "ep\n1" },
      { operation: "status_delta", session_ids: ["s-a"], cursor: "ep\t1" },
      { operation: "status_delta", session_ids: ["s-a"], cursor: "ep\u00001" },
      { operation: "status_delta", session_ids: ["s-a"], cursor: "ep\u001b1" },
      { operation: "status_delta", session_ids: ["s-a"], cursor: "游标" },
      { operation: "status_delta", session_ids: ["s-a"], cursor: 123 },
      { operation: "status_delta", session_ids: ["s-a"], cursor: "x".repeat(129) },
      { operation: "status_delta", session_ids: ["s-a"], delivery_authorized: true },
      { operation: "status_delta", session_ids: ["s-a"], extra: 1 },
    ]) {
      const before = server.connectionCount();
      const reply = await send(bad);
      assert.equal(reply.code, 1, `should reject ${JSON.stringify(bad)}`);
      assert.equal(server.connectionCount(), before, `should reject before connect: ${JSON.stringify(bad)}`);
      assert.match(reply.stderr, /^invalid_request:/);
    }
    assert.deepEqual(requests, [initial, withNull, withCursor, maxCursor]);
  } finally {
    await server.close();
  }
});

test("真实 socket 往返：成功应答原样输出并以 0 退出", async () => {
  const server = await startStubServer((request) => ({
    ok: true,
    result: { echo: request.operation, session_id: request.session_id },
  }));
  try {
    const result = await runExample('{"operation":"status","session_id":"s-1"}', {
      CODEFACTORY_DISPATCH_DIR: server.dir,
    });
    assert.equal(result.code, 0);
    const reply = JSON.parse(result.stdout);
    assert.equal(reply.ok, true);
    assert.equal(reply.result.echo, "status");
    assert.equal(reply.result.session_id, "s-1");
  } finally {
    await server.close();
  }
});

test("失败应答不会被包装成成功", async () => {
  const server = await startStubServer(() => ({
    ok: false,
    error: { code: "not_found", message: "session not found" },
  }));
  try {
    const result = await runExample('{"operation":"status","session_id":"missing"}', {
      CODEFACTORY_DISPATCH_DIR: server.dir,
    });
    assert.equal(result.code, 1);
    assert.equal(JSON.parse(result.stdout).error.code, "not_found");
  } finally {
    await server.close();
  }
});

test("应用不在时给出明确错误，而不是谎报成功", async () => {
  const result = await runExample('{"operation":"stop"}', {
    CODEFACTORY_DISPATCH_DIR: join(tmpdir(), "cf-dispatch-absent"),
  });
  assert.equal(result.code, 2);
  assert.match(result.stderr, /unauthenticated/);
});
