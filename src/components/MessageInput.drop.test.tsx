// SPDX-License-Identifier: Apache-2.0
import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";

const invoke = vi.hoisted(() => vi.fn());
const openDialog = vi.hoisted(() => vi.fn());
const dragDropHandler = vi.hoisted(() => ({ current: undefined as ((event: { payload: unknown }) => void) | undefined }));
vi.mock("../lib/tauri", () => ({ invoke }));
vi.mock("@tauri-apps/api/core", () => ({
  convertFileSrc: (path: string) => `asset://${path}`,
  Channel: class { onmessage?: (event: unknown) => void },
}));
vi.mock("@tauri-apps/plugin-dialog", () => ({ open: openDialog }));
vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({ onDragDropEvent: async (handler: (event: { payload: unknown }) => void) => { dragDropHandler.current = handler; return () => {}; } }),
}));

import { registerUpdateEditor } from "../lib/updateWorkspace";
import { MessageInput } from "./MessageInput";

function renderInput(props: Partial<React.ComponentProps<typeof MessageInput>> = {}) {
  render(
    <MessageInput
      cwd="/synthetic"
      sessionId="m289"
      onSend={vi.fn()}
      onCancel={() => {}}
      streaming={false}
      disabled={false}
      {...props}
    />,
  );
}

function drop(files: File[]) {
  fireEvent.dragEnter(window, { dataTransfer: { types: ["Files"], files } });
  fireEvent.drop(window, { dataTransfer: { types: ["Files"], files } });
}

describe("M289 whole-window file drop", () => {
  beforeEach(() => {
    openDialog.mockReset();
    invoke.mockReset().mockImplementation(async (command, args) => {
      if (command === "attachment_metadata") return { max_bytes: 50 * 1024 * 1024, max_mebibytes: 50, max_model_image_bytes: 8 * 1024 * 1024, max_model_image_mebibytes: 8 };
      if (command === "save_session_attachment") {
        return { path: `/synthetic/${args.filename}`, name: args.filename, size_bytes: args.dataBase64.length };
      }
      return [];
    });
  });

  it.each(["读取附件", ""])("preserves each selected document on live guidance with text %j", async (text) => {
    const onGuide = vi.fn();
    const onSend = vi.fn();
    const first = String.raw`C:\项目 (1)\.codefactory\attachments\a.txt`;
    const second = String.raw`C:\项目 (1)\.codefactory\attachments\b.txt`;
    openDialog.mockResolvedValue(["材料.txt"]);
    const copies = [first, second];
    invoke.mockImplementation(async (command) => command === "copy_session_attachments"
      ? [{ path: copies.shift(), name: "材料.txt", size_bytes: 5 }] : []);
    renderInput({ streaming: true, guidanceActive: true, onGuide, onSend });
    for (const [i, path] of [first, second].entries()) {
      fireEvent.click(screen.getByRole("button", { name: "附加文件" }));
      await screen.findByText("材料.txt");
      const input = screen.getByRole("textbox");
      fireEvent.change(input, { target: { value: text } });
      fireEvent.keyDown(input, { key: "Enter" });
      await waitFor(() => expect(onGuide).toHaveBeenCalledTimes(i + 1));
      expect(onGuide.mock.calls[i][0]).toContain(` — 本地路径: ${path}`);
      expect(onGuide.mock.calls[i][0]).not.toContain(i ? first : second);
      await waitFor(() => expect(screen.queryByText("材料.txt")).not.toBeInTheDocument());
    }
    expect(onSend).not.toHaveBeenCalled();
  });

  it("sends selected draft documents to the final project only, including a second upload", async () => {
    const onSend = vi.fn();
    const props = { draft: true, sessionId: "draft", onSend, streaming: false, onCancel: vi.fn(), disabled: false };
    const { rerender } = render(<MessageInput {...props} cwd={null} />);
    const a = "/app/attachments/draft/123-a1234567.txt";
    const b = "/app/attachments/draft/124-b1234567.txt";
    const paths = [a, b];
    openDialog.mockResolvedValue(["材料.txt"]);
    invoke.mockImplementation(async (command) => {
      if (command === "copy_session_attachments") return [{ path: paths.shift(), name: "材料.txt", size_bytes: 5 }];
      if (command === "bind_draft_documents") return ["/final/.codefactory/attachments/a.txt", "/final/.codefactory/attachments/b.txt"];
      return [];
    });
    fireEvent.click(screen.getByRole("button", { name: "附加文件" }));
    await screen.findByText("材料.txt");
    rerender(<MessageInput {...props} cwd="/final" />);
    fireEvent.click(screen.getByRole("button", { name: "附加文件" }));
    await waitFor(() => expect(screen.getAllByText("材料.txt")).toHaveLength(2));
    fireEvent.keyDown(screen.getByRole("textbox"), { key: "Enter" });
    await waitFor(() => expect(onSend).toHaveBeenCalledTimes(1));
    expect(invoke.mock.calls.filter(([key]) => key === "copy_session_attachments").map(([, args]) => args.cwd)).toEqual([null, null]);
    expect(invoke).toHaveBeenCalledWith("bind_draft_documents", { sessionId: "draft", cwd: "/final", paths: [a, b] });
    expect(onSend.mock.calls[0][0]).toContain("/final/.codefactory/attachments/a.txt");
    expect(onSend.mock.calls[0][0]).toContain("/final/.codefactory/attachments/b.txt");
    expect(onSend.mock.calls[0][0]).not.toContain("/app/");
  });

  it("restores an older project upload and binds only the newly added draft document", async () => {
    const onSend = vi.fn();
    const cwd = String.raw`C:\旧项目 (1)`;
    const prior = cwd + String.raw`\.codefactory\attachments\123-a1234567.txt`;
    const staged = String.raw`C:\AppData\attachments\restored\124-b1234567.txt`;
    const bound = cwd + String.raw`\.codefactory\attachments\new.txt`;
    const release = registerUpdateEditor("restored", () => ({
      text: "", attachments: [{ id: "old", path: prior, name: "已有.txt", sizeBytes: 5 }],
    }));
    release();
    openDialog.mockResolvedValue(["新文件.txt"]);
    invoke.mockImplementation(async (command) => {
      if (command === "copy_session_attachments") return [{ path: staged, name: "新文件.txt", size_bytes: 5 }];
      if (command === "bind_draft_documents") return [bound];
      return [];
    });
    renderInput({ draft: true, sessionId: "restored", cwd, checkpointForUpdate: true, onSend });
    await screen.findByText("已有.txt");
    fireEvent.click(screen.getByRole("button", { name: "附加文件" }));
    await screen.findByText("新文件.txt");
    fireEvent.keyDown(screen.getByRole("textbox"), { key: "Enter" });
    expect(invoke).toHaveBeenCalledWith("bind_draft_documents", { sessionId: "restored", cwd, paths: [staged] });
    await waitFor(() => expect(onSend).toHaveBeenCalledTimes(1));
    expect(onSend.mock.calls[0][0]).toContain(prior);
    expect(onSend.mock.calls[0][0]).toContain(bound);
  });

  it("keeps the standalone draft if preparing the selected file fails", async () => {
    const onSend = vi.fn();
    openDialog.mockResolvedValue(["材料.txt"]);
    const path = "/app/attachments/draft/123-a1234567.txt";
    invoke.mockImplementation(async (command) => {
      if (command === "copy_session_attachments") return [{ path, name: "材料.txt", size_bytes: 5 }];
      if (command === "bind_draft_documents") throw new Error("文件已不可用");
      return [];
    });
    const props = { draft: true, sessionId: "draft", cwd: null, onSend, streaming: false, onCancel: vi.fn(), disabled: false };
    render(<MessageInput {...props} />);
    fireEvent.click(screen.getByRole("button", { name: "附加文件" }));
    await screen.findByText("材料.txt");
    fireEvent.keyDown(screen.getByRole("textbox"), { key: "Enter" });
    await screen.findByText(/文件已不可用/);
    expect(invoke).toHaveBeenCalledWith("bind_draft_documents", { sessionId: "draft", cwd: null, paths: [path] });
    expect(onSend).not.toHaveBeenCalled();
    expect(screen.getByText("材料.txt")).toBeVisible();
  });

  it("does not deliver a draft to a new project after the bind starts", async () => {
    const onSend = vi.fn();
    const props = { draft: true, sessionId: "draft", onSend, streaming: false, onCancel: vi.fn(), disabled: false };
    const { rerender } = render(<MessageInput {...props} cwd="/initial" />);
    const path = "/app/attachments/draft/123-a1234567.txt";
    let finish!: (value: string[]) => void;
    const pending = new Promise<string[]>((resolve) => { finish = resolve; });
    openDialog.mockResolvedValue(["材料.txt"]);
    invoke.mockImplementation(async (command) => {
      if (command === "copy_session_attachments") return [{ path, name: "材料.txt", size_bytes: 5 }];
      if (command === "bind_draft_documents") return pending;
      return [];
    });
    fireEvent.click(screen.getByRole("button", { name: "附加文件" }));
    await screen.findByText("材料.txt");
    const input = screen.getByRole("textbox");
    fireEvent.keyDown(input, { key: "Enter" });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(invoke.mock.calls.filter(([key]) => key === "bind_draft_documents")).toHaveLength(1);
    rerender(<MessageInput {...props} cwd="/other" />);
    finish(["/initial/.codefactory/attachments/a.txt"]);
    await waitFor(() => expect(screen.getByRole("button", { name: "附加文件" })).toBeEnabled());
    expect(onSend).not.toHaveBeenCalled();
    expect(screen.getByText("材料.txt")).toBeVisible();
  });

  it("uses the native picker and path-copy route without reading browser File bytes", async () => {
    openDialog.mockResolvedValue(["C:/资料/large deck.pptx"]);
    invoke.mockImplementation(async (command) => {
      if (command === "copy_session_attachments") return [{ path: "/saved/large-deck.pptx", name: "large deck.pptx", size_bytes: 80 * 1024 * 1024 }];
      if (command === "attachment_metadata") return { max_bytes: 200 * 1024 * 1024, max_mebibytes: 200, max_clipboard_bytes: 20 * 1024 * 1024, max_clipboard_mebibytes: 20, max_model_image_bytes: 8 * 1024 * 1024, max_model_image_mebibytes: 8 };
      return [];
    });
    renderInput();

    fireEvent.click(screen.getByRole("button", { name: "附加文件" }));

    await waitFor(() => expect(invoke).toHaveBeenCalledWith("copy_session_attachments", expect.objectContaining({ paths: ["C:/资料/large deck.pptx"] })));
    expect(await screen.findByText("large deck.pptx")).toBeInTheDocument();
    expect(invoke.mock.calls.some(([command]) => command === "save_session_attachment")).toBe(false);
  });

  it("accepts exactly 200 MiB by path and reports the backend-provided limit", async () => {
    Object.assign(window, { __TAURI_INTERNALS__: { metadata: { currentWindow: { label: "main" } } } });
    invoke.mockImplementation(async (command, args) => {
      if (command === "copy_session_attachments") return args.paths.map((path: string) => ({ path: `/saved/${path.split("/").pop()}`, name: path.split("/").pop(), size_bytes: 200 * 1024 * 1024 }));
      if (command === "attachment_metadata") return { max_bytes: 200 * 1024 * 1024, max_mebibytes: 200, max_clipboard_bytes: 20 * 1024 * 1024, max_clipboard_mebibytes: 20, max_model_image_bytes: 8 * 1024 * 1024, max_model_image_mebibytes: 8 };
      return [];
    });
    renderInput();
    await waitFor(() => expect(dragDropHandler.current).toBeTypeOf("function"));
    dragDropHandler.current?.({ payload: { type: "drop", paths: ["C:/资料/200 MiB 样本.xlsx"], position: { x: 10, y: 10 } } });
    expect(await screen.findByText("200 MiB 样本.xlsx")).toBeInTheDocument();
    expect(invoke).toHaveBeenCalledWith("copy_session_attachments", expect.objectContaining({ paths: ["C:/资料/200 MiB 样本.xlsx"] }));
    delete (window as typeof window & { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  });

  it("handles Tauri native whole-window drops through the shared backend route", async () => {
    Object.assign(window, { __TAURI_INTERNALS__: { metadata: { currentWindow: { label: "main" } } } });
    invoke.mockImplementation(async (command, args) => {
      if (command === "copy_session_attachments") return args.paths.map((path: string) => ({ path: `/saved/${path.split("/").pop()}`, name: path.split("/").pop(), size_bytes: 5 }));
      if (command === "attachment_metadata") return { max_bytes: 50 * 1024 * 1024, max_mebibytes: 50, max_model_image_bytes: 8 * 1024 * 1024, max_model_image_mebibytes: 8 };
      return [];
    });
    renderInput();
    await waitFor(() => expect(dragDropHandler.current).toBeTypeOf("function"));
    dragDropHandler.current?.({ payload: { type: "over", position: { x: 10, y: 10 } } });
    expect(await screen.findByRole("status")).toHaveTextContent("松开以添加 1 个文件");
    dragDropHandler.current?.({ payload: { type: "drop", paths: ["C:/synthetic/one.png", "C:/synthetic/two.txt"], position: { x: 10, y: 10 } } });
    await screen.findByRole("img", { name: "one.png" });
    await screen.findByText("two.txt");
    expect(invoke).toHaveBeenCalledWith("copy_session_attachments", expect.objectContaining({ paths: ["C:/synthetic/one.png", "C:/synthetic/two.txt"] }));
    delete (window as typeof window & { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  });

  it("shows a whole-window drop target and saves every dropped file through the shared route", async () => {
    renderInput();
    const files = [new File(["image"], "one.png", { type: "image/png" }), new File(["notes"], "two.txt", { type: "text/plain" })];

    fireEvent.dragEnter(window, { dataTransfer: { types: ["Files"], files } });
    expect(screen.getByRole("status")).toHaveTextContent("松开以添加 2 个文件");
    fireEvent.drop(window, { dataTransfer: { types: ["Files"], files } });

    await screen.findByRole("img", { name: "one.png" });
    await screen.findByText("two.txt");
    expect(invoke.mock.calls.filter(([command]) => command === "save_session_attachment")).toHaveLength(2);
    expect(screen.queryByRole("status")).not.toBeInTheDocument();
  });

  it("does not intercept internal text dragging", () => {
    renderInput();
    fireEvent.dragEnter(window, { dataTransfer: { types: ["text/plain"], files: [] } });
    expect(screen.queryByRole("status")).not.toBeInTheDocument();
  });

  it("explains why a drop cannot be accepted when the composer is unavailable", async () => {
    renderInput({ disabled: true });
    drop([new File(["notes"], "blocked.txt", { type: "text/plain" })]);
    expect(await screen.findByRole("alert")).toHaveTextContent("当前输入框不可用");
    expect(invoke.mock.calls.some(([command]) => command === "save_session_attachment")).toBe(false);
  });

  it("keeps same-name files as separate attachments", async () => {
    renderInput();
    drop([new File(["first"], "same.txt"), new File(["second"], "same.txt")]);
    await waitFor(() => expect(invoke.mock.calls.filter(([command]) => command === "save_session_attachment")).toHaveLength(2));
    expect(await screen.findAllByText("same.txt")).toHaveLength(2);
  });

  it("rejects folders with an explicit explanation", async () => {
    renderInput();
    const folder = new File([], "source-folder");
    const item = { kind: "file", getAsFile: () => folder, webkitGetAsEntry: () => ({ isDirectory: true }) };
    fireEvent.dragEnter(window, { dataTransfer: { types: ["Files"], files: [folder], items: [item] } });
    fireEvent.drop(window, { dataTransfer: { types: ["Files"], files: [folder], items: [item] } });
    expect(await screen.findByRole("alert")).toHaveTextContent("source-folder 是文件夹，暂不支持添加");
    expect(invoke.mock.calls.some(([command]) => command === "save_session_attachment")).toBe(false);
  });

  it("accepts a 20 MiB image attachment and leaves model compression to the send path", async () => {
    renderInput();
    const largeImage = new File(["x"], "photo.png", { type: "image/png" });
    Object.defineProperty(largeImage, "size", { value: 20 * 1024 * 1024 });
    drop([largeImage]);
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("save_session_attachment", expect.objectContaining({ filename: "photo.png" })));
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("accepts exactly 20 MiB from clipboard and rejects one byte more with the backend-provided clipboard limit", async () => {
    invoke.mockImplementation(async (command, args) => {
      if (command === "attachment_metadata") return { max_bytes: 200 * 1024 * 1024, max_mebibytes: 200, max_clipboard_bytes: 20 * 1024 * 1024, max_clipboard_mebibytes: 20, max_model_image_bytes: 8 * 1024 * 1024, max_model_image_mebibytes: 8 };
      if (command === "save_session_attachment") return { path: `/synthetic/${args.filename}`, name: args.filename, size_bytes: args.dataBase64.length };
      return [];
    });
    renderInput();
    const edge = new File(["x"], "edge.bin");
    const tooLarge = new File(["x"], "large.bin");
    Object.defineProperty(edge, "size", { value: 20 * 1024 * 1024 });
    Object.defineProperty(tooLarge, "size", { value: 20 * 1024 * 1024 + 1 });

    drop([edge, tooLarge]);

    await waitFor(() => expect(invoke).toHaveBeenCalledWith("save_session_attachment", expect.objectContaining({ filename: "edge.bin" })));
    expect(await screen.findByRole("alert")).toHaveTextContent("large.bin 超过 20MiB 剪贴板上限，请用添加附件或拖入");
    expect(invoke).not.toHaveBeenCalledWith("save_session_attachment", expect.objectContaining({ filename: "large.bin" }));
  });
});
