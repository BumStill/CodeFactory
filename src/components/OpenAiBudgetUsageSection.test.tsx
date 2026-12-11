// SPDX-License-Identifier: Apache-2.0
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { OpenAiBudgetUsageSection } from "./OpenAiBudgetUsageSection";

const mocks = vi.hoisted(() => ({
  invoke: vi.fn(),
  save: vi.fn(),
  settings: {} as Record<string, unknown> | null,
}));

vi.mock("../lib/tauri", () => ({ invoke: mocks.invoke }));
vi.mock("../stores/settings", () => {
  const useSettingsStore = Object.assign(
    () => ({ settings: mocks.settings, save: mocks.save }),
    { getState: () => ({ settings: mocks.settings }) },
  );
  return { useSettingsStore };
});

const monthlyStatus = {
  endpoint: "openai-api",
  monthly_spent_usd: 12.5,
  monthly_remaining_usd: 87.5,
  monthly_reset_at_ms: Date.UTC(2027, 0, 1, 16, 0, 0),
  monthly_pace_usd: 4.17,
  monthly_timezone: "Asia/Singapore",
};

function submit() {
  const button = screen.getByRole("button", { name: "保存 OpenAI API 预算" });
  fireEvent.submit(button.closest("form") as HTMLFormElement);
}

describe("OpenAiBudgetUsageSection (M328)", () => {
  beforeEach(() => {
    mocks.invoke.mockReset();
    mocks.save.mockReset();
    mocks.settings = { theme: "dark" };
  });

  it("defaults to a $100 monthly cap with the daily cap off when settings have none", async () => {
    mocks.invoke.mockResolvedValue({});
    render(<OpenAiBudgetUsageSection />);

    expect(await screen.findByText("暂无月度用量数据。")).toBeTruthy();
    expect(mocks.invoke).toHaveBeenCalledWith("get_endpoint_spend_status");
    expect((screen.getByLabelText("每月上限（USD）") as HTMLInputElement).value).toBe("100");
    expect((screen.getByLabelText("启用日上限") as HTMLInputElement).checked).toBe(false);
    expect((screen.getByLabelText("每日上限（USD）") as HTMLInputElement).value).toBe("3");
  });

  it("shows this month's spend, remaining budget, reset time and advisory pace", async () => {
    mocks.invoke.mockResolvedValue({ usd_statuses: [monthlyStatus] });
    const { container } = render(<OpenAiBudgetUsageSection />);

    await screen.findByText(/本月已用/);
    const text = container.textContent ?? "";
    expect(text).toContain("本月已用 $12.50，剩余 $87.50。");
    expect(text).toContain("重置：");
    expect(text).toContain("建议节奏 $4.17 / 天（仅提示）");
    expect(screen.queryByText("暂无月度用量数据。")).toBeNull();
  });

  it("falls back to the empty state when the spend status cannot be read", async () => {
    mocks.invoke.mockRejectedValue(new Error("backend unavailable"));
    render(<OpenAiBudgetUsageSection />);

    expect(await screen.findByText("暂无月度用量数据。")).toBeTruthy();
  });

  it("prefills the saved caps and saves edited monthly and daily caps together", async () => {
    mocks.invoke.mockResolvedValue({});
    mocks.save.mockResolvedValue(undefined);
    mocks.settings = {
      theme: "dark",
      openai_api_monthly_cap_usd: 80,
      openai_api_daily_cap: { enabled: false, daily_cap_usd: 2 },
    };
    render(<OpenAiBudgetUsageSection />);

    const monthly = (await screen.findByLabelText("每月上限（USD）")) as HTMLInputElement;
    expect(monthly.value).toBe("80");
    fireEvent.change(monthly, { target: { value: "150" } });
    fireEvent.click(screen.getByLabelText("启用日上限"));
    fireEvent.change(screen.getByLabelText("每日上限（USD）"), { target: { value: "5" } });
    submit();

    await waitFor(() => expect(mocks.save).toHaveBeenCalledTimes(1));
    expect(mocks.save).toHaveBeenCalledWith({
      theme: "dark",
      openai_api_monthly_cap_usd: 150,
      openai_api_daily_cap: { enabled: true, daily_cap_usd: 5 },
    });
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("tells the user when saving the budget fails and re-enables the button", async () => {
    mocks.invoke.mockResolvedValue({});
    mocks.save.mockRejectedValue(new Error("disk full"));
    render(<OpenAiBudgetUsageSection />);

    await screen.findByText("暂无月度用量数据。");
    submit();

    expect((await screen.findByRole("alert")).textContent).toBe("保存 OpenAI API 预算失败");
    expect(
      (screen.getByRole("button", { name: "保存 OpenAI API 预算" }) as HTMLButtonElement).disabled,
    ).toBe(false);
  });
});
