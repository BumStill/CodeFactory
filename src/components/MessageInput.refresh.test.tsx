// SPDX-License-Identifier: Apache-2.0
import { fireEvent, render, screen, within } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { MessageInput } from "./MessageInput";

it("keeps attach and send/stop in the same toolbar as model and permissions", () => {
  const onSend = vi.fn();
  const onCancel = vi.fn();
  const renderInput = (streaming: boolean) => <MessageInput
    disabled={false} streaming={streaming} onSend={onSend} onCancel={onCancel}
    toolbar={<><button>模型</button><button>权限</button></>}
  />;
  const { rerender } = render(renderInput(false));
  const toolbar = within(screen.getByRole("toolbar", { name: "输入工具" }));
  expect(toolbar.getAllByRole("button").map((button) => button.getAttribute("aria-label") ?? button.textContent)).toEqual(["附加文件", "模型", "权限", "发送"]);
  fireEvent.change(screen.getByRole("textbox"), { target: { value: "验证合成消息" } });
  fireEvent.click(toolbar.getByRole("button", { name: "发送" }));
  expect(onSend).toHaveBeenCalledWith("验证合成消息");
  rerender(renderInput(true));
  const stop = toolbar.getByRole("button", { name: "停止后续生成" });
  fireEvent.click(stop);
  expect(onCancel).toHaveBeenCalledOnce();
});
