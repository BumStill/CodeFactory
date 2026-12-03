# CM-1：云端节点核心——飞书专用 bot、家庭白名单授权与云端无头执行

## 背景与用户决定（2026-11-27）

- 用户希望 CodeFactory 能在云端工作，并通过飞书 bot 接入。设计文档：`~/.codefactory/agent-tools/research/cloud-mode/2026-11-27-cloud-mode-design-v1.md`。
- 用户决定：
  1. **必须登录，且只通过 bot 接入**；现阶段仅家人可用。
  2. 像 OpenClaw 一样建立一个**专用飞书 bot**（企业自建应用）。
  3. 家人可进行对话、文件处理和云端写代码；**不可**推送 GitHub 或对外发送消息。
  4. 家人**无每日消费上限**：使用全局额度，直到额度用尽。
  5. 云端**不使用 GPT 订阅**，只使用 GPT API 和 DeepSeek。
  6. 用户不选择模型或 effort（自动选择属于 CM-2；本任务只预留接口并使用固定默认路由）。
- 部署目标：东京腾讯云轻量应用服务器，2 核 / 4 GB、Ubuntu 24.04，与生产基金项目服务共用。**本任务不接触服务器。** 发布后由编排方部署，因此本任务交付可部署产物和部署文档。
- 可复用组件：`src-tauri/crates/agent-loop`（平台无关循环：`ModelTransport` / `ToolBackend`）与 `src-tauri/crates/agent-headless`（独立二进制）。

## 规格

### CM1-R1 Cloud node service

- A new independently runnable cloud node (location is your choice, e.g. `src-tauri/crates/cloud-node` or a sidecar). It does not depend on Tauri or the desktop UI.
- Linux x86_64 build artifact plus a systemd unit (or container image) with memory/CPU limits (default ≤1.5 GB memory) so it cannot crowd out co-located services.
- Configuration and secrets come only from an environment file or secret file (permissions 600). The repo and logs never contain secrets.
- The service starts with only outbound connections and **no public HTTP listener**.

### CM1-R2 Feishu bot entry

- Receive events through Feishu's **long-connection (WebSocket) mode**, then reply with text, rich text, cards and files.
- Verify event signatures / decrypt events. Deduplicate events: the same event_id is handled only once.
- Reconnect with backoff after disconnects, with a structured event recorded for each.
- Private chats are supported; in group chats the bot responds only to @mentions. (Whether groups are open is a configuration switch, off by default.)

### CM1-R3 Identity and authorisation

- Identity is decided only by the Feishu `open_id`. Self-claims inside message content are never trusted.
- Roles: admin (configured open_id), member, visitor.
- When an unauthorised person sends a message: reply only "not activated, the admin has been notified"; send the admin **a private-chat approval card** (requester, first message truncated, time, approve/reject/block); notify for the same person at most once per 24 hours; process nothing else.
- After approval, store the member in the database with a validity period (permanent / 30 days / 7 days).
- Admin commands (natural language or card): list members, deactivate a member (takes effect immediately and aborts that member's running tasks), pause service (rejects every new non-admin task), resume service.
- **Only the admin's own open_id can approve.** A click from anyone else is rejected and audited.

### CM1-R4 Member permission boundary

- Members get conversation, file handling (attachments downloaded into their own workspace, results returned as Feishu files) and writing/running code in their own cloud workspace.
- Pushing to GitHub, sending outbound messages, accessing anything outside the node and deleting data outside the workspace are refused at the tool layer (refusal, not prompt wording) and audited.
- The admin's high-risk actions go through private-chat approval cards.

### CM1-R5 Workspace isolation

- Each member's workspace is `<data_root>/users/<open_id hash>/`; members cannot see each other's files.
- Tool execution is confined to that directory, with time, memory and output limits. Prefer OS-level isolation (container, namespace, or the existing M224 sandbox capability); state the choice and its strength in the PR.
- Default concurrency is 1 task (configurable); excess tasks queue, and the user is told which position they hold.

### CM1-R6 Doing the work

- Each conversation maps to a persistent cloud session (SQLite) that uses the agent-loop.
- Model access goes only through GPT API and DeepSeek (OpenAI-compatible endpoints, keys from R1's secret file). **The ChatGPT subscription is not wired up.**
- The fixed default route for this ticket: DeepSeek first, falling back to GPT API. Leave a `ModelRouter`-style interface for CM-2.
- Progress messages to the user use business wording and **never contain internal terms such as model name, effort, quota or retry**.

### CM1-R7 Quota exhaustion

- There is no per-member cap.
- When the global quota or provider balance runs out (402/429/insufficient balance and similar), tell the user plainly that it is used up and when it is expected to recover, then end the task in a clear terminal state. **Never** park the task in a limbo state.
- Record usage per person and per day, so the admin's "today's usage" command can show it.

### CM1-R8 Audit and recovery

- Write structured events for: authorisation changes, task start/end, refused actions, approvals and usage.
- After a restart, unfinished tasks either complete on their own or reach an explicit terminal state, and queued messages are not lost (aligned with the M287/M291 semantics).

## Tests (red first, then green; real entry points)

- Synthetic Feishu long-connection server (fixture): visitor message → admin receives an approval card → approve → member conversation succeeds. Non-admin approval click is refused. Duplicate event_id is handled only once. Reconnect after disconnect.
- Member trying to push to GitHub or send outbound messages: refused at the tool layer.
- Isolation: member A cannot read member B's files.
- Exhausted provider (fake 402/insufficient-balance): the user receives a clear message and the task reaches a terminal state.
- Restart recovery.
- Deactivating a member aborts that member's running task.
- Run the Linux build in CI (or explain the substitute evidence) and validate the systemd unit with `systemd-analyze verify`.

## Deliverables

- Deployment doc at `docs/ops/cloud-node-deploy.md`. It must cover:
  - how to create the Feishu self-built app: permission scopes; the long-connection mode;
  - which secrets the user fills in themselves and where;
  - install/upgrade/rollback commands;
  - resource limits and their impact on co-located services.
- The doc must not contain any real secrets, and must not contain the server address.

## Constraints

- Modify files only with edit_file / write_file.
- Do not change trust roots. Scenario gaps are only appended to `docs/testing/scenario-mappings.json`.
- Do not touch credentials, settings.json, other sessions' PRs, or any `merge-queue: hold` label.
- Do not connect to any real server and do not call the real Feishu API (use fixtures).
- Explain the purpose and risk of any new dependency (e.g. the official Feishu SDK) in the PR body.
- Large ticket: may be split into multiple PRs (e.g. ① service + Feishu gateway + authorisation, ② workspace isolation + execution + recovery). Each PR must be complete in its own right and carry its own R table.

## Roadmap

- **CM-2：自动模型与 effort 选择。** 在 CM-1 的 `ModelRouter` 接口上加入任务分类、自动路由和统一额度策略。
- **CM-3：扩展云端执行。** 增强大文件、Office 文件和长任务执行能力。
- **CM-4：本地节点。** Mac 主动连接云端，提供本地模型与管理员本人项目能力。
- **CM-5：PM 智能体飞书入口。** 让项目经理智能体通过飞书在云端或 Mac 节点调度工作会话。

## 发布后验收（由编排方执行）

- 编排方部署到服务器，并请用户自行填写 secrets。
- 家人的飞书账号申请 → 用户批准 → 对话和处理 Excel 文件均成功。
- 陌生人账号被拒绝，且用户只收到一次提醒。
- 共置基金服务的健康检查和响应时间不受影响。
