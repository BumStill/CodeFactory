// SPDX-License-Identifier: Apache-2.0
import { PmIcon } from "../pages/Workspace/PmIcon";
import { FileLinkScope, openFileLinkVisible } from "./MessageFileLinks";
import { createContext, memo, useCallback, useContext, useEffect, useLayoutEffect, useRef, useState } from "react";
import ReactMarkdown, { defaultUrlTransform } from "react-markdown";
import type { UrlTransform } from "react-markdown";
import { convertFileSrc } from "@tauri-apps/api/core";
import { projectThinState, showsThinStatus, thinStateCopy } from "../lib/thinState";
import remarkGfm from "remark-gfm";
import type { Components } from "react-markdown";
import { createHighlighter, type Highlighter } from "shiki";
import {
  AlertTriangle,
  Check,
  Clock3,
  Copy,
  Ellipsis,
  ChevronDown,
  ChevronUp,
  LoaderCircle,
} from "lucide-react";
import { OutputScope, OutputRoot, ReplyFiles, useOutputMention } from "./MessageOutputs";
import { ToolCallCard } from "./ToolCallCard";
import { ImagePreview } from "./ImagePreview";
import { formatAttachmentSize } from "./attachmentPresentation";
import { MessageFileArtifactCard, isDocumentPath } from "./MessageFileArtifactCard";
import { WelcomeScreen, BeikeMark } from "./WelcomeScreen";
import { useStickyAutoScroll } from "./useStickyAutoScroll";
import { ChatGptAuthRecovery } from "./ChatGptAuthRecovery";
import { formatElapsedClock, useNowTick } from "../lib/duration";
import { formatUsageTokens } from "./TokenUsageHeatmap";
import { TurnProgress } from "./TurnProgress";
import {
  currentTurnOwnership,
  rootTurnIdForMessage,
  systemOwnsObjective,
} from "../lib/turnOwnership";
import { statusBannerView } from "../lib/statusBanner";
import { invoke } from "../lib/tauri";
import type { TurnView } from "../lib/turnView";
import {
  summarizeTurnEvidence,
  TurnResultSnapshot,
} from "./TurnResultSnapshot";
import type {
  ExternalJobState,
  TurnTimingProfile,
} from "../lib/chatPlan";
import type { UIMessage } from "../stores/chat";
import {
  isModelRouteExhaustedError,
  MODEL_ROUTE_EXHAUSTED_GUIDANCE,
  USAGE_WINDOW_WAIT_LABEL,
  type TurnSegment,
} from "../stores/chatEvents";

interface Props {
  outputSessionId?: string;
  workspace?: boolean;
  welcomeName?: string;
  messages: UIMessage[];
  streaming: boolean;
  turnView?: TurnView | null;
  /** Legacy standalone fixture inputs; not turn ownership. */
  turnActive?: boolean;
  turnExecutionActive?: boolean;
  sessionIsRunning?: boolean;
  /** Working directory of the active session. */
  cwd?: string | null;
  /** Called when the user picks an example prompt from the welcome screen. */
  onUsePrompt?: (text: string) => void;
  onOpenUsage?: () => void;
  /** Resume an existing conversation from the empty-state welcome screen. */
  onOpenSession?: (id: string) => void;
  /** Re-scope the current draft to a project directory (null = standalone). */
  onPickProject?: (cwd: string | null) => void;
  onOpenDocument?: (path: string) => void;
  pmAuthor?: React.ReactNode;
  messageAttachment?: { messageId: string; content: React.ReactNode };
  onOpenEvidence?: (messageId: string) => void;
  evidenceControlsId?: string;
  openEvidenceMessageId?: string | null;
  conversationKey?: string | null;
  hasOlderHistory?: boolean;
  loadingOlderHistory?: boolean;
  historyTruncated?: boolean;
  onLoadOlder?: () => Promise<void>;
  timingProfile?: TurnTimingProfile | null;
  externalJobs?: ExternalJobState[];
}

// ── Shiki singleton ──────────────────────────────────────────────────────────
let _hlPromise: Promise<Highlighter> | null = null;
function getHighlighter(): Promise<Highlighter> {
  if (!_hlPromise) {
    _hlPromise = createHighlighter({
      themes: ["github-dark"],
      langs: [
        "typescript", "javascript", "tsx", "jsx",
        "rust", "python", "bash", "sh", "json",
        "yaml", "toml", "html", "css", "sql",
        "markdown", "go", "java", "cpp", "c",
        "diff",
      ],
    });
  }
  return _hlPromise;
}

// ── Code block with language label + copy button ─────────────────────────────
function CodeBlock({ lang, code }: { lang: string; code: string }) {
  const [html, setHtml] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);

  useEffect(() => {
    let cancelled = false;
    getHighlighter().then((hl) => {
      if (cancelled) return;
      try {
        const resolved = hl.getLoadedLanguages().includes(lang as never) ? lang : "text";
        setHtml(hl.codeToHtml(code, { lang: resolved, theme: "github-dark" }));
      } catch {
        setHtml(null);
      }
    });
    return () => { cancelled = true; };
  }, [lang, code]);

  const handleCopy = () => {
    navigator.clipboard.writeText(code).then(() => {
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    });
  };

  return (
    <div className="my-2 rounded-lg overflow-hidden border border-border bg-[#0d1117]">
      <div className="flex items-center justify-between px-3 py-1 bg-surface-3 border-b border-border">
        <span className="text-caption uppercase tracking-wide text-gray-500 font-sans">
          {lang === "text" ? "code" : lang}
        </span>
        <button
          onClick={handleCopy}
          className="flex min-h-7 items-center gap-1 rounded px-1.5 text-caption text-gray-500 transition-colors hover:bg-surface-4 hover:text-gray-200 font-sans"
          title="复制代码"
          aria-label={copied ? "已复制代码" : "复制代码"}
        >
          {copied ? <><Check size={14} className="text-status-success" /> 已复制</> : <><Copy size={14} /> 复制</>}
        </button>
      </div>
      {html ? (
        <div
          className="text-note overflow-x-auto [&>pre]:!p-3 [&>pre]:!bg-transparent"
          dangerouslySetInnerHTML={{ __html: html }}
        />
      ) : (
        <pre className="p-3 overflow-x-auto text-note leading-relaxed">
          <code>{code}</code>
        </pre>
      )}
    </div>
  );
}

const allowedLocalImageUrl: UrlTransform = (value, key, node): string => {
  if (node.tagName === "a" && key === "href") {
    if (/^(?:https?:|file:)/i.test(value) || !/^[A-Za-z][A-Za-z\d+.-]*:/.test(value) || /^[A-Za-z]:[\\/]/.test(value)) return value;
    return "";
  }
  if (node.tagName === "img" && key === "src" && value.startsWith("file://")) return value;
  return defaultUrlTransform(value);
};

function localFilePathFromUrl(url: string): string {
  const path = url.slice("file://".length);
  try {
    return decodeURI(path);
  } catch {
    return path;
  }
}

function previewImageSrc(src: string | undefined): string {
  if (!src) return "";
  if (src.startsWith("file://")) return convertFileSrc(localFilePathFromUrl(src));
  if (/^\/|^[A-Za-z]:[\\/]/.test(src)) return convertFileSrc(src);
  return src;
}


function normalizeLocalImageMarkdown(text: string): string {
  // react-markdown/commonmark treats whitespace inside a destination as the
  // end of the URL unless the destination is wrapped in <...>. Older persisted
  // messages and current send payloads store local image links as
  // `![name](file:///Users/me/Project With Spaces/.codefactory/attachments/x.png)`,
  // so normalize just those local-image links before markdown parsing.
  return text.replace(
    /!\[([^\]\n]*)\]\((file:\/\/[^)\n]+\.(?:png|jpe?g|gif|webp))\)/gi,
    (match, alt: string, url: string) => {
      if (!/\s/.test(url) || (url.startsWith("<") && url.endsWith(">"))) return match;
      return `![${alt}](<${url}>)`;
    },
  );
}

const HasReplyFiles = createContext(false);
function AnswerParagraph({ children }: { children?: React.ReactNode }) {
  const withFiles = useContext(HasReplyFiles);
  const duplicate = useOutputMention(withFiles && typeof children === "string" ? children : undefined);
  return duplicate ? null : <p className="my-2 leading-relaxed">{children}</p>;
}

function InlineDocument(props: React.ComponentProps<typeof MessageFileArtifactCard>) {
  return useOutputMention(props.path)
    ? <code>{props.path}</code>
    : <MessageFileArtifactCard {...props}/>;
}

function AnswerLink({href,children}: {href?: string; children?: React.ReactNode}) {
  if (useOutputMention(href)) return <span>{children}</span>;
  return href?.startsWith("file://") && href.includes("/attachments/")
    ? <MessageFileArtifactCard path={href} name={typeof children === "string" ? children : undefined} compact />
    : <a href={href} target="_blank" rel="noreferrer" className="text-accent hover:underline">{children}</a>;
}

function MarkdownContent({ content, onOpenDocument }: { content: string; onOpenDocument?: (path: string) => void }) {
  const components = onOpenDocument
    ? {
        ...markdownComponents,
        code({ className, children, ...props }: { className?: string; children?: React.ReactNode }) {
          const code = String(children).replace(/\n$/, "");
          const match = /language-(\w+)/.exec(className || "");
          if (!match && isDocumentPath(code)) {
            return <InlineDocument path={code} compact onPreview={onOpenDocument} {...props} />;
          }
          if (match) return <CodeBlock lang={match[1]} code={code} />;
          return <code className="rounded bg-accent/10 px-1 py-0.5 font-mono text-note text-gray-300" {...props}>{children}</code>;
        },
      }
    : markdownComponents;
  return (
    <ReactMarkdown
      components={components}
      remarkPlugins={[remarkGfm]}
      urlTransform={allowedLocalImageUrl}
    >
      {normalizeLocalImageMarkdown(content)}
    </ReactMarkdown>
  );
}

function MarkdownImage({ src, alt }: { src?: string; alt?: string }) {
  const [failed, setFailed] = useState(false);
  const [sizeBytes, setSizeBytes] = useState<number | null>(null);
  useEffect(() => {
    let active = true;
    setSizeBytes(null); setFailed(false);
    if (src?.startsWith("file://") && "__TAURI_INTERNALS__" in window) {
      void invoke<{ size_bytes: number } | null>("attachment_metadata", { path: localFilePathFromUrl(src) })
        .then((data) => { if (active && data) setSizeBytes(data.size_bytes); })
        .catch(() => { if (active) setFailed(true); });
    }
    return () => { active = false; };
  }, [src]);
  const label = alt || "图片附件";
  const previewSrc = previewImageSrc(src);
  if (failed) {
    return (
      <span className="my-2 inline-flex max-w-full items-center gap-2 rounded-lg border border-dashed border-border/70 bg-surface-2 px-3 py-2 text-label text-gray-500 align-top">
        <span className="font-medium text-gray-400">图片预览失败</span>
        <span className="text-caption">文件可能已删除或无法访问</span>
        <span className="max-w-[220px] truncate font-mono text-caption">{label}</span>
      </span>
    );
  }
  return (
    <span className="my-2 inline-block max-w-full align-top">
      <ImagePreview
        src={previewSrc}
        alt={label}
        thumbnailClassName="max-h-80 max-w-full rounded-lg border border-border bg-surface-2 object-contain transition-opacity hover:opacity-90"
        caption={sizeBytes !== null ? `${label} · ${formatAttachmentSize(sizeBytes)}` : alt}
        onError={() => setFailed(true)}
      />
    </span>
  );
}

// ── Rich markdown component overrides ────────────────────────────────────────
const markdownComponents: Components = {
  code({ className, children, ...props }) {
    const match = /language-(\w+)/.exec(className || "");
    const isBlock = !!match;
    const code = String(children).replace(/\n$/, "");
    if (!isBlock && isDocumentPath(code)) {
      return <InlineDocument path={code} compact {...props} />;
    }
    if (isBlock) {
      return <CodeBlock lang={match![1]} code={code} />;
    }
    return (
      <code className="rounded bg-accent/10 px-1 py-0.5 font-mono text-note text-gray-300 ring-1 ring-inset ring-accent/10" {...props}>
        {children}
      </code>
    );
  },
  h1: ({ children }) => (
    <h1 className="mt-6 mb-3 pb-2 border-b border-border text-heading font-semibold text-gray-100">{children}</h1>
  ),
  h2: ({ children }) => (
    <h2 className="mt-5 mb-2 text-title font-semibold text-gray-100">{children}</h2>
  ),
  // The heading ladder never drops below the body it introduces. h3 and h4 used
  // to sit two steps down the old scale, rendering at 12.25px inside a 15px
  // message — the heading was smaller than the paragraph under it. At body size
  // they separate by weight instead, the way rendered Markdown normally does.
  h3: ({ children }) => (
    <h3 className="mt-4 mb-2 text-reading font-semibold text-gray-200">{children}</h3>
  ),
  h4: ({ children }) => (
    <h4 className="mt-3 mb-1.5 text-reading font-medium text-gray-300">{children}</h4>
  ),
  p: AnswerParagraph,
  ul: ({ children }) => (
    <ul className="my-2 ml-4 space-y-1 list-disc marker:text-gray-600">{children}</ul>
  ),
  ol: ({ children }) => (
    <ol className="my-2 ml-4 space-y-1 list-decimal marker:text-gray-500">{children}</ol>
  ),
  li: ({ children }) => <li className="leading-relaxed pl-1">{children}</li>,
  blockquote: ({ children }) => (
    <blockquote className="my-3 pl-3 border-l-2 border-accent/60 bg-accent/5 py-1 text-gray-300 italic">
      {children}
    </blockquote>
  ),
  hr: () => <hr className="my-4 border-border/60" />,
  table: ({ children }) => (
    <div className="my-3 overflow-x-auto">
      <table className="w-full border-collapse text-note">{children}</table>
    </div>
  ),
  thead: ({ children }) => <thead className="bg-surface-3">{children}</thead>,
  th: ({ children }) => (
    <th className="border border-border px-2 py-1 text-left font-semibold text-gray-200">{children}</th>
  ),
  td: ({ children }) => (
    <td className="border border-border px-2 py-1 text-gray-300">{children}</td>
  ),
  img: ({ src, alt }) => <MarkdownImage src={src} alt={alt} />,
  a: AnswerLink,
  strong: ({ children }) => <strong className="font-semibold text-gray-100">{children}</strong>,
  em: ({ children }) => <em className="italic text-gray-200">{children}</em>,
};

const TimelineMarkdownSegment = memo(function TimelineMarkdownSegment({
  text,
  isFinal,
}: {
  text: string;
  isFinal: boolean;
}) {
  return (
    <div
      data-segment={isFinal ? "final" : "step"}
      className={
        isFinal
          // The final answer is the reading stream — it must not be smaller
          // than the step narration above it. It used to carry no font size at
          // all and inherited the row's 14px, so a turn with tool calls showed
          // its mid-turn narration at 15px and its actual answer at 14px.
          ? "prose dark:prose-invert prose-sm max-w-none text-reading leading-[1.8] [overflow-wrap:anywhere] [&_pre]:!p-0 [&_pre]:!bg-transparent [&>*:first-child]:mt-0 [&>*:last-child]:mb-0"
          : "prose dark:prose-invert prose-sm max-w-none py-0.5 text-reading leading-6 text-gray-300 [&_pre]:!p-0 [&_pre]:!bg-transparent [&_p]:my-1 [&_ul]:my-1 [&_ol]:my-1 [&_h1]:mt-2 [&_h2]:mt-2 [&_h3]:mt-1.5 [&_h4]:mt-1.5 [&>*:first-child]:mt-0 [&>*:last-child]:mb-0"
      }
    >
      <MarkdownContent content={text} />
    </div>
  );
});

// ── Main component ───────────────────────────────────────────────────────────
export function MessageList({
  workspace = false,
  welcomeName,
  cwd,
  messages,
  streaming,
  turnView,
  onUsePrompt,
  onOpenUsage,
  onOpenSession,
  onPickProject,
  onOpenDocument,
  pmAuthor,
  messageAttachment,
  onOpenEvidence,
  evidenceControlsId,
  openEvidenceMessageId,
  outputSessionId,
  conversationKey,
  hasOlderHistory = false,
  loadingOlderHistory = false,
  historyTruncated = false,
  onLoadOlder,
  timingProfile = null,
  externalJobs = [],
}: Props) {
  const resolvedConversationKey = conversationKey ?? messages[0]?.id ?? null;
  const turnActive = turnView != null && turnView.status !== "ended";
  const tailMessage = messages[messages.length - 1];
  const tailSegment = tailMessage?.segments?.[tailMessage.segments.length - 1];
  const tailTool = tailMessage?.toolCalls?.[tailMessage.toolCalls.length - 1];
  // This signal changes for actual conversation arrivals, not for local UI
  // disclosure state. The scroll hook can therefore distinguish a user
  // expanding old evidence from a new token/tool/result reaching the tail.
  const contentSignal = !tailMessage
    ? null
    : [
        messages.length,
        tailMessage.id,
        tailMessage.content.length,
        tailMessage.segments?.length ?? 0,
        tailSegment?.kind === "text" ? tailSegment.text.length : tailSegment?.toolCallId ?? "",
        tailMessage.toolCalls?.length ?? 0,
        tailTool?.id ?? "",
        tailTool?.status ?? "",
        tailTool?.result?.length ?? 0,
        tailMessage.completionState ?? "",
      ].join(":");
  // Rows the conversation actually shows. Computed before the branch below so
  // the start page is decided by "there is nothing to show", not by a raw
  // message count: a session whose history is still loading — or one whose
  // history holds only tool/system rows — used to fall through to the message
  // branch and paint an empty page.
  const visible = messages.filter(
    (m) =>
      m.role !== "tool" &&
      m.completionState !== "rejected_candidate" &&
      (m.role !== "system" || m.completionState === "turn_notice"),
  );
  const showingStartPage = visible.length === 0;
  const {
    scrollerRef,
    pinned,
    hasNewContent,
    jumpToBottom,
    prepareForPrepend,
  } = useStickyAutoScroll(
    resolvedConversationKey,
    contentSignal,
    showingStartPage ? "top" : "bottom",
  );
  const conversationKeyRef = useRef(resolvedConversationKey);
  conversationKeyRef.current = resolvedConversationKey;
  const loadOlder = useCallback(async () => {
    const expectedConversationKey = conversationKeyRef.current;
    const anchor = prepareForPrepend();
    await onLoadOlder?.();
    requestAnimationFrame(() => {
      if (
        conversationKeyRef.current !== expectedConversationKey ||
        !anchor ||
        scrollerRef.current !== anchor.element
      ) {
        return;
      }
      anchor.restore();
    });
  }, [onLoadOlder, prepareForPrepend, scrollerRef]);

  if (showingStartPage) {
    return (
      <FileLinkScope.Provider value={{ cwd, sessionId: conversationKey }}>
      <div className="relative flex-1 min-h-0">
        {/* Same containment as the message branch below: the wrapper owns the
            height and an `absolute inset-0` child scrolls inside it. A plain
            block child here sizes to its own content instead, spills past the
            wrapper, and — because the wrapper is positioned and the composer is
            not — paints on top of the composer, burying the input. */}
        {/* The ref matters as much as the containment: React reuses this box
            across the start-page/conversation swap, so the previous
            conversation's scroll offset survives into it. Registering the
            scroller is what lets the hook reset the start page to its own top
            (`mode="top"`) instead of opening half-scrolled with the usage card
            cut off above the fold. */}
        <div ref={scrollerRef} className="absolute inset-0 overflow-y-auto">
          <WelcomeScreen
            name={welcomeName}
            onUsePrompt={onUsePrompt}
            onOpenUsage={onOpenUsage}
            onOpenSession={onOpenSession}
            onPickProject={onPickProject}
          />
        </div>
        {turnActive && (
          <div className="absolute bottom-3 left-1/2 w-[calc(100%-2rem)] max-w-[var(--reading-column)] -translate-x-1/2">
            <AuthoritativeTurnStatus view={turnView} />
          </div>
        )}
      </div>
      </FileLinkScope.Provider>
    );
  }

  let latestUserIndex = -1;
  let latestAssistantIndex = -1;
  visible.forEach((message, index) => {
    if (message.role === "user") latestUserIndex = index;
    if (message.role === "assistant") latestAssistantIndex = index;
  });
  const currentAssistantId =
    latestAssistantIndex > latestUserIndex
      ? visible[latestAssistantIndex]?.id ?? null
      : null;
  const settledRootTurnIds = new Set(
    visible.flatMap((message) => {
      if (message.turnSettledAt == null && !message.turnActivity?.terminalReason) return [];
      const rootTurnId = rootTurnIdForMessage(message);
      return rootTurnId ? [rootTurnId] : [];
    }),
  );
  const currentOwnership = currentTurnOwnership(visible);
  const activeProgressMessage = [...currentOwnership.messages]
    .reverse()
    .find((message) => {
      const rootTurnId = rootTurnIdForMessage(message);
      if (rootTurnId && settledRootTurnIds.has(rootTurnId)) {
        return false;
      }
      if (message.turnActivity?.terminalReason) {
        return false;
      }
      if (
        message.turnActivity?.objectiveStatus &&
        !systemOwnsObjective(message.turnActivity.objectiveStatus)
      ) {
        return false;
      }
      if (streaming) {
        return message.role === "assistant" && Boolean(message.plan || message.turnActivity);
      }
      return systemOwnsObjective(message.turnActivity?.objectiveStatus);
    });
  const rootsByMessage = new Map<string, string>();
  const lastAssistantIdByRootTurn = new Map<string, string>();
  const turnTokenTotalsByAssistantId = new Map<string, number>();
  const turnStartedAtByAssistantId = new Map<string, number>();
  const userIndexById = new Map<string, number>();
  const tokenPrefix = [0];
  for (const [index, message] of visible.entries()) {
    if (message.role === "user") userIndexById.set(message.id, index);
    tokenPrefix.push(
      tokenPrefix[index] +
      (message.role === "assistant"
        ? (message.inputTokens ?? 0) + (message.outputTokens ?? 0)
        : 0),
    );
  }
  let currentLegacyUserId = "conversation-start";
  let pendingUserIndex = 0;
  for (const [index, message] of visible.entries()) {
    if (message.role === "user") {
      currentLegacyUserId = message.id;
      pendingUserIndex = index;
    } else if (message.role === "assistant") {
      const rootTurnId =
        message.rootTurnId ??
        message.turnActivity?.rootTurnId ??
        message.plan?.rootTurnId;
      rootsByMessage.set(message.id, rootTurnId ?? currentLegacyUserId);
      lastAssistantIdByRootTurn.set(
        rootTurnId ?? currentLegacyUserId,
        message.id,
      );
      const rootIndex = rootTurnId != null
        ? (userIndexById.get(rootTurnId) ?? pendingUserIndex)
        : pendingUserIndex;
      turnTokenTotalsByAssistantId.set(
        message.id,
        tokenPrefix[index + 1] - tokenPrefix[rootIndex],
      );
      turnStartedAtByAssistantId.set(
        message.id,
        visible[rootIndex]?.createdAt ?? message.createdAt,
      );
    }
  }
  const lastAssistantIdsByUserTurn = new Set(lastAssistantIdByRootTurn.values());
  const latestAssistantId = [...messages].reverse().find((message) => message.role === "assistant")?.id;

  return (
    <FileLinkScope.Provider value={{ cwd, sessionId: conversationKey }}>
    <div className="relative flex-1 min-h-0" onClickCapture={(event) => {
      const target = (event.target as Element).closest?.("a")?.getAttribute("href");
      if (!target) return;
      event.preventDefault();
      event.stopPropagation();
      openFileLinkVisible(target, cwd, conversationKey);
    }}>
      <div
        ref={scrollerRef}
        data-conversation-scroll
        className={workspace ? "absolute inset-0 overflow-y-auto px-4 py-5 sm:px-8 sm:py-9" : "absolute inset-0 overflow-y-auto px-4 py-4"}
      >
        <OutputScope sessionId={outputSessionId} answers={lastAssistantIdByRootTurn} settled={!streaming && !turnActive}>
        <div
          data-testid="conversation-reading-column"
          className="mx-auto w-full max-w-[720px] pb-2"
        >
        {turnView?.status === "running" && activeProgressMessage?.plan && (
          <div className="sticky top-0 z-20 mb-3 flex justify-center">
            <ActiveTurnProgress
              plan={activeProgressMessage.plan}
              activity={activeProgressMessage.turnActivity}
              startedAt={activeProgressMessage.createdAt}
              timingProfile={timingProfile}
              externalJobs={externalJobs}
              systemRunning
            />
          </div>
        )}
        {hasOlderHistory && (
          <div className="flex justify-center">
            <button
              type="button"
              onClick={() => void loadOlder()}
              disabled={streaming || loadingOlderHistory}
              className="flex items-center gap-1 rounded-full border border-border bg-surface-2 px-2.5 py-1 text-caption text-gray-400 transition-colors hover:bg-surface-3 hover:text-gray-200 disabled:cursor-not-allowed disabled:opacity-50"
            >
              <ChevronUp size={14} />
              {loadingOlderHistory ? "正在加载更早记录" : "加载更早记录"}
            </button>
          </div>
        )}
        {historyTruncated && (
          <div
            role="status"
            className="mx-auto max-w-xl rounded-lg border border-status-warning/25 bg-status-warning-soft/55 px-3 py-2 text-center text-caption text-status-warning"
          >
            为保持超长会话可用，部分超大历史内容仅显示预览或分段加载；完整原始记录仍保存在本机。
          </div>
        )}
        {visible.map((msg, index) => {
          const previous = visible[index - 1];
          const messageFlow =
            msg.role === "user"
              ? "user-turn"
              : previous?.role === "assistant"
                ? "turn-continuation"
                : "turn-start";
          const spacing =
            index === 0
              ? ""
              : msg.role === "user"
                ? "mt-6"
                : messageFlow === "turn-continuation"
                  ? "mt-1"
                  : "mt-3";
          return (
          <div
            key={msg.id}
            data-message-row={msg.id}
            data-message-flow={messageFlow}
            data-message-role={msg.role}
            data-message-final={msg.role === "assistant" && (msg.completionState == null || msg.completionState === "final") && Boolean(msg.content.trim())}
            className={workspace && msg.role === "assistant" ? `${spacing} sm:pl-8` : spacing}
          >
            {pmAuthor && msg.role==="assistant" && messageFlow==="turn-start" && pmAuthor}
            {!pmAuthor && workspace && msg.role === "assistant" && messageFlow === "turn-start" && (
              <div className="mb-3 flex items-center gap-2.5 pt-4 text-body font-semibold text-[color:var(--ink)] sm:-ml-8">
                <BeikeMark size={20} />
                贝壳
              </div>
            )}
            <OutputRoot value={rootsByMessage.get(msg.id)}>
            <MessageRow
              workspace={workspace}
              msg={msg}
              isStreamingTail={streaming && msg.id === currentAssistantId}
              isTurnActive={turnActive && msg.id === currentAssistantId}
              isCurrentAssistant={msg.id === currentAssistantId}
              isLastAssistantInUserTurn={lastAssistantIdsByUserTurn.has(msg.id)}
              isLatestAssistant={turnView === undefined && msg.id === latestAssistantId}
              turnTokenTotal={turnTokenTotalsByAssistantId.get(msg.id) ?? 0}
              turnStartedAt={turnStartedAtByAssistantId.get(msg.id) ?? msg.createdAt}
              conversationKey={resolvedConversationKey}
              onOpenDocument={onOpenDocument}
              onOpenEvidence={onOpenEvidence}
              evidenceControlsId={evidenceControlsId}
              evidenceOpen={openEvidenceMessageId === msg.id}
            />
            </OutputRoot>
            {messageAttachment?.messageId === msg.id && msg.role === "assistant" && messageAttachment.content}
            {pmAuthor && msg.role==="assistant" && msg.content.trim() && !msg.toolCalls?.length && !(streaming && msg.id===currentAssistantId) &&
              <PmReplyTools text={msg.content} onReuse={()=>onUsePrompt?.(msg.content)} />}

          </div>
          );
        })}
        {turnView && <AuthoritativeTurnStatus view={turnView} />}
        </div>
        </OutputScope>
      </div>

      {!pinned && (
        <button
          onClick={jumpToBottom}
          className={
            hasNewContent
              ? "absolute bottom-3 left-1/2 -translate-x-1/2 z-10 flex items-center gap-1.5 px-3 py-1.5 rounded-full border border-accent/60 bg-accent/15 text-accent text-caption font-medium shadow-lg hover:bg-accent/25 transition-colors animate-pulse motion-reduce:animate-none"
              : "absolute bottom-3 left-1/2 -translate-x-1/2 z-10 flex items-center gap-1 px-2.5 py-1 rounded-full border border-border bg-surface-2 text-caption text-gray-300 shadow-lg hover:bg-surface-3 transition-colors"
          }
          title={
            hasNewContent
              ? "有新内容，点击回到最新并恢复自动跟随"
              : "回到最新消息并恢复自动跟随"
          }
        >
          <ChevronDown size={14} />
          {hasNewContent ? "有新内容" : "回到最新"}
        </button>
      )}
    </div>
    </FileLinkScope.Provider>
  );
}

function AuthoritativeTurnStatus({ view }: { view: TurnView }) {
  if (view.status === "ended") {
    return view.reason ? <p role="status" className="mt-2 break-words text-caption text-gray-500">{view.reason}</p> : null;
  }
  if (view.status === "waiting" && view.kind === "model") {
    return <ModelUnavailableNotice reason={view.on} retryAt={view.until} inline />;
  }
  const waiting = view.status === "waiting";
  const modelWorking = waiting ? /^等 .+ 首次回复$/.test(view.on) : /^正在调用/.test(view.detail);
  const Icon = waiting && !modelWorking ? Clock3 : LoaderCircle;
  return (
    <div data-testid="inline-turn-status" data-status-tone={waiting && view.actor === "user" ? "warning" : "progress"} role="status" className="mt-1.5 flex items-start gap-1.5 break-words text-caption text-[color:var(--muted)]">
      <Icon size={14} aria-hidden="true" className={waiting && !modelWorking ? "shrink-0" : "shrink-0 animate-spin motion-reduce:animate-none"} />
      <span>{modelWorking ? "正在想下一步…" : waiting ? view.on : view.detail}</span>
    </div>
  );
}

function ModelUnavailableNotice({ reason, retryAt, inline = false }: { reason: string; retryAt?: number | null; inline?: boolean }) {
  return (
    <div data-testid={inline ? "inline-turn-status" : "usage-window-wait-notice"} data-status-tone="warning" role="status" aria-live="polite" className="my-1.5 flex max-w-full items-start gap-2 rounded-[var(--r)] border border-[color:var(--line)] bg-[color:var(--panel)] px-3 py-2 text-caption text-[color:var(--muted)]">
      <span aria-hidden="true" className="mt-1.5 h-2 w-2 shrink-0 rounded-full bg-[color:var(--warn)]" />
      <div className="min-w-0 break-words">
        <strong className="block font-semibold text-[color:var(--ink)]">暂停：现在没有可用的模型</strong>
        {reason.replace(/^等待模型可用[：:]\s*/, "")}
        {retryAt != null && <> · 最早 {new Date(retryAt).toLocaleString([], { month: "numeric", day: "numeric", hour: "2-digit", minute: "2-digit" })} 自动尝试继续</>}
      </div>
    </div>
  );
}

function RoutineToolGroup({
  tools,
  open,
  controlsId,
  onToggle,
}: {
  tools: ToolCallState[];
  open: boolean;
  controlsId: string;
  onToggle: () => void;
}) {
  const summary = routineToolSummary(tools);
  return (
    <div data-tool-group="routine" className="my-0.5 w-fit max-w-full">
      <button
        type="button"
        aria-expanded={open}
        aria-controls={controlsId}
        aria-label={`${open ? "收起" : "展开"} ${tools.length} 项例行操作${summary ? `，${summary}` : ""}`}
        onClick={onToggle}
        className="inline-flex min-h-7 max-w-full items-center gap-1.5 rounded-lg px-1.5 text-left text-note text-gray-600 transition-colors hover:bg-surface-3/55 hover:text-gray-400"
      >
        <Check size={14} className="text-status-success/70" />
        <span>{open ? "收起" : "已收起"} {tools.length} 项例行操作{summary ? ` · ${summary}` : ""}</span>
        <ChevronDown size={14} className={`ml-auto transition-transform motion-reduce:transition-none ${open ? "rotate-180" : ""}`} />
      </button>
      {open && (
        <div id={controlsId} role="group" aria-label="例行操作详情" className="ml-2 border-l border-border/40 pl-2">
          {tools.map((tool) => <ToolCallCard key={tool.id} tc={tool} />)}
        </div>
      )}
    </div>
  );
}

function ActiveTurnProgress({
  plan,
  activity,
  startedAt,
  timingProfile,
  externalJobs,
  systemRunning = false,
}: {
  plan?: UIMessage["plan"];
  activity?: UIMessage["turnActivity"];
  startedAt: number;
  timingProfile: TurnTimingProfile | null;
  externalJobs: ExternalJobState[];
  /** CF-HDE-R11: R9 的同一份真实状态——这一轮此刻是否真的在跑。 */
  systemRunning?: boolean;
}) {
  const nowMs = useNowTick(true);
  if (!plan) {
    // CF-RSB-R1..R4: one pure view decides what the banner may say. Internal
    // control-loop identifiers, owners and meaningless "0ms" hints never reach
    // the screen; a settled turn renders no banner at all.
    const banner = statusBannerView({ activity, startedAt, nowMs, systemRunning });
    if (!banner) return null;
    return (
      <div
        role="status"
        data-testid="turn-activity-progress"
        data-status-tone={banner.tone}
        className={`flex max-w-[min(34rem,calc(100vw-2rem))] items-center gap-2 rounded-full border bg-surface-2/95 px-3 py-1.5 text-caption shadow-lg backdrop-blur ${
          banner.tone === "warning"
            ? "border-status-warning/35 text-status-warning"
            : "border-border text-gray-300"
        }`}
      >
        {banner.tone === "warning" ? (
          <AlertTriangle size={14} aria-hidden="true" className="shrink-0" />
        ) : (
          <span className="h-2 w-2 shrink-0 animate-pulse rounded-full bg-status-progress motion-reduce:animate-none" />
        )}
        <span className="truncate">{banner.text}</span>
        {banner.detail && (
          <span className="max-w-[18rem] truncate text-gray-400">
            · {banner.detail}
          </span>
        )}
        {banner.waitHint && (
          <span className="shrink-0 text-gray-500">
            · {banner.waitHint}
          </span>
        )}
        <span className="shrink-0 text-gray-600">{banner.elapsed}</span>
      </div>
    );
  }
  return (
    <TurnProgress
      plan={plan}
      timingProfile={timingProfile}
      externalJobs={externalJobs}
      elapsedMs={Math.max(0, nowMs - startedAt)}
      nowMs={nowMs}
      activityLabel={activity?.kind === "tool_wait" ? activity.label : null}
      activityWaitingReason={activity?.waitingReason}
    />
  );
}

type ToolCallState = NonNullable<UIMessage["toolCalls"]>[number];

const ROUTINE_TOOL_CATEGORIES: Readonly<Record<string, string>> = {
  read_file: "读取",
  read: "读取",
  grep: "搜索",
  glob: "文件",
  list_files: "文件",
};

function isRoutineSuccess(tool: ToolCallState | undefined): tool is ToolCallState {
  return Boolean(
    tool &&
    tool.status === "done" &&
    !tool.isError &&
    ROUTINE_TOOL_CATEGORIES[tool.name],
  );
}

function routineToolSummary(tools: ToolCallState[]): string {
  const counts = new Map<string, number>();
  for (const tool of tools) {
    const label = ROUTINE_TOOL_CATEGORIES[tool.name];
    if (!label) continue;
    counts.set(label, (counts.get(label) ?? 0) + 1);
  }
  return ["读取", "搜索", "文件"]
    .flatMap((label) => {
      const count = counts.get(label);
      return count ? [`${label} ${count}`] : [];
    })
    .join(" · ");
}

function isModelRouteSwitchNotice(detail: string): boolean {
  return detail.includes("已自动切换到") && detail.includes("任务继续执行");
}

// M193：收敛不再按固定工具调用次数触发，提示也只走工具结果通道。这条历史
// 通知既不该再产生，也不该作为可见警告出现——旧会话里已落库的行同样按「不
// 渲染」处理（用户不需要为系统内部的收敛动作做任何决定）。
function isLegacyToolAmplificationNotice(detail: string): boolean {
  return detail.includes("本回合工具调用较多") && detail.includes("收敛剩余步骤");
}

// M151：卡住的会话必须能自己导出「为什么卡」的事实，并在没有活执行者时被拉回
// 可用状态。入口就长在「正在做」这句话旁边——用户此刻看的正是这里。
export function StuckSessionRecovery({ sessionId }: { sessionId: string }) {
  const [notice, setNotice] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const explain = async () => {
    setBusy(true);
    try {
      const report = await invoke<Record<string, unknown>>("session_diagnostics", { sessionId });
      const text = JSON.stringify(report, null, 2);
      try {
        await navigator.clipboard.writeText(text);
        setNotice("诊断已复制到剪贴板");
      } catch {
        const derived = (report?.derived_state as { state?: string } | undefined)?.state;
        const matching = report?.cache_matches_facts;
        setNotice(`推导状态 ${derived ?? "未知"}｜缓存与事实${matching ? "一致" : "不一致"}`);
      }
    } catch (error) {
      setNotice(`诊断失败：${String(error)}`);
    } finally {
      setBusy(false);
    }
  };

  const reset = async () => {
    setBusy(true);
    try {
      const outcome = await invoke<{ reset: boolean; reason?: string | null; resulting_state?: string }>(
        "reset_session_state",
        { sessionId },
      );
      setNotice(
        outcome.reset
          ? `已重置为${outcome.resulting_state === "ended" ? "已结束" : "等待你"}，消息都还在`
          : outcome.reason || "当前无法重置",
      );
    } catch (error) {
      setNotice(`重置失败：${String(error)}`);
    } finally {
      setBusy(false);
    }
  };

  return (
    <span data-testid="stuck-session-recovery" className="inline-flex flex-wrap items-center gap-2">
      <button
        type="button"
        disabled={busy}
        onClick={() => void explain()}
        title="导出这个会话为什么卡住的事实依据（不含消息正文）"
        className="rounded-lg border border-surface-4 px-1.5 py-0.5 text-caption text-gray-400 hover:bg-surface-3 disabled:opacity-50"
      >
        会话诊断
      </button>
      <button
        type="button"
        disabled={busy}
        onClick={() => void reset()}
        title="在没有活执行者时把状态拉回可用；不会删除任何消息"
        className="rounded-lg border border-surface-4 px-1.5 py-0.5 text-caption text-gray-400 hover:bg-surface-3 disabled:opacity-50"
      >
        重置会话状态
      </button>
      {notice && <span role="status" className="text-caption text-gray-500">{notice}</span>}
    </span>
  );
}

function AnswerActions({ answer, onMore }: { answer: string; onMore?: () => void }) {
  const [state, setState] = useState<"idle" | "copied" | "failed">("idle");
  useEffect(() => {
    if (state === "idle") return;
    const timer = setTimeout(() => setState("idle"), 2000);
    return () => clearTimeout(timer);
  }, [state]);
  const label = state === "copied" ? "已复制回答" : "复制回答";
  const action = "grid size-8 place-items-center rounded-lg hover:bg-surface-1 hover:shadow-sm focus-visible:outline-accent";
  return (
    <div className="-ml-2 flex items-center gap-1 pt-1 text-[color:var(--muted)]">
      <button type="button" aria-label={label} title={label} className={action} onClick={async () => {
        try {
          await navigator.clipboard.writeText(answer);
          setState("copied");
        } catch {
          setState("failed");
        }
      }}>
        {state === "copied" ? <Check size={16} /> : <Copy size={16} />}
      </button>
      {onMore && <button type="button" aria-label="查看回答详情" title="查看回答详情" className={action} onClick={onMore}>
        <Ellipsis size={16} />
      </button>}
      {state === "failed" && <span role="status" className="text-caption">复制失败</span>}
    </div>
  );
}

const MessageRow = memo(function MessageRow({
  workspace,
  msg,
  isStreamingTail,
  isTurnActive,
  isCurrentAssistant,
  isLastAssistantInUserTurn,
  isLatestAssistant,
  turnTokenTotal,
  turnStartedAt,
  conversationKey,
  onOpenDocument,
  onOpenEvidence,
  evidenceControlsId,
  evidenceOpen,
}: {
  workspace: boolean;
  msg: UIMessage;
  isStreamingTail: boolean;
  isTurnActive: boolean;
  isCurrentAssistant: boolean;
  isLastAssistantInUserTurn: boolean;
  isLatestAssistant: boolean;
  turnTokenTotal: number;
  turnStartedAt: number;
  conversationKey: string | null;
  onOpenDocument?: (path: string) => void;
  onOpenEvidence?: (messageId: string) => void;
  evidenceControlsId?: string;
  evidenceOpen: boolean;
}) {
  const isUser = msg.role === "user";
  const [processMode, setProcessMode] = useState<"compact" | "fresh" | "expanded">("compact");
  const previousTurnActiveRef = useRef(isTurnActive);
  const previousCurrentAssistantRef = useRef(isCurrentAssistant);
  const previousConversationKeyRef = useRef(conversationKey);
  useLayoutEffect(() => {
    const conversationChanged = previousConversationKeyRef.current !== conversationKey;
    const justSettled =
      previousTurnActiveRef.current && !isTurnActive && isCurrentAssistant;
    const becameHistorical =
      previousCurrentAssistantRef.current && !isCurrentAssistant;

    if (conversationChanged || becameHistorical) {
      setProcessMode("compact");
    } else if (justSettled) {
      // Preserve what the user just watched. useLayoutEffect prevents the
      // active timeline from flashing compact before this state lands.
      setProcessMode("fresh");
    }

    previousTurnActiveRef.current = isTurnActive;
    previousCurrentAssistantRef.current = isCurrentAssistant;
    previousConversationKeyRef.current = conversationKey;
  }, [conversationKey, isCurrentAssistant, isTurnActive]);
  const turnBoundaryFailure = Boolean(
    msg.failureEvidence ||
    msg.runtimeError ||
    msg.turnActivity?.terminalReason,
  );

  // A persisted turn failure (provider error that killed the turn). Keep the
  // raw evidence across reloads without handing system-owned recovery back to
  // the user — the 2026-07-21 interruptions left zero trace because errors
  // were transient events.
  if (msg.completionState === "turn_error") {
    const persistedError = msg.content.replace(/^回合中断[::]\s*/, "");
    if (isModelRouteExhaustedError(persistedError)) {
      return (
        <section
          data-testid="failure-resolution-card"
          data-status-tone="warning"
          aria-label="系统仍在处理"
          className="max-w-[72ch] space-y-2 rounded-xl border border-status-warning/25 bg-status-warning-soft/55 px-3 py-2.5 text-note leading-5"
        >
          <div className="flex items-center gap-2">
            <AlertTriangle
              size={16}
              aria-hidden="true"
              className="shrink-0 text-status-warning"
            />
            <span className="font-semibold text-gray-200">系统仍在处理</span>
          </div>
          <p className="text-gray-300">
            {MODEL_ROUTE_EXHAUSTED_GUIDANCE}
          </p>
          <details className="border-t border-status-warning/20 pt-2 text-gray-500">
            <summary className="w-fit cursor-pointer select-none transition-colors hover:text-gray-300">
              查看失败详情
            </summary>
            <div className="mt-1 whitespace-pre-wrap break-words text-gray-500">
              {persistedError}
            </div>
          </details>
        </section>
      );
    }
    return (
      <section
        data-testid="failure-resolution-card"
        data-status-tone="danger"
        aria-label="回合中断"
        className="max-w-[72ch] space-y-1.5 rounded-xl border border-status-danger/25 bg-status-danger-soft/55 px-3 py-2.5 text-note leading-5"
      >
        <div className="flex items-center gap-2 font-semibold text-gray-200">
          <AlertTriangle
            size={16}
            aria-hidden="true"
            className="shrink-0 text-status-danger"
          />
          回合中断
        </div>
        <p className="break-words text-gray-300">{persistedError}</p>
      </section>
    );
  }

  if (msg.completionState === "auth_expired") {
    return (
      <div className="max-w-[72ch] space-y-2 rounded-lg border border-status-warning/30 bg-status-warning-soft/55 p-3">
        <p className="text-body font-medium text-gray-200">ChatGPT 授权已过期</p>
        <p className="text-label leading-5 text-gray-500">
          重新验证后系统会从已持久化的安全检查点自动继续，不会重复已确认的工具副作用。
        </p>
        <ChatGptAuthRecovery />
      </div>
    );
  }

  // Verification-incomplete warning: the reply stands, amber notice below.
  if (msg.completionState === "gate_warning") {
    return (
      <div className="flex justify-center">
        <div className="max-w-[85%] rounded border border-status-warning/30 bg-status-warning-soft/55 px-2.5 py-1 text-caption leading-snug text-status-warning break-words whitespace-pre-wrap">
          {msg.content}
        </div>
      </div>
    );
  }

  // Neutral runtime notices (e.g. images stripped for a no-vision model).
  if (msg.completionState === "turn_notice") {
    if (isModelRouteSwitchNotice(msg.content)) {
      return (
        <div
          role="status"
          aria-live="polite"
          className="text-note leading-5 text-gray-500 break-words"
        >
          {msg.content}
        </div>
      );
    }
    if (isLegacyToolAmplificationNotice(msg.content)) {
      // M193：固定次数收敛提示已取消，历史行也不再渲染为警告。
      return null;
    }
    return (
      <div className="flex justify-center">
        <div className="max-w-[85%] rounded border border-status-info/30 bg-status-info-soft/55 px-2.5 py-1 text-caption leading-snug text-status-info break-words">
          {msg.content}
        </div>
      </div>
    );
  }

  // Gate prompts are framework instructions persisted as role=user so replayed
  // history stays faithful. They are not the user's words, so they stay out of
  // the transcript. A rejected draft, by contrast, is real model output and
  // renders like any other step in the turn.
  if (
    msg.completionState === "gate_recovery" ||
    msg.completionState === "gate_ready" ||
    msg.completionState === "gate_blocked"
  ) {
    return null;
  }

  if (isUser) {
    return (
      <div className="flex flex-col items-end">
        <div
          className={`ml-auto min-w-0 w-fit max-w-[87%] max-[780px]:max-w-[95%] [overflow-wrap:anywhere] bg-surface-3 rounded-2xl px-4 py-2.5 ${
            msg.steerPending ? "opacity-60" : ""
          }`}
        >
          <div className="prose dark:prose-invert prose-sm max-w-none whitespace-pre-wrap text-reading leading-6 text-gray-200 [&>*:first-child]:mt-0 [&>*:last-child]:mb-0">
            <MarkdownContent content={msg.content} onOpenDocument={onOpenDocument} />
          </div>
        </div>
        {/* Until a round boundary drains it the model genuinely has not seen
            this, and saying so is cheaper than letting the user wonder why
            nothing changed. */}
        {msg.steerPending && (
          <span className="mt-0.5 mr-1 text-caption text-gray-500">等待当前步骤结束…</span>
        )}
      </div>
    );
  }

  // Turn timeline: when segments exist (live-streamed turns), render
  // narration and tool cards in ARRIVAL order — mid-turn narration as light
  // step lines, only the final segment as full prose. Without segments
  // (hydrated history), fall back to the classic cards-then-content layout;
  // persisted turns are already split into separate interleaved rows.
  const timeline = msg.segments && msg.segments.length > 0 ? msg.segments : null;
  const toolById = new Map((msg.toolCalls ?? []).map((tc) => [tc.id, tc]));
  const lastTextIndex = timeline
    ? timeline.reduce((acc, s, i) => (s.kind === "text" ? i : acc), -1)
    : -1;
  // Hydrated tool rounds are intermediate assistant narration, not separate
  // answers. Only a tool-free hydrated answer (or a live timeline ending in
  // prose) owns settled metadata such as elapsed time.
  const isSettledAnswer =
    !isTurnActive &&
    isLastAssistantInUserTurn &&
    !!msg.content &&
    (timeline
      ? lastTextIndex === timeline.length - 1
      : !msg.toolCalls || msg.toolCalls.length === 0);
  const isSettledTurnTail =
    !isStreamingTail && isLastAssistantInUserTurn && msg.turnSettledAt != null;
  const hasActiveTool = (msg.toolCalls ?? []).some(
    (tool) =>
      tool.status === "running" ||
      tool.status === "waiting" ||
      tool.status === "waiting_permission",
  );
  const isWaitingOnModelTransport = isStreamingTail && !hasActiveTool;
  const settledDuration = isSettledTurnTail
    ? formatElapsedClock(msg.turnSettledAt! - turnStartedAt)
    : null;
  // Compact only known, successful read-only evidence. Narration, writes,
  // commands, unknown tools and every attention state stay in the causal
  // reading flow; position in the array is never treated as importance.
  const groupedTimeline = timeline
    ? timeline.reduce<Array<{ kind: "segment"; segment: TurnSegment; index: number } | { kind: "tools"; tools: NonNullable<UIMessage["toolCalls"]>; startIndex: number; endIndex: number }>>((items, segment, index) => {
        if (segment.kind !== "tool") {
          items.push({ kind: "segment", segment, index });
          return items;
        }
        const tool = toolById.get(segment.toolCallId);
        if (isTurnActive || !isRoutineSuccess(tool)) {
          items.push({ kind: "segment", segment, index });
          return items;
        }
        const last = items[items.length - 1];
        if (last?.kind === "tools") {
          last.tools.push(tool!);
          last.endIndex = index;
        } else {
          items.push({ kind: "tools", tools: [tool!], startIndex: index, endIndex: index });
        }
        return items;
      }, [])
    : null;

  const showReplyFiles = isSettledAnswer && !msg.failureEvidence && !isStreamingTail &&
    (msg.completionState == null || msg.completionState === "final");
  return (
    <HasReplyFiles.Provider value={showReplyFiles}>
    <div
      data-testid={msg.failureEvidence ? "failure-resolution-card" : undefined}
      data-status-tone={msg.failureEvidence ? "warning" : undefined}
      aria-label={msg.failureEvidence ? "失败证据" : undefined}
      className={`group space-y-1.5 text-body text-gray-200 ${
        msg.failureEvidence
          ? "max-w-[72ch] rounded-xl border border-status-warning/25 bg-status-warning-soft/55 px-3 py-2.5"
          : ""
      }`}
    >
      {msg.failureEvidence && (
        <div className="flex items-center gap-2">
          <AlertTriangle
            size={16}
            aria-hidden="true"
            className="shrink-0 text-status-warning"
          />
          <span className="text-note font-semibold text-gray-200">
            执行异常
          </span>
        </div>
      )}
      {msg.runtimeError?.code === "AUTH_EXPIRED" && (
        <div className="max-w-[72ch] space-y-2 rounded-lg border border-status-warning/30 bg-status-warning-soft/55 p-3">
          <p className="text-body font-medium text-gray-200">ChatGPT 授权已过期</p>
          <p className="text-label leading-5 text-gray-500">
            重新验证后可以回到这个会话继续；当前失败回合不会自动重放。
          </p>
          <ChatGptAuthRecovery />
        </div>
      )}
      {timeline ? (
        <>
          {groupedTimeline!.map((item, itemIndex) => {
            if (item.kind === "tools") {
              if (item.tools.length >= 3) {
                if (processMode === "fresh") {
                  return item.tools.map((tool) => <ToolCallCard key={`tool-${tool.id}`} tc={tool} />);
                }
                return (
                  <RoutineToolGroup
                    key={`tool-group-${itemIndex}`}
                    tools={item.tools}
                    open={processMode === "expanded"}
                    controlsId={`routine-tools-${msg.id}-${itemIndex}`}
                    onToggle={() => setProcessMode((value) => value === "expanded" ? "compact" : "expanded")}
                  />
                );
              }
              return item.tools.map((tool) => <ToolCallCard key={`tool-${tool.id}`} tc={tool} />);
            }
            const { segment, index } = item;
            if (segment.kind === "tool") {
              const tc = toolById.get(segment.toolCallId);
              return tc ? <ToolCallCard key={`tool-${segment.toolCallId}`} tc={tc} /> : null;
            }
            const isFinal = index === lastTextIndex;
            return (
              <TimelineMarkdownSegment
                key={`seg-${index}`}
                text={segment.text}
                isFinal={isFinal}
              />
            );
          })}
        </>
      ) : (
        <>
          {(() => {
            const tools = msg.toolCalls ?? [];
            const items: Array<{ kind: "tools"; tools: typeof tools } | { kind: "tool"; tool: typeof tools[number] }> = [];
            for (const tool of tools) {
              if (!isTurnActive && isRoutineSuccess(tool)) {
                const last = items[items.length - 1];
                if (last?.kind === "tools") last.tools.push(tool);
                else items.push({ kind: "tools", tools: [tool] });
              } else {
                items.push({ kind: "tool", tool });
              }
            }
            return items.map((item, index) => {
              if (item.kind === "tool") return <ToolCallCard key={item.tool.id} tc={item.tool} />;
              if (item.tools.length >= 3) {
                return (
                  <RoutineToolGroup
                    key={`hydrated-tool-group-${index}`}
                    tools={item.tools}
                    open={processMode === "expanded"}
                    controlsId={`hydrated-routine-tools-${msg.id}-${index}`}
                    onToggle={() => setProcessMode((value) => value === "expanded" ? "compact" : "expanded")}
                  />
                );
              }
              return item.tools.map((tool) => <ToolCallCard key={tool.id} tc={tool} />);
            });
          })()}
        </>
      )}
      {msg.transportRetries && msg.transportRetries.length > 0 && (() => {
        // CF-WINDOW-R5（M86 返修）："所有候选都不可用，等到 X 点自动继续"是任务
        // 状态，不是连接故障。它必须直接显示在会话里——不折叠、不被写成"连接
        // 不稳定"——用户才知道为什么没动静、什么时候会继续、要做什么。
        const waitNotices = msg.transportRetries.filter((entry) => entry.label === USAGE_WINDOW_WAIT_LABEL);
        const connectionRetries = msg.transportRetries.filter((entry) => entry.label !== USAGE_WINDOW_WAIT_LABEL);
        return (
          <>
            {waitNotices.map((entry, index) => (
              <ModelUnavailableNotice key={`usage-window-wait-${index}`} reason={entry.reason} />
            ))}
            {connectionRetries.length > 0 && (
              <details className="w-fit max-w-full text-note leading-5 text-gray-500">
                <summary className="cursor-pointer select-none hover:text-gray-400">
                  {isWaitingOnModelTransport ? "模型连接不稳定，正在重新连接…" : "模型连接曾短暂不稳定，已完成重连"}
                </summary>
                <div className="ml-4 mt-1 space-y-0.5 text-note leading-5 text-gray-600">
                  {connectionRetries.map((entry, index) => (
                    <div key={`${entry.attempt}-${index}`} className="break-words">
                      第 {entry.attempt} 次 · {entry.reason}
                    </div>
                  ))}
                </div>
              </details>
            )}
          </>
        );
      })()}
      {msg.gateActions
        ?.filter((action) => action.kind === "warning" || action.kind === "turn_notice")
        .map((action, index) => (
          <div
            key={`notice-${index}`}
            role={isModelRouteSwitchNotice(action.detail) ? "status" : undefined}
            aria-live={isModelRouteSwitchNotice(action.detail) ? "polite" : undefined}
            className={
              action.kind === "warning"
                ? "w-fit max-w-full rounded border border-status-warning/30 bg-status-warning-soft/55 px-2 py-1 text-caption leading-snug text-status-warning break-words"
                : isModelRouteSwitchNotice(action.detail)
                  ? "text-note leading-5 text-gray-500 break-words"
                : "w-fit max-w-full rounded border border-status-info/30 bg-status-info-soft/55 px-2 py-1 text-caption leading-snug text-status-info break-words"
            }
          >
            {action.detail}
          </div>
        ))}
      {!timeline && msg.content ? (
        <div className="prose dark:prose-invert prose-sm max-w-none text-reading leading-[1.8] [overflow-wrap:anywhere] [&_pre]:!p-0 [&_pre]:!bg-transparent [&>*:first-child]:mt-0 [&>*:last-child]:mb-0">
          <MarkdownContent content={msg.content} />
        </div>
      ) : null}
      {msg.failureEvidence && (
        <details className="mt-2 max-w-full border-t border-status-warning/20 pt-2 text-note leading-5 text-gray-500">
          <summary className="w-fit cursor-pointer select-none transition-colors hover:text-gray-300">
            查看失败详情
          </summary>
          <div className="mt-1 max-w-[72ch] whitespace-pre-wrap break-words text-gray-500">
            {msg.failureEvidence}
          </div>
        </details>
      )}
      {(() => {
        const thin = projectThinState({
          kind: msg.turnActivity?.kind,
          label: msg.turnActivity?.label,
          waitingReason: msg.turnActivity?.waitingReason,
        });
        const copy = thinStateCopy(thin);
        if (!copy || !showsThinStatus(thin, { settled: msg.turnSettledAt != null, latest: isLatestAssistant })) return null;
        return (
          <div className="mt-1 flex max-w-[72ch] flex-col gap-1">
            <div
              data-testid="thin-state"
              data-thin-state={thin.state}
              className="inline-flex items-start gap-1.5 text-caption text-gray-400"
            >
              <span className="select-none">
                {thin.state === "waiting_user" ? null : thin.state === "waiting_wake" ? "等唤醒" : "正在做"}
              </span>
              <span className="break-words text-gray-500">{thin.state === "waiting_user" ? copy : copy.replace(/^(等唤醒|正在做)[：:]?/, "")}</span>
            </div>

          </div>
        );
      })()}
      {showReplyFiles && <ReplyFiles />}
      {workspace && showReplyFiles && (
        <AnswerActions
          answer={timeline && timeline[lastTextIndex]?.kind === "text" ? timeline[lastTextIndex].text : msg.content}
          onMore={onOpenEvidence && msg.turnActivity ? () => onOpenEvidence(msg.id) : undefined}
        />
      )}
      {settledDuration && (
        <div
          data-testid="settled-turn-status"
          className="inline-flex items-center gap-1.5 text-caption text-gray-500 tabular-nums select-none"
        >
          <Check size={14} aria-hidden="true" className="text-status-success" />
          <span>已结束 · {formatUsageTokens(turnTokenTotal)} tokens · {settledDuration}</span>
        </div>
      )}
      {isSettledAnswer && msg.plan && (() => {
        const evidence = summarizeTurnEvidence(msg.turnToolCalls ?? msg.toolCalls ?? []);
        if (msg.turnToolCallCount != null) evidence.operationCount = msg.turnToolCallCount;
        return (
          <TurnResultSnapshot
            plan={msg.plan}
            evidence={evidence}
            objectiveStatus={(() => {
              const kind = msg.turnActivity?.kind;
              if (kind === "thin_ended") return "completed";
              if (kind === "thin_waiting_wake") return "waiting_system";
              if (kind === "thin_waiting_user") return "waiting_core_input";
              if (kind === "thin_running" && msg.turnSettledAt == null) return "active";
              return msg.turnActivity?.objectiveStatus ?? null;
            })()}
            turnBoundaryFailure={turnBoundaryFailure}
            durationMs={msg.durationMs ?? null}
            onOpenEvidence={
              onOpenEvidence ? () => onOpenEvidence(msg.id) : undefined
            }
            evidenceControlsId={evidenceControlsId}
            evidenceOpen={evidenceOpen}
          />
        );
      })()}
    </div>
    </HasReplyFiles.Provider>
  );
});

function PmReplyTools({text,onReuse}:{text:string;onReuse:()=>void}) {
  const [result,setResult]=useState("");
  return <div className="pm-reply-tools">
    <button type="button" aria-label="复制回复" onClick={async()=>{
      try {await navigator.clipboard.writeText(text);setResult("已复制");}
      catch {setResult("复制失败");}
    }}><PmIcon name="copy"/></button>
    <details onKeyDown={e=>{if(e.key==="Escape")e.currentTarget.open=false;}} onBlur={e=>{if(!e.currentTarget.contains(e.relatedTarget))e.currentTarget.open=false;}}>
      <summary aria-label="更多回复操作"><PmIcon name="more"/></summary>
      <button type="button" onClick={e=>{e.currentTarget.closest("details")?.removeAttribute("open");onReuse();}}>引用到输入框</button>
    </details>
    <span role="status">{result}</span>
  </div>
}
