#!/usr/bin/env node
// SPDX-License-Identifier: Apache-2.0
//
// 本地派单入口的可运行示例（CF-HDE-R5）。
//
// 用法：
//   node scripts/dispatch-task.mjs '<请求 JSON>'
//   node scripts/dispatch-task.mjs -            # 从 stdin 读请求
//
// 安全边界（和原生侧同一套规则，这里再挡一层，避免把注定失败的请求发出去）：
//   * 交付授权只能来自结构化字段 `delivery_authorized`，绝不从消息文字推断；
//   * 请求体必须正好是协议认识的那些字段；
//   * 只连本机 Unix domain socket，不用任何网络地址。

import { constants, openSync, fstatSync, readSync, closeSync } from "node:fs";
import { connect } from "node:net";
import { homedir } from "node:os";
import { dirname, join } from "node:path";

const OPERATIONS = new Set([
  "create_and_send",
  "send",
  "set_permission",
  "status",
  "status_batch",
  "status_delta",
  "set_model",
  "switch_session",
  "stop",
  "list_approvals",
  "resolve_approval",
  "focus_main_display",
  "clean_build_cache",
  "get_usage_windows",
  "set_usage_window",
  "set_session_usage_window_override",
  "get_quota",
  "set_quota_cap",
]);

const PERMISSION_MODES = new Set(["safe", "standard", "trusted"]);

/// CF-HDE-R8：`send` 的方向。省略即 `steer`（界面不加修饰键按 Enter 的语义）。
/// 只有这两个取值——猜错方向等于用户以为在插话、其实在排队。
const SEND_MODES = new Set(["steer", "queue"]);

const MESSAGE_OPERATIONS = new Set(["create_and_send", "send"]);

function fail(code, message) {
  console.error(`${code}: ${message}`);
  process.exit(1);
}

/** 与原生协议一致的字段校验：不合法就根本不发出去。 */
function validate(request) {
  if (request === null || typeof request !== "object" || Array.isArray(request)) {
    fail("invalid_request", "the request must be a JSON object");
  }
  const operation = request.operation;
  if (typeof operation !== "string" || !OPERATIONS.has(operation)) {
    fail("invalid_request", `unsupported operation: ${String(operation)}`);
  }
  if (operation === "status_batch") {
    const ids = request.session_ids;
    if (!Array.isArray(ids) || !ids.length || ids.length > 200 ||
        ids.some((id) => typeof id !== "string" || !id.trim()) ||
        Object.keys(request).some((key) => !["operation", "session_ids"].includes(key))) {
      fail("invalid_request", "status_batch requires only 1 to 200 explicit session_ids");
    }
  }
  if (operation === "status_delta") {
    const ids = request.session_ids;
    if (!Array.isArray(ids) || !ids.length || ids.length > 200 ||
        ids.some((id) => typeof id !== "string" || !id.trim()) ||
        Object.keys(request).some((key) => !["operation", "session_ids", "cursor"].includes(key))) {
      fail("invalid_request", "status_delta requires 1 to 200 explicit session_ids and optional cursor");
    }
    if (request.cursor !== undefined && request.cursor !== null) {
      if (typeof request.cursor !== "string" || !/^[\x21-\x7e]{1,128}$/.test(request.cursor)) {
        fail("invalid_request", "cursor must be 1 to 128 printable non-whitespace ASCII characters");
      }
    }
  }
  if (MESSAGE_OPERATIONS.has(operation)) {
    if (typeof request.message !== "string" || !request.message.trim()) {
      fail("invalid_request", "message must be a non-empty string");
    }
    if (typeof request.delivery_authorized !== "boolean") {
      // 写得再像"请合并这个 PR"也没用：授权只能来自这个字段。
      fail("invalid_request", "delivery_authorized must be explicit");
    }
  }
  if (operation === "set_permission" && !PERMISSION_MODES.has(request.permission_mode)) {
    fail("invalid_request", "permission_mode must be safe, standard or trusted");
  }
  // CF-HDE-R8: 只有 steer（插话引导当前执行）/ queue（本轮结束后再发）两种方向。
  // 省略则按 steer 处理，与原生侧的 `SEND_MODES` 是同一套取值。
  if (operation === "send" && request.mode !== undefined && !SEND_MODES.has(request.mode)) {
    fail("invalid_request", "mode must be steer or queue");
  }
  if (operation === "resolve_approval" && typeof request.approve !== "boolean") {
    fail("invalid_request", "approve must be explicit");
  }
  if (operation !== "list_approvals" && operation !== "focus_main_display") {
    if (typeof request.session_id === "string" && !request.session_id.trim()) {
      fail("invalid_request", "session_id must not be empty");
    }
  }
  if (operation === "set_quota_cap") {
    if (typeof request.endpoint !== "string" || !request.endpoint.trim()) {
      fail("invalid_request", "endpoint must be a non-empty string");
    }
    const keys = ["five_hour_percent", "weekly_percent"];
    if (!keys.some((key) => key in request)) fail("invalid_request", "at least one quota cap must be supplied");
    for (const key of keys) {
      if (key in request && (!Number.isInteger(request[key]) || request[key] < 1 || request[key] > 100)) {
        fail("invalid_request", `${key} must be an integer from 1 to 100`);
      }
    }
    if (Object.keys(request).some((key) => !["operation", "endpoint", ...keys].includes(key))) {
      fail("invalid_request", "unknown quota field");
    }
  }
  if (operation === "get_quota" && Object.keys(request).some((key) => key !== "operation")) {
    fail("invalid_request", "get_quota takes no fields");
  }
  return request;
}

function socketPath() {
  const base =
    process.env.CODEFACTORY_DISPATCH_DIR ??
    (process.platform === "darwin"
      ? join(homedir(), "Library/Application Support/com.codefactory.app")
      : join(homedir(), ".config/com.codefactory.app"));
  return join(base, "dispatch.sock");
}

function readToken(path) {
  const fd = openSync(join(dirname(path), "dispatch.token"), constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
  try {
    const stat = fstatSync(fd);
    if (!stat.isFile() || stat.uid !== process.getuid() || (stat.mode & 0o777) !== 0o600 || stat.size !== 64) {
      throw new Error("invalid token file");
    }
    const bytes = Buffer.alloc(65);
    const length = readSync(fd, bytes);
    const token = bytes.toString("ascii", 0, length);
    if (length !== 64 || !/^[0-9a-f]{64}$/.test(token)) throw new Error("invalid token");
    return token;
  } finally {
    closeSync(fd);
  }
}

async function readStdin() {
  const chunks = [];
  for await (const chunk of process.stdin) chunks.push(chunk);
  return Buffer.concat(chunks).toString("utf8");
}

async function main() {
  const arg = process.argv[2];
  if (arg === undefined) {
    fail("invalid_request", "usage: node scripts/dispatch-task.mjs '<request json>' | -");
  }
  const raw = arg === "-" ? await readStdin() : arg;
  let parsed;
  try {
    parsed = JSON.parse(raw);
  } catch (error) {
    fail("invalid_request", `request is not valid JSON: ${error.message}`);
  }
  const request = validate(parsed);
  const path = socketPath();
  let auth;
  try {
    auth = readToken(path);
  } catch {
    console.error("unauthenticated: no usable dispatch token; start or update CodeFactory");
    process.exit(2);
  }

  const response = await new Promise((resolve) => {
    const socket = connect(path);
    let buffer = "";
    socket.on("connect", () => socket.write(`${JSON.stringify({ auth, request })}\n`));
    socket.on("data", (chunk) => {
      buffer += chunk.toString("utf8");
      if (buffer.includes("\n")) {
        socket.end();
        resolve(buffer.trim());
      }
    });
    socket.on("error", (error) => {
      console.error(
        `internal: CodeFactory is not accepting local tasks (${path}): ${error.message}`,
      );
      process.exit(2);
    });
  });

  let reply;
  try {
    reply = JSON.parse(response);
  } catch (error) {
    console.error(`internal: malformed reply from the app: ${error.message}`);
    process.exit(2);
  }
  console.log(JSON.stringify(reply, null, 2));
  process.exit(reply.ok ? 0 : 1);
}

await main();
