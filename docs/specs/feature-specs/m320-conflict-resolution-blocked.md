# M320（P0）：信任模式下无法解决任何合并冲突——「Workspace backup failed」

Release-Urgency: immediate

## 现场（2026-12-07，只读取证）
- 会话 a1b1f5be（12-04 18:30）与 dd8f4d47（12-07 15:04）在解决 PR #1180 的合并冲突时，`git add -- docs/testing/scenario-mappings.json` 连续 3 次返回 `Workspace backup failed; local rewrite was not executed`，会话被判「同一个技术失败连续 3 次」结束。#1180（M314，删除定时兜底）因此卡死三天。
- 代码路径：`agent/tool_backend.rs` ~2740–2762，信任模式下敏感 git 命令（`trusted_git::sensitive`）执行前调用 `trusted_git::backup_registered` 做快照；`trusted_git.rs` 的 `snapshot` 在**实时索引**上执行 `git write-tree`。合并冲突期间索引含未合并条目（stage 1/2/3），`git write-tree` 必然失败 → 备份失败 → 命令被拒。
- 结论：信任模式下，任何「合并/变基出现冲突后 git add 解决」的操作都不可能完成。这不是偶发，是确定性阻断。

## 要求
- R1 快照不依赖实时索引能否 write-tree：用私有索引（临时 GIT_INDEX_FILE，从 HEAD 读入后把工作区文件加入，遵守 .gitignore）生成快照树；未合并条目按工作区当前文件内容记录，并额外保存 `git ls-files -u` 的冲突阶段信息（或 MERGE_HEAD 等引用）以便还原。不得改动实时索引。
- R2 先写失败测试（真实 git 仓库）：制造合并冲突 → 编辑解决 → 信任模式下执行 `git add <文件>` 与 `git commit --no-edit`，修复前被拒、修复后成功；快照 ref 可还原出冲突解决前的工作区文件。再覆盖 rebase 冲突一例。
- R3 备份确实无法完成时（磁盘满、仓库损坏）的报错要说清具体原因（带 git 的原始错误），而不是笼统的「backup failed」；同一原因不得让会话进入「连续 3 次技术失败」直接结束，应转为告诉用户卡在哪里。
- R4 不放宽信任模式的安全边界：仍然先备份再执行，只是修好备份本身。
