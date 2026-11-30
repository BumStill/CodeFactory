# CodeFactory 云端节点部署

本文只描述 CM-1 云端节点的部署与回滚，不包含服务器地址或真实 secret。节点通过飞书长连接主动出站，不监听公网 HTTP 端口。

## 1. 创建飞书企业自建应用

1. 在飞书开放平台创建“企业自建应用”，启用机器人能力。
2. 申请并由管理员批准以下最小权限：读取机器人接收的私聊与群聊消息、读取消息中的资源文件、以机器人身份发送消息、卡片与文件、读取交互卡片回调中的用户身份。
3. 在事件订阅中选择“使用长连接接收事件”，订阅消息接收与卡片交互事件；不要配置公网回调 URL。
4. 设置应用可用范围。CM-1 仍会以事件里的 `open_id` 执行独立白名单校验，昵称和消息内自述身份均不可信。
5. 从凭据页取得 App ID、App Secret、Verification Token 与 Encrypt Key。由用户在服务器上填写；不要把它们提交到仓库、命令历史或日志。

## 2. 构建 Linux x86_64 产物

在 Linux x86_64 构建机或 CI 中执行：

```bash
CARGO_TARGET_DIR="$PWD/.codefactory-cache/cargo-target-cm1-linux" cargo build \
  --manifest-path src-tauri/Cargo.toml \
  --package codefactory-cloud-node \
  --release \
  --target x86_64-unknown-linux-gnu
```

产物为 `.codefactory-cache/cargo-target-cm1-linux/x86_64-unknown-linux-gnu/release/codefactory-cloud-node`。发布包同时包含 `deploy/cloud-node/codefactory-cloud-node.service`。

## 3. 安装

```bash
sudo useradd --system --home /var/lib/codefactory-cloud-node --shell /usr/sbin/nologin codefactory-cloud
sudo install -d -o codefactory-cloud -g codefactory-cloud -m 0700 /var/lib/codefactory-cloud-node
sudo install -d -o root -g root -m 0755 /opt/codefactory-cloud-node /etc/codefactory-cloud-node
sudo install -o root -g root -m 0755 codefactory-cloud-node /opt/codefactory-cloud-node/codefactory-cloud-node
sudo install -o root -g root -m 0644 codefactory-cloud-node.service /etc/systemd/system/codefactory-cloud-node.service
sudo install -o root -g root -m 0600 env /etc/codefactory-cloud-node/env
sudo systemd-analyze verify /etc/systemd/system/codefactory-cloud-node.service
sudo systemctl daemon-reload
sudo systemctl enable --now codefactory-cloud-node.service
```

`env` 必须由用户自行填写，且权限必须为 `0600`：

```dotenv
FEISHU_APP_ID=fill-me
FEISHU_APP_SECRET=fill-me
FEISHU_VERIFICATION_TOKEN=fill-me
FEISHU_ENCRYPT_KEY=fill-me
ADMIN_OPEN_ID=fill-me
DATA_ROOT=/var/lib/codefactory-cloud-node
DEEPSEEK_BASE_URL=https://api.deepseek.com/v1
DEEPSEEK_API_KEY=fill-me
DEEPSEEK_MODEL=fill-me
OPENAI_BASE_URL=https://api.openai.com/v1
OPENAI_API_KEY=fill-me
OPENAI_MODEL=fill-me
GROUPS_ENABLED=false
MAX_CONCURRENCY=1
COMMAND_TIMEOUT_SEC=120
COMMAND_OUTPUT_LIMIT_BYTES=1000000
```

没有 ChatGPT 订阅配置项。默认路由固定为 DeepSeek 优先、GPT API 回落。

## 4. 升级

```bash
sudo systemctl stop codefactory-cloud-node.service
sudo cp /opt/codefactory-cloud-node/codefactory-cloud-node /opt/codefactory-cloud-node/codefactory-cloud-node.previous
sudo install -o root -g root -m 0755 codefactory-cloud-node /opt/codefactory-cloud-node/codefactory-cloud-node
sudo systemctl start codefactory-cloud-node.service
sudo systemctl --no-pager --full status codefactory-cloud-node.service
```

升级不会覆盖 `/etc/codefactory-cloud-node/env` 或 `/var/lib/codefactory-cloud-node`。启动时未完成的任务进入明确的 `interrupted` 终态，持久队列与会话保留在 SQLite 中。

## 5. 回滚

```bash
sudo systemctl stop codefactory-cloud-node.service
sudo cp /opt/codefactory-cloud-node/codefactory-cloud-node.previous /opt/codefactory-cloud-node/codefactory-cloud-node
sudo systemctl start codefactory-cloud-node.service
sudo systemctl --no-pager --full status codefactory-cloud-node.service
```

回滚前保留数据目录快照。若新版本包含未来 schema 迁移，应按对应发布说明选择兼容版本；CM-1 只创建向后兼容的新表。

## 6. 资源限制与共置影响

systemd unit 设置 `MemoryMax=1536M`、`MemoryHigh=1280M`、`CPUQuota=100%`、`TasksMax=128`，默认并发为 1。它限制节点最多使用约一个 CPU 核和 1.5 GiB 内存，避免挤占共置服务；代价是大任务会排队，达到内存上限的子进程会失败并被记录，而不是侵占整机资源。

执行隔离采用 systemd 的 OS 级服务沙箱：`NoNewPrivileges`、`PrivateTmp`、`PrivateDevices`、`ProtectSystem=strict`、`ProtectHome=true`，仅数据目录可写。其强度高于提示词约束，但不是每任务独立容器；CM-1 同时在工具层做每用户哈希工作区路径校验，并拒绝 GitHub push、对外消息和工作区外访问。生产验收时应确认共置基金服务的健康检查和响应时间无变化。

## 7. 验证与日志

```bash
sudo systemctl is-active codefactory-cloud-node.service
sudo journalctl -u codefactory-cloud-node.service --since today --no-pager
```

日志是结构化事件，不应包含环境文件内容或密钥。真实飞书申请、管理员批准、对话、Excel 文件处理与共置服务指标验收由编排方在发布部署后执行。
