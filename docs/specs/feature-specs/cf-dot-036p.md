# CF-DOT-036P 发布前单次调度

R1：原 changelog 继承 contents: write，与 prepare-release 同权。只合并这两个 Ubuntu job，不新增凭据传递。旧测试按独立 job 切分已不适用，改查授权步骤后的不可变检出、四处 SHA 消费与双端共同依赖。

R2：先校验标签、生成说明，再按授权 SHA 检出，策略仍取 github.sha。远端标签、前版祖先和场景通过才建草稿；双端同时成功才发布。Windows 专项、签名、升级、回滚及发布前后真包检查不变。独审重点：同 runner 的工具环境共享、说明输出与 SHA 绑定。回退为撤销本提交。

验收：python3 -m unittest discover -s tests -p 'test_release*.py'。单次调度测试基线 2 != 1，候选为 1。v1.212.1 两段排队 345/194 秒、执行 10/24 秒；消除第二次调度，不将历史排队当作实省。仅在后续获准的常规发布按同一 SHA 记录 CI 起点至双端发布后检查结束的墙钟时间，超过 1800 秒不达标。
