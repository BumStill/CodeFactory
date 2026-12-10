# CI-FAST-1：用已验证的 main 提交发版，版本来自 tag

## 主路径与验收

| Req ID | 要求 | 验收 |
| --- | --- | --- |
| RF1-R1 | 保留批次和版本规划；六项必需检查及线上新增必需检查都必须在授权的 main SHA 成功，才直接打 tag，不创建发版前版本 PR。 | 本地门禁测试；真实 Auto Release 日志记录校验的 SHA、tag 和发布派发。 |
| RF1-R2 | Windows/macOS 只在构建工作区更新四个版本清单；版本以 tag 为准。 | 本地 stamp 测试；公开安装包的 Windows 文件版本、macOS `CFBundleShortVersionString` 与 `latest.json` 一致。 |
| RF1-R3 | 发布验证后才独立打开同步 PR；它不阻挡发版，其提交不得触发下次发版。 | 发布完成后出现同步 PR；单独规划同步提交时不切版。 |
| RF1-R4 | 保持 updater、发布说明、历史、hold 和 release artifact 场景门禁。 | 现有发布回归和一次双平台真实发布。 |

## 实施与兼容边界

- `scenario-gate-pr` 和 `remote-real-app-gui` 在合并后的 SHA 上也实际执行；原 PR 检查和 ruleset 不移除、不重命名。无证据不得用 PR 的绿灯替代。
- Windows/macOS 构建及安装包验证使用同一不可变 tag；发布失败不移动 tag，不以同步 PR 代替补救。切版前治理升级通过外部 trust-root bootstrap，不允许候选分支自证。
- Harness：Spec（上表）、Release（真实发布与安装）、Compatibility（既有 updater 和旧版本恢复）、Observation（同批 tag、SHA 和版本），AI Collaboration（重点复核检查来源、实际 SHA 和同步竞态）。未取得线上证据前状态为 not live。
