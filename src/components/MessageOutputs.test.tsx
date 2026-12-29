// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it, vi, beforeEach } from "vitest";
import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { OutputWorkspace } from "./MessageOutputs";
import { MessageList } from "./MessageList";
import type { UIMessage } from "../stores/chatEvents";
const invoke = vi.hoisted(() => vi.fn());
vi.mock("../lib/tauri", async (load) => ({ ...(await load<typeof import("../lib/tauri")>()), invoke }));

const deck = {
  id: "proof1",
  sessionId: "s",
  sessionTitle: "季度汇报",
  rootTurnId: "user1",
  toolCallId: "call1",
  name: "汇报 (1).pptx",
  relativePath: "成果/汇报 (1).pptx",
  createdAt: 2000,
  sizeBytes: 1536,
  status: "available",
};
const messages: UIMessage[] = [
  { id: "user1", role: "user", createdAt: 1000, content: "生成汇报" },
  { id: "draft", rootTurnId: "user1", role: "assistant", createdAt: 1100, content: "正在整理" },
  {
    id: "answer1",
    rootTurnId: "user1",
    role: "assistant",
    createdAt: 2000,
    content: deck.name,
    completionState: "final",
  },
  { id: "user2", role: "user", createdAt: 3000, content: "讨论文件名" },
  {
    id: "answer2",
    rootTurnId: "user2",
    role: "assistant",
    createdAt: 4000,
    content: deck.name,
    completionState: "final",
  },
];
const props = { workspace: true, conversationKey: "s", outputSessionId: "s", messages, streaming: false };
describe("049 产出物按实际回执显示", () => {
  beforeEach(() => {
    invoke
      .mockReset()
      .mockImplementation(async (cmd) =>
        cmd === "list_output_files" ? { items: [deck], nextCursor: null } : undefined,
      );
  });
  it("只把成功交付的文件放在对应轮次的最终答复，不把同名提及当作成果", async () => {
    const { container } = render(<MessageList {...props} />);
    const open = await screen.findByRole("button", { name: "打开 汇报 (1).pptx" });
    expect(open.closest("[data-message-row]")).toHaveAttribute("data-message-row", "answer1");
    expect(container.querySelectorAll(".out-strip")).toHaveLength(1);
    // Only the receipt-backed answer collapses an otherwise standalone
    // filename. A plain mention in the next turn must remain intact.
    expect(screen.getAllByText(deck.name)).toHaveLength(2);
    expect(container.querySelector('[data-message-row="answer1"] p')).toBeNull();
    expect(container.querySelector('[data-message-row="answer2"] p')).toHaveTextContent(deck.name);
    fireEvent.click(open);
    expect(invoke).toHaveBeenCalledWith("open_output_file", { id: deck.id, reveal: false });
    fireEvent.click(screen.getByRole("button", { name: "在文件夹中显示 汇报 (1).pptx" }));
    expect(invoke).toHaveBeenCalledWith("open_output_file", { id: deck.id, reveal: true });
    expect(invoke).not.toHaveBeenCalledWith("open_chat_link", expect.anything());
  });
  it("不向无痕或其他会话展示旧链接", async () => {
    const { rerender } = render(<MessageList {...props} />);
    await screen.findByRole("button", { name: "打开 汇报 (1).pptx" });
    invoke.mockClear();
    rerender(<MessageList {...props} outputSessionId={undefined} conversationKey="private" />);
    expect(screen.queryByRole("button", { name: "打开 汇报 (1).pptx" })).toBeNull();
    expect(invoke).not.toHaveBeenCalledWith("list_output_files", expect.anything());
  });
  it("失效及同一脚本生成的多份成果分开显示", async () => {
    invoke.mockResolvedValue({
      items: [deck, { ...deck, id: "proof2", name: "表.xlsx", status: "changed" }],
      nextCursor: null,
    });
    render(<MessageList {...props} />);
    const row = (await screen.findByText("文件已变更")).closest(".out-row")!;
    expect(within(row as HTMLElement).getByRole("button")).toBeDisabled();
    expect(screen.getByRole("button", { name: "打开 汇报 (1).pptx" })).toBeEnabled();
  });
  it("正文重复引用同一个结果时只留下一个经过核验的文件卡", async () => {
    const output = { ...deck, name: "report.pptx", relativePath: "slides/report.pptx" };
    invoke.mockResolvedValue({ items: [output], nextCursor: null });
    const answer = { ...messages[2], content: "已完成 `" + output.relativePath + "`" };
    const { container } = render(<MessageList {...props} messages={[messages[0], answer]} />);
    await screen.findByRole("button", { name: "打开 " + output.name });
    expect(container.querySelectorAll("button[title*='打开']")).toHaveLength(0);
    expect(screen.queryByText("打开")).toBeNull();
    expect(screen.queryByText("复制路径")).toBeNull();
    expect(screen.getByText(output.relativePath)).toBeInTheDocument();
  });
  it("只在主动切换后跨会话查询，支持翻页、搜索和回到来源", async () => {
    const close = vi.fn(),
      go = vi.fn();
    const another = { ...deck, id: "another", sessionId: "s2", name: "表.xlsx", sessionTitle: "月度回顾" };
    invoke.mockImplementation(async (_, a) =>
      a.sessionId
        ? { items: [deck, another], nextCursor: null }
        : a.cursor || a.query
          ? { items: [another], nextCursor: null }
          : { items: [deck], nextCursor: "page2" },
    );
    render(<OutputWorkspace sessionId="s" onClose={close} onOpenSession={go} />);
    await screen.findByText(deck.name);
    expect(screen.queryByText(another.name)).toBeNull();
    fireEvent.click(screen.getByText("全部会话"));
    fireEvent.click(await screen.findByText("加载更多"));
    fireEvent.click(await screen.findByText(another.sessionTitle));
    expect(go).toHaveBeenCalledWith("s2");
    const search = screen.getByRole("searchbox");
    fireEvent.change(search, { target: { value: " 月度 " } });
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith(
        "list_output_files",
        expect.objectContaining({ query: "月度", sessionId: null, cursor: null }),
      ),
    );
    fireEvent.keyDown(search, { key: "Escape" });
    expect(search).toHaveValue("");
    expect(close).not.toHaveBeenCalled();
    fireEvent.keyDown(search, { key: "Escape" });
    expect(close).toHaveBeenCalledTimes(1);
  });
  it("查询失败能重试，不把错误当成空列表", async () => {
    invoke.mockRejectedValueOnce(new Error("read failed")).mockResolvedValue({ items: [], nextCursor: null });
    render(<OutputWorkspace sessionId="s" onClose={vi.fn()} onOpenSession={vi.fn()} />);
    fireEvent.click(await screen.findByText("重试"));
    expect(await screen.findByText("当前会话还没有产出物")).toBeInTheDocument();
  });
  it("忽略切换会话后迟到的查询", async () => {
    let finish!: (v: unknown) => void;
    invoke.mockImplementation((cmd, args) =>
      cmd === "list_output_files" && args.sessionId === "s"
        ? new Promise((resolve) => {
            finish = resolve;
          })
        : Promise.resolve({ items: [], nextCursor: null }),
    );
    const { rerender } = render(<MessageList {...props} />);
    await waitFor(() => expect(finish).toBeTypeOf("function"));
    rerender(<MessageList {...props} conversationKey="other" outputSessionId="other" />);
    finish({ items: [deck], nextCursor: null });
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith(
        "list_output_files",
        expect.objectContaining({ sessionId: "other" }),
      ),
    );
    expect(screen.queryByRole("button", { name: "打开 汇报 (1).pptx" })).toBeNull();
  });
});
