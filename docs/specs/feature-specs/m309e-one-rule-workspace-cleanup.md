# M309e：工作区清理改成一条规则（M309 家族第 5 轮，按「同族 ≥3 次改架构」处理）

## 现场（2026-12-04 18:02，v1.159.0 装后 1 小时）
M309d 大幅见效：active 80→2（=活会话数 2）、目录 131→69、占用 71G→40G。但 cleanup_pending 27 + incident 3 = 30，未达 ≤9。剩下的不是 bug，是「分类后故意保留」：dirty（有未提交改动）8、merge_unproven 7、pr_closed_unmerged（PR 已关闭未合并，如 #599/#600/#609/#704）6、identity_conflict 3、build_in_use 1、未标原因 5；每分钟被重新扫描一次、反复改状态却不前进。
M309、b、c、d 四轮都在给「为什么不能删」加分类和特例，这是同一个错误方向。

## 新规则（替换现有分类）
- 会话不在运行（无活会话/已 ended）且工作区 24 小时无更新 → **一律归档后删除**：
  1. 归档 = `git bundle`（工作区分支相对 origin/main 的全部提交，没有就跳过）+ 未忽略文件的 tar（含未提交改动），写到 `<app data>/workspace-archive/<日期>/<工作区 id>` 对应的 `.bundle` 和 tar 文件。macOS 用系统 tar 内置的 gzip 写 `.tar.gz`，旧 `.tar.zst` 仍按原规则到期清理，其他平台继续写 `.tar.zst`。归档后写一行索引（工作区 id、分支、PR 号、原因、大小）。
  2. 校验归档可读（bundle verify、tar 列表）后删除目录、删除本地分支、记录 closed。
  3. 归档保留 30 天后自动删除（索引行保留）。
- 正在构建（build_in_use 心跳有效）的跳过本轮，不进 incident。
- 不再需要的分类与特例（dirty、merge_unproven、pr_closed_unmerged、identity_conflict 的各自处理分支、重试计数与 incident 升级）删除；目录已不存在的直接 closed。
- 不碰：活会话的工作区；远端分支与 PR（不关闭、不删除远端分支——那是 M318 的边界）。

## 要求
- R1 先写失败测试（真实形态 fixture：dirty、已关闭未合并 PR、已合并、无 git、目录缺失、构建中），断言新规则下各类都归档+删除（构建中除外），归档可还原（bundle 能 clone、tar 能解出未提交文件）。
- R2 净删代码：PR 正文给出前后行数，execution_workspace.rs 清理部分必须净减少。
- R3 验收（编排者真机）：安装后 1 小时 cleanup_pending + incident ≤ 3，目录数 ≈ 活会话数 + 构建中数；归档目录大小与索引行数写进验收记录。
