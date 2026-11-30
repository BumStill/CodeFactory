# M299：附件上限提到 200MB，按路径复制不经 base64；大 Office 文件不崩溃、模型可按需读取

## 现场（用户 2026-11-27，Windows，v1.131.0）
- 选择一个约 80MB 的文件上传，提示「超过 50MiB 上限，已跳过」。用户经常处理 Office 类文件（Word/Excel/PPT），要求上限 200MB，并「确保不崩溃」。
- 现状（v1.131.0）：`src/components/MessageInput.tsx` 约 170–195 行 `saveAttachmentFile` 把整个 File 读成 ArrayBuffer → 拼二进制字符串 → `btoa` → 通过 `invoke("save_session_attachment", { dataBase64 })` 送到后端（`src-tauri/src/clipboard_attachments.rs`，上限常量 `MAX_ATTACHMENT_BYTES = 50 MiB`）。200MB 文件在这条路径上内存峰值约为文件大小的 4–6 倍（ArrayBuffer + 二进制字符串 + base64 + IPC 序列化 + 后端解码），WebView 与进程都可能崩溃。
- Office 工具：`src-tauri/src/tools/{docx,pptx,pptx_edit,xlsx,read}.rs`，xlsx 有 `MAX_ROWS=400`，其他未见大小/分段约束（请核实是否整文件解压/读入）。

## 规格
- R1：附件单文件上限 200MB（仍由 Rust 单一常量定义，前端从 `attachment_metadata` 取，提示文案随常量）。
- R2：大文件不再走 base64：
  - 拖放（Tauri drag-drop 给出路径）与「添加附件」（改用原生文件选择对话框拿到路径）都由后端按路径流式复制到会话附件目录（固定内存缓冲，带进度与取消）；
  - 只有剪贴板粘贴（拿不到路径）继续走字节，但单独设较小上限（如 20MB），超限明确提示「请用添加附件或拖入」。
- R3：复制过程中界面显示进度、可取消；失败（磁盘满、权限、文件被占用——Windows 上 Office 打开的文件常被锁）给出可读原因，不静默。
- R4：发送给模型：非图片附件只传路径与基本元数据（文件名、类型、大小、页数/表数等可廉价得到的信息），由模型按需调用工具读取；图片沿用 M289 的自动压缩。
- R5：Office 工具在 200MB 级文件上不崩溃、不卡死：docx/pptx/xlsx/read 均流式或分段读取（只解压需要的部件），有输出上限与分页/范围参数（按页、按工作表与行范围、按幻灯片范围），超出部分给出「还有 N 页/行，可用参数继续读」的提示；单次工具调用有内存与时间上限。
- R6：Windows 优先：路径含中文/空格、被 Office 占用（共享读）、OneDrive 占位文件（未下载）等情况都有确定行为。

## 测试（先红后绿）
- 合成 200MB 文件（含一个 ~80MB 的 xlsx/docx/pptx 合成样本）：按路径复制成功，测内存峰值（断言不超过固定上限，如 300MB 增量），进度事件单调；200MB+1 字节被拒并提示。
- 剪贴板字节路径 20MB 边界。
- Office 工具：大样本按范围读取返回有限输出且耗时有上限；损坏文件给出可读错误。
- 前端 headless 真浏览器：进度条、取消、错误提示；不得只用 jsdom。
- Windows 场景纳入 M296 的 windows-latest 真实 app 验收（若 M296 已合并，则在该作业加用例；否则在 PR 写明需 Windows 回填：80MB Office 文件选择与拖入）。

## M299b：大型 Word/PPT/PDF 的 `read_file` 有界读取

### 背景
- M299 R5 要求 `docx`/`pptx`/`xlsx`/`read` 均流式或分段读取，并有输出上限与分页；此前只给 `read_pptx` 和 `read_xlsx` 增加了范围参数。
- 当前 `read_file` 对 `.docx`/`.pptx`/`.pdf` 调用 `knowledge::extract_plain_text` 后一次返回全文，`offset`/`limit` 对文档无效；docx 会把完整 `word/document.xml` 读进 String，pdf 会用 `std::fs::read` 读完整文件。

### 规格
- R1：当 `read_file` 读取文档（`.docx`/`.pptx`/`.pdf`）时：
  - 支持分页：按页/幻灯片范围，或按字符 offset；
  - 单次返回有上限（例如 40k 字符或几千行）；
  - 输出被截断时说明总页数/总字符数、已返回区间，以及继续读取所用参数；
  - `offset`/`limit` 对文档生效，或增加文档专用参数并写入工具描述。
- R2：内存有界：
  - docx：流式解析 `document.xml`（例如 quick-xml event stream），读够即停；
  - pdf：不再对整个文件使用 `fs::read`，或至少设置大小阈值并逐页提取；
  - xlsx：80MB 样本的内存峰值必须有固定上限；若 calamine 无法做到，改用流式 reader 或清晰拒绝；
  - 单次工具调用有时间上限，超时返回可读错误。
- R3：知识库索引（`extract_document` 的其他调用者）保持原行为，或改用相同有界路径；PR 中说明采用哪一种。

### 测试
- 测试时合成约 80MB 的 docx、pdf、xlsx 大样本，不提交仓库。对每个 `read_file`/`read_xlsx` 验证：
  - 返回字符数不超过限制；
  - 包含继续读取提示；
  - 按提示参数正确读取下一段；
  - 耗时低于固定上限；
  - macOS/Linux 测进程内存增量低于固定上限；Windows CI 至少断言输出大小和耗时。
- 小文档行为与此前一致（回归）。
- 损坏文件返回可读错误。

### 实现边界
- 知识库索引继续使用完整 `extract_document` 路径，保持现有索引行为；`read_file` 使用独立的有界提取路径。

## 约束
改文件只用 edit_file / write_file。不改信任根；场景缺口只追加 `docs/testing/scenario-mappings.json`。不碰凭据、settings.json、其他会话 PR，不动任何 merge-queue: hold 标签。规格文件在工作区外，用 bash cat 只读查看。新增依赖须在 PR 正文说明用途与风险。

## 交付
PR 正文 `R | 是否完成 | 证据` 列 R1–R6；`Release-Urgency: immediate`（用户日常工作文件加不进来）。

## 验收（发版后）
用户在 Windows 上：选择并拖入约 80MB 的 Office 文件，均成功加入附件，app 不卡死；发送后模型能读到指定页/表内容。

## M299c：80MB 以上的 Excel 被直接拒绝——改为流式按需读取（合并后审计逃逸，PR #1108）

### 现场（只读核实，main 8281183）
- `src-tauri/src/tools/xlsx.rs:59` `XLSX_READ_MAX_BYTES = 80 MiB`，108 行起：工作簿 ≥80MiB 直接返回「达到 read_xlsx 的 80 MiB memory limit…请先拆分或压缩工作簿后再读取」。
- M299 规格要求 200MB 级 Office 文件「不崩溃、模型可按需读取」，M299b R2 要求「xlsx 峰值有界」，不是拒绝。用户的日常 Excel 文件正是 80MB 级；让用户自己拆表等于功能没交付。提示里还混了英文「memory limit」。
- 根因：calamine `open_workbook_auto` 整表加载。

### 规格（追加到 `docs/specs/feature-specs/m299-attachments-200mb-office.md` 的 M299c 小节）
- R1：read_xlsx 在 ≤200MB（与附件上限常量一致）的工作簿上不拒绝：按工作表 + 行范围（及可选列范围）流式读取 sheet XML（quick-xml 事件流，zip 内只解压所需部件），只解析到请求范围为止；共享字符串表按需或有界缓存（超大 sharedStrings 不得整体常驻，写明策略）。
- R2：输出上限与续读提示沿用现有 row_limit/MAX_ROWS 语义：返回工作表列表、总行数（可廉价得到时）、本次区间、「还有 N 行，可用参数继续读」。
- R3：单次调用内存与时间有界：200MB 合成样本 peak RSS 增量 < 300MB、耗时上限写明并断言；超时给出可读中文原因与续读建议。
- R4：所有用户/模型可见文案为中文业务说法，不出现「memory limit」「calamine」等内部词。
- R5：小文件行为与现有测试保持一致（可继续用 calamine 或统一流式路径，写明取舍）；.xls（老格式）若无法流式，给出明确可读说明与替代（例如提示另存为 xlsx），不崩溃。

### 测试（先红后绿）
- 合成 ~80MB 与 ~190MB xlsx（大量行 + 大 sharedStrings）：读取首段、中段、末段行范围成功；隔离进程 peak RSS 断言；耗时断言。
- 损坏 xlsx、空表、多表、.xls 反例。
- 删除或改写 `m299b_read_xlsx_rejects_80mb_before_calamine_load`（它固化的是逃逸行为）。

### 约束
改文件只用 edit_file / write_file。不改信任根；场景缺口只追加 `docs/testing/scenario-mappings.json`。不碰凭据、settings.json、其他会话 PR，不动任何 merge-queue: hold 标签。规格文件在工作区外，用 bash cat 只读查看。新增依赖须在 PR 正文说明用途与风险。

### 交付
PR 正文 `R | 是否完成 | 证据` 列 R1–R5；`Release-Urgency: immediate`（用户日常 80MB Excel 读不了）。

### 验收（发版后）
编排方真机：会话附加一个 ~80MB 合成 xlsx，让模型读取指定工作表第 100000–100050 行，返回正确内容；Windows 由用户回填。
