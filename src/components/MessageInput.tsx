// SPDX-License-Identifier: Apache-2.0
import { registerUpdateEditor, updateInput, finishWorkspaceRestore } from "../lib/updateWorkspace";
import { useLayoutEffect, forwardRef, useRef, useState, useEffect, useId, useImperativeHandle, KeyboardEvent, ClipboardEvent, type ReactNode } from "react";
import { recallHistory, pushHistory } from "./messageHistory";
import { ArrowUp, Plus, Send, Square, X, Loader2, Check } from "lucide-react";
import {
  filterSlashCommandSuggestions,
  parseSlashCommand,
  type ParsedSlashCommand,
} from "../stores/slashCommands";
import { invoke } from "../lib/tauri";
import { convertFileSrc, Channel } from "@tauri-apps/api/core";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { getCurrentWindow, type DragDropEvent } from "@tauri-apps/api/window";
import { ImagePreview } from "./ImagePreview";
import { ComposerControlBar } from "./ComposerControlBar";
import { MessageFileArtifactCard } from "./MessageFileArtifactCard";
import { attachmentLink, attachmentType, formatAttachmentSize } from "./attachmentPresentation";

interface SkillSlashCommand {
  name: string;
  description: string;
  template: string;
}

/** A file the user pasted, dropped, or picked — already persisted under
 *  `<cwd>/.codefactory/attachments/`. Images embed as markdown image links
 *  (the agent reads them as vision blocks); documents embed as a labelled
 *  path the agent can hand to read_pptx / read_file. */
interface AttachmentChip {
  id: string;
  path: string;
  name: string;
  sizeBytes: number;
}

interface AttachmentLimits {
  max_bytes: number;
  max_mebibytes: number;
  max_clipboard_bytes: number;
  max_clipboard_mebibytes: number;
  max_model_image_bytes: number;
  max_model_image_mebibytes: number;
}

const IMAGE_EXTS = ["png", "jpg", "jpeg", "gif", "webp"];

function extOf(name: string): string {
  const i = name.lastIndexOf(".");
  return i >= 0 ? name.slice(i + 1).toLowerCase() : "";
}
// An update can restore chips from a previous version that saved project
// drafts directly into the selected project's upload directory. Never
// accept another project's path or a nested relative path as pre-bound.
function isExistingProjectUpload(path: string, cwd?: string | null) {
  if (!cwd) return false;
  const windows = /^(?:[a-z]:[\\/]|\\\\)/i.test(cwd);
  const normalize = (value: string) => windows ? value.replace(/\\/g, "/") : value;
  const prefix = normalize(cwd).replace(/\/+$/, "") + "/.codefactory/attachments/";
  const normalized = normalize(path);
  return normalized.startsWith(prefix) && /^\d+-[a-f\d]{8}\.[a-z\d]+$/.test(normalized.slice(prefix.length));
}

function isImageAttachment(name: string): boolean {
  return IMAGE_EXTS.includes(extOf(name));
}
function attachmentImageSrc(path: string): string {
  const localPath = path.startsWith("file://") ? path.slice("file://".length) : path;
  return convertFileSrc(localPath);
}

function attachmentImageMarkdown(name: string, path: string): string {
  return attachmentLink(name, path, true);
}

interface Props {
  onSend: (text: string) => void;
  /** Route the primary input as an autonomous-run interjection instead of a chat turn. */
  onGuide?: (text: string) => Promise<void | { delivery: { status: "delivered" | "queued"; into?: "new_turn" | "current_run" } }>;
  onCommand?: (command: ParsedSlashCommand) => void | Promise<void>;
  onCancel: () => void;
  streaming: boolean;
  /** True while an autonomous task run is active; Enter submits guidance for the next task. */
  guidanceActive?: boolean;
  /** M2-R5：本轮此刻是否真的能被引导（有活跃执行）。为 false 而 guidanceActive 为 true
   *  时说明回合已停摆，Enter 会直接开新一轮，提示与按钮不得再说"引导当前执行"。 */
  steeringActive?: boolean;
  /** M2-R5：已经有一条插话在等当前步骤结束——再按 Enter 只会继续等待，提示要说明。 */
  hasPendingSteer?: boolean;
  disabled: boolean;
  /** When set, this text will be appended to the current input value. */
  pendingInsert?: string;
  /** Called after pendingInsert has been consumed. */
  onInsertConsumed?: () => void;
  /** Extra slash commands from enabled skills */
  skillSlashCommands?: SkillSlashCommand[];
  /** cwd of the active session — attachments land in that project's
   *  .codefactory/attachments dir. Without a cwd they land under the app
   *  data dir, scoped by sessionId, so projectless chats can attach too. */
  sessionId?: string | null;
  /** A draft can still switch projects before its first send. */
  draft?: boolean;
  checkpointForUpdate?: boolean;
  loginSaveReply?: boolean;
  loginSavePromptId?: string;
  cwd?: string | null;
  /** Seed ↑/↓ recall with this session's already-sent user messages (oldest
   *  first). Combined with a per-session `key`, recall is scoped per session. */
  initialHistory?: string[];
  /** Controls for project/model/permission/context inside the input surface. */
  toolbar?: ReactNode;
}

/** How long after compositionend an Enter keydown is still treated as the
 *  candidate-commit key rather than a send (WebKit event ordering). Real
 *  human "commit then send" double-Enters measure well above this. */
const IME_COMMIT_GRACE_MS = 100;

/** 输入框对外的控制面。菜单栏 / 无障碍通道靠它聚焦和发送,不依赖键盘焦点 ——
 *  WKWebView 在非活动窗口里不处理键盘事件,所以"后台发一条消息"必须能从外面
 *  驱动输入框,而不是假装敲键盘。 */
export interface MessageInputHandle {
  /** 聚焦输入框(⌘L / 菜单「聚焦输入框」)。 */
  focus: () => void;
  /** 发送输入框此刻的真实内容(菜单「发送输入框内容」)。 */
  submit: () => Promise<void>;
  /** 把文本写进输入框再发送(菜单「从剪贴板发送到当前会话」)。
   *  文本会先出现在输入框里,用户看得见要发什么,然后走同一个 submit。 */
  sendText: (text: string) => Promise<void>;
}

/** 发送时以输入框的**真实 DOM 值**为准。
 *
 * 只信 React state 会漏掉所有非键盘写入:菜单栏的剪贴板发送、无障碍工具写
 * AXValue、以及任何脚本直接改 `textarea.value`。这些情况下 state 还是旧的,
 * 用户却已经在输入框里看见了内容 —— 发出去的必须是看见的那一份。
 * DOM 与 state 一致时(正常打字)两者等价,取谁都一样。 */
export function readComposerText(
  element: HTMLTextAreaElement | null,
  stateValue: string,
): string {
  const domValue = element?.value;
  if (typeof domValue === "string" && domValue !== stateValue) return domValue.trim();
  return stateValue.trim();
}

export const MessageInput = forwardRef<MessageInputHandle, Props>(function MessageInput({ draft, checkpointForUpdate, loginSaveReply, loginSavePromptId, onSend, onGuide, onCommand, onCancel, streaming, guidanceActive = false, steeringActive = guidanceActive, hasPendingSteer = false, disabled, pendingInsert, onInsertConsumed, skillSlashCommands = [], cwd, sessionId, initialHistory, toolbar }: Props, handleRef) {
  const [value, setValue] = useState(() => !checkpointForUpdate || loginSaveReply ? "" : updateInput(sessionId)?.text ?? "");
  const stopDescriptionId = useId();
  const shortcutId = useId();
  const windows = /^Win/i.test(navigator.platform);
  const enterAction = !guidanceActive ? "发送"
    : !steeringActive ? "当前步骤结束后读取"
    : hasPendingSteer ? "继续引导当前执行 · 上一条等当前步骤结束后读取"
    : "引导当前执行";
  const queueHint = windows
    ? (guidanceActive || streaming ? " · Ctrl+Enter 这轮结束后再发" : "")
    : (guidanceActive && steeringActive && !hasPendingSteer ? " · ⌘Enter 等这轮结束再发" : "");
  const shortcut = `Enter ${enterAction}${queueHint} · Shift+Enter 换行`;
  const ref = useRef<HTMLTextAreaElement>(null);
  const [attachments, setAttachments] = useState<AttachmentChip[]>(() => !checkpointForUpdate || loginSaveReply ? [] : updateInput(sessionId)?.attachments ?? []);
  const [pendingUploads, setPendingUploads] = useState(0);
  const [copyProgress, setCopyProgress] = useState<{ copyId: string; name: string; bytesCopied: number; totalBytes: number } | null>(null);
  const activeCopyIdRef = useRef<string | null>(null);
  const uploading = pendingUploads > 0;
  // Stage a draft under its id until the user commits to a project. Never
  // infer attachment ownership from paths typed in a message.
  const uploadCwd = draft ? null : cwd ?? null;
  const binding = useRef(false);
  const target = useRef({ sessionId, cwd, draft });
  useLayoutEffect(() => { target.current = { sessionId, cwd, draft }; }, [sessionId, cwd, draft]);
  const checkpoint = useRef({ text:value, attachments, secret:loginSaveReply, uploading });
  useLayoutEffect(() => {
    checkpoint.current = { text:value, attachments, secret:loginSaveReply, uploading };
  }, [value, attachments, loginSaveReply, uploading]);
  useLayoutEffect(() => {
    if (!checkpointForUpdate || !sessionId) return;
    const release = registerUpdateEditor(sessionId, () => ({
      ...checkpoint.current, text:ref.current?.value ?? checkpoint.current.text,
    }));
    if (!loginSaveReply) finishWorkspaceRestore(sessionId);
    return release;
  }, [sessionId, loginSaveReply, checkpointForUpdate]);
  const [dragOver, setDragOver] = useState(false);
  const [dragFileCount, setDragFileCount] = useState(0);
  const dragDepthRef = useRef(0);
  const limitsRef = useRef<AttachmentLimits | null>(null);
  const [attachError, setAttachError] = useState<string | null>(null);
  const [guidanceState, setGuidanceState] = useState<
    { kind: "idle" } | { kind: "pending" } | { kind: "success"; message: string } | { kind: "error"; message: string }
  >({ kind: "idle" });
  // Shell-style input history: sent messages this session + where we are in it.
  // Seeded from the session's prior user messages (the component is keyed by
  // session, so this re-seeds on switch).
  const [history, setHistory] = useState<string[]>(() => initialHistory ?? []);
  const [histPos, setHistPos] = useState(0);
  const draftRef = useRef("");

  useEffect(() => {
    if (!pendingInsert) return;
    setValue((prev) => (prev ? `${prev} ${pendingInsert}` : pendingInsert));
    setHistPos(0); // an insert exits history-recall mode, like typing does
    onInsertConsumed?.();
    ref.current?.focus();
  }, [pendingInsert]);

  // ── Attachment plumbing ──────────────────────────────────────────────
  //
  // Native picker/drop paths are copied by Rust with a bounded buffer. Only
  // clipboard File objects (which have no trustworthy filesystem path) use
  // the byte/base64 fallback and its independent 20 MiB ceiling.
  const getAttachmentLimits = async (): Promise<AttachmentLimits> => {
    if (limitsRef.current) return limitsRef.current;
    const limits = await invoke<AttachmentLimits>("attachment_metadata", { path: null });
    limitsRef.current = limits;
    return limits;
  };

  const saveAttachmentFile = async (file: File): Promise<void> => {
    const limits = await getAttachmentLimits();
    const clipboardMaxBytes = limits.max_clipboard_bytes ?? limits.max_bytes;
    const clipboardMaxMebibytes = limits.max_clipboard_mebibytes ?? limits.max_mebibytes;
    if (file.size > clipboardMaxBytes) {
      setAttachError((prev) => [prev, `${file.name} 超过 ${clipboardMaxMebibytes}MiB 剪贴板上限，请用添加附件或拖入`].filter(Boolean).join("\n"));
      return;
    }
    const filename = file.name || `粘贴图片-${Date.now()}-${crypto.randomUUID().slice(0, 8)}.${file.type.split("/")[1]?.replace("jpeg", "jpg") || "png"}`;
    setPendingUploads((n) => n + 1);
    try {
      const buf = await file.arrayBuffer();
      // Browser-safe base64 of binary data.
      let binary = "";
      const bytes = new Uint8Array(buf);
      const CHUNK = 0x8000;
      for (let i = 0; i < bytes.length; i += CHUNK) {
        binary += String.fromCharCode.apply(null, Array.from(bytes.subarray(i, i + CHUNK)));
      }
      const b64 = btoa(binary);
      const saved = await invoke<AttachmentChip & { size_bytes: number }>(
        "save_session_attachment",
        { cwd: uploadCwd, sessionId: sessionId ?? null, filename, dataBase64: b64 },
      );
      // Display the original filename (the on-disk name is a uuid); the
      // original name's extension is what tells images from documents.
      setAttachments((prev) => [
        ...prev,
        { id: crypto.randomUUID(), path: saved.path, name: filename, sizeBytes: saved.size_bytes },
      ]);
    } catch (e) {
      setAttachError((prev) => [prev, `${filename} 保存失败：${String(e)}`].filter(Boolean).join("\n"));
    } finally {
      setPendingUploads((n) => n - 1);
    }
  };

  const pasteNativeAttachments = async () => {
    setPendingUploads((n) => n + 1);
    try {
      const saved = await invoke<{ path: string; name: string; size_bytes: number; error?: string }[]>(
        "paste_session_attachments", { cwd: uploadCwd, sessionId: sessionId ?? null, paths: null },
      );
      for (const item of saved ?? []) {
        if (item.error) setAttachError((prev) => [prev, item.error].filter(Boolean).join("\n"));
        else setAttachments((prev) => [...prev, { id: crypto.randomUUID(), path: item.path, name: item.name, sizeBytes: item.size_bytes }]);
      }
    } catch (e) {
      setAttachError((prev) => [prev, `剪贴板附件读取失败：${String(e)}`].filter(Boolean).join("\n"));
    } finally {
      setPendingUploads((n) => n - 1);
    }
  };

  const enqueueFiles = (files: File[]) => {
    for (const file of files) void saveAttachmentFile(file);
  };

  const addSavedAttachments = (saved: { path: string; name: string; size_bytes: number; error?: string }[]) => {
    for (const item of saved ?? []) {
      if (item.error) setAttachError((prev) => [prev, item.error].filter(Boolean).join("\n"));
      else setAttachments((prev) => [...prev, { id: crypto.randomUUID(), path: item.path, name: item.name, sizeBytes: item.size_bytes }]);
    }
  };

  const enqueueNativePaths = async (paths: string[], source: "选择" | "拖放" = "拖放") => {
    if (disabled) {
      setAttachError("当前输入框不可用，请先打开或新建会话后再添加附件");
      return;
    }
    const copyId = crypto.randomUUID();
    activeCopyIdRef.current = copyId;
    const progress = new Channel<{ copy_id: string; name: string; bytes_copied: number; total_bytes: number }>();
    progress.onmessage = (event) => {
      setCopyProgress({ copyId: event.copy_id, name: event.name, bytesCopied: event.bytes_copied, totalBytes: event.total_bytes });
    };
    setPendingUploads((n) => n + 1);
    try {
      const saved = await invoke<{ path: string; name: string; size_bytes: number; error?: string }[]>(
        "copy_session_attachments", { cwd: uploadCwd, sessionId: sessionId ?? null, paths, copyId, progress },
      );
      addSavedAttachments(saved);
    } catch (error) {
      setAttachError((prev) => [prev, `${source}附件读取失败：${String(error)}`].filter(Boolean).join("\n"));
    } finally {
      activeCopyIdRef.current = null;
      setCopyProgress(null);
      setPendingUploads((n) => n - 1);
    }
  };

  useEffect(() => {
    const hasFiles = (event: globalThis.DragEvent) => Array.from(event.dataTransfer?.types ?? []).includes("Files");
    const resetDrag = () => {
      dragDepthRef.current = 0;
      setDragOver(false);
      setDragFileCount(0);
    };
    const onWindowDragEnter = (event: globalThis.DragEvent) => {
      if (!hasFiles(event)) return;
      event.preventDefault();
      dragDepthRef.current += 1;
      setDragFileCount(event.dataTransfer?.files?.length || event.dataTransfer?.items?.length || 1);
      setDragOver(true);
    };
    const onWindowDragOver = (event: globalThis.DragEvent) => {
      if (!hasFiles(event)) return;
      event.preventDefault();
      if (event.dataTransfer) event.dataTransfer.dropEffect = "copy";
    };
    const onWindowDragLeave = (event: globalThis.DragEvent) => {
      if (!hasFiles(event)) return;
      dragDepthRef.current = Math.max(0, dragDepthRef.current - 1);
      if (dragDepthRef.current === 0) resetDrag();
    };
    const onWindowDrop = (event: globalThis.DragEvent) => {
      if (!hasFiles(event)) return;
      event.preventDefault();
      const directoryNames = Array.from(event.dataTransfer?.items ?? [])
        .filter((item) => item.kind === "file" && item.webkitGetAsEntry?.()?.isDirectory)
        .map((item) => item.getAsFile()?.name || "文件夹");
      const files = Array.from(event.dataTransfer?.files ?? []);
      resetDrag();
      if (disabled) {
        setAttachError("当前输入框不可用，请先打开或新建会话后再添加附件");
        return;
      }
      if (directoryNames.length > 0) {
        setAttachError((prev) => [prev, ...directoryNames.map((name) => `${name} 是文件夹，暂不支持添加`)].filter(Boolean).join("\n"));
      }
      const directorySet = new Set(directoryNames);
      enqueueFiles(files.filter((file) => !directorySet.has(file.name)));
    };
    const onWindowBlur = () => resetDrag();

    let nativeUnlisten: (() => void) | undefined;
    const tauriInternals = (window as typeof window & {
      __TAURI_INTERNALS__?: { metadata?: { currentWindow?: { label?: string } } };
    }).__TAURI_INTERNALS__;
    if (tauriInternals?.metadata?.currentWindow?.label) {
      void getCurrentWindow().onDragDropEvent((event: { payload: DragDropEvent }) => {
        if (event.payload.type === "over") {
          setDragFileCount(1);
          setDragOver(true);
        } else if (event.payload.type === "drop") {
          resetDrag();
          void enqueueNativePaths(event.payload.paths);
        } else {
          resetDrag();
        }
      }).then((unlisten) => { nativeUnlisten = unlisten; }).catch((error) => {
        setAttachError(`文件拖放监听失败：${String(error)}`);
      });
    }

    window.addEventListener("dragenter", onWindowDragEnter);
    window.addEventListener("dragover", onWindowDragOver);
    window.addEventListener("dragleave", onWindowDragLeave);
    window.addEventListener("drop", onWindowDrop);
    window.addEventListener("blur", onWindowBlur);
    return () => {
      nativeUnlisten?.();
      window.removeEventListener("dragenter", onWindowDragEnter);
      window.removeEventListener("dragover", onWindowDragOver);
      window.removeEventListener("dragleave", onWindowDragLeave);
      window.removeEventListener("drop", onWindowDrop);
      window.removeEventListener("blur", onWindowBlur);
    };
  }, [disabled, uploadCwd, sessionId]);

  const onPaste = (e: ClipboardEvent<HTMLTextAreaElement>) => {
    const data = e.clipboardData;
    if (!data) return;
    const files = Array.from(data.files ?? []);
    if (!files.length) {
      for (const item of Array.from(data.items ?? [])) {
        if (item.kind !== "file") continue;
        const file = item.getAsFile();
        if (file) files.push(file);
      }
    }
    // Do not preventDefault: browser inserts the text portion of mixed content.
    if (files.length) enqueueFiles(files);
    else {
      const text = data.getData?.("text/plain") ?? "";
      const hasTextItem = Array.from(data.items ?? []).some((item) => item.kind === "string" && item.type === "text/plain");
      if ((!text && !hasTextItem) || /^(file:\/\/|\/|[A-Za-z]:[\\/])/.test(text.trim())) void pasteNativeAttachments();
    }
  };

  const onPickFiles = async () => {
    try {
      const selected = await openDialog({ multiple: true, directory: false });
      const paths = typeof selected === "string" ? [selected] : selected ?? [];
      if (paths.length > 0) await enqueueNativePaths(paths, "选择");
    } catch (error) {
      setAttachError(`打开文件选择器失败：${String(error)}`);
    }
  };

  const cancelCopy = () => {
    const copyId = activeCopyIdRef.current;
    if (copyId) void invoke("cancel_attachment_copy", { copyId });
  };

  const removeAttachment = (id: string) => {
    setAttachments((prev) => prev.filter((a) => a.id !== id));
  };

  // Merge builtin + skill slash command suggestions
  const builtinSuggestions = filterSlashCommandSuggestions(value);
  const skillSuggestions = value.startsWith("/") && !value.includes(" ")
    ? skillSlashCommands
        .filter((c) => `/${c.name}`.startsWith(value.toLowerCase()))
        .map((c) => ({ name: c.name, usage: `/${c.name}`, description: c.description, argumentHint: "{input}" as string | undefined }))
    : [];
  const suggestions = [
    ...builtinSuggestions,
    ...skillSuggestions.filter((s) => !builtinSuggestions.some((b) => b.name === s.name)),
  ];
  const commandCandidate = parseSlashCommand(value.trim());

  const retryingSave = useRef(false);
  const submit = async ({ forceQueue = false }: { forceQueue?: boolean } = {}) => {
    if (uploading || binding.current) return;
    // 真实 DOM 值优先:粘贴、无障碍写值、菜单栏剪贴板发送都不经过 React 的
    // onChange,state 可能落后于用户眼前看到的内容。
    const text = readComposerText(ref.current, value);
    // Allow submission with attachments but no text — the markdown links
    // appended below count as content for the model.
    if (!text && attachments.length === 0) return;
    setHistPos(0); // leave history-navigation mode on any submit
    const command = parseSlashCommand(text);
    // Slash commands run synchronously and are never queued — they would
    // be confusing as deferred work (`/cwd` two stream-finishes later).
    if (command) {
      if (!onCommand) return;
      setValue("");
      setAttachments([]);
      ref.current!.style.height = "auto";
      void onCommand(command);
      return;
    }
    const saveText = text === "重试" && !attachments.length;
    if (loginSaveReply && saveText) {
      if (!sessionId || !loginSavePromptId || !(streaming || guidanceActive) || retryingSave.current) return;
      retryingSave.current = true;
      try {
        if (await invoke<boolean>("retry_login_save", { sessionId, text, promptId: loginSavePromptId })) {
          if (ref.current && readComposerText(ref.current, value) === text) {
            setValue("");
            ref.current.style.height = "auto";
          }
          setGuidanceState({ kind: "idle" });
          return;
        }
        // A late reply to a save prompt must never start or steer a turn.
        return;
      } catch {
        // Uncertain delivery: leave the draft intact, never send it twice.
        return;
      } finally {
        retryingSave.current = false;
      }
    }
    // Append attachments at send time so the user can freely remove chips
    // before send without text-editing the textarea. Images become vision
    // markdown links; documents become a labelled path the agent reads with
    // read_pptx (preserving-edit) or read_file (plain-text extraction).
    let outgoing = text;
    if (attachments.length > 0) {
      const blocks: string[] = [];
      const images = attachments.filter((a) => isImageAttachment(a.name));
      const docs = attachments.filter((a) => !isImageAttachment(a.name));
      for (const a of images) blocks.push(attachmentImageMarkdown(a.name, a.path));
      if (docs.length > 0) {
        let paths = docs.map((doc) => doc.path);
        const pending = draft ? paths.filter((path) => !isExistingProjectUpload(path, cwd)) : [];
        if (pending.length && sessionId) {
          const scope = target.current;
          binding.current = true;
          setPendingUploads((n) => n + 1);
          try {
            const bound = await invoke<string[]>("bind_draft_documents", { sessionId, cwd: cwd || null, paths: pending });
            // Never deliver to a different draft, or erase edits/removals
            // made while a large attachment was being prepared.
            if (target.current !== scope || !ref.current || checkpoint.current.attachments !== attachments
              || readComposerText(ref.current, value) !== text) return;
            if (bound.length !== pending.length || bound.some((p) => !p)) throw new Error("附件未就绪");
            let i = 0;
            paths = paths.map((path) => isExistingProjectUpload(path, cwd) ? path : bound[i++]);
          } catch (error) {
            setAttachError(String(error));
            return;
          } finally {
            binding.current = false;
            setPendingUploads((n) => n - 1);
          }
        }
        const lines = docs.map((a, i) => `- ${attachmentLink(a.name, paths[i])} (${formatAttachmentSize(a.sizeBytes)}) — 本地路径: ${paths[i]}`).join("\n");
        blocks.push(
          `已上传以下文件（.pptx 用 read_pptx 读结构后：edit_pptx 原地增强内容、format_pptx 统一美化排版；.xlsx 用 read_xlsx 读成表格、edit_xlsx 把结果写回单元格（如逐行总结到某列）；要总结/演讲稿就读取后在聊天框回答或 write_docx 生成。.docx/.pdf 用 read_file 提取文本）：\n${lines}`,
        );
      }
      const appendix = blocks.join("\n\n");
      outgoing = text ? `${text}\n\n${appendix}` : appendix;
    }
    if (guidanceActive && !forceQueue && onGuide) {
      setGuidanceState({ kind: "pending" });
      try {
        const receipt = await onGuide(outgoing);
        setValue("");
        setAttachments([]);
        setAttachError(null);
        if (ref.current) ref.current.style.height = "auto";
        setGuidanceState({ kind: "success", message: receipt?.delivery.status === "delivered"
          ? receipt.delivery.into === "current_run" ? "已插入当前执行" : "已开始新一轮"
          : "当前步骤结束后读取" });
      } catch (error) {
        setGuidanceState({ kind: "error", message: String(error) });
      }
      return;
    }
    if (disabled) return;
    // Record real (non-command) sends for ↑/↓ recall — slash commands run
    // locally and shouldn't pollute message history.
    if (text) setHistory((h) => pushHistory(h, text));
    setValue("");
    setAttachments([]);
    setAttachError(null);
    ref.current!.style.height = "auto";
    onSend(outgoing);
  };

  // 非键盘写入同步:菜单栏 / 无障碍工具直接改 DOM 值时不会触发 React 的
  // onChange,发送按钮会一直停在禁用状态 —— 用户看见输入框里有字却发不出去。
  // 监听原生 input 事件把 DOM 值同步回 state,按钮的可用状态就跟着对上了。
  const valueRef = useRef(value);
  valueRef.current = value;
  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    const sync = () => {
      if (el.value === valueRef.current) return;
      valueRef.current = el.value;
      setValue(el.value);
      setHistPos(0);
      if (guidanceState.kind !== "idle") setGuidanceState({ kind: "idle" });
      autoResize();
    };
    el.addEventListener("input", sync);
    return () => el.removeEventListener("input", sync);
  }, [guidanceState.kind]);

  // 菜单栏 / 无障碍通道的入口。三个动作都复用界面自己的提交路径,所以
  // "从菜单发送"和"手动输入后按发送"在数据层是同一次调用。
  useImperativeHandle(handleRef, () => ({
    focus: () => {
      ref.current?.focus();
    },
    submit: () => submit(),
    sendText: async (text: string) => {
      // 先把文本放进输入框(用户看得见要发什么),再走同一个 submit —— 空文本
      // 会在 submit 里被同一条校验挡下。
      const el = ref.current;
      if (el) el.value = text;
      valueRef.current = text;
      setValue(text);
      await submit();
    },
  }));

  const moveCursorToEnd = () => {
    requestAnimationFrame(() => {
      const el = ref.current;
      if (el) {
        el.selectionStart = el.selectionEnd = el.value.length;
        autoResize();
      }
    });
  };

  // ── IME composition tracking (see the Enter guard below) ──
  const composingRef = useRef(false);
  const compositionEndedAtRef = useRef(0);

  const onKey = (e: KeyboardEvent<HTMLTextAreaElement>) => {
    if (e.key === "Enter" && !e.shiftKey) {
      // IME guard: Enter with the candidate list open COMMITS the
      // composition, it doesn't send. Chromium delivers that keydown while
      // still composing; WebKit (our runtime) fires compositionend FIRST and
      // then the same physical Enter as a plain keydown — only the short
      // window after compositionend tells it apart from a real send.
      if (
        composingRef.current ||
        e.nativeEvent.isComposing ||
        Date.now() - compositionEndedAtRef.current < IME_COMMIT_GRACE_MS
      ) {
        return;
      }
      e.preventDefault();
      // While a run is in flight the default is to steer it. ⌘/Ctrl+Enter is
      // the escape hatch for "this is a separate thing, do it after" — a
      // per-message modifier, not a mode the user has to manage.
      void submit({ forceQueue: e.metaKey || e.ctrlKey });
      return;
    }
    // Shell-style history recall. ↑ enters history only when the caret is at
    // the very start (so multi-line editing isn't hijacked); once navigating,
    // ↑/↓ step through it. ↓ walks back out to the live draft.
    if (e.key === "ArrowUp" && history.length > 0) {
      const el = ref.current;
      const atStart = !!el && el.selectionStart === 0 && el.selectionEnd === 0;
      if (histPos > 0 || atStart) {
        e.preventDefault();
        if (histPos === 0) draftRef.current = value;
        const { value: v, pos } = recallHistory(history, histPos, "up", draftRef.current);
        setValue(v);
        setHistPos(pos);
        moveCursorToEnd();
      }
      return;
    }
    if (e.key === "ArrowDown" && histPos > 0) {
      e.preventDefault();
      const { value: v, pos } = recallHistory(history, histPos, "down", draftRef.current);
      setValue(v);
      setHistPos(pos);
      moveCursorToEnd();
    }
  };

  const autoResize = () => {
    const el = ref.current;
    if (!el) return;
    el.style.height = "auto";
    el.style.height = Math.min(el.scrollHeight, 200) + "px";
  };

  // canSubmit recomputes with attachments too — a chip-only message is valid.
  const hasContent = Boolean(value.trim()) || attachments.length > 0;
  const submitReady = guidanceActive
    ? hasContent && guidanceState.kind !== "pending"
    : hasContent && (!disabled || Boolean(commandCandidate));

  return (
    <div className="group relative mx-auto w-full min-w-0 max-w-[752px]">
      {dragOver && (
        <div
          role="status"
          aria-live="polite"
          className="fixed inset-3 z-[100] flex items-center justify-center rounded-2xl border-2 border-dashed border-accent bg-surface-0/90 text-center shadow-2xl backdrop-blur-sm pointer-events-none"
        >
          <div className="rounded-xl bg-surface-2 px-6 py-4 text-reading font-medium text-accent">
            松开以添加 {dragFileCount} 个文件
          </div>
        </div>
      )}
      {suggestions.length > 0 && !streaming && (
        <div className="mb-2 max-h-48 overflow-auto rounded-lg border border-border bg-surface-2 shadow-xl">
          {suggestions.map((command) => (
            <button
              key={command.name}
              type="button"
              onClick={() => {
                setValue(command.argumentHint ? `/${command.name} ` : command.usage);
                ref.current?.focus();
              }}
              className="grid w-full grid-cols-[7rem_minmax(0,1fr)] gap-3 px-3 py-2 text-left text-label hover:bg-surface-3"
            >
              <span className="font-mono text-accent">{command.usage}</span>
              <span className="truncate text-gray-500">{command.description}</span>
            </button>
          ))}
        </div>
      )}
      {/* Attachment previews — images show thumbnails; documents stay as chips. */}
      {(attachments.length > 0 || uploading || attachError) && (
        <div className="mb-2 flex flex-wrap items-end gap-2">
          {attachments.map((a) => (
            isImageAttachment(a.name) ? (
              <figure
                key={a.id}
                className="group relative overflow-hidden rounded-xl border border-border bg-surface-3 p-1 shadow-sm"
                title={a.name}
              >
                <ImagePreview
                  src={attachmentImageSrc(a.path)}
                  alt={a.name}
                  thumbnailClassName="block h-20 w-28 rounded-lg bg-surface-2 object-cover transition-opacity hover:opacity-90"
                  title={`${a.name} · ${formatAttachmentSize(a.sizeBytes)}`}
                />
                <figcaption className="mt-1 flex max-w-28 items-center gap-1 text-caption text-gray-400">
                  <span className="truncate" title={a.name}>{a.name}</span>
                  <span className="shrink-0 text-gray-600">{attachmentType(a.name)} · {formatAttachmentSize(a.sizeBytes)}</span>
                </figcaption>
                <button
                  type="button"
                  onClick={() => removeAttachment(a.id)}
                  className="absolute right-0 top-0 flex h-[44px] w-[44px] items-center justify-center rounded-full bg-surface-0/80 text-gray-400 opacity-90 transition-colors hover:bg-status-danger-soft hover:text-status-danger lg:right-1 lg:top-1 lg:h-[36px] lg:w-[36px]"
                  title="移除"
                  aria-label={`移除 ${a.name}`}
                >
                  <X size={14} />
                </button>
              </figure>
            ) : (
              <span
                key={a.id}
                className="inline-flex min-h-8 min-w-0 max-w-full items-center gap-1.5 rounded-full border border-border bg-surface-3 px-2.5 text-note text-gray-300"
                title={a.path}
              >
                <MessageFileArtifactCard path={a.path} name={a.name} sizeBytes={a.sizeBytes} cwd={cwd} sessionId={sessionId} compact />
                <button
                  type="button"
                  onClick={() => removeAttachment(a.id)}
                  className="flex h-[44px] w-[44px] items-center justify-center rounded-full text-gray-500 hover:bg-status-danger-soft hover:text-status-danger lg:h-[36px] lg:w-[36px]"
                  title="移除"
                  aria-label={`移除 ${a.name}`}
                >
                  <X size={14} />
                </button>
              </span>
            )
          ))}
          {uploading && (
            <span role="status" aria-live="polite" className="inline-flex min-w-52 items-center gap-2 text-note text-gray-500">
              <Loader2 size={14} className="animate-spin motion-reduce:animate-none" />
              <span>{copyProgress ? `${copyProgress.name} ${Math.min(100, Math.round(copyProgress.bytesCopied / Math.max(1, copyProgress.totalBytes) * 100))}%` : "保存中…"}</span>
              {copyProgress && <progress aria-label="附件复制进度" value={copyProgress.bytesCopied} max={copyProgress.totalBytes} className="w-24" />}
              {activeCopyIdRef.current && <button type="button" onClick={cancelCopy} className="rounded px-2 py-1 text-status-danger hover:bg-status-danger-soft">取消</button>}
            </span>
          )}
          {attachError && (
            <span role="alert" className="inline-flex items-center gap-1 whitespace-pre-line text-note text-status-danger">
              {attachError}
              <button type="button" aria-label="移除附件错误" onClick={() => setAttachError(null)} className="rounded p-2 hover:bg-status-danger-soft"><X size={14} /></button>
            </span>
          )}
        </div>
      )}
      <div
        data-testid="message-input-control-row"
        className="composer-card mx-auto max-w-[720px] rounded-2xl"
      >
        <div className="flex px-[13px] pt-[14px]">
        <textarea
          ref={ref}
          value={value}
          onChange={(e) => {
            setValue(e.target.value);
            setHistPos(0);
            if (guidanceState.kind !== "idle") setGuidanceState({ kind: "idle" });
            autoResize();
          }}
          onKeyDown={onKey}
          onCompositionStart={() => {
            composingRef.current = true;
          }}
          onCompositionEnd={() => {
            composingRef.current = false;
            compositionEndedAtRef.current = Date.now();
          }}
          onPaste={onPaste}
          rows={1}
          spellCheck={false}
          autoCorrect="off"
          autoCapitalize="off"
          placeholder={
            dragOver
              ? "松开以附加文件"
              : guidanceActive && steeringActive
              ? "引导当前执行…"
              : guidanceActive
              ? "当前步骤结束后读取…"
              : disabled
              ? "选择项目，或输入 /cwd <path>"
              : "输入消息，或拖入文件"
          }
          className="composer-text min-h-[55px] max-h-[200px] min-w-0 flex-1 resize-none bg-transparent py-1 text-reading leading-6 outline-none disabled:opacity-40"
        />
        </div>
        <ComposerControlBar shortcutHint={windows ? undefined : shortcut}>
        <button
          type="button"
          onClick={() => void onPickFiles()}
          disabled={uploading}
          aria-label="附加文件"
          className="composer-control flex h-[44px] w-[44px] shrink-0 items-center justify-center disabled:opacity-30 lg:h-[36px] lg:w-[36px]"
          title="附加文件（图片 / pptx / docx / pdf / xlsx）"
        >
          <Plus size={16} />
        </button>
        {toolbar}
        {/* Keep the buttons anchored at the bottom right when help wraps. */}
        <div className={windows ? "ml-auto flex max-w-full flex-1 items-end justify-end gap-1" : "ml-auto flex shrink-0 items-center gap-1"}>
        {streaming && submitReady && (
          <button
            type="button"
            onClick={() => void submit({ forceQueue: true })}
            disabled={!submitReady}
            aria-label="排到当前执行之后"
            className={`${windows ? "peer" : ""} composer-control flex h-[44px] w-[44px] shrink-0 items-center justify-center lg:h-[36px] lg:w-[36px]`}
            title={windows ? undefined : "排到当前执行之后"}
            aria-describedby={windows ? shortcutId : undefined}
          >
            <Send size={16} />
          </button>
        )}
        <button
          type="button"
          onClick={streaming ? onCancel : () => void submit()}
          disabled={!streaming && !submitReady}
          aria-label={streaming ? "停止后续生成" : guidanceActive && steeringActive ? "引导当前执行" : guidanceActive ? "当前步骤结束后读取" : "发送"}
          className={`${windows && !streaming ? "peer" : ""} composer-control composer-submit flex h-[44px] w-[44px] shrink-0 items-center justify-center disabled:opacity-30 lg:h-[36px] lg:w-[36px]`}
          title={streaming ? "停止后续生成不会撤销已经完成的修改、提交或推送" : windows ? undefined : "Enter 发送 · Shift+Enter 换行"}
          aria-describedby={streaming ? stopDescriptionId : windows ? shortcutId : undefined}
        >
          {streaming ? (
            <Square size={16} />
          ) : guidanceState.kind === "pending" ? (
            <Loader2 size={16} className="animate-spin motion-reduce:animate-none" />
          ) : (
            <ArrowUp size={16} />
          )}
        </button>
        {windows && <span
          id={shortcutId}
          data-testid="composer-shortcut-hint"
          className="pointer-events-none order-first hidden min-w-0 select-none self-center text-right text-caption text-[var(--muted)] [overflow-wrap:anywhere] peer-hover:block peer-focus-visible:block"
        >
          {shortcut}
        </span>}
        {streaming && (
          <span id={stopDescriptionId} className="sr-only">停止后续生成不会撤销已经完成的修改、提交或推送</span>
        )}
        </div>
        </ComposerControlBar>
      </div>
      {guidanceState.kind !== "idle" && (
        <div className="mt-1 flex min-h-4 items-center gap-2 text-caption text-gray-600 select-none">
        {guidanceState.kind === "success" && (
          <span aria-live="polite" className="flex items-center gap-1 text-status-success">
            <Check size={14} /> {guidanceState.message}
          </span>
        )}
        {guidanceState.kind === "error" && (
          <span role="alert" className="truncate text-status-danger">
            引导发送失败：{guidanceState.message}
          </span>
        )}
      </div>
      )}
    </div>
  );
});
