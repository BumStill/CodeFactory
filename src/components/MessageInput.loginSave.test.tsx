// SPDX-License-Identifier: Apache-2.0
import { expect, it, vi } from "vitest";
import { act, render, fireEvent, screen, waitFor } from "@testing-library/react";
import { MessageInput } from "./MessageInput";
const invoke = vi.hoisted(() => vi.fn());
vi.mock("../lib/tauri", () => ({ invoke }));

it.each([true, false])("原输入框仅在本会话有待处理保存失败时接管，pending=%s", async (pending) => {
  const onGuide = vi.fn();
  const onSend = vi.fn();
  const sessionId = crypto.randomUUID();
  const promptId = crypto.randomUUID();
  invoke.mockReset().mockResolvedValue(true);
  render(<MessageInput sessionId={sessionId} loginSaveReply={pending} loginSavePromptId={promptId} streaming guidanceActive onGuide={onGuide} onSend={onSend} onCancel={() => {}} disabled={false} cwd="/synthetic" />);
  const box = screen.getByRole("textbox");
  fireEvent.change(box, {target: {value: "重试"}});
  fireEvent.keyDown(box, {key: "Enter"});
  if (pending) fireEvent.keyDown(box, {key: "Enter"});
  await waitFor(() => expect(box).toHaveValue(""));
  if (pending) expect(invoke).toHaveBeenCalledWith("retry_login_save", {sessionId, text: "重试", promptId});
  expect(invoke.mock.calls.filter(([name]) => name === "retry_login_save")).toHaveLength(pending ? 1 : 0);
  expect(onGuide).toHaveBeenCalledTimes(pending ? 0 : 1);
  expect(onSend).not.toHaveBeenCalled();
  fireEvent.change(box, {target: {value: "重试上一项"}});
  fireEvent.keyDown(box, {key: "Enter"});
  await waitFor(() => expect(onGuide).toHaveBeenCalledWith("重试上一项"));
});

it.each([[true, true], [true, false], [false, false]])("保存回复已失去监听时不转为引导或发送，stream=%s guide=%s", async (streaming, guidanceActive) => {
  const onGuide = vi.fn();
  const onSend = vi.fn();
  const sessionId = crypto.randomUUID();
  invoke.mockReset().mockResolvedValue(false);
  render(<MessageInput sessionId={sessionId} loginSaveReply loginSavePromptId={guidanceActive ? "old" : undefined} streaming={streaming} guidanceActive={guidanceActive} onGuide={onGuide} onSend={onSend} onCancel={() => {}} disabled={false} cwd="/synthetic" />);
  const box = screen.getByRole("textbox");
  fireEvent.change(box, {target: {value: "重试"}});
  await act(async () => { fireEvent.keyDown(box, {key: "Enter"}); });
  expect(invoke.mock.calls.filter(([name]) => name === "retry_login_save")).toHaveLength(guidanceActive ? 1 : 0);
  expect(onGuide).not.toHaveBeenCalled();
  expect(onSend).not.toHaveBeenCalled();
  expect(box).toHaveValue("重试");
});
