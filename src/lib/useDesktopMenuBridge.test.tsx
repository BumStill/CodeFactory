// SPDX-License-Identifier: Apache-2.0
import { createRef } from "react";
import { act, fireEvent, render, screen } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { MessageInput, type MessageInputHandle } from "../components/MessageInput";
import { dispatchMenuEvent } from "./desktopMenu";

vi.mock("./tauri", () => ({ invoke: vi.fn() }));

// Exercise each possible receiver independently. Only Windows can establish
// which one actually receives a physical Ctrl+Enter in WebView2.
it.each([
  { running: false, receiver: "composer", expected: "send" },
  { running: false, receiver: "menu", expected: "send" },
  { running: true, receiver: "composer", expected: "send" },
  { running: true, receiver: "menu", expected: "guide" },
])("$receiver: one submission, running=$running → $expected", async ({ running, receiver, expected }) => {
  const ref = createRef<MessageInputHandle>();
  const onSend = vi.fn();
  const onGuide = vi.fn();
  render(
    <MessageInput ref={ref} onSend={onSend} onGuide={onGuide}
      onCancel={vi.fn()} streaming={running} guidanceActive={running} disabled={false} cwd="/proj" />,
  );
  const box = screen.getByRole("textbox");
  fireEvent.change(box, { target: { value: "这条只发一次" } });
  await act(async () => {
    if (receiver === "composer") {
      box.focus();
      fireEvent.keyDown(box, { key: "Enter", ctrlKey: true });
    } else {
      box.blur();
      await dispatchMenuEvent({ action: "session.send" }, { hasProject: true, running }, {
        sendComposer: () => ref.current!.submit(),
        newSession: vi.fn(), switchSession: vi.fn(), setPermissionMode: vi.fn(),
        focusInput: vi.fn(), sendText: vi.fn(), stopRun: vi.fn(), cleanBuildCache: vi.fn(),
      });
    }
  });
  expect(onSend).toHaveBeenCalledTimes(expected === "send" ? 1 : 0);
  expect(onGuide).toHaveBeenCalledTimes(expected === "guide" ? 1 : 0);
});
