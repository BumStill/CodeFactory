<div align="center">

<img src="docs/icon.png" alt="CodeFactory" width="128" />

# CodeFactory

**Local-first AI coding assistant for Windows & macOS — bring a folder, set a goal, ship faster.**

[![Latest Release](https://img.shields.io/github/v/release/BumStill/CodeFactory)](https://github.com/BumStill/CodeFactory/releases/latest)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
[![CI](https://github.com/BumStill/CodeFactory/actions/workflows/ci.yml/badge.svg)](https://github.com/BumStill/CodeFactory/actions)

[Download](https://github.com/BumStill/CodeFactory/releases/latest) · [Issues](https://github.com/BumStill/CodeFactory/issues)

</div>

<!-- README-CONTRACT: evergreen
Release-specific versions and change details belong in GitHub Release notes.
Update this file in the same PR when a public product, install, privacy, or
platform promise changes; keep download links version-neutral.
-->

---

CodeFactory is a Tauri desktop app that turns ideas into shipped code. It talks
to any OpenAI-compatible model provider — OpenRouter, DeepSeek, Anthropic,
OpenAI, local LMStudio / Ollama — and gives the model real tools to read,
write, edit, search, and run code on your machine, with the safety rails you'd
want on something doing that.

## Why

Most AI coding tools are chat windows that paste snippets. The interesting
work — running tests, applying multi-file edits, recovering from a flubbed
refactor, and distinguishing system recovery from a real business decision —
happens between the snippets.
CodeFactory is built around that loop.

It runs locally — your conversations and settings stay on your machine
(`%APPDATA%\com.codefactory.app\` on Windows, `~/Library/Application
Support/com.codefactory.app/` on macOS) — and there's no telemetry. Bring
your own API key, or sign in with ChatGPT for the Codex-backed provider.
ChatGPT login updates are written to the OS credential store. If an update
cannot be saved during a chat, follow the prompt in that conversation and
reply `重试` to retry the save without submitting the task again.

## Features

| | |
|---|---|
| 🔌 **Multi-provider** | OpenRouter, DeepSeek, Anthropic, OpenAI, LMStudio, Ollama. Per-endpoint custom models + auto vendor-prefix normalization (`deepseek/v4-pro` → `v4-pro` for direct providers). |
| 🛠 **Real tool use** | `read_file`, `write_file`, `edit_file`, `bash` (PowerShell), `grep`, `glob`. Per-file locks + atomic writes + post-write byte-level integrity check. |
| 🧱 **Trusted-mode OS sandbox** | On macOS, trusted-mode commands run inside a real Seatbelt sandbox: writes are confined to the project folder, the shared build cache and this worktree's git metadata, and signals stay inside it. It is **not** a universal cage — reads are generally unrestricted except for sensitive directories such as SSH credentials, cloud credentials, and macOS Keychains; Mach service lookups use an explicit allowlist, network is not restricted in this stage, and there is no user-facing switch (on by default; Windows/Linux not covered yet). Boundaries in [docs/specs/feature-specs/m224-os-sandbox-trusted-commands.md](docs/specs/feature-specs/m224-os-sandbox-trusted-commands.md). |
| 📄 **Documents** | Generate and edit Office files from chat: PowerPoint (`read`/`edit`/`format`/`write_pptx`), Word (`write_docx`), Excel (`read_xlsx` / `edit_xlsx` — e.g. summarize a column into the next one row by row). Drop a `.pptx` / `.docx` / `.pdf` / `.xlsx` into the message box and the agent reads it. You can attach files even without a project. Open verified results directly from the reply, or choose **… → 产出物** to search the current chat or all chats. |
| 👁 **Sight for text-only models** | `view_image` lets any model look at a screenshot, chart, or slide — a vision-capable endpoint you already configured describes it, and with none available the built-in OCR (macOS Vision / Windows OCR / tesseract) returns the text plus its position. PowerPoint decks and PDFs are rendered to page images first, so even a text-only model can inspect them page by page. Every result states where the image went; images never go to a service you did not configure. |
| 🗂 **Sessions** | Lightweight chats and project workspaces share one rail. Long commands show progress and return their result to the same turn. When the app restarts, an interrupted, unsettled turn can resume from its checkpoint. |
| 🗓 **Project assistant** | View one-off tasks and scheduled reports in the assistant’s task panel. Reports arrive in the local conversation while the app is running. You can change the schedule, pause it, or resume it. |
| ⌨️ **Menu bar & shortcuts** | The everyday actions live in a real menu bar: new session (⌘N), switch session, permission mode, focus input (⌘L), send (⌘↩), send from clipboard, stop. Identically-named sessions are distinguishable by screen readers, and the first click on an inactive window lands on the page instead of being swallowed. |
| 🧠 **Context-aware** | Live context-window meter, adaptive compression of oversized tool results when nearing the model's limit, `reasoning_content` propagation for DeepSeek reasoner / Claude thinking-mode models. |
| 🛡 **Safe by default** | Two permission levels: local changes, including Git commits, follow session write permissions; remote actions require the session's Allow delivery switch, with one-click approval when needed. Read-only command segments are checked individually; trusted mode skips routine read-only approval without bypassing remote authorization, and a trusted session may run its own session-owned git commit and push. A compound command is judged segment by segment, so an allowed `git add` never authorises the `git push` behind it. Read-only instructions and delivery revocation lower authority; message wording never grants remote authority. Path-typo detection blocks hallucinated targets like `app/__iniy/` before they write. Daily DB backups with 7-day rolling retention. |
| 🤖 **Subagents** | Conversation-native task delegation → parallel subagent dispatch, shared brief, verification engine, evidence pack auto-collection. Long-lived specs stay in the repository and travel with Git. |
| 🪝 **Hooks & Skills** | Run scripts on tool events (commit-on-edit, lint-on-write). Create, edit, import, or let the agent search for skill packs (system prompts + slash commands) right from the chat box — pull in Superpowers / OpenSpec-style skills with a preview-then-enable step. |
| 🌐 **MCP client** | Connect Model Context Protocol servers for arbitrary tool extension. |
| 🌍 **Read web pages** | `web_fetch` reads HTML, JSON, PDF, and plain text, including compressed pages, without opening a browser. Readable Markdown and pagination keep long pages manageable; fall back to a managed browser for login, interaction, or JavaScript-rendered pages. |
| 🔎 **Inline interpreter approval** | Inline interpreter code that cannot be statically proved to produce only literal output requires approval, even in trusted mode. Explicit denies still win. This approval check is separate from OS sandboxing. |
| 🌐 **On-demand browser** | Task-scoped managed browser sessions open an embedded pane only when needed; pause for login or approval, then recover the session without leaving an idle browser daemon behind. Connect to your own signed-in browser through the extension, with automatic reconnect after app or browser restarts and connection diagnostics to help resolve pairing issues. Attached sessions are read-only: select a verified tab, read text, or capture the already-active HTTP(S) tab for image/OCR understanding; they never click, type, activate tabs, or focus windows. Visible-tab capture requires you to invoke the extension on that tab to grant temporary `activeTab` access; host access stays limited to HTTP(S), without `<all_urls>`. |
| 📦 **Docker sandbox** | Optional `sandbox_mode: Docker` runs every shell/tool command in a disposable container instead of your host shell. |
| 🔔 **IM notifications** | Optional WeCom / Feishu / generic-JSON webhook pings you when a task finishes, fails, or needs permission — fire-and-forget, no secrets in the payload. |
| 🚚 **Controlled delivery** | Turn a completed task into an auditable PR → CI → merge → release flow, bounded by the user's authorization. Green PRs enter a merge queue and merge one at a time after checks against the latest main branch. Local dispatch can carry delivery authorization and an immediate-release preference with the task; merge and release remain separate, and release safeguards still apply. Show the actual stage — PR opened / waiting for CI / merged / released — rather than marking delivered work as failed or system interruptions as user cancellations. Recoverable CI, metadata, network, and restart failures remain system-owned recovery. The PR description's delivery declaration, scenario coverage and release trailer are generated from the change set and validated before the PR counts as delivered, and a system wake no longer ends a session that is still waiting on CI. |
| 🖥 **Local dispatch** | Submit and control sessions without interacting with the GUI, even while the screen is locked: `CodeFactory --dispatch` (the `codefactory --dispatch` entry) or the repository's dispatch script. Target a session, choose models, steer or queue messages, query replies and PR state, stop, and handle individual approvals. The running app is required; this is not a standalone headless agent. Read-only queries never launch the app. Native task submissions can start it when absent; on macOS a second launch for the same app data directory exits before desktop initialization. Current transport is a private Unix domain socket for the current OS user, with no network listener; Windows named-pipe transport is not implemented. Explicit `delivery_authorized` is required, and the same permission, delivery, and completion gates apply — no blanket high-risk approval. [Usage and security boundary](docs/headless-dispatch-entry.md). |
| 📊 **Subscription quota reserve** | ChatGPT subscription endpoints have configurable 5-hour and weekly usage caps, both defaulting to 80%. At the cap, routing uses the next available endpoint in preference order; the cap is a hard ceiling rather than a hint, so when every endpoint is capped the turn waits for the window to reset instead of overshooting, and that wait survives a restart. After reset, new turns can return to the preferred subscription endpoint. Server usage is used when available; local fallback readings are marked Estimated. Caps govern CodeFactory requests, not your other clients, and do not apply to pay-as-you-go endpoints. [Scope and metering](docs/specs/feature-specs/subscription-quota-cap.md). |
| 🧹 **Build-cache budget** | Managed Rust build caches share dependencies and a configurable total budget (default 60 GiB), reclaiming eligible least-recently-used caches and task-private artifacts after completion, failure, or stop. Active builds and resumable tasks are protected, so protected caches can prevent reaching the budget immediately. Disk-space checks, bounded heavy-build concurrency, usage inspection, and cleanup controls help avoid runaway disk use. [Limits and safeguards](docs/specs/feature-specs/build-cache-budget.md). |
| ✅ **Automatic merge closeout** | After a session's PR is confirmed merged, including an external merge, settle the result and clean its managed workspace and exact branches only when all work is contained in the merge. Keep uncommitted, unpushed, or extra work and explain what remains; a PR closed without merging keeps its workspace. Interrupted cleanup can resume, and a workspace left dirty by an incident is rescued automatically instead of being discarded. [Closeout rules](docs/specs/feature-specs/delivery-closeout.md). |
| 🏷 **Release from a session** | An explicitly authorized release-only task can publish the exact main head without changes of its own or a new PR. Merge is not release: the batch must satisfy release-cadence gates, including no hold and a feat/fix (a batch without one needs explicit force approval). Report publication only after the release and required artifacts are confirmed. [Release-only delivery](docs/specs/feature-specs/release-only-delivery.md). |
| ⏹ **Stop means stop** | Stop fences the session's pending push, PR, merge, and release actions, including delivery waiting for CI; completed actions are not rolled back. Continuing delivery requires an explicit user or orchestrator request, not a background retry. Steering reports whether the message was actually read or is queued behind the current tool. [Stop boundaries](docs/specs/feature-specs/stop-means-stop.md). |
| 🔁 **Auto-update** | Signed updates over GitHub Releases. Choose notification, automatic download, or idle updates. After confirmation the app verifies the download, saves the current draft, and restarts automatically. Force update asks which active work to interrupt and still waits for safe installation. |

## Install

Grab the latest build from
[Releases](https://github.com/BumStill/CodeFactory/releases/latest):

- **Windows** — `CodeFactory_X.Y.Z_x64-setup.exe` (NSIS installer, no admin
  rights required)
- **macOS (Apple Silicon)** — `CodeFactory_X.Y.Z_aarch64.dmg` (macOS 11+)

> **Windows SmartScreen warning is expected on first run.** CodeFactory
> isn't currently signed with a paid Authenticode certificate (working on
> it — see [#code-signing](#code-signing-status)), so SmartScreen treats
> it as an unrecognised app. To install:
>
> 1. Click **More info** on the blue SmartScreen popup
> 2. Click **Run anyway**
>
> If you'd like extra confidence before doing that, you can verify the
> installer's integrity:
>
> ```pwsh
> # The expected SHA-256 is published in each release's asset list:
> # https://github.com/BumStill/CodeFactory/releases/latest
> Get-FileHash CodeFactory_*_x64-setup.exe
> ```
>
> Updates installed via the in-app updater bypass this dialog because
> the updater verifies the Tauri signature (`.sig`) against the embedded
> public key — only the first manual install gets the warning.

> **macOS Gatekeeper warning is expected on first launch.** CodeFactory isn't
> notarized with an Apple Developer ID yet, so macOS refuses to open it
> directly. To get past it:
>
> 1. Open the `.dmg` and drag **CodeFactory** to **Applications**
> 2. In Applications, **right-click (or Control-click) CodeFactory → Open**
> 3. Click **Open** in the dialog (only needed the first time)
>
> Alternatively, after the blocked first launch, allow it under **System
> Settings → Privacy & Security → Open Anyway**. As on Windows, in-app updates
> afterward are verified by the Tauri signature and don't prompt.

On first launch you'll be prompted for an API key. Anything OpenAI-compatible
works — OpenRouter is the easiest if you want access to multiple frontier
models with one key.

### Code-signing status

Both platforms currently ship **unsigned** binaries with Tauri-signed updates;
the first-install OS warning is expected and one-time. The plan:

- **Now**: unsigned NSIS installer (Windows) and unsigned `.dmg` (macOS) +
  Tauri-signed auto-updates — good enough for technical users who can dismiss
  the SmartScreen / Gatekeeper prompt once
- **Next**: apply for [SignPath.io](https://signpath.io/) free OSS code signing
  on Windows (eliminates the SmartScreen warning at no cost)
- **Later**: Apple Developer ID notarization for macOS, and a full EV cert on
  Windows, if download volume justifies the spend

## Quick start

1. Open a project folder (sidebar → `+` → pick a directory).
2. Pick a model in the top-right model picker.
3. Try one of the welcome prompts, or write your own.

The agent reads, writes, and runs commands inside your project's directory.
Tool calls that touch files or shell ask for permission the first time per
session (configurable in Settings → Permissions).

## Build from source

```pwsh
git clone https://github.com/BumStill/CodeFactory
cd CodeFactory
pnpm install
pnpm tauri dev
```

Requires Rust stable + Node 20 + pnpm 10. The first build is ~3 min as it
compiles the Tauri toolchain; subsequent builds are seconds.

To produce installers:

```pwsh
pnpm tauri build
```

On Windows the NSIS installer lands in
`src-tauri/target/release/bundle/nsis/`; on Apple Silicon macOS the DMG lands
in `src-tauri/target/release/bundle/dmg/`.

For a deeper walkthrough of the codebase layout, test commands, and
where runtime data lives, see [DEVELOPMENT.md](DEVELOPMENT.md).
Release / versioning policy lives in [VERSIONING.md](VERSIONING.md).

## Data & privacy

Everything lives on your machine:

| What | Where |
|---|---|
| Sessions, messages, costs (SQLite) | `%APPDATA%\com.codefactory.app\codefactory.db` (Windows) / `~/Library/Application Support/com.codefactory.app/codefactory.db` (macOS) |
| Settings (endpoints, permissions, hooks) | same app-data folder, `settings.json` |
| API keys | OS keychain — Windows Credential Manager / macOS Keychain |
| Daily DB backups (7 day retention) | same app-data folder, `codefactory.db.backup-YYYYMMDD` |

Uninstall preserves all of the above. Reinstall picks up where you left off.

## Architecture

```
┌─────────────────────────────────────────────────────────────┐
│  React + Vite + Tailwind  ◄──┐                              │
│  ChatPage · MessageList · ToolCallCard · ContextUsageBar    │
│                              │ Tauri IPC                    │
│  Rust (tokio + axum-less)    ▼                              │
│  ┌──────────────────────────────────────────────────────┐   │
│  │ Agent loop                                           │   │
│  │   ├─ SSE-buffered streaming (OpenAI / Anthropic)     │   │
│  │   ├─ Tool dispatcher (bash, read, write, edit,       │   │
│  │   │   grep, glob, MCP) with per-file locks           │   │
│  │   ├─ Context manager (compression + reasoning)       │   │
│  │   └─ Hook runner (pre / post tool)                   │   │
│  └──────────────────────────────────────────────────────┘   │
│  ┌──────────────────────────────────────────────────────┐   │
│  │ Storage: SQLite via sqlx, atomic writes, daily backup│   │
│  └──────────────────────────────────────────────────────┘   │
└─────────────────────────────────────────────────────────────┘
```

Backend lives in [src-tauri/src/](src-tauri/src/), frontend in
[src/](src/). Conventional-commit messages drive
auto-generated release notes via [`cliff.toml`](cliff.toml).

## Memory & self-evolution

CodeFactory's tagline is **软件工厂 · 本地助手 · 自进化** — it's meant to get
better from its own use. Concretely, today: sessions are mined locally for
reusable patterns with no model call and no data leaving your machine, and
accepted lessons land in a per-project `memory.md` that's injected back into
future context — automatically, no "remember" button required. Skill
proposals and tool-permission tightening go through a human review step
before they take effect. This is still an early, honestly-scoped version of
the idea — memory has no decay/retirement loop yet, and full autonomous
self-modification is not implemented. See
[docs/self-evolution/README.md](docs/self-evolution/README.md) for the
current state and phased roadmap, and [docs/BACKLOG.md](docs/BACKLOG.md) for
what's planned next.

## Roadmap

- [ ] Welcome page with template projects
- [ ] Linux build

## License

Apache-2.0 — see [LICENSE](LICENSE).
