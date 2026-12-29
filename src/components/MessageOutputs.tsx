// SPDX-License-Identifier: Apache-2.0
import { createContext, useContext, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { FolderOpen, Search, X } from "lucide-react";
import { invoke } from "../lib/tauri";
import { notifyFileLinkError } from "./MessageFileLinks";
import { formatAttachmentSize } from "./attachmentPresentation";
import "./MessageOutputs.css";

interface OutputFile {
  id: string;
  sessionId: string;
  sessionTitle: string;
  rootTurnId: string;
  toolCallId: string;
  relativePath: string;
  name: string;
  createdAt: number;
  sizeBytes: number | null;
  status: "available" | "missing" | "changed" | "unavailable";
}
type Page = { items: OutputFile[]; nextCursor: string | null };

function list(
  sessionId: string | null,
  cursor: string | null,
  query: string | null,
  rootTurnIds: string[] | null,
) {
  return invoke<Page>("list_output_files", { sessionId, cursor, query, rootTurnIds, limit: 50 });
}

export function openOutput(id: string, reveal = false) {
  // No path is taken from Markdown, the selected project, or a stale tool argument.
  return invoke<void>("open_output_file", { id, reveal }).catch(notifyFileLinkError);
}

const messages = createContext<ReadonlyMap<string, OutputFile[]> | null>(null);

// Several historical messages can belong to a single answer. Load one set of
// receipts for the displayed turns, never one query per message or streamed token.
export function OutputScope({
  sessionId,
  answers,
  settled,
  children,
}: {
  sessionId?: string;
  answers: Map<string, string>;
  settled: boolean;
  children: ReactNode;
}) {
  const [snapshot, setSnapshot] = useState<{ session: string; rows: OutputFile[] } | null>(null);
  const key = sessionId && answers.size ? JSON.stringify([...answers.entries()]) : "";
  useEffect(() => {
    if (!sessionId || !key) return;
    let cancelled = false;
    const load = async () => {
      const roots = (JSON.parse(key) as [string, string][]).map(([root]) => root);
      const rows: OutputFile[] = [];
      for (let start = 0; start < roots.length; start += 250) {
        const batch = roots.slice(start, start + 250);
        let cursor: string | null = null;
        do {
          const page: Page = await list(sessionId, cursor, null, batch);
          if (cancelled) return;
          if (!page || !Array.isArray(page.items)) return;
          rows.push(
            ...page.items.filter((item) => item.sessionId === sessionId && batch.includes(item.rootTurnId)),
          );
          if (cursor && cursor === page.nextCursor) throw new Error("分页未推进");
          cursor = page.nextCursor;
        } while (cursor);
      }
      if (!cancelled) setSnapshot({ session: sessionId, rows });
    };
    void load().catch(() => {
      if (!cancelled) setSnapshot(null);
    });
    return () => {
      cancelled = true;
    };
  }, [sessionId, key, settled]);

  const byRoot = useMemo(() => {
    if (!sessionId) return null;
    const map = new Map<string, OutputFile[]>();
    if (snapshot?.session === sessionId) {
      for (const row of snapshot.rows) {
        const items = map.get(row.rootTurnId) ?? [];
        items.push(row);
        map.set(row.rootTurnId, items);
      }
    }
    return map;
  }, [sessionId, snapshot]);
  return <messages.Provider value={byRoot}>{children}</messages.Provider>;
}

const CurrentRoot = createContext<string | undefined>(undefined);
export const OutputRoot = CurrentRoot.Provider;

// A path the model types in the answer is just text when the output already
// has a card. Never open that second, unverified spelling of the file.
export function useOutputMention(path: string | undefined) {
  const root = useContext(CurrentRoot);
  const index = useContext(messages);
  if (!root || !index || !path || /^(?:https?|mailto):/i.test(path)) return false;
  const files = index.get(root);
  if (!files?.length) return false;
  let decoded = path;
  try {
    decoded = decodeURIComponent(path);
  } catch {
    /* A literal percent is legal in a filename. */
  }
  const entry = decoded
    .trim()
    .replace(/\\/g, "/")
    .replace(/^file:\/\//i, "")
    .replace(/^\.\//, "");
  return files.some((file) => {
    const rel = file.relativePath.replace(/\\/g, "/");
    return entry === rel || entry === file.name || entry.endsWith("/" + rel);
  });
}

export function useToolOutput(toolCallId: string) {
  const index = useContext(messages);
  const root = useContext(CurrentRoot);
  return {
    managed: index != null,
    output: root ? index?.get(root)?.find((f) => f.toolCallId === toolCallId) : undefined,
  };
}

const glyphs: Record<string, [string, string]> = {
  pptx: ["P", "#cf562b"],
  ppt: ["P", "#cf562b"],
  docx: ["W", "#386fc4"],
  doc: ["W", "#386fc4"],
  xlsx: ["X", "#258660"],
  xls: ["X", "#258660"],
  csv: ["X", "#258660"],
  pdf: ["PDF", "#c54152"],
  html: ["<>", "#7954bd"],
  htm: ["<>", "#7954bd"],
};
function OutputGlyph({ name }: { name: string }) {
  const ext = name.split(".").pop()?.toLowerCase() ?? "";
  const [label, color] = glyphs[ext] ?? [ext.slice(0, 3).toUpperCase(), "#5968b0"];
  return (
    <span aria-hidden="true" className="out-type" style={{ color }}>
      <svg viewBox="0 0 32 38">
        <path
          d="M3 5a4 4 0 0 1 4-4h12l10 10v22a4 4 0 0 1-4 4H7a4 4 0 0 1-4-4z"
          fill="currentColor"
          fillOpacity=".12"
        />
        <path d="M19 1v7a3 3 0 0 0 3 3h7z" fill="currentColor" fillOpacity=".34" />
        <text
          textAnchor="middle"
          x="16"
          y="28"
          fontFamily="Arial,sans-serif"
          fontWeight="700"
          fontSize={label.length > 1 ? 10 : 16}
          fill="currentColor"
        >
          {label}
        </text>
      </svg>
    </span>
  );
}

function when(ms: number) {
  const d = new Date(ms),
    today = new Date(),
    yesterday = new Date();
  yesterday.setDate(today.getDate() - 1);
  const prefix =
    d.toDateString() === today.toDateString()
      ? "今天"
      : d.toDateString() === yesterday.toDateString()
        ? "昨天"
        : null;
  if (!prefix)
    return d.toLocaleDateString("zh-CN", {
      year: d.getFullYear() === today.getFullYear() ? undefined : "numeric",
      month: "long",
      day: "numeric",
    });
  return prefix + " " + d.toLocaleTimeString("zh-CN", { hour12: false, hour: "2-digit", minute: "2-digit" });
}
const info = { changed: "文件已变更", missing: "文件已移走", unavailable: "文件不可用" };

function OutputRow({
  file,
  library,
  onSource,
}: {
  file: OutputFile;
  library?: boolean;
  onSource?: (id: string) => void;
}) {
  const ready = file.status === "available";
  const title = file.relativePath;
  const label =
    file.status === "available"
      ? file.sizeBytes == null
        ? ""
        : formatAttachmentSize(file.sizeBytes).replace(/\.0 (KB|MB)$/, " $1")
      : info[file.status];
  return (
    <div className="out-row">
      <button
        type="button"
        disabled={!ready}
        className="out-file"
        aria-label={(ready ? "打开 " : label + " ") + file.name}
        title={title}
        onClick={() => void openOutput(file.id)}
      >
        <OutputGlyph name={file.name} />
        <span className="out-main">
          <span className="out-title">{file.name}</span>
          <span className="out-info">{label}</span>
        </span>
      </button>
      {onSource && (
        <button
          type="button"
          className="out-origin"
          title={"返回会话 " + file.sessionTitle}
          onClick={() => onSource(file.sessionId)}
        >
          {file.sessionTitle || "未命名会话"}
        </button>
      )}
      {library && (
        <time className="out-date" title={new Date(file.createdAt).toLocaleString("zh-CN")}>
          {when(file.createdAt)}
        </time>
      )}
      {ready ? (
        <button
          type="button"
          className="out-reveal"
          title="在文件夹中显示"
          aria-label={"在文件夹中显示 " + file.name}
          onClick={() => void openOutput(file.id, true)}
        >
          <FolderOpen size={16} aria-hidden />
        </button>
      ) : (
        <span className="out-slot" />
      )}
    </div>
  );
}

export function ReplyFiles() {
  const root = useContext(CurrentRoot);
  const index = useContext(messages);
  const files = root ? index?.get(root) : undefined;
  if (!files?.length) return null;
  return (
    <div className="out-area out-strip" role="group" aria-label="本轮产出物">
      {files.map((file) => (
        <OutputRow key={file.id} file={file} />
      ))}
    </div>
  );
}

// The search and pagination state belong to one scope. A key change unmounts
// it so a delayed global response cannot replace the current conversation.
function OutputResults({
  sessionId,
  query,
  onSource,
}: {
  sessionId: string | null;
  query: string;
  onSource?: (id: string) => void;
}) {
  const [page, setPage] = useState<Page>({ items: [], nextCursor: null });
  const [busy, setBusy] = useState(true);
  const [failed, setFailed] = useState(false);
  const [attempt, setAttempt] = useState(0);
  const [cursor, setCursor] = useState<string | null>(null);
  useEffect(() => {
    let active = true;
    setBusy(true);
    setFailed(false);
    const load = async () => {
      try {
        const next = await list(sessionId, cursor, query || null, null);
        if (!active) return;
        if (!next || !Array.isArray(next.items) || (cursor && next.nextCursor === cursor))
          throw new Error("产出物列表不可用");
        const items = next.items.filter((row) => !sessionId || row.sessionId === sessionId);
        setPage((prev) => {
          const seen = new Set(prev.items.map((i) => i.id));
          return {
            nextCursor: next.nextCursor,
            items: cursor ? [...prev.items, ...items.filter((i) => !seen.has(i.id))] : items,
          };
        });
      } catch {
        if (active) setFailed(true);
      } finally {
        if (active) setBusy(false);
      }
    };
    const timer = setTimeout(load, query && !cursor ? 180 : 0);
    return () => {
      active = false;
      clearTimeout(timer);
    };
  }, [query, sessionId, cursor, attempt]);

  return (
    <div className="out-scroll" aria-busy={busy}>
      {page.items.map((file) => (
        <OutputRow key={file.id} file={file} library onSource={onSource} />
      ))}
      {busy ? (
        <p role="status" className="out-note">
          正在查找产出物…
        </p>
      ) : failed ? (
        <p role="alert" className="out-note">
          暂时无法读取产出物
          <button type="button" onClick={() => setAttempt((x) => x + 1)}>
            重试
          </button>
        </p>
      ) : page.nextCursor ? (
        <div className="out-note">
          <button type="button" onClick={() => setCursor(page.nextCursor)}>
            加载更多
          </button>
        </div>
      ) : (
        !page.items.length && (
          <p className="out-note" role="status">
            {query ? "没有匹配的产出物" : sessionId ? "当前会话还没有产出物" : "还没有产出物"}
          </p>
        )
      )}
    </div>
  );
}

export function OutputWorkspace({
  sessionId,
  onClose,
  onOpenSession,
}: {
  sessionId: string | null;
  onClose: () => void;
  onOpenSession: (id: string) => void;
}) {
  const [all, setAll] = useState(sessionId === null);
  const [query, setQuery] = useState("");
  const close = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    close.current?.focus({ preventScroll: true });
  }, []);
  const scope = all ? null : sessionId;
  return (
    <section
      aria-label="产出物"
      className="out-area out-work"
      onKeyDown={(event) => {
        if (event.key !== "Escape" || event.nativeEvent.isComposing) return;
        event.preventDefault();
        event.stopPropagation();
        if (query) setQuery("");
        else onClose();
      }}
    >
      <div className="out-top">
        <h1>产出物</h1>
        <button
          ref={close}
          type="button"
          className="out-x"
          aria-label="返回会话"
          title="返回会话"
          onClick={onClose}
        >
          <X size={16} aria-hidden />
        </button>
      </div>
      <div className="out-wrap">
        <div className="out-nav">
          <div className="out-tabs">
            <button type="button" disabled={!sessionId} aria-pressed={!all} onClick={() => setAll(false)}>
              当前会话
            </button>
            <button type="button" aria-pressed={all} onClick={() => setAll(true)}>
              全部会话
            </button>
          </div>
          <label className="out-search">
            <Search size={16} aria-hidden />
            <input
              type="search"
              value={query}
              placeholder={all ? "搜索文件或会话" : "搜索文件"}
              aria-label={all ? "搜索文件或会话" : "搜索文件"}
              onChange={(e) => setQuery(e.target.value)}
            />
          </label>
        </div>
        <OutputResults
          key={JSON.stringify([scope, query.trim()])}
          sessionId={scope}
          query={query.trim()}
          onSource={all ? onOpenSession : undefined}
        />
      </div>
    </section>
  );
}
