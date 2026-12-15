# CF-DOT-036：本地钩子的候选边界

Leo 批准的独立治理变更。Spec / AI Collaboration；不改变 CI、发布、信任文件或用户配置。

- C1：保留分支同步。以本次 Git 的 index（包括部分提交的临时 index）生成树，记录 HEAD、分支、index 和 origin/main，检查结束复核；不读未暂存内容作判据。
- P1：按 stdin 中各目的地的旧值分别扣除旧历史和主线，检查所有新增提交及 tip；只有完整、有效的纯删除可免树检查。拒绝缺行、截断、未知对象和变化的来源。
- V1：固定本地 origin/main 为受信策略，隔离 Git 环境，在一次性仓库中以该基线为父、候选原树为内容，令未修改的 local runner 的三点 diff、场景和全树校验一致。只运行基线校验器；不写原仓库 HEAD、refs 或 index。CI 仍是最终裁决。

验收：合成仓库真实 commit / push；交叉验证两个 index、linked worktree、已存在坏历史与新分支先坏后修、混合删除和无效协议。重点复核：旧远端仅用于选择提交，不得作为策略或比较基线。
