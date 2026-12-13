// SPDX-License-Identifier: Apache-2.0
import { expect, it, vi } from "vitest";
import { render, fireEvent, screen, waitFor } from "@testing-library/react";
import { MessageInput } from "./MessageInput";
const invoke = vi.hoisted(() => vi.fn());
vi.mock("../lib/tauri", () => ({ invoke }));

it.each([true, false])("原输入框仅在本会话有待处理保存失败时接管，pending=%s", async (pending) => {
  const onGuide = vi.fn();
  const onSend = vi.fn();
  const sessionId = crypto.randomUUID();
  invoke.mockReset().mockResolvedValue(pending);
  render(<MessageInput sessionId={sessionId} streaming guidanceActive onGuide={onGuide} onSend={onSend} onCancel={() => {}} disabled={false} cwd="/synthetic" />);
  const box = screen.getByRole("textbox");
  fireEvent.change(box, {target: {value: "重试"}});
  fireEvent.keyDown(box, {key: "Enter"});
  fireEvent.keyDown(box, {key: "Enter"});
  await waitFor(() => expect(box).toHaveValue(""));
  expect(invoke).toHaveBeenCalledWith("retry_login_save", {sessionId, text: "重试"});
  expect(invoke.mock.calls.filter(([name]) => name === "retry_login_save")).toHaveLength(1);
  expect(onGuide).toHaveBeenCalledTimes(pending ? 0 : 1);
  expect(onSend).not.toHaveBeenCalled();
  fireEvent.change(box, {target: {value: "重试上一项"}});
  fireEvent.keyDown(box, {key: "Enter"});
  await waitFor(() => expect(onGuide).toHaveBeenCalledWith("重试上一项"));
});
