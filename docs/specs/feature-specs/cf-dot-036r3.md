# CF-DOT-036R3：精确暂存批准文件并校验批量写入

范围：用户批准交付后，`agent/delivery.rs` 在当前工作树准备签收目标或执行普通暂存。只处理文件选择和索引写入，不改变审批、体积守卫、签收协议、钩子或发布规则。

## 问题与验收

- R1：真实 Rust 红测 `r3_literal_target_tree` 记录 `excluded private.rs entered target`。`--` 不能阻止 `:!a.rs` 和 `x*.rs` 被解释为路径模式。使用 `status --porcelain=v1 -z --untracked-files=all`，消费改名及复制的第二路径，保留空白、换行及中文；非 UTF-8、截断和歧义拒绝。保留内建与额外排除；签收 manifest 仍覆盖跟踪和全部未忽略的未跟踪文件，包括额外排除项。
- R2：隔离索引先 `git add -u`，再按含根路径和转义余量的 UTF-16 预算分批 `git --literal-pathspecs add -- <批准路径>`。对照前后 `ls-files --stage -z`，拒绝漏收、扩展、意外 gitlink、类型漂移及原条目被改写。真实 clean filter 失败曾留下部分暂存；复验失败不污染、后批 ignore 变化和外来锁。
- R3：普通 `stage_scoped` 单独准备临时索引，不生成签收树或两次遍历 manifest。锁内复核选择、原索引和锁归属，原子换入；保留并发改动。首次暂存曾因复制不存在的 index 失败，手工解决冲突曾因提前 write-tree 失败。只允许合法符号分支、未出生、无引用且目标引用确证不存在的新库初始化空索引，锁内再确认；不以依赖默认分支的 `is_empty` 判断。已有 HEAD 丢失 index 的反例曾返回 `Ok(["app.rs", "new.rs"])`，须拒绝且保留文件、HEAD 和缺失状态。签收入口仍拒绝无索引或未合并索引。

## 本地证据与复验

上述反例在合成库先红后绿，含显式初始分支、损坏索引、并发创建与真实文件名。独审要求保留小批量成本：普通 0/1 文件分别 4/7 个 Git 命令，包含锁内选择复验；1 文件还需两次索引快照。一次串行样本约 125/205 ms，不省略校验。

M258 原 1005 文件测试保持不变。独审样本开启 Git Trace2：7.64 s、1005 次逐文件添加 → 0.73 s、619 + 386 两批，另保留一次 `add -u`。这是本地单次对比，不代表 Windows CI 或稳定提速比例。

主线集成复验：`pnpm cargo:shared -- test --offline --manifest-path src-tauri/Cargo.toml --lib -- agent::delivery::tests tools::delivery_thin`，运行场景注册表治理和仓库治理基线；正常本地提交，核对仅本规格和 delivery.rs。
