# M319：上传的文件「不在工作区内」，模型读不到（Windows 用户报告，Mac 同样存在）

Release-Urgency: immediate（Windows 用户在等）

## 用户原话（12-04）
「我在 Windows 上传的文件，总是提示不在工作区内，有时候模型好的话能复制进来，不行的话直接就获取不到了。」

## 根因（编排者已定位，只读取证）
- 附件保存位置：`commands/chat.rs` `chat_links::attachment_dir` —— 有项目的会话一律存到 `<项目目录>/.codefactory/attachments/`；前端 `MessageInput.tsx` 调 `save_session_attachment` / `copy_session_attachments` / `paste_session_attachments` 时传的 `cwd` 是**项目目录**。
- 但任务实际在**托管执行工作区**里跑（`~/Library/Application Support/com.codefactory.app/execution-workspaces/<repo>/<id>`，Windows 对应 %APPDATA% 下同名目录），这是另一个 git worktree；`.codefactory/attachments` 不被 git 跟踪，所以执行工作区里根本没有这些文件。本机核对：所有执行工作区内 `.codefactory/attachments` 都不存在，附件全在项目根目录。
- `read_file` 等读取工具（`tools/read.rs:181` → `workspace_path::resolve_existing`）只允许读执行工作区内的路径，于是消息里给出的附件绝对路径一律报 `Path ... is outside the workspace`。生产库可见同类拒绝（例如 11-26、11-27、10-29 读 `~/.codefactory/agent-tools/*.md` 被拒）。
- 「有时能复制进来」：模型改用 bash `cp`/`cat` 绕过（bash 没有同样的路径限制，或在 Windows 上没有 OS 沙箱）；模型不这么做时就读不到。图片之所以正常，是因为图片由应用在发消息时直接内嵌（`agent/attachments.rs`），不经过读取工具；文档类（docx/xlsx/pdf/txt 等）必须靠工具读，所以失败。
- 没有执行工作区的会话（普通对话、直接在项目目录运行）不受影响，这也是「时好时坏」的另一个来源。

## 要求
- R1 用户为本会话上传/粘贴/拖入的附件，模型用 read_file 及文档读取工具（docx/xlsx/pptx/pdf 等）一定能读到，不依赖模型自己想办法复制。优先做法（二选一，选更简单的并在 PR 说明理由）：
  a) 附件目录作为本会话的**只读**额外根：读取类工具允许读「本会话附件目录」下的文件，写入类工具仍只限执行工作区；或
  b) 发消息/开始回合时把本条消息引用的附件复制到执行工作区内（被 .gitignore 忽略的位置，如 `.codefactory/attachments/`），并把消息里的路径改写成工作区相对路径。
  不允许放开对任意工作区外路径的读取。
- R2 Windows 路径：盘符大小写、`\\?\` 前缀、反斜杠、含空格/中文文件名都要覆盖；用真实 Windows 路径形态的测试数据。
- R3 先写失败测试：会话在托管执行工作区运行，项目目录下有附件（docx、xlsx、txt、含中文和空格的文件名），断言修复前 read_file 报 outside、修复后读到内容；写入附件目录仍被拒（R1a）或附件出现在工作区且不进 git（R1b）。
- R4 真实应用验收（编排者 + Windows 验收环境）：Mac 上拖入一个 docx 和一个 xlsx 让模型总结内容，不出现「不在工作区」；Windows 走 windows-real-app-gui 验收里的同一路径。PR 写明实地走过的场景。
- R5 不改：图片内嵌逻辑、附件大小限制、执行工作区的写入边界。
