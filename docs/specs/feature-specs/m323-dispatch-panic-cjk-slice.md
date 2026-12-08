# M323（P0）：一条中英混排的消息就能让整个应用崩溃（字节切片落在中文字符中间）

Release-Urgency: immediate

## 现场（2026-12-07 16:47:46 与 16:48:04，v1.161.0，连续两次）
- `~/Library/Application Support/com.codefactory.app/crash/panic-20261207-084746.496.log` / `panic-20261207-084804.097.log`：
  `thread: tokio-rt-worker  location: src/agent/dispatch.rs:562:30  message: start byte index 299 is not a char boundary; it is inside '，' (bytes 297..300 of string)`
- 触发：编排者通过 `codefactory --dispatch` 发送一条中英混排的派单消息（含反引号、路径、中文否定词）。`has_write_intent`（dispatch.rs ~555）里 `before[before.len() - negation.len()..]` 按否定词的**字节长度**倒切 `before`，前文是中英混排时切点落在多字节字符中间 → panic → release 构建 panic=abort → **整个应用退出，所有正在运行的会话一起中断**。代码自 2026-11-04 `fbcbe4c71` 起存在。
- 同一条消息重发一次就再崩一次。

## 要求
- R1 修正 `has_write_intent`：用 `before.ends_with(negation)` 或按字符（`char_indices`）判断，不做字节下标切片。
- R2 清点并修掉同类风险：全仓对用户/模型文本做 `&s[a..b]` / `s[..n]` 字节切片的位置（至少 agent/、commands/、tools/ 下处理消息、标题、预览、截断的代码），改为 char 边界安全的写法（如 `floor_char_boundary` 等价实现或按字符截断）。PR 里列出清点结果。
- R3 源码门禁：加一条与 `no_window_regression` 同类的扫描测试或 clippy 规则（`clippy::string_slice` 在这些模块启用），防止新的不安全切片。
- R4 隔离：dispatch / 消息处理这类请求级任务里的 panic 不得让整个应用退出——要么这些路径不用 panic 的写法，要么请求处理在可恢复边界内（返回错误给调用方），PR 说明采用哪种以及为什么。
- R5 先写失败测试：用今天的真实消息形态（中英混排、反引号、路径、「不要」「不」等否定词出现在各种位置）跑 `has_write_intent`，修复前 panic、修复后返回正确结果；再加一组随机中英混排的属性测试（至少 1000 例）。
- R6 真机验收（编排者）：安装后用当时崩溃的同一条消息派单，应用不崩溃、会话正常开始。
