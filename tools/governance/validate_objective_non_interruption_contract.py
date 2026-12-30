#!/usr/bin/env python3
"""Reject manual user takeover contracts for system-owned technical failures.

This is intentionally a semantic, context-aware gate rather than a forbidden-word
list. Product documentation must remain free to describe historical defects and
forbidden copy, while normative specs and production UI copy must not make a user
click retry/continue/resend to recover a technical objective.
"""

from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys
from collections import Counter
from dataclasses import dataclass
from pathlib import Path, PurePosixPath
from typing import Iterable, Sequence


REPO_ROOT = Path(__file__).resolve().parents[2]
VIOLATION_CODE = "OBJECTIVE_MANUAL_TECHNICAL_HANDOFF"

DOC_PREFIXES = ("docs/specs/", "docs/design/")
SOURCE_PREFIXES = ("src/", "src-tauri/src/")
SOURCE_SUFFIXES = {".rs", ".ts", ".tsx", ".js", ".jsx", ".html"}
TEST_PATH_RE = re.compile(
    r"(?:^|/)(?:tests?|__tests__|fixtures?)(?:/|$)|"
    r"\.(?:test|spec|stories)\.(?:[cm]?[jt]sx?|rs)$",
    re.IGNORECASE,
)

ACTION_RE = re.compile(
    r"(?:"
    r"继续(?:执行|处理|任务)|"
    r"回复.{0,6}继续|"
    r"重试(?:失败(?:步骤|项|任务)?|原端点|读取|任务|执行|请求)?|"
    r"已修复.{0,6}重试|"
    r"重新(?:发送|运行)(?:需要继续的内容|内容|消息|任务|失败步骤)?|"
    r"回到对话(?:处理)?|"
    r"再试一次|"
    r"\b(?:retry|continue|resend|back\s+to\s+chat)\b"
    r")",
    re.IGNORECASE,
)

TECHNICAL_RE = re.compile(
    r"(?:"
    r"技术|失败|错误|异常|中断|超时|耗尽|不可用|断开|崩溃|"
    r"恢复|修复|授权|权限|凭据|端点|候选|路由|"
    r"provider|transport|auth|credential|permission|route|"
    r"error|failed|failure|timeout|timed[_ -]?out|channel[_ -]?closed|"
    r"blocked|incident|panic|remediation|restart|"
    r"CI|测试失败|验证失败|检查失败|进程退出|应用退出"
    r")",
    re.IGNORECASE,
)

TAKEOVER_RE = re.compile(
    r"(?:"
    r"按钮|点击|"
    r"(?<!执行)(?<!唤醒)(?<!命令)(?<!调度)(?<!工具)(?<!统一)(?<!代码)入口|"
    r"(?:用户|手动|人工|交互|按钮|卡片)动作|"
    r"动作(?:按钮|入口|CTA)|"
    r"向用户(?:提供|展示|显示|暴露)[^，,。；;\n]{0,12}(?:入口|按钮|CTA|(?:重试|继续|恢复|外部)?动作(?!摘要|进度|日志|状态|记录|回执|键|边界|意图))|"
    r"(?:提供|展示|显示|暴露).{0,8}(?:重试|继续|恢复|外部)?动作(?!摘要|进度|日志|状态|记录|回执|键|边界|意图)|"
    r"(?:(?:供|让|由|要求|需要|允许)用户|用户(?:(?:需要|必须|应当|应|可(?!见)).{0,8})?)"
    r"(?:点击|操作|触发|回复|发送|推动|手动|重试|继续|恢复|执行)|"
    r"等待用户|由用户|需要你|"
    r"请(?:你|用户|在|先|回复|重新|点击|稍后|提供|打开|检查|完成|修复|手动|重试|继续|再试)|"
    r"手动(?!竞态)|人工|输入框|"
    r"CTA|\baction\b|(?:aria-)?label\s*[:=]|\bbutton\b|onClick|"
    r"retry_primary|user[_ -]?action|"
    r"(?:please|ask\s+the\s+user\s+to|the\s+user\s+(?:clicks?|must|should))\s+"
    r"(?:click\s+)?(?:retry|continue|resend)"
    r")",
    re.IGNORECASE,
)

SYSTEM_OWNED_RE = re.compile(
    r"(?:"
    r"系统(?:正在|会|将|自动|继续|持有)|自动(?:重试|续接|恢复|继续)|"
    r"无需用户|不需要用户|system[_ -]?owned|supervisor|remediation|"
    r"recovery owner|waiting_system|platform_incident|failed_internal"
    r")",
    re.IGNORECASE,
)
TYPED_USER_WAIT_RE = re.compile(
    r"(?:core[_ -]?input|核心输入|typed\s+input|needs_business_decision|business\s+decision|业务决定)",
    re.IGNORECASE,
)

SAFE_SECTION_RE = re.compile(
    r"(?:"
    r"问题|背景|现状|历史|根因|风险|非目标|兼容|Compatibility|证据|Evidence|"
    r"文案禁区|禁用|禁止|反例|不可接受|旧行为|被取代|superseded"
    r")",
    re.IGNORECASE,
)

DIRECT_NEGATION_PREFIXES = (
    r"不得",
    r"不应",
    r"不要",
    r"不再",
    r"不允许",
    r"不显示",
    r"不提供",
    r"不要求",
    r"不依赖",
    r"不生成",
    r"不使用",
    r"不出现",
    r"不需要",
    r"无需",
    r"禁止",
    r"删除",
    r"移除",
    r"取代",
    r"拒绝",
    r"无(?:人工|手动)?",
    r"没有(?:人工|手动)?",
    r"未(?:要求|提供|显示|触发|允许|支持|采用|使用|引入|暴露|再)",
    r"不能(?:[^，,。；;\n]{0,18}或)?(?:要求|显示|提供|依赖|生成|使用|作为|变成)",
    r"不能把",
    r"\bmust\s+not\b",
    r"\bdo\s+not\b",
    r"\bwithout\s+(?:a\s+)?user\b",
    r"\bwithout(?:\s+a)?\b",
    r"\bno\s+manual\b",
    r"\bno\b",
    r"\bnever\b",
)
DIRECT_NEGATION_RE = re.compile(
    rf"(?:{'|'.join(DIRECT_NEGATION_PREFIXES)})[^，,。；;\n]{{0,32}}{ACTION_RE.pattern}",
    re.IGNORECASE,
)
NEGATIVE_EXAMPLE_ENUM_RE = re.compile(
    r"(?:禁止|不得|禁用|不应|不要|不再|删除|移除|拒绝)[^。；;\n]{0,30}"
    r"(?:文案|按钮|动作|入口|CTA|提示|恢复契约)[^。；;\n]{0,8}"
    r"(?:，|,|：|:)\s*(?:例如|如|比如|譬如|e\.g\.)",
    re.IGNORECASE,
)
NEGATIVE_INTRO_RE = re.compile(
    r"(?:不得|禁止|不应|不再|不要|删除|移除|拒绝).{0,24}"
    r"(?:以下|这些|该|此类)?(?:文案|按钮|动作|入口|CTA|恢复契约)",
    re.IGNORECASE,
)
SAFE_TABLE_HEADER_FULL_RE = re.compile(
    r"^(?:"
    r"禁止(?:文案|项|行为|内容)?|不得|禁用(?:文案|项|内容)?|"
    r"证据|现状|历史(?:缺陷|故障|问题|记录|行为)?|"
    r"缺陷|故障|问题|现象|复现|旧行为|反例|"
    r"forbidden(?:\s+copy)?|evidence"
    r")$",
    re.IGNORECASE,
)
NORMATIVE_TABLE_HEADER_RE = re.compile(
    r"(?:整改|方案|处理|恢复|设计|目标|策略|要求|契约|预期|建议|action|recovery|fix)",
    re.IGNORECASE,
)
HISTORICAL_INLINE_RE = re.compile(
    r"旧(?:文案|行为|实现|契约).{0,100}(?:取代|删除|不再|禁止|为准)",
    re.IGNORECASE,
)
HISTORICAL_DEFECT_STATEMENT_RE = re.compile(
    r"(?:"
    r"(?:旧版本?|历史(?:缺陷|故障|版本|行为|记录)|此前版本?)[^，,。；;]{0,36}"
    r"(?:曾|未|没有|不会|无法|导致|遗漏|漏|错|卡住)|"
    r"曾(?:出现|发生|导致)[^，,。；;]{0,36}(?:未|没有|遗漏|卡住)"
    r")",
    re.IGNORECASE,
)
NORMATIVE_MANDATE_RE = re.compile(
    r"(?:"
    r"新版|新方案|改为|沿用|保留|保持|延续|现阶段|当前|本版本|"
    r"仍|维持|照旧|默认|后续|继续支持|继续采用|同样适用|支持手动|弹出|回复继续|回到对话|重新发送|再试一次|"
    r"应当|必须|要求用户|需要用户|由用户|供用户|让用户|等待用户|通过点击|"
    r"用户.{0,6}(?:点击|操作|触发|回复|发送|推动|手动|重试|继续|恢复|执行)|"
    r"请(?:你|用户)?(?:点击|手动|重试|继续|重新发送|回复)|"
    r"(?:显示|提供|展示|暴露).{0,10}(?:按钮|入口|动作|\[)|"
    r"\[[^\]\n]+\]|按钮|入口|"
    r"\b(?:must|should|keep|retain|click|manual|please)\b"
    r")",
    re.IGNORECASE,
)
HISTORICAL_RETENTION_RE = re.compile(
    r"(?:"
    r"沿用|保留|保持|延续|现阶段|当前|本版本|新方案|"
    r"仍|维持|照旧|默认|后续|继续支持|继续采用|同样适用|支持手动|"
    r"\b(?:keep|retain|still\s+applies)\b"
    r")",
    re.IGNORECASE,
)
HISTORICAL_REPLACED_BY_AUTO_RE = re.compile(
    r"(?:"
    r"改为[^，,。；;\n]{0,16}(?:系统|自动)|"
    r"由(?:系统|后台)自动(?:重试|恢复|继续|接管)|"
    r"(?:不再(?:展示|显示|提供|要求|保留|支持|使用|依赖|出现|允许)|不得|禁止|移除|删除|取代)"
    r"[^，,。；;\n]{0,10}(?:手动|人工|用户|按钮|入口|CTA|该(?:方式|按钮|入口|流程|文案)|旧(?:方式|流程|行为|文案|契约))"
    r")",
    re.IGNORECASE,
)
SOURCE_LINK_TARGET_RE = re.compile(
    r"^(?:"
    r"https?://(?:github\.com|gitlab\.com)/[^)\s]+/(?:blob|tree|commit|pull|issues|actions/runs)/[^)\s]+|"
    r"(?:\.{0,2}/)?[A-Za-z0-9_./-]+\.(?:rs|tsx?|jsx?|mjs|cjs|py|md|ya?ml|json|toml|sql|sh|ps1|html|css)(?:#[A-Za-z0-9_.-]+)?"
    r")$",
    re.IGNORECASE,
)
MARKDOWN_LINK_RE = re.compile(r"\[([^\]\n]+)\]\(([^)\n]+)\)")
MARKDOWN_REF_LINK_RE = re.compile(r"\[([^\]\n]+)\]\[([^\]\n]+)\]")
MARKDOWN_REF_DEF_RE = re.compile(r"^\s{0,3}\[([^\]\n]+)\]:\s*<?(\S+?)>?\s*$")
MARKDOWN_CONTROL_RE = re.compile(
    r"\[[^\]\n]*(?:重试|继续|重新发送|回到对话|retry|continue|resend)[^\]\n]*\]",
    re.IGNORECASE,
)
OPEN_FENCE_RE = re.compile(r"^\s{0,3}(?:(`{3,})[^`]*|(~{3,}).*)$")
CLOSE_FENCE_RE = re.compile(r"^\s{0,3}(`{3,}|~{3,})\s*$")
SENTENCE_BOUNDARY_RE = re.compile(
    r"(?:[。；;]|(?<=[a-z0-9])\.\s+(?=[A-Z]))",
)
CLAUSE_BOUNDARY_RE = re.compile(
    r"(?:"
    r"[。；;]|"
    r"(?<=[a-z0-9])\.\s+(?=[A-Z])|"
    r"[，,](?=\s*(?:但|仅|而是|改为|新版|新方案|现阶段|当前|本版本|仍|维持|后续|默认|请|由用户|供用户|让用户|需要用户|要求用户|等待用户|"
    r"用户.{0,4}(?:点击|操作|手动|重试|继续)|however\b|but\b|instead\b|please\b|ask\s+the\s+user\b|the\s+user\s+(?:clicks?|must|should)\b))"
    r")",
    re.IGNORECASE,
)
NEGATIVE_ASSERTION_RE = re.compile(
    r"(?:negative|forbidden|负向|禁用).{0,28}(?:copy|assert|文案|断言)|"
    r"(?:发布阻断|阻断缺陷|forbidden copy)",
    re.IGNORECASE,
)
CORE_INPUT_ACTION_RE = re.compile(
    r"(?:重试|重新)(?:登录|验证|授权)|验证失败.{0,12}重试|"
    r"(?:retry|restart)\s+(?:login|oauth|authentication)",
    re.IGNORECASE,
)
COMMENT_LINE_RE = re.compile(r"^\s*(?://|/\*|\*|\*/|<!--)")
HEADING_RE = re.compile(r"^\s{0,3}#{1,6}\s+(.+?)\s*$")
TABLE_SEPARATOR_RE = re.compile(r"^:?-{3,}:?$")
DIFF_HUNK_RE = re.compile(
    r"^@@\s+-\d+(?:,\d+)?\s+\+(?P<start>\d+)(?:,(?P<count>\d+))?\s+@@"
)


@dataclass(frozen=True)
class Violation:
    code: str
    path: str
    line: int
    message: str
    excerpt: str


def _normalise_path(path: str | Path) -> str:
    return PurePosixPath(str(path).replace("\\", "/")).as_posix().lstrip("./")


def _is_protected_path(path: str) -> bool:
    if path.startswith(DOC_PREFIXES):
        return path.endswith(".md")
    if not path.startswith(SOURCE_PREFIXES):
        return False
    if TEST_PATH_RE.search(path):
        return False
    return PurePosixPath(path).suffix.lower() in SOURCE_SUFFIXES


def _is_source_path(path: str) -> bool:
    return path.startswith(SOURCE_PREFIXES)


def _directly_negates_action_at(clause: str, action: re.Match[str]) -> bool:
    window_start = max(0, action.start() - 40)
    window = clause[window_start : action.end()]
    return bool(DIRECT_NEGATION_RE.search(window))


def _previous_lines_forbid_copy(lines: Sequence[str], index: int) -> bool:
    """Only apply a negative-intro heading/lead-in within the same contiguous block."""
    start = max(0, index - 3)
    for i in range(index - 1, start - 1, -1):
        prev = lines[i]
        if not prev.strip() or HEADING_RE.match(prev) or _table_cells(prev) is not None:
            break
        if NEGATIVE_INTRO_RE.search(prev):
            return True
    return False


def _context(lines: Sequence[str], index: int, radius: int = 4) -> str:
    start = max(0, index - radius)
    end = min(len(lines), index + radius + 1)
    return "\n".join(lines[start:end])


def _table_cells(line: str) -> list[str] | None:
    """Split a Markdown table row ignoring pipes inside backticks and escaped pipes."""
    stripped = line.strip()
    if not (stripped.startswith("|") and stripped.endswith("|")):
        return None
    # Reject trailing escaped pipe `\|` as unclosed row.
    backslashes = 0
    pos = len(stripped) - 2
    while pos >= 0 and stripped[pos] == "\\":
        backslashes += 1
        pos -= 1
    if backslashes % 2 == 1:
        return None

    inner = stripped[1:-1]
    cells: list[str] = []
    current: list[str] = []
    in_code = False
    i = 0
    while i < len(inner):
        ch = inner[i]
        if ch == "\\" and not in_code and i + 1 < len(inner) and inner[i + 1] == "|":
            current.append("|")
            i += 2
            continue
        if ch == "`":
            in_code = not in_code
            current.append(ch)
            i += 1
            continue
        if ch == "|" and not in_code:
            cells.append("".join(current).strip())
            current = []
            i += 1
            continue
        current.append(ch)
        i += 1
    cells.append("".join(current).strip())
    return cells


def _is_table_separator(cells: list[str] | None) -> bool:
    return bool(cells) and all(TABLE_SEPARATOR_RE.fullmatch(cell) for cell in cells)


def _is_safe_table_header_cell(cell: str) -> bool:
    cleaned = re.sub(r"[\s*_`：:()（）\[\]【】]", "", cell)
    if not cleaned or NORMATIVE_TABLE_HEADER_RE.search(cleaned):
        return False
    return bool(SAFE_TABLE_HEADER_FULL_RE.fullmatch(cleaned))


def _step_fence(
    line: str, in_fence: bool, fence_char: str, fence_len: int
) -> tuple[bool, bool, str, int]:
    """Advance CommonMark fenced code block state. Returns (is_fence_line, in_fence, char, length)."""
    if not in_fence:
        opened = OPEN_FENCE_RE.match(line)
        if opened:
            marker = opened.group(1) or opened.group(2)
            return True, True, marker[0], len(marker)
        return False, False, "", 0
    closed = CLOSE_FENCE_RE.match(line)
    if closed:
        marker = closed.group(1)
        if marker[0] == fence_char and len(marker) >= fence_len:
            return True, False, "", 0
    return False, True, fence_char, fence_len


def _collect_source_link_refs(lines: Sequence[str]) -> set[str]:
    refs: set[str] = set()
    in_fence = False
    fence_char = ""
    fence_len = 0
    for line in lines:
        is_fence, in_fence, fence_char, fence_len = _step_fence(
            line, in_fence, fence_char, fence_len
        )
        if is_fence or in_fence:
            continue
        match = MARKDOWN_REF_DEF_RE.match(line)
        if match and SOURCE_LINK_TARGET_RE.fullmatch(match.group(2).strip()):
            refs.add(match.group(1).strip().lower())
    return refs


CODE_SLUG_LINK_LABEL_RE = re.compile(
    r"^`?[A-Za-z0-9_./:-]+`?$"
)
UI_LINK_LABEL_HINT_RE = re.compile(r"(?:button|btn|cta|click)", re.IGNORECASE)


def _source_link_replacement(label: str) -> str:
    stripped = label.strip().strip("`").strip()
    if (
        CODE_SLUG_LINK_LABEL_RE.fullmatch(stripped)
        and any(sep in stripped for sep in ("-", "_", "/", "."))
        and not UI_LINK_LABEL_HINT_RE.search(stripped)
    ):
        return "SOURCE_LINK"
    return label


def _replace_source_links(text: str, source_link_refs: set[str]) -> str:
    """Normalise verifiable source/doc links without hiding UI handoff text.

    Pure code/package/file slugs (such as ``[llm-retry](https://github.com/...)``
    or ``[retry-policy](docs/design/recovery.md)``) become ``SOURCE_LINK`` so
    adjacent prose like ``入口见 [llm-retry](...)`` does not false-positive.
    Natural-language or UI-like labels (such as ``[重试失败步骤](...)`` or
    ``[Retry](...)``) are unwrapped to their visible label text so handoff copy
    like ``请用户点击 [重试失败步骤](...)`` is still caught, while plain
    descriptive references like ``见 [重试调度实现](...)`` remain allowed.
    Interactive links (``javascript:``, ``#anchors``, arbitrary app URLs) and
    button-plus-note syntax like ``[继续执行](超时后展示)`` are preserved intact
    with brackets so ``MARKDOWN_CONTROL_RE`` catches them.
    """
    def _inline_sub(match: re.Match[str]) -> str:
        target = match.group(2).strip()
        if SOURCE_LINK_TARGET_RE.fullmatch(target):
            return _source_link_replacement(match.group(1))
        return match.group(0)

    def _ref_sub(match: re.Match[str]) -> str:
        ref = match.group(2).strip().lower()
        if ref in source_link_refs:
            return _source_link_replacement(match.group(1))
        return match.group(0)

    replaced = MARKDOWN_LINK_RE.sub(_inline_sub, text)
    if source_link_refs:
        replaced = MARKDOWN_REF_LINK_RE.sub(_ref_sub, replaced)
    return replaced


def _rust_test_lines(lines: Sequence[str]) -> set[int]:
    """Best-effort line map for conventional `#[cfg(test)] mod tests { ... }` blocks."""

    test_lines: set[int] = set()
    cfg_test_pending = False
    in_test_module = False
    brace_depth = 0
    for index, line in enumerate(lines):
        if not in_test_module and "#[cfg(test)]" in line:
            cfg_test_pending = True
            test_lines.add(index)
            continue
        if cfg_test_pending and not in_test_module:
            test_lines.add(index)
            if re.search(r"\bmod\s+tests\b", line) and "{" in line:
                in_test_module = True
                brace_depth = line.count("{") - line.count("}")
            elif line.strip() and not line.lstrip().startswith("#"):
                cfg_test_pending = False
            continue
        if in_test_module:
            test_lines.add(index)
            brace_depth += line.count("{") - line.count("}")
            if brace_depth <= 0:
                in_test_module = False
                cfg_test_pending = False
    return test_lines


def _is_historical_defect_clause(clause: str, sentence: str) -> bool:
    if not HISTORICAL_DEFECT_STATEMENT_RE.search(clause):
        return False
    if NORMATIVE_MANDATE_RE.search(clause):
        return False
    if HISTORICAL_RETENTION_RE.search(sentence) and not HISTORICAL_REPLACED_BY_AUTO_RE.search(sentence):
        return False
    return True


def _split_sentences(text: str) -> list[str]:
    parts = [part for part in SENTENCE_BOUNDARY_RE.split(text) if part and part.strip()]
    return parts or [text]


def _split_clauses(text: str) -> list[str]:
    parts = [part for part in CLAUSE_BOUNDARY_RE.split(text) if part and part.strip()]
    return parts or [text]


def _action_match_is_takeover(
    segment: str, action: re.Match[str], source: bool
) -> bool:
    if re.search(r"(?:回复|重新发送|回到对话|已修复|再试)", action.group(0), re.I):
        return True
    local_start = max(0, action.start() - 80)
    local_end = min(len(segment), action.end() + 80)
    local_context = segment[local_start:local_end]
    takeover_context = re.sub(
        r"(?:无需|不需要|不要求|不指示|不得要求|不要让|不要询问)用户[^，,。；;\n]{0,16}"
        r"(?:点击|操作|触发|回复|发送|推动|手动|重试|继续|恢复|执行)?",
        "",
        local_context,
        flags=re.IGNORECASE,
    )
    takeover_context = re.sub(
        r"(?:不再|不得|不应|不要|无|没有|不|禁止|移除|删除)"
        r"(?:显示|展示|提供|暴露|含|引入|使用|保留)?\s*"
        r"(?:人工|手动|重试|恢复|接管)?(?:按钮|入口|CTA)",
        "",
        takeover_context,
        flags=re.IGNORECASE,
    )
    explicit_takeover = bool(TAKEOVER_RE.search(takeover_context))
    if source:
        return explicit_takeover
    markdown_control = any(
        match.start() <= action.start() and action.end() <= match.end()
        for match in MARKDOWN_CONTROL_RE.finditer(segment)
    )
    return explicit_takeover or markdown_control


def _find_manual_handoff_action(
    segment: str,
    context: str,
    *,
    source: bool,
    source_link_refs: set[str],
) -> re.Match[str] | None:
    cleaned = segment if source else _replace_source_links(segment, source_link_refs)
    sentences = [cleaned] if source else _split_sentences(cleaned)
    for sentence in sentences:
        clauses = [sentence] if source else _split_clauses(sentence)
        for clause in clauses:
            if not ACTION_RE.search(clause):
                continue
            if (
                HISTORICAL_INLINE_RE.search(clause)
                or NEGATIVE_ASSERTION_RE.search(clause)
                or CORE_INPUT_ACTION_RE.search(clause)
                or (not source and NEGATIVE_EXAMPLE_ENUM_RE.search(clause))
            ):
                continue
            if not source and _is_historical_defect_clause(clause, sentence):
                continue
            if SYSTEM_OWNED_RE.search(clause) and TYPED_USER_WAIT_RE.search(clause):
                continue
            for action in ACTION_RE.finditer(clause):
                if _directly_negates_action_at(clause, action):
                    continue
                takeover = _action_match_is_takeover(clause, action, source)
                if SYSTEM_OWNED_RE.search(context) and not takeover:
                    continue
                if takeover:
                    return action
    return None


def validate_text(path: str | Path, text: str) -> list[Violation]:
    """Validate one in-memory file and return semantic contract violations."""

    normalised = _normalise_path(path)
    if not _is_protected_path(normalised):
        return []

    source = _is_source_path(normalised)
    lines = text.splitlines()
    rust_test_lines = _rust_test_lines(lines) if normalised.endswith(".rs") else set()
    source_link_refs = set() if source else _collect_source_link_refs(lines)
    section = ""
    violations: list[Violation] = []
    safe_table_columns: set[int] = set()
    table_col_count = 0
    in_table = False
    in_fence = False
    fence_char = ""
    fence_len = 0

    for index, line in enumerate(lines):
        if not source:
            was_in_fence = in_fence
            is_fence, in_fence, fence_char, fence_len = _step_fence(
                line, in_fence, fence_char, fence_len
            )
            if is_fence:
                if not was_in_fence:
                    in_table = False
                    safe_table_columns.clear()
                    table_col_count = 0
                continue

        heading = HEADING_RE.match(line) if (not source and not in_fence) else None
        if heading:
            section = heading.group(1)
            in_table = False
            safe_table_columns.clear()
            table_col_count = 0
            continue
        if not source and not in_fence:
            ref_def = MARKDOWN_REF_DEF_RE.match(line)
            if ref_def and SOURCE_LINK_TARGET_RE.fullmatch(ref_def.group(2).strip()):
                continue
        if source and COMMENT_LINE_RE.match(line):
            continue
        if index in rust_test_lines:
            continue
        if source and re.search(r"\bassert(?:_eq|_ne)?!\s*\(", line):
            continue

        cells = _table_cells(line) if (not source and not in_fence) else None
        segments: list[str]
        if cells is None:
            in_table = False
            safe_table_columns.clear()
            table_col_count = 0
            segments = [line]
        else:
            next_cells = (
                _table_cells(lines[index + 1]) if index + 1 < len(lines) else None
            )
            if _is_table_separator(next_cells) and len(next_cells or []) == len(cells):
                in_table = True
                table_col_count = len(cells)
                safe_table_columns = {
                    cell_index
                    for cell_index, cell in enumerate(cells)
                    if _is_safe_table_header_cell(cell)
                }
                continue
            if in_table and _is_table_separator(cells) and len(cells) == table_col_count:
                continue
            if in_table and len(cells) == table_col_count:
                segments = [
                    cell
                    for cell_index, cell in enumerate(cells)
                    if cell_index not in safe_table_columns
                ]
            else:
                # Fail closed on misaligned or headerless pipe lines.
                in_table = False
                safe_table_columns.clear()
                table_col_count = 0
                segments = [line]

        if not any(ACTION_RE.search(segment) for segment in segments):
            continue
        if not source and SAFE_SECTION_RE.search(section):
            continue
        if not in_table and _previous_lines_forbid_copy(lines, index):
            continue

        context = _context(lines, index)
        if not TECHNICAL_RE.search(context):
            continue

        matched_action: re.Match[str] | None = None
        for segment in segments:
            matched_action = _find_manual_handoff_action(
                segment,
                context,
                source=source,
                source_link_refs=source_link_refs,
            )
            if matched_action is not None:
                break
        if matched_action is None:
            continue

        excerpt = line.strip()
        if len(excerpt) > 220:
            excerpt = excerpt[:217] + "..."
        violations.append(
            Violation(
                code=VIOLATION_CODE,
                path=normalised,
                line=index + 1,
                message=(
                    f"system-owned technical state requires manual '{matched_action.group(0)}'; "
                    "project it as typed objective recovery and auto-resume after safe input"
                ),
                excerpt=excerpt,
            )
        )

    return violations


def validate_paths(
    repo_root: Path,
    paths: Iterable[str | Path],
    relevant_lines: dict[str, set[int]] | None = None,
) -> list[Violation]:
    violations: list[Violation] = []
    for raw_path in paths:
        relative = _normalise_path(raw_path)
        if not _is_protected_path(relative):
            continue
        target = repo_root / relative
        if not target.is_file():
            continue
        file_violations = validate_text(
            relative, target.read_text(encoding="utf-8", errors="replace")
        )
        if relevant_lines is not None:
            added = relevant_lines.get(relative, set())
            file_violations = [
                violation
                for violation in file_violations
                if any(abs(violation.line - line) <= 4 for line in added)
            ]
        violations.extend(file_violations)
    return violations


def _git(*args: str, repo_root: Path) -> str | None:
    try:
        result = subprocess.run(
            ["git", *args],
            cwd=repo_root,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=True,
        )
    except (OSError, subprocess.CalledProcessError):
        return None
    return result.stdout.strip()


def _resolve_base_ref(repo_root: Path, base: str | None = None) -> str:
    resolved_base = (base or os.environ.get("GOVERNANCE_BASE_SHA", "")).strip()
    if not resolved_base:
        resolved_base = (
            _git("rev-parse", "--verify", "--quiet", "origin/main", repo_root=repo_root)
            or ""
        )
    return resolved_base


def _git_show_file(repo_root: Path, ref: str, relative: str) -> str | None:
    try:
        result = subprocess.run(
            ["git", "show", f"{ref}:{relative}"],
            cwd=repo_root,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=True,
        )
    except (OSError, subprocess.CalledProcessError):
        return None
    return result.stdout


def changed_files(repo_root: Path, base: str | None = None) -> list[str] | None:
    resolved_base = _resolve_base_ref(repo_root, base)
    if not resolved_base:
        return None
    output = _git("diff", "--name-only", f"{resolved_base}...HEAD", repo_root=repo_root)
    if output is None:
        return None
    return [line.strip() for line in output.splitlines() if line.strip()]


def _parse_added_line_numbers(diff: str) -> dict[str, set[int]]:
    """Return new-file line numbers from a zero-context unified diff."""

    result: dict[str, set[int]] = {}
    current_path: str | None = None
    for raw_line in diff.splitlines():
        if raw_line.startswith("+++ "):
            marker = raw_line[4:].strip()
            if marker == "/dev/null":
                current_path = None
            else:
                current_path = marker[2:] if marker.startswith("b/") else marker
                current_path = _normalise_path(current_path)
                result.setdefault(current_path, set())
            continue
        hunk = DIFF_HUNK_RE.match(raw_line)
        if not hunk or current_path is None:
            continue
        start = int(hunk.group("start"))
        count = int(hunk.group("count") or "1")
        if count:
            result[current_path].update(range(start, start + count))
    return result


def changed_line_numbers(
    repo_root: Path, base: str | None = None
) -> dict[str, set[int]] | None:
    resolved_base = _resolve_base_ref(repo_root, base)
    if not resolved_base:
        return None
    diff = _git(
        "diff",
        "--unified=0",
        "--diff-filter=ACMR",
        f"{resolved_base}...HEAD",
        "--",
        repo_root=repo_root,
    )
    if diff is None:
        return None
    return _parse_added_line_numbers(diff)


def validate_changed_paths(
    repo_root: Path, base: str | None = None
) -> list[Violation] | None:
    """Report violations newly introduced relative to *base* (ratchet mode).

    Comparing HEAD violations against *base* per changed file preserves the
    ratchet (untouched legacy violations stay non-blocking) while catching
    context-lifting edits such as deleting a safe heading or renaming a
    forbidden table column into a normative column.
    """
    resolved_base = _resolve_base_ref(repo_root, base)
    if not resolved_base:
        return None
    files = changed_files(repo_root, resolved_base)
    if files is None:
        return None
    compare_ref = _git("merge-base", resolved_base, "HEAD", repo_root=repo_root) or resolved_base
    violations: list[Violation] = []
    for raw_path in files:
        relative = _normalise_path(raw_path)
        if not _is_protected_path(relative):
            continue
        target = repo_root / relative
        if not target.is_file():
            continue
        head_violations = validate_text(
            relative, target.read_text(encoding="utf-8", errors="replace")
        )
        if not head_violations:
            continue
        base_text = _git_show_file(repo_root, compare_ref, relative)
        if base_text is None:
            violations.extend(head_violations)
            continue
        base_counts = Counter(
            (v.code, v.excerpt) for v in validate_text(relative, base_text)
        )
        for violation in head_violations:
            key = (violation.code, violation.excerpt)
            if base_counts[key] > 0:
                base_counts[key] -= 1
            else:
                violations.append(violation)
    return violations


def _all_protected_files(repo_root: Path) -> list[str]:
    paths: list[str] = []
    for prefix in (*DOC_PREFIXES, *SOURCE_PREFIXES):
        base = repo_root / prefix
        if not base.exists():
            continue
        for target in base.rglob("*"):
            if target.is_file():
                relative = target.relative_to(repo_root).as_posix()
                if _is_protected_path(relative):
                    paths.append(relative)
    return sorted(set(paths))


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("paths", nargs="*", help="repo-relative files to validate")
    parser.add_argument("--base", help="base SHA/ref for changed-file validation")
    parser.add_argument("--all", action="store_true", help="scan every protected product/spec file")
    args = parser.parse_args(argv)

    if args.paths and args.all:
        parser.error("paths and --all are mutually exclusive")
    if args.paths:
        paths: list[str] | None = list(args.paths)
        violations: list[Violation] | None = validate_paths(REPO_ROOT, paths)
    elif args.all:
        paths = _all_protected_files(REPO_ROOT)
        violations = validate_paths(REPO_ROOT, paths)
    else:
        paths = changed_files(REPO_ROOT, args.base)
        violations = validate_changed_paths(REPO_ROOT, args.base)
    if paths is None or violations is None:
        print("::error::objective non-interruption contract: unable to determine changed files")
        return 2

    if violations:
        print(f"objective-non-interruption-contract: {len(violations)} violation(s)")
        for violation in violations:
            print(
                f"::error file={violation.path},line={violation.line}::"
                f"{violation.code}: {violation.message} [{violation.excerpt}]"
            )
        return 1

    checked = sum(1 for path in paths if _is_protected_path(_normalise_path(path)))
    print(f"objective-non-interruption-contract: OK ({checked} protected file(s) checked)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
