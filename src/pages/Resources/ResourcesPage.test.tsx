// SPDX-License-Identifier: Apache-2.0
import { beforeEach, describe, expect, it, vi } from "vitest";
import { render, screen } from "@testing-library/react";
import { ResourcesPage } from "./ResourcesPage";

const mocks = vi.hoisted(() => ({ loadSkills: vi.fn(), getSkillDetail: vi.fn() }));
vi.mock("../../components/BuildCachePanel", () => ({ default: () => <section aria-label="构建缓存" /> }));
vi.mock("../../stores/skills", () => ({
  useSkillsStore: () => ({
    skills: [], loading: false, catalogError: null,
    loadSkills: mocks.loadSkills, getSkillDetail: mocks.getSkillDetail,
    enableSkill: vi.fn(), disableSkill: vi.fn(), installFromUrl: vi.fn(),
    installMarketplace: vi.fn(), selectSourceDirectory: vi.fn(), importFromDirectory: vi.fn(),
    createSkill: vi.fn(), updateSkill: vi.fn(), deleteSkill: vi.fn(),
  }),
}));
vi.mock("../../stores/chat", () => ({
  useChatStore: (selector: (state: { activeSession: null }) => unknown) => selector({ activeSession: null }),
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

describe("ResourcesPage", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocks.loadSkills.mockResolvedValue(undefined);
    mocks.getSkillDetail.mockResolvedValue({
      manifest: { id: "continuity-helper", name: "Continuity Helper", description: "", version: "1.0.0", author: "fixture", tags: [], enabled: false, source: "user" },
      system_prompt: "Stay continuous.", slash_commands: [], has_tool_policy: false,
      tool_policy: null, review_fingerprint: "sha256:continuity",
    });
  });

  it("keeps skill management without an entry to retired knowledge libraries", async () => {
    render(<ResourcesPage onBack={() => {}} />);
    expect(await screen.findByRole("heading", { name: "资源中心" })).toBeInTheDocument();
    expect(screen.getByRole("tab", { name: "技能" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "已安装" })).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByRole("button", { name: "市场" })).toHaveAttribute("aria-pressed", "false");
    expect(screen.getByRole("button", { name: "从本地导入" })).toBeVisible();
    expect(screen.getByRole("button", { name: "从 URL 安装技能" })).toBeDisabled();
    expect(screen.getByRole("region", { name: "构建缓存" })).toBeInTheDocument();
    expect(screen.queryByRole("tab", { name: "知识库" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "添加知识库" })).not.toBeInTheDocument();
    expect(mocks.loadSkills).toHaveBeenCalled();
  });

  it("opens the skills tab and exact review target from a chat receipt", async () => {
    render(<ResourcesPage onBack={() => {}} initialTab="skills" initialSkillId="continuity-helper" />);
    expect(await screen.findByRole("heading", { name: "Continuity Helper" })).toBeInTheDocument();
    expect(mocks.getSkillDetail).toHaveBeenCalledWith("continuity-helper");
    expect(screen.getByText("已安装，尚未启用。检查内容后再启用。")).toBeInTheDocument();
    expect(screen.getByRole("tab", { name: "技能" })).toHaveAttribute("aria-selected", "true");
  });
});
