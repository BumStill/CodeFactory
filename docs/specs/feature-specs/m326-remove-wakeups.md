# M326 定时唤醒退役：发布验收

- R1–R5：停用旧提醒及外部事件触发的对话；后台命令、PR/CI 等待与模型不可用均在原回合结算。只允许从未结算且无存活执行进程的旧回合恢复。保留 E2E-001 的同一会话、同一根回合、单条用户消息及副作用幂等断言。
- R6–R7：消息已保存但执行者还未注册时，不得推断中断；读取会话状态不能创建提问或提交状态变更。

## Windows 真机（windows-real-app-gui）与 macOS 真机（R8）

使用候选安装包，记录版本、构建 SHA、操作系统、模型路由与录屏。启动正式客户端主界面（不是 M296 静态验收页），确认模型可用，新建空会话并只发送一条 `你好`。从点击发送前开始录制，到助手回复并结束为止。验收要求：有正常的非空助手回复；整个过程中没有「无法自动继续」「接续中断回合」；只有这一条用户消息、不需要回复任何接手问题。Windows 与 macOS 各独立执行，分别提交证据。

## Windows 真机执行

在安装候选包且模型可用的 Windows 桌面上启动 `tauri-driver`，设置 `CODEFACTORY_M326_REAL_APP`（候选 EXE）、`WEBVIEW2_USER_DATA_FOLDER`（独立 WebView2 目录）和 `EVIDENCE_DIR`，运行 `node scripts/verify-windows-real-app-gui.mjs`。验收结果应包含 `m326-real-app-fresh-greeting: pass` 和 `m326-fresh-greeting` 截图。未指定正式客户端时，合成场景只能报告 `needs-real-machine`，不能计入 R8。

## 场景登记交接

受保护的场景登记由编排方更新（R5）。HLT-001 原来的 `m178_wait_has_reason_and_survives_real_process_restart` 与 `m164_model_wait_persists_exact_wake_across_restart` 验证的是已退役的定时模型恢复；应替换为 `rust:m326_model_exhaustion_settles_without_scheduling_or_new_user_turn`，并保留 HLT-001 原有的真实进程重启证据。不要把模型耗尽单测当成跨进程恢复证据。

## 生产观察（R5）

安装候选版本后记录数据库基线并观察 24 小时，使用只读查询核对观察窗内旧调度表新增行数为 0，核对对话中没有定时或外部事件造成的新回合。记录采样窗、构建身份和脱敏结果；不能用合成 GUI 或源码扫描代替真机及生产观察。
