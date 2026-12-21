# macOS 正式版发布信任：架构设计

## 基线通道（当前生效）

```text
Auto Release
  -> version PR / required checks / tag
  -> Tauri build + updater signature
  -> build DMG real-app smoke
  -> publish latest.json
  -> anonymous public DMG download
  -> public DMG real-app smoke
```

基线通道只依赖现有 `RELEASE_PAT`、`TAURI_SIGNING_PRIVATE_KEY` 与 `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`。它不得读取或检查 Apple Developer ID/notarization 凭据。

## 可选 Apple 信任增强（尚未启用）

Developer ID、公证与 stapling 若未来被业务明确采纳，应作为独立 capability 实现：

1. 先在不影响基线发布的验证 workflow 中证明证书导入、hardened runtime、notary、staple 与 `spctl`。
2. 对构建 DMG、公开回下载 DMG 和 updater App 验证同一身份与公证状态。
3. 在凭据和真实产物证据稳定后，再通过显式配置切换发布策略。
4. 配置缺失或增强验证失败时保持基线通道可用；只有产品契约明确要求增强通道时才 fail closed。

## CF-DOT-026：升级后的钥匙串身份连续性（候选，未启用）

**边界**（CF-MRT-01～06）：现有 `signingIdentity: "-"` 只封存本次构建，Tauri updater 签名只认证更新载荷。现场报告显示同 bundle ID 的 ad-hoc 构建没有 TeamIdentifier，升级后 CDHash 改变，旧钥匙串项的 ACL 不再信任新代码。当前版本获准读取不代表下版会继承授权。公证和 stapling 也不授予钥匙串访问权。以下是独立增强的验收条件，不改变兼容渠道、工作流或现有发布门禁。

1. **固定访问者身份。** 优先用 Developer ID Application。对实际访问钥匙串的签名代码，两个版本分别验证 `codesign --verify --deep --strict`，比对签名 identifier、Info.plist 的 `CFBundleIdentifier` 与预先批准的 `com.codefactory.app`，并核对预定 TeamIdentifier。用 `codesign -d -r-` 取指定要求（DR），以 `codesign --verify -R "=$old_dr" "$new_app"` 验证新版满足旧版 DR（`old_dr` 仅含要求表达式；`=` 表示内联文本，退出码 3 才表示签名完整但要求不匹配）；独立校验 Apple 信任链、Developer ID Application 证书类型及团队，不能只相信包自报字段或两个版本彼此相同。若由 helper 访问，也须核验该 helper 自身的预定身份。证书续期重跑验证，不固定叶证书哈希或 CDHash。参考 [Apple TN3127](https://developer.apple.com/documentation/technotes/tn3127-inside-code-signing-requirements/)。
2. **旧版 → 首个稳定版。** 不假设旧 ad-hoc ACL 会自动迁移。保留旧项，不改 ACL，不后台循环读取或反复索权。若系统拒绝或需要交互则停止；未来仅在用户主动重新连接时经正常认证为稳定身份新建独立版本化钥匙串项，读回成功再选用。取消或失败保留旧状态，不落明文。回退仅使用原渠道原项，不放宽新项权限，也不承诺首次迁移零交互。
3. **稳定版 N → N+1。** 在独立 macOS 测试账户、已解锁的隔离钥匙串中，由 N 通过实际凭据路径创建随机合成项。退出并原位升级至代码确有变化的 N+1；冷启动、重复读取、重启后再读均须命中同一项且值一致，新增授权弹窗为零。禁用交互的探针应直接成功，另以正常交互模式观察弹窗；禁止以缓存、重建项或回退代替读取。分别覆盖 DMG 替换和 updater。另测旧 ad-hoc 项拒绝、迁移取消与回退。
4. **反例与证据。** 换团队、换 identifier、同 ID 的 ad-hoc 应被身份检查拒绝；隔离环境下错误身份禁交互直接读取也必须拿不到合成值，不能仅凭预检拒绝认定 ACL 有效。篡改包应在验签时失败。只记录版本、渠道、身份检查结果、DR 匹配、读取状态与弹窗次数，不记录凭据或证书内容。缺少获准签名身份或连续两版真实签名样本时，连续性验收为 `not live`，不影响基线发布。

**本地隔离验证（CF-DOT-026）**：仅对临时目录中 `true`、`false` 的副本做 ad-hoc 签名。严格验签通过；在同一架构提取和比较 CDHash，原副本匹配原哈希（0），同 identifier 的另一副本通过标识检查（0）但不匹配原哈希（3）。不同 identifier 的副本不匹配预定标识（3）；同 ID 的 ad-hoc 副本不满足 Apple 锚点及 Developer ID Application 叶证书要求（3）。这是显式签名要求测试，不是旧 ACL 内容取证或钥匙串读取测试。本机 `security find-identity -v -p codesigning` 在当前环境返回 0 个有效身份，不能据此判断组织持证情况。仍需在获准的隔离签名环境提供连续两版及异团队对照样本，运行上述合成项验收。

## 失败语义

- 现有 updater 签名或真实产物验证失败：`platform_incident`，自动修复/重试，不能伪造发布。
- Apple 可选能力未配置：`capability_unavailable`，非终态、非 blocker、不得请求用户继续。
- 需要改变发布信任等级：`needs_business_decision`，仅在确实要采用该业务目标时提出一次完整决策。
