from __future__ import annotations

import unittest
import subprocess
import tempfile
from pathlib import Path

from tools.governance.validate_objective_non_interruption_contract import (
    _parse_added_line_numbers,
    validate_changed_paths,
    validate_text,
)


REPO_ROOT = Path(__file__).resolve().parents[1]


class ObjectiveNonInterruptionContractTests(unittest.TestCase):
    def _git(self, repo: Path, *args: str) -> str:
        result = subprocess.run(
            ["git", "-C", str(repo), *args],
            check=True,
            capture_output=True,
            text=True,
        )
        return result.stdout.strip()

    def assert_rejected(self, path: str, text: str) -> None:
        violations = validate_text(path, text)
        self.assertTrue(violations, f"expected {path} to be rejected")
        self.assertEqual(violations[0].code, "OBJECTIVE_MANUAL_TECHNICAL_HANDOFF")

    def assert_allowed(self, path: str, text: str) -> None:
        self.assertEqual(validate_text(path, text), [], path)

    def test_normative_specs_cannot_require_manual_technical_recovery(self) -> None:
        cases = (
            "技术失败后显示“重试失败步骤”按钮，用户点击后继续。",
            "Provider 候选耗尽后提供 [继续执行]，等待用户恢复任务。",
            "授权通道超时后，请重新发送需要继续的内容。",
            "CI 失败时显示“回到对话处理”，由用户触发下一轮。",
            "运行环境错误后要求用户回复继续。",
        )
        for contract in cases:
            with self.subTest(contract=contract):
                self.assert_rejected(
                    "docs/specs/feature-specs/example.md",
                    f"# Example\n\n## Requirements Traceability\n\n- {contract}\n",
                )

    def test_ux_design_cannot_reintroduce_a_technical_takeover_button(self) -> None:
        self.assert_rejected(
            "docs/design/example-ux-design.md",
            """# UX

## 权限超时

权限通道失败后显示：

```text
[已修复，重试] [回到对话处理]
```
""",
        )

    def test_production_ui_and_backend_copy_are_checked(self) -> None:
        self.assert_rejected(
            "src/components/FailureCard.tsx",
            """export function FailureCard({ error }: Props) {
  return error ? <button aria-label="重试失败步骤">重试</button> : null;
}
""",
        )
        self.assert_rejected(
            "src-tauri/src/agent/recovery.rs",
            'let message = "模型服务失败，请回复继续执行";\n',
        )
        self.assert_rejected(
            "src/pages/StatusPage.tsx",
            'throw new Error("控制面请求超时，请重试");\n',
        )

    def test_problem_statements_and_forbidden_copy_examples_are_allowed(self) -> None:
        self.assert_allowed(
            "docs/design/example-business-design.md",
            """# Design

## 问题

旧实现会在技术失败后显示“重试失败步骤”，让用户承担调度职责。
""",
        )
        self.assert_allowed(
            "docs/design/example-ux-design.md",
            """# UX

## 文案禁区

- “回复继续”“继续执行”；
- “重新发送需要继续的内容”；
- “回到对话处理”。
""",
        )
        self.assert_allowed(
            "docs/specs/feature-specs/example.md",
            """# Spec

## Requirements Traceability

- 技术失败不得显示“重试”按钮，也不要求用户回复继续。
""",
        )

    def test_system_owned_recovery_and_normal_user_steer_are_allowed(self) -> None:
        self.assert_allowed(
            "docs/specs/feature-specs/example.md",
            """# Spec

## Primary User Path

Provider 超时后系统自动重试并继续执行，无需用户操作。
""",
        )
        self.assert_allowed(
            "src/components/ObjectiveProgress.tsx",
            'const status = error ? "系统正在继续处理" : "运行中";\n',
        )
        self.assert_allowed(
            "src-tauri/src/http_util.rs",
            'Err(AppError::Other(format!("{label} retry budget exhausted")))\n',
        )
        self.assert_allowed(
            "docs/specs/feature-specs/example.md",
            """# Spec

## Primary User Path

目标空闲时，用户可以继续输入新的分析要求，形成新的 steer。
""",
        )

    def test_comments_tests_and_unprotected_paths_are_not_product_copy(self) -> None:
        self.assert_allowed(
            "src/components/FailureCard.tsx",
            "// Regression: the old UI rendered a 重试失败步骤 button.\nexport const ok = true;\n",
        )
        self.assert_allowed(
            "src/components/FailureCard.test.tsx",
            'expect(screen.queryByText("重试失败步骤")).not.toBeInTheDocument();\n',
        )
        self.assert_allowed(
            "docs/long-tasks/historical.md",
            "历史版本曾要求用户点击重试失败步骤。\n",
        )

    def test_forbidden_markdown_table_column_is_descriptive_not_normative(self) -> None:
        self.assert_allowed(
            "docs/design/example-ux-design.md",
            """# UX

## 状态

| state | expected | 禁止 |
| --- | --- | --- |
| failed | system owner + next observation | 人工技术重试、回到对话处理 |
""",
        )

    def test_zero_context_diff_parser_tracks_only_added_lines(self) -> None:
        parsed = _parse_added_line_numbers(
            """diff --git a/src/a.tsx b/src/a.tsx
--- a/src/a.tsx
+++ b/src/a.tsx
@@ -2,0 +3,2 @@
+one
+two
diff --git a/docs/specs/x.md b/docs/specs/x.md
--- /dev/null
+++ b/docs/specs/x.md
@@ -0,0 +1,3 @@
+a
+b
+c
"""
        )
        self.assertEqual(parsed["src/a.tsx"], {3, 4})
        self.assertEqual(parsed["docs/specs/x.md"], {1, 2, 3})

    def test_changed_line_gate_ratchets_without_blocking_untouched_legacy_copy(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            repo = Path(temp_dir)
            self._git(repo, "init", "-b", "main")
            self._git(repo, "config", "user.name", "Contract Test")
            self._git(repo, "config", "user.email", "contract@example.invalid")
            target = repo / "docs/specs/feature-specs/example.md"
            target.parent.mkdir(parents=True)
            target.write_text(
                "# Spec\n\n## Requirements Traceability\n\n"
                "技术失败后显示 [继续执行]。\n" + "\n" * 12,
                encoding="utf-8",
            )
            self._git(repo, "add", ".")
            self._git(repo, "commit", "-m", "initial legacy contract")
            base = self._git(repo, "rev-parse", "HEAD")

            target.write_text(
                target.read_text(encoding="utf-8") + "系统自动恢复，无需用户操作。\n",
                encoding="utf-8",
            )
            self._git(repo, "add", ".")
            self._git(repo, "commit", "-m", "safe unrelated update")
            self.assertEqual(validate_changed_paths(repo, base), [])

            target.write_text(
                target.read_text(encoding="utf-8")
                + "Provider 超时后请点击 [重试失败步骤]。\n",
                encoding="utf-8",
            )
            self._git(repo, "add", ".")
            self._git(repo, "commit", "-m", "reintroduce manual takeover")
            violations = validate_changed_paths(repo, base)
            self.assertIsNotNone(violations)
            self.assertEqual(len(violations or []), 1)
            self.assertIn("重试失败步骤", (violations or [])[0].excerpt)

    def test_governance_checker_executes_the_manifest_rule_in_ci(self) -> None:
        checker = (REPO_ROOT / "tools/governance/check_governance_rules.py").read_text(
            encoding="utf-8"
        )
        workflow = (REPO_ROOT / ".github/workflows/governance-baseline.yml").read_text(
            encoding="utf-8"
        )
        self.assertIn("check_objective_non_interruption_contract", checker)
        self.assertIn('rid == "objective-non-interruption-contract"', checker)
        self.assertIn("check_governance_rules.py", workflow)
        self.assertIn("github.event.before", workflow)

    def test_historical_defect_facts_are_allowed_while_normative_manual_retry_is_rejected(self) -> None:
        # False-positive group 1 (PR #1350 line 24): historical defect in an evidence table & prose.
        self.assert_allowed(
            "docs/design/example-stability-review.md",
            """# Stability Review

## 02 为什么越修越多

| 证据 | 断点 | 整改方向 |
|---|---|---|
| 038-R，旧版等待中手动重试及自动恢复都没有刷新清单。见[升级状态](https://github.com/BumStill/CodeFactory/blob/b039d9ea48c07b4b9e923bcc8eae4c1396d076e0/src/stores/updater.ts#L463-L536)。 | 已经确认升级、准备好的包、现在应安装的版本被混用。 | 先刷新可信清单，再核验本机、等待记录与包身份。旧回调不能覆盖新决策。 |
""",
        )
        self.assert_allowed(
            "docs/design/example-stability-review.md",
            """# Stability Review

## 02 复盘记录

- 038-R，旧版等待中手动重试及自动恢复都没有刷新清单，导致版本判断错误。
""",
        )
        # Counterexamples: real manual-handoff instructions must STILL be rejected even next to historical text.
        self.assert_rejected(
            "docs/design/example-stability-review.md",
            """# Stability Review

## 02 为什么越修越多

| 证据 | 断点 | 整改方向 |
|---|---|---|
| 038-R，旧版等待中手动重试未刷新清单。 | 清单过期 | 升级失败后请用户手动点击重试按钮刷新清单。 |
""",
        )
        self.assert_rejected(
            "docs/design/example-stability-review.md",
            """# Stability Review

## 02 复盘记录

- 旧版等待中失败后直接中断，新版改为请用户手动重试失败步骤。
""",
        )

    def test_action_idempotency_keys_are_allowed_while_user_retry_actions_are_rejected(self) -> None:
        # False-positive group 2 (PR #1350 line 61): external action / idempotency action key across retries.
        self.assert_allowed(
            "docs/design/example-stability-review.md",
            """# Stability Review

### 事实归属与最小迁移

| 对象 | 唯一事实及约束 | 现有落点 |
|---|---|---|
| 授权和外部动作 | 动作键由目标版本、逻辑步骤、作用对象及参数摘要组成，跨重试保持。权限只对批准范围有效。 | [权限](https://github.com/BumStill/CodeFactory/blob/b039d9ea48c07b4b9e923bcc8eae4c1396d076e0/src-tauri/src/agent/permission_intent.rs)、[工具恢复](https://github.com/BumStill/CodeFactory/blob/b039d9ea48c07b4b9e923bcc8eae4c1396d076e0/src-tauri/src/agent/tool_recovery.rs) |
""",
        )
        # Counterexamples: real user-triggered retry actions must STILL be rejected.
        self.assert_rejected(
            "docs/design/example-stability-review.md",
            """# Stability Review

### 事实归属与最小迁移

| 对象 | 唯一事实及约束 | 现有落点 |
|---|---|---|
| 授权和外部动作 | 外部动作失败后向用户提供重试动作并等待用户点击继续。 | [权限](https://example.invalid/permission_intent.rs) |
""",
        )
        self.assert_rejected(
            "docs/specs/feature-specs/example.md",
            """# Spec

## Requirements Traceability

- 工具执行失败后暴露重试动作入口，由用户手动触发恢复。
""",
        )

    def test_source_links_with_retry_in_name_are_allowed_while_ui_controls_and_handoff_links_are_rejected(self) -> None:
        # False-positive group 3 (PR #1350 line 82): Markdown source hyperlink [llm-retry](https://...).
        self.assert_allowed(
            "docs/design/example-stability-review.md",
            """# Stability Review

## 04 对照模块

| 能力 | DSH 已提供 | 贝壳采用方式及筛选条件 |
|---|---|---|
| 中断重试 | [llm-retry](https://github.com/deepseek-ai/deepseek-harness/blob/42235f1263a2e7bd2e07617d27f498dcbb77a261/packages/llm/llm-retry/src/index.ts) 按提供方选择策略，退避前记录计划，可中止等待。 | **随 DSH 引擎整体使用。** 它依赖上游会话、模型、事件与超时机制。贝壳只负责管理总期限、停止执行和核对外部操作回执。 |
""",
        )
        # Counterexamples: real UI button mockup or manual instruction alongside a source link MUST be rejected.
        self.assert_rejected(
            "docs/design/example-stability-review.md",
            """# Stability Review

## 04 对照模块

| 能力 | DSH 已提供 | 贝壳采用方式及筛选条件 |
|---|---|---|
| 中断重试 | [llm-retry](https://github.com/deepseek-ai/deepseek-harness/blob/42235f1263a2e7bd2e07617d27f498dcbb77a261/packages/llm/llm-retry/src/index.ts) 耗尽后展示 [重试] 按钮，由用户点击继续。 | 随引擎使用。 |
""",
        )
        self.assert_rejected(
            "docs/design/example-stability-review.md",
            """# Stability Review

## 04 对照模块

- 模型请求失败后请用户点击 [重试失败步骤](https://example.invalid/retry) 继续任务。
""",
        )
        self.assert_rejected(
            "docs/design/example-stability-review.md",
            """# Stability Review

## 04 对照模块

- [llm-retry](https://example.invalid/packages/llm/llm-retry/src/index.ts) 仅处理单次退避，耗尽后展示 [继续执行] 等待用户恢复。
""",
        )

    def test_adversarial_table_header_fence_and_pipe_bypasses_are_rejected(self) -> None:
        # F1.1: Normative headers containing words like 故障/问题/历史 must NOT exempt the column.
        for header in ("故障整改方案", "问题处理", "历史与新设计"):
            with self.subTest(header=header):
                self.assert_rejected(
                    "docs/specs/feature-specs/example.md",
                    f"# Spec\n\n## 恢复方案\n\n| 场景 | {header} |\n|---|---|\n"
                    "| Provider 超时 | 显示“重试失败步骤”按钮，等待用户点击继续。 |\n",
                )

        # F1.2: Fenced wireframes, unclosed pipes, and back-to-back tables must NOT hide violations.
        self.assert_rejected(
            "docs/design/example-ux.md",
            "## 权限超时\n\n```text\n| 权限失败，请点击 [重试失败步骤] |\n```\n",
        )
        self.assert_rejected(
            "docs/design/example-ux.md",
            "## 权限超时\n\n```text\n| 权限故障提示 |\n| [已修复，重试] [回到对话处理] |\n```\n",
        )
        self.assert_rejected(
            "docs/design/example-ux.md",
            "## 状态\n\n| 场景 | 整改方向 |\n| --- | --- |\n"
            "| 断点说明 | 正常文本\n"
            "| Provider 超时 | 显示 [重试失败步骤] 按钮，等待用户点击继续。 |\n",
        )
        self.assert_rejected(
            "docs/design/example-ux.md",
            "## 方案\n\n| 证据 | 备注 |\n| --- | --- |\n| 旧版失败 | 无 |\n"
            "| 场景 | 整改方案 |\n| --- | --- |\n"
            "| Provider 超时后请用户点击 [重试失败步骤] | ok |\n",
        )

        # F1.3: Pipes inside backticks must not shift normative cells into a safe column.
        self.assert_rejected(
            "docs/design/example-ux.md",
            "## 方案\n\n| 整改方案 | 证据 |\n|---|---|\n"
            "| 权限失败 (`E_AUTH | E_TIMEOUT`) 后请用户点击 [重试失败步骤] | 038-R |\n",
        )

        # F5.1: First two rows of a table with a 禁止 column must still reject normative-column violations.
        self.assert_rejected(
            "docs/design/example-ux.md",
            "## 状态\n\n| state | expected | 禁止 |\n| --- | --- | --- |\n"
            "| failed | 失败后请用户点击 [重试失败步骤] 按钮 | 回到对话处理 |\n",
        )
        self.assert_rejected(
            "docs/specs/feature-specs/example.md",
            "# Spec\n\n不得显示以下文案：\n\n## 恢复契约\n技术失败后请用户点击 [重试失败步骤]。\n",
        )

    def test_adversarial_historical_smuggling_interactive_links_and_action_phrasing(self) -> None:
        # F2.1 & F2.2: Smuggled normative takeover alongside historical nouns or ASCII/comma clauses.
        smuggled = (
            "- 升级失败后，旧版手动重试，继续沿用。",
            "- 历史故障通过点击重试恢复。",
            "- 权限超时场景，此前版本提供手动重试，当前保留。",
            "- 曾出现授权超时，本版本保持手动重试，用户可点击 [继续执行]。",
            "- 旧版 had timeout issues; on failure the user clicks retry button to continue.",
            "- 旧版等待中手动重试未刷新清单; 失败后需要用户点击重试恢复",
            "- On provider timeout, do not retry automatically. Ask the user to click retry button.",
            "- Provider 超时后不再自动重试，请用户点击 [重试失败步骤] 按钮。",
        )
        for line in smuggled:
            with self.subTest(line=line):
                self.assert_rejected(
                    "docs/specs/feature-specs/example.md",
                    f"# Spec\n\n## 恢复方案\n\n{line}\n",
                )

        # F3.1: Interactive links & button-plus-note syntax must still be rejected.
        interactive = (
            "- Provider 候选耗尽后提供 [继续执行](javascript:retry())。",
            "- 权限失败后展示 [重试失败步骤](#retry) 以便恢复。",
            "- 模型请求失败后展示 [重试失败步骤](https://app.example/retry) 恢复任务。",
            "- Provider 超时后展示 [继续执行](超时后展示)。",
        )
        for line in interactive:
            with self.subTest(line=line):
                self.assert_rejected(
                    "docs/specs/feature-specs/example.md",
                    f"# Spec\n\n## 恢复方案\n\n{line}\n",
                )

        # F3.2: Reference-style source links and source links near 入口 must be allowed.
        self.assert_allowed(
            "docs/design/example-stability-review.md",
            """# Review

## 04 对照模块

- 中断超时处理见 [llm-retry][dsh-retry]。

| 能力 | 入口说明 |
|---|---|
| 中断重试 | 入口见 [llm-retry](https://github.com/deepseek-ai/deepseek-harness/blob/main/packages/llm/llm-retry/src/index.ts) |

[dsh-retry]: https://github.com/deepseek-ai/deepseek-harness/blob/main/packages/llm/llm-retry/src/index.ts
""",
        )

        # F4.1: System-owned action phrasing allowed; user-offered external action rejected.
        self.assert_allowed(
            "docs/specs/feature-specs/example.md",
            "# Spec\n\n## 恢复方案\n\n"
            "- Provider 超时后，系统执行恢复动作并自动重试。\n"
            "- 技术失败后，系统记录动作日志并自动重试。\n",
        )
        self.assert_rejected(
            "docs/specs/feature-specs/example.md",
            "# Spec\n\n## 恢复方案\n\n- 工具调用失败后，展示一个外部动作供用户重试。\n",
        )

    def test_changed_path_ratchet_catches_context_lifting_heading_deletion_and_header_rename(self) -> None:
        # F5.3: Deleting a safe heading or renaming a forbidden header must be caught.
        with tempfile.TemporaryDirectory() as temp_dir:
            repo = Path(temp_dir)
            self._git(repo, "init", "-b", "main")
            self._git(repo, "config", "user.name", "Contract Test")
            self._git(repo, "config", "user.email", "contract@example.invalid")
            target = repo / "docs/specs/feature-specs/example.md"
            target.parent.mkdir(parents=True)
            target.write_text(
                "# Spec\n\n## 问题\n" + "\n" * 6
                + "技术失败后请用户点击 [重试失败步骤]。\n",
                encoding="utf-8",
            )
            self._git(repo, "add", ".")
            self._git(repo, "commit", "-m", "base safe section")
            base = self._git(repo, "rev-parse", "HEAD")

            # Remove the safe heading `## 问题` without touching the violation line 7 lines below.
            target.write_text(
                "# Spec\n\n## 恢复方案\n" + "\n" * 6
                + "技术失败后请用户点击 [重试失败步骤]。\n",
                encoding="utf-8",
            )
            self._git(repo, "add", ".")
            self._git(repo, "commit", "-m", "lift section into normative")
            violations = validate_changed_paths(repo, base)
            self.assertIsNotNone(violations)
            self.assertEqual(len(violations or []), 1)

    def test_round2_fence_historical_negation_word_boundary_and_real_repo_patterns(self) -> None:
        # R2-1: Inline triple-backtick code span at start of line must NOT be skipped as a fence.
        self.assert_rejected(
            "docs/specs/feature-specs/example.md",
            "# Spec\n\n## 恢复方案\n\n```E_TIMEOUT``` 失败后请用户点击 [重试失败步骤] 按钮。\n",
        )

        # R2-2: Historical condition + retention/default/handoff phrasing must STILL be rejected.
        for line in (
            "- 旧版失败时手动重试，后续继续支持。",
            "- 历史故障失败时支持手动重试，维持不变。",
            "- 旧版超时失败后弹出“回复继续”提示，仍维持该流程。",
            "- 此前版本异常触发手动重试，默认开启。",
            "- 旧版失败后直接中断，v2 仍支持手动重试。",
        ):
            with self.subTest(line=line):
                self.assert_rejected(
                    "docs/specs/feature-specs/example.md",
                    f"# Spec\n\n## 恢复方案\n\n{line}\n",
                )

        # R2-3: Real-repo safe phrases must NOT false-positive.
        for line in (
            "- `continuity_checkpointed`：内部保存成功，用户可见“继续处理中”；",
            "- 失败回退后用户可见助手结论并重试一次。",
            "- 系统技术失败由系统自动重试/自愈，不指示用户执行 Git 操作。",
            "- 按退避自动重试，不进入 waiting_user，不要求用户操作。",
            "- Provider 超时仅展示一条低对比 retry 提示、技术详情折叠且无 CTA。",
            "- Provider 失败后，系统向用户展示外部动作摘要，并自动重试。",
            "- Provider 超时后，UI 展示系统恢复动作进度并自动重试。",
            "- Provider 失败退避见 [retry-policy](./recovery.md#retry-policy)。",
        ):
            with self.subTest(safe_line=line):
                self.assert_allowed(
                    "docs/specs/feature-specs/example.md",
                    f"# Spec\n\n## 恢复方案\n\n{line}\n",
                )

        # R2-5: English `no` must not match inside `notice`.
        self.assert_rejected(
            "docs/specs/feature-specs/example.md",
            "# Spec\n\n## Recovery\n\n- On provider timeout, show a notice to click retry button.\n",
        )

        # Real-repo safe compounds: internal entry points, system-prefixed continuation,
        # and manual race conditions (not manual retry controls).
        for line in (
            "- Objective 恢复由共享唤醒入口与执行入口驱动，不引入人工按钮。",
            "- 系统继续处理技术超时；仅 `nextActionOwner=user` 可显示“需要你处理”。",
            "- 调度器通过租约隔离解决后台恢复与手动竞态，不暴露人工恢复动作。",
        ):
            with self.subTest(real_repo_safe=line):
                self.assert_allowed(
                    "docs/specs/feature-specs/example.md",
                    f"# Spec\n\n## 恢复方案\n\n{line}\n",
                )

        # Counterexamples: retry/action entry points, user-directed continuation,
        # and manual retry must STILL be rejected.
        for line in (
            "- 超时失败时向用户暴露重试入口。",
            "- 网络异常后在卡片展示重试动作入口。",
            "- Provider 超时后由用户继续处理并点击恢复。",
            "- 后台任务超时后支持手动重试以解决状态异常。",
        ):
            with self.subTest(real_repo_counterexample=line):
                self.assert_rejected(
                    "docs/specs/feature-specs/example.md",
                    f"# Spec\n\n## 恢复方案\n\n{line}\n",
                )

    def test_round3_system_prefix_historical_retention_and_negation_scope(self) -> None:
        # R3-1: System-prefixed action text MUST still be rejected when wrapped in UI/takeover controls.
        self.assert_rejected(
            "src/components/FailureCard.tsx",
            "export function F({ error }: P) { return error ? <button onClick={onRetry}>系统重试</button> : null; }\n",
        )
        self.assert_rejected(
            "src-tauri/src/agent/recovery.rs",
            'let msg = "技术失败，请点击系统继续处理";\n',
        )
        for line in (
            "- 技术失败后，用户点击系统重试按钮。",
            "- Provider 失败后显示 [系统重试] 按钮，等待用户点击。",
            "- 授权失败后，请手动触发系统继续执行。",
            "- 技术失败后请点击 [系统自动重试] 按钮恢复任务。",
            # R3-2: Comma-separated historical retention smuggling must be rejected.
            "- 旧版曾提供手动重试，当前场景同样适用。",
            "- 旧版曾采用手动重试，新方案继续采用。",
            "- 旧版曾提供手动重试，当前不再自动恢复而是保留。",
            # R3-3: Exposing command entry point to user for retry must be rejected.
            "- Provider 失败后向用户提供命令入口以重试失败步骤。",
            # R3-4: Unrelated `未` before a comma must not negate manual retry after the comma.
            "- 权限超时后未自动恢复，只能人工重试。",
            "- 旧版未刷新清单时手动重试，继续沿用该方式。",
        ):
            with self.subTest(r3_rejected=line):
                self.assert_rejected(
                    "docs/specs/feature-specs/example.md",
                    f"# Spec\n\n## 恢复方案\n\n{line}\n",
                )

        # Safe controls for R3-1..R3-4: comma before 仅, old-replaced-by-auto, and action summary display.
        for line in (
            "- system-owned 恢复是“系统继续处理”，仅 `nextActionOwner=user` 可显示“需要你处理”。",
            "- 旧版曾要求手动重试，新版改为系统自动重试，不再展示按钮。",
            "- Provider 失败后，系统向用户展示外部动作摘要，并自动重试。",
        ):
            with self.subTest(r3_allowed=line):
                self.assert_allowed(
                    "docs/specs/feature-specs/example.md",
                    f"# Spec\n\n## 恢复方案\n\n{line}\n",
                )

    def test_grok_cloud_review_block_findings_and_controls(self) -> None:
        # 1. Source/doc links whose visible text carries a user-clicked retry action must be rejected.
        for line in (
            "- Provider 超时后请用户点击 `[重试失败步骤](src/components/RetryButton.tsx)`。",
            "- Provider 超时后请用户点击 [重试失败步骤](src/components/RetryButton.tsx)。",
            "- Provider 超时后请用户点击 [重试失败步骤](docs/design/recovery.md)。",
            "- Provider 超时后请用户点击 [重试失败步骤][retry-doc]。\n\n[retry-doc]: docs/design/recovery.md",
            "- On provider timeout, ask the user to click [Retry](src/components/RetryButton.tsx).",
            "- On provider timeout, show [retry-button](src/components/RetryButton.tsx).",
            # 2. Negating automatic recovery does NOT cancel historical manual takeover.
            "- 技术失败后旧版曾提供手动重试，当前不再提供自动恢复而是保留。",
            "- 技术失败后旧版曾提供手动重试，当前禁止自动恢复而是保留。",
            # 3. Negated user action before a comma must not swallow a click/retry after the comma.
            "- 技术失败后无需用户排查日志，直接点击重试失败步骤。",
            "- 技术失败后不要求用户手动排查，直接点击重试。",
        ):
            with self.subTest(grok_block_rejected=line):
                self.assert_rejected(
                    "docs/specs/feature-specs/example.md",
                    f"# Spec\n\n## 恢复方案\n\n{line}\n",
                )

        # Controls: pure source/doc links & system auto-retry without user action remain allowed.
        for line in (
            "- Provider 失败退避详见 [retry-policy](docs/design/recovery.md)。",
            "- 自动退避调度见 [重试调度实现](src-tauri/src/agent/provider_recovery.rs)。",
            "- 技术失败后系统自动重试，无需用户操作。",
        ):
            with self.subTest(grok_block_control_allowed=line):
                self.assert_allowed(
                    "docs/specs/feature-specs/example.md",
                    f"# Spec\n\n## 恢复方案\n\n{line}\n",
                )


if __name__ == "__main__":
    unittest.main()



