// SPDX-License-Identifier: Apache-2.0
import { describe, it, expect, vi } from "vitest";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { ProfilePage } from "./ProfilePage";

const { invoke } = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock("../../lib/tauri", () => ({ invoke }));
vi.mock("../../stores/chat", () => ({
  useChatStore: () => ({ sessions: [{ id: "demo", cwd: "/demo" }], loadSessions: vi.fn() }),
}));

describe("个人偏好与项目记忆", () => {
  it("supports keyboard editing of the whole preference row and keeps scope explicit", async () => {
    const user = userEvent.setup();
    invoke.mockImplementation(async (command, { cwd }) => {
      if (command === "list_user_preferences") {
        return [{ cwd, key: "testing_habit", value: "补回归测试", source: "ai" }];
      }
      if (command === "read_project_memory") return { path: "memory.md", content: "项目说明", exists: true };
    });
    const open = vi.fn();
    render(<ProfilePage onBack={vi.fn()} onOpenEvolution={open} />);
    expect(screen.getByRole("heading", { name: "我的画像" })).toBeInTheDocument();
    const row = await screen.findByRole("button", { name: /测试习惯.*补回归测试/ });
    expect(row).toHaveTextContent("AI 学的");
    row.focus();
    await user.keyboard("{Enter}取消{Escape}");
    expect(screen.getByRole("button", { name: /测试习惯.*补回归测试/ })).toHaveFocus();
    expect(invoke).not.toHaveBeenCalledWith("upsert_user_preference", expect.anything());
    await user.click(screen.getByRole("button", { name: "当前项目" }));
    expect(screen.getByRole("button", { name: "当前项目" })).toHaveAttribute("aria-pressed", "true");
    await user.click(await screen.findByRole("button", { name: /测试习惯/ }));
    const edit = screen.getByRole("textbox", { name: "测试习惯" });
    await user.clear(edit);
    await user.type(edit, "先写测试");
    await user.keyboard("{Control>}{Enter}{/Control}");
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("upsert_user_preference", {
      cwd: "/demo", key: "testing_habit", value: "先写测试", source: "user",
    }));
    expect(screen.getByRole("textbox", { name: "项目记忆" })).toHaveValue("项目说明");
    await user.click(screen.getByRole("button", { name: "前往进化审查" }));
    expect(open).toHaveBeenCalledWith("/demo");
  });
});
