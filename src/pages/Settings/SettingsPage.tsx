// SPDX-License-Identifier: Apache-2.0
import { useEffect, useId, useRef, useState } from "react";
import {
  SlidersHorizontal, Layers, ChartNoAxesColumn, Terminal, GitBranch, Info, Plus, Trash2, Eye, EyeOff, Check, AlertCircle, Ellipsis, Plug, Square, Contrast,
  RefreshCw, Package, LogIn, PanelLeft, MessageSquare, Github, ExternalLink,
  ArrowRight, UserRound, GitPullRequestArrow, Puzzle, ShieldCheck,
  PanelTop,
} from "lucide-react";
import {
  invoke,
  onChromiumProgress,
  codexLogout,
  codexAccount,
  codexLoginStart,
  codexLoginOpen,
  codexLoginStatus,
  codexLoginCancel,
  listBrowserSessions,
  closeBrowserSession,
} from "../../lib/tauri";
import { useSettingsStore } from "../../stores/settings";
import { useChatStore } from "../../stores/chat";
import { useGitRemoteStore } from "../../stores/gitRemote";
import { useUpdaterStore, type UpdateMode } from "../../stores/updater";
import { UpdateDownloadProgress, UpdateStatusPill } from "../../components/UpdateStatusPill";
import type {
  Settings,
  Endpoint,
  ApiStyle,
  CustomModel,
  AddGitRemoteRequest,
  GitRemoteConfig,
  GitProvider,
  CodexAccount,
  CodexLoginFlow,
  GithubCliCredentialStatus,
  BrowserSession,
} from "../../lib/tauri";
import { CHATGPT_DEFAULT_MODEL, CHATGPT_ENDPOINT_KEY } from "../../lib/chatgptModels";
import { syncChatGptCatalog } from "../../stores/chatgptCatalog";
import { UsageDashboardSection } from "../../components/UsageDashboardSection";
import { OpenAiBudgetUsageSection } from "../../components/OpenAiBudgetUsageSection";
import { ModelUsageWindowsSection } from "../../components/ModelUsageWindowsSection";
import { SubscriptionQuotaSection } from "../../components/SubscriptionQuotaSection";

export type SettingsTab = "capabilities" | "usage" | "endpoints" | "browser" | "general" | "hooks" | "remotes" | "appearance" | "about";

interface Props {
  onBack: () => void;
  initialTab?: SettingsTab;
  onOpenSession?: (sessionId: string) => void;
  onOpenJobLog?: (sessionId: string, taskId: string) => void;
  onOpenProfile?: () => void;
  onOpenEvolution?: () => void;
  onOpenResources?: () => void;
  onOpenControlPlane?: () => void;
}

type Tab = SettingsTab;

const tabGroups: { name: string; tabs: { id: Tab; label: string; description: string; icon: typeof Layers; tone: string }[] }[] = [
  { name: "应用", tabs: [
    { id: "general", label: "通用", description: "设置终端、任务执行与通知。", icon: SlidersHorizontal, tone: "#59647a" },
    { id: "appearance", label: "外观", description: "调整主题、字体和正文字号。", icon: Contrast, tone: "#8657bc" },
    { id: "capabilities", label: "功能", description: "管理跨会话使用的工具和技能。", icon: Layers, tone: "#5064b3" },
    { id: "about", label: "关于", description: "查看版本与应用更新。", icon: Info, tone: "#677289" },
  ] },
  { name: "模型", tabs: [
    { id: "endpoints", label: "端点", description: "管理模型登录、API 端点和新会话的默认连接。", icon: Plug, tone: "#4b60bf" },
    { id: "usage", label: "用量与预算", description: "查看模型调用、Token 用量和预算提醒。", icon: ChartNoAxesColumn, tone: "#217c65" },
  ] },
  { name: "开发工具", tabs: [
    { id: "browser", label: "浏览器会话", description: "查看并结束受管的自动化浏览器会话。", icon: PanelTop, tone: "#2b779d" },
    { id: "remotes", label: "远程仓库", description: "配置代码交付使用的 GitHub/GitLab 凭据或复用 GitHub CLI。", icon: GitBranch, tone: "#397772" },
    { id: "hooks", label: "钩子", description: "配置工具、任务和验证事件触发的本地自动化。", icon: Terminal, tone: "#64697a" },
  ] },
];
const allTabs = tabGroups.flatMap(group => group.tabs);
const elevation = "transition-shadow motion-reduce:transition-none hover:shadow-[0_1px_3px_#1a26461c,0_3px_10px_#1a264611] focus-visible:outline focus-visible:outline-2 focus-visible:outline-accent focus-visible:outline-offset-1";
const control = `rounded-lg bg-[var(--panel)] px-3 py-1.5 text-note text-[color:var(--ink)] shadow-[0_2px_7px_#232c490a,0_1px_2px_#232c4906] ${elevation}`;
const card = "rounded-[14px] bg-[var(--settings-soft)] px-3 sm:px-[18px]";
const row = "flex min-h-[69px] flex-wrap items-center gap-3 py-[11px]";
const mark = "hidden h-[35px] w-[35px] shrink-0 place-items-center rounded-[10px] bg-[var(--panel)] text-[color:var(--muted)] min-[751px]:grid";
const sectionTitle = "mb-[11px] mt-[23px] text-body font-semibold";

const SHELL_OPTIONS =
  typeof navigator !== "undefined" && /Mac|Linux/.test(navigator.platform)
    ? ["zsh", "bash", "powershell", "cmd"]
    : ["powershell", "cmd", "bash"];

// ── Hooks types ───────────────────────────────────────────────────────────────

type HookActionType = "log_to_file" | "run_command" | "emit_event" | "auto_git_commit";

interface HookConfig {
  id: string;
  name: string;
  event: string;
  action: {
    type: HookActionType;
    path?: string;
    command?: string;
    cwd?: string;
    event_name?: string;
    message_template?: string;
  };
  enabled: boolean;
  filter: string | null;
}

// ── Helpers ───────────────────────────────────────────────────────────────────

interface EndpointDraft {
  key: string;       // map key in settings.endpoints
  base_url: string;
  api_style: ApiStyle;
  api_key: string;   // replacement-only input; saved key values are not read by default
  key_ref?: string;  // e.g. "codefactory.endpoint.myname"
  custom_models: CustomModel[];
}

// ── Custom Models sub-editor (nested in EndpointCard) ────────────────────────

function CustomModelsEditor({
  models,
  onChange,
}: {
  models: CustomModel[];
  onChange: (next: CustomModel[]) => void;
}) {
  const [expanded, setExpanded] = useState(models.length > 0);

  const updateAt = (idx: number, patch: Partial<CustomModel>) =>
    onChange(models.map((m, i) => (i === idx ? { ...m, ...patch } : m)));

  const removeAt = (idx: number) =>
    onChange(models.filter((_, i) => i !== idx));

  const addNew = () =>
    onChange([...models, { id: "", name: "" }]);

  return (
    <div className="space-y-1.5 pt-1 border-t border-border/60">
      <button
        type="button"
        onClick={() => setExpanded((v) => !v)}
        aria-expanded={expanded}
        className={`flex w-full items-center rounded-lg p-1 text-label text-gray-500 hover:bg-[var(--panel)] ${elevation}`}
      >
        <span>
          自定义模型
          {models.length > 0 && (
            <span className="ml-1.5 text-caption text-gray-600">({models.length})</span>
          )}
        </span>
      </button>

      {expanded && (
        <div className="space-y-1.5">
          {models.length === 0 && (
            <div className="text-caption text-gray-600 italic">
              暂无自定义模型。适用于不暴露 <code>/models</code> 的 LMStudio / Ollama / 私有网关。
            </div>
          )}

          {models.map((m, idx) => (
            <div key={idx} className="flex items-center gap-1.5">
              <input
                value={m.id}
                onChange={(e) => updateAt(idx, { id: e.target.value })}
                placeholder="模型 ID(例如 llama3.1:8b)"
                className="flex-[2] bg-surface-3 border border-border rounded px-2 py-1 text-label text-gray-200 placeholder-gray-600 outline-none focus:border-accent/40"
              />
              <input
                value={m.name ?? ""}
                onChange={(e) =>
                  updateAt(idx, { name: e.target.value || undefined })
                }
                placeholder="显示名称(可选)"
                className="flex-1 bg-surface-3 border border-border rounded px-2 py-1 text-label text-gray-200 placeholder-gray-600 outline-none focus:border-accent/40"
              />
              <button
                onClick={() => removeAt(idx)}
                className="p-1 text-gray-600 hover:text-red-400 transition-colors"
                title="移除"
              >
                <Trash2 size={14} />
              </button>
            </div>
          ))}

          <button
            type="button"
            onClick={addNew}
            className="flex items-center gap-1 text-caption text-accent hover:text-accent-hover"
          >
            <Plus size={14} /> 添加模型
          </button>
        </div>
      )}
    </div>
  );
}

function EndpointCard({
  draft,
  isDefault,
  onSetDefault,
  onSave,
  onDelete,
}: {
  draft: EndpointDraft;
  isDefault: boolean;
  onSetDefault: () => void;
  onSave: (d: EndpointDraft) => Promise<void>;
  onDelete: () => void;
}) {
  const [local, setLocal] = useState(draft);
  const [editing, setEditing] = useState(false);
  const editorId = useId();
  const EndpointIcon = draft.key.toLowerCase() === "openai" ? Square : draft.custom_models.length ? Terminal : Layers;
  const [showKey, setShowKey] = useState(false);
  const [saving, setSaving] = useState(false);
  const [saved, setSaved] = useState(false);
  const hasSavedKeyRef = Boolean(local.key_ref);

  useEffect(() => {
    setLocal(draft);
    setShowKey(false);
  }, [draft]);

  const dirty =
    local.base_url !== draft.base_url ||
    local.api_style !== draft.api_style ||
    local.api_key !== draft.api_key ||
    JSON.stringify(local.custom_models) !== JSON.stringify(draft.custom_models);

  const handleSave = async () => {
    setSaving(true);
    await onSave(local);
    setSaving(false);
    setSaved(true);
    setTimeout(() => setSaved(false), 1500);
  };

  return (
    <div className="relative min-w-0 [&+&]:border-t [&+&]:border-[var(--line2)]">
      <div className={row}>
        <span className={mark}><EndpointIcon aria-hidden size={16} /></span>
        <div className="min-w-0 flex-1 basis-[120px] break-all">
          <p className="text-body font-medium">{local.key}</p>
          <p className="text-label text-[color:var(--muted)]">
            {local.api_style === "openai" ? "OpenAI 兼容" : "Anthropic Messages"}
            {local.custom_models.length > 0 ? ` · ${local.custom_models.length} 个自定义模型` : hasSavedKeyRef ? " · 已配置密钥" : ""}
          </p>
        </div>
        <div className="flex items-center gap-2">
          {isDefault ? (
            <span className="rounded bg-status-success-soft px-1.5 py-0.5 text-label text-status-success">默认</span>
          ) : (
            <button type="button" onClick={onSetDefault} className={control}>设为默认</button>
          )}
          <button
            type="button"
            aria-label={`编辑端点 ${local.key}`}
            aria-expanded={editing}
            aria-controls={editorId}
            onClick={() => { setEditing(!editing); setShowKey(false); }}
            className={`grid h-8 w-8 place-items-center rounded-lg text-[color:var(--muted)] hover:bg-[var(--panel)] ${elevation}`}
          >
            <Ellipsis size={16} />
          </button>
        </div>
      </div>
      <div id={editorId} hidden={!editing} className="space-y-2.5 pb-4 [&_input]:min-w-0">
        {/* Base URL */}
        <div className="space-y-1">
          <label className="text-caption text-gray-500">基础 URL</label>
          <input
            value={local.base_url}
            onChange={(e) => setLocal({ ...local, base_url: e.target.value })}
            placeholder="https://openrouter.ai/api/v1"
            className="w-full bg-surface-3 border border-border rounded px-2 py-1 text-label text-gray-200 placeholder-gray-600 outline-none focus:border-accent/40"
          />
        </div>

        {/* API Key */}
        <div className="space-y-1">
          <label className="text-caption text-gray-500">API 密钥</label>
          <div className="flex gap-1">
            <input
              type={showKey ? "text" : "password"}
              value={local.api_key}
              onChange={(e) => setLocal({ ...local, api_key: e.target.value })}
              placeholder={hasSavedKeyRef ? "已保存，输入新密钥以替换" : "sk-…"}
              className="flex-1 bg-surface-3 border border-border rounded px-2 py-1 text-label text-gray-200 placeholder-gray-600 outline-none focus:border-accent/40"
            />
            <button
              onClick={() => setShowKey((v) => !v)}
              disabled={local.api_key.length === 0}
              className="p-1 rounded border border-border text-gray-500 hover:text-gray-300 disabled:opacity-40 disabled:hover:text-gray-500"
              title="显示/隐藏本次输入的密钥"
            >
              {showKey ? <EyeOff size={14} /> : <Eye size={14} />}
            </button>
          </div>
          <p className="text-caption leading-4 text-gray-600">
            {hasSavedKeyRef
              ? "已保存。输入新密钥可替换。"
              : "默认保存到系统凭据库，不包含在设置备份中。"}
          </p>
        </div>

        {/* API Style */}
        <div className="space-y-1">
          <label className="text-caption text-gray-500">API 风格</label>
          <div className="flex flex-wrap gap-3">
            {(["openai", "anthropic"] as ApiStyle[]).map((style) => (
              <label key={style} className="flex items-center gap-1.5 cursor-pointer">
                <input
                  type="radio"
                  name={`style-${local.key}`}
                  checked={local.api_style === style}
                  onChange={() => setLocal({ ...local, api_style: style })}
                />
                <span className="text-label text-gray-300">
                  {style === "openai" ? "OpenAI 兼容" : "Anthropic Messages"}
                </span>
              </label>
            ))}
          </div>
        </div>

        {/* Custom Models */}
        <CustomModelsEditor
          models={local.custom_models}
          onChange={(custom_models) => setLocal({ ...local, custom_models })}
        />

        <div className="flex items-center justify-between">
          <button type="button" aria-label={`删除端点 ${local.key}`} onClick={onDelete} className="rounded p-1.5 text-gray-500 hover:text-red-400">
            <Trash2 size={14} />
          </button>
          {dirty && (
            <button
              onClick={handleSave}
              disabled={saving}
              className="flex items-center gap-1 px-3 py-1 rounded bg-accent hover:bg-accent-hover text-label text-white transition-colors disabled:opacity-50"
            >
              {saved ? <><Check size={14} /> 已保存</> : saving ? "保存中…" : "保存"}
            </button>
          )}
        </div>
      </div>
    </div>
  );
}

// ── Add Endpoint dialog ───────────────────────────────────────────────────────

function AddEndpointModal({
  existing,
  onAdd,
  onClose,
}: {
  existing: string[];
  onAdd: (key: string, ep: Endpoint) => void;
  onClose: () => void;
}) {
  const [key, setKey] = useState("");
  const [url, setUrl] = useState("");
  const [style, setStyle] = useState<ApiStyle>("openai");
  const [err, setErr] = useState("");

  const handleAdd = () => {
    const k = key.trim().toLowerCase().replace(/\s+/g, "-");
    if (!k) { setErr("请填写名称"); return; }
    if (existing.includes(k)) { setErr(`"${k}" 已存在`); return; }
    if (!url.trim()) { setErr("请填写基础 URL"); return; }
    onAdd(k, { base_url: url.trim(), api_style: style, custom_models: [] });
    onClose();
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/60" onClick={onClose}>
      <div
        className="w-96 rounded-xl border border-border bg-surface-2 shadow-2xl p-4 space-y-3"
        onClick={(e) => e.stopPropagation()}
      >
        <h3 className="text-body font-semibold text-gray-200">添加端点</h3>

        <div className="space-y-1">
          <label className="text-caption text-gray-500">名称(slug)</label>
          <input
            autoFocus
            value={key}
            onChange={(e) => { setKey(e.target.value); setErr(""); }}
            placeholder="我的端点"
            className="w-full bg-surface-3 border border-border rounded px-2 py-1.5 text-label text-gray-200 placeholder-gray-600 outline-none focus:border-accent/40"
          />
        </div>

        <div className="space-y-1">
          <label className="text-caption text-gray-500">基础 URL</label>
          <input
            value={url}
            onChange={(e) => { setUrl(e.target.value); setErr(""); }}
            placeholder="https://api.example.com/v1"
            className="w-full bg-surface-3 border border-border rounded px-2 py-1.5 text-label text-gray-200 placeholder-gray-600 outline-none focus:border-accent/40"
          />
        </div>

        <div className="space-y-1">
          <label className="text-caption text-gray-500">API 风格</label>
          <div className="flex gap-3">
            {(["openai", "anthropic"] as ApiStyle[]).map((s) => (
              <label key={s} className="flex items-center gap-1.5 cursor-pointer">
                <input type="radio" checked={style === s} onChange={() => setStyle(s)} />
                <span className="text-label text-gray-300">
                  {s === "openai" ? "OpenAI 兼容" : "Anthropic Messages"}
                </span>
              </label>
            ))}
          </div>
        </div>

        {err && (
          <div className="flex items-center gap-1 text-label text-red-400">
            <AlertCircle size={14} /> {err}
          </div>
        )}

        <div className="flex justify-end gap-2 pt-1">
          <button onClick={onClose} className="px-3 py-1.5 rounded text-label text-gray-500 hover:text-gray-300">
            取消
          </button>
          <button onClick={handleAdd} className="px-3 py-1.5 rounded bg-accent hover:bg-accent-hover text-label text-white transition-colors">
            添加
          </button>
        </div>
      </div>
    </div>
  );
}


// ── Main Settings Page ────────────────────────────────────────────────────────

export function SettingsPage({
  onBack,
  initialTab,
  onOpenSession,
  onOpenJobLog,
  onOpenProfile,
  onOpenEvolution,
  onOpenResources,
  onOpenControlPlane,
}: Props) {
  const { settings, load, save, saveApiKey } = useSettingsStore();
  const [sidebarOpen, setSidebarOpen] = useState(true);
  const [tab, setTab] = useState<Tab>((initialTab as Tab | undefined) ?? "endpoints");
  const [endpointDrafts, setEndpointDrafts] = useState<EndpointDraft[]>([]);
  const [showAddEp, setShowAddEp] = useState(false);
  const [generalDraft, setGeneralDraft] = useState<{
    default_model: string;
    shell: string;
    auto_create_pr: boolean;
    remote_postmortem_enabled: boolean;
    reasoning_effort: Settings["reasoning_effort"];
    max_parallel_tasks: number;
    subagent_isolation: NonNullable<Settings["subagent_isolation"]>;
    delivery_ceiling: NonNullable<Settings["delivery_ceiling"]>;
    im_webhook_url: string;
    im_webhook_format: NonNullable<Settings["im_webhook_format"]>;
    sandbox_mode: NonNullable<Settings["sandbox_mode"]>;
    sandbox_image: string;
    dispatch_privileged_ops: boolean;
  } | null>(null);
  const [generalSaved, setGeneralSaved] = useState(false);
  const [showImBindingDialog, setShowImBindingDialog] = useState(false);
  const [showManualImWebhook, setShowManualImWebhook] = useState(false);
  const [selectedImProvider, setSelectedImProvider] = useState<"wecom" | "feishu" | null>(null);

  // ── Load ───────────────────────────────────────────────────────────────────

  useEffect(() => {
    load();
  }, []);

  useEffect(() => {
    if (!settings) return;

    // Build endpoint drafts without reading saved keychain values. Reading raw
    // API keys can trigger OS password prompts on macOS, and the settings page
    // only needs to know whether a key reference exists.
    setEndpointDrafts(
      Object.entries(settings.endpoints).map(([key, ep]) => ({
        key,
        base_url: ep.base_url,
        api_style: ep.api_style,
        api_key: "",
        key_ref: ep.key_ref,
        custom_models: ep.custom_models ?? [],
      })),
    );

    setGeneralDraft({
      default_model: settings.default_model,
      shell: settings.shell.shell,
      auto_create_pr: (settings as Settings & { auto_create_pr?: boolean }).auto_create_pr ?? false,
      remote_postmortem_enabled: settings.remote_postmortem_enabled ?? false,
      reasoning_effort: settings.reasoning_effort ?? "medium",
      max_parallel_tasks: settings.max_parallel_tasks ?? 3,
      subagent_isolation: settings.subagent_isolation ?? "shared",
      delivery_ceiling: settings.delivery_ceiling ?? "through_release",
      im_webhook_url: settings.im_webhook_url ?? "",
      im_webhook_format: settings.im_webhook_format ?? "wecom",
      sandbox_mode: settings.sandbox_mode ?? "off",
      sandbox_image: settings.sandbox_image ?? "ubuntu:24.04",
      dispatch_privileged_ops: settings.dispatch_privileged_ops ?? false,
    });
  }, [settings]);

  if (!settings || !generalDraft) {
    return (
      <div className="flex h-full items-center justify-center text-label text-gray-600">
        正在加载设置…
      </div>
    );
  }

  // ── Endpoint handlers ──────────────────────────────────────────────────────

  const handleSaveEndpoint = async (draft: EndpointDraft) => {
    // Persist a replacement API key only when the user typed one. Existing
    // key_ref values are preserved, but saved keychain values are never read
    // back into the form.
    const replacementApiKey = draft.api_key.trim();
    const keyRef =
      draft.key_ref ?? (replacementApiKey ? `codefactory.endpoint.${draft.key}` : undefined);
    if (replacementApiKey && keyRef) {
      await saveApiKey(keyRef, replacementApiKey, draft.key, draft.base_url);
    }

    // Rebuild endpoints map.
    // Filter out blank rows before persisting so trailing empty "Add model"
    // entries don't pollute the model picker.
    const cleanedModels = draft.custom_models
      .map((m) => ({ ...m, id: m.id.trim() }))
      .filter((m) => m.id.length > 0);

    const newEndpoints: Record<string, Endpoint> = { ...settings.endpoints };
    newEndpoints[draft.key] = {
      base_url: draft.base_url,
      api_style: draft.api_style,
      ...(keyRef ? { key_ref: keyRef } : {}),
      custom_models: cleanedModels,
    };
    await save({ ...settings, endpoints: newEndpoints });

    // Tell the chat store to reload models so the picker reflects the change
    // immediately — without waiting for endpoint switch.
    const chatState = useChatStore.getState();
    chatState.loadModels(settings.default_endpoint);

    // Update local drafts state with the cleaned (id-trimmed, blank-stripped) model list
    setEndpointDrafts((prev) =>
      prev.map((d) =>
        d.key === draft.key
          ? { ...draft, api_key: "", key_ref: keyRef, custom_models: cleanedModels }
          : d,
      ),
    );
  };

  const handleSetDefault = async (key: string) => {
    await save({ ...settings, default_endpoint: key });
  };

  const handleDeleteEndpoint = async (key: string) => {
    if (settings.default_endpoint === key) return; // can't delete default
    const keyRef =
      settings.endpoints[key]?.key_ref ?? `codefactory.endpoint.${key}`;
    await invoke("delete_api_key", { keyRef });
    const newEndpoints = { ...settings.endpoints };
    delete newEndpoints[key];
    await save({ ...settings, endpoints: newEndpoints });
    setEndpointDrafts((prev) => prev.filter((d) => d.key !== key));
  };

  const handleAddEndpoint = async (key: string, ep: Endpoint) => {
    const newEndpoints = { ...settings.endpoints, [key]: ep };
    await save({ ...settings, endpoints: newEndpoints });
    setEndpointDrafts((prev) => [
      ...prev,
      {
        key,
        base_url: ep.base_url,
        api_style: ep.api_style,
        api_key: "",
        key_ref: ep.key_ref,
        custom_models: ep.custom_models ?? [],
      },
    ]);
  };

  // ── General handlers ───────────────────────────────────────────────────────

  const handleSaveGeneral = async () => {
    if (!generalDraft) return;

    // We dropped the "Default Model" UI control; model selection is fully
    // per-endpoint now (see ModelPicker in the chat header). Only shell +
    // auto_create_pr remain on this tab. Keep default_model untouched in
    // settings.json — it stays as a back-compat fallback for Settings::active_model_for.
    const { plaintext_key_fallback: _backendOnly, ...generalSettings } = settings;
    await save({
      ...generalSettings,
      shell: { shell: generalDraft.shell },
      auto_create_pr: generalDraft.auto_create_pr,
      remote_postmortem_enabled: generalDraft.remote_postmortem_enabled,
      reasoning_effort: generalDraft.reasoning_effort,
      max_parallel_tasks: Math.min(8, Math.max(1, Math.round(generalDraft.max_parallel_tasks) || 3)),
      subagent_isolation: generalDraft.subagent_isolation,
      delivery_ceiling: generalDraft.delivery_ceiling,
      delivery_ceiling_explicit: true,
      im_webhook_url: generalDraft.im_webhook_url.trim(),
      im_webhook_format: generalDraft.im_webhook_format,
      sandbox_mode: generalDraft.sandbox_mode,
      sandbox_image: generalDraft.sandbox_image.trim() || "ubuntu:24.04",
      dispatch_privileged_ops: generalDraft.dispatch_privileged_ops,
    } as Settings & { auto_create_pr: boolean });

    setGeneralSaved(true);
    setTimeout(() => setGeneralSaved(false), 1500);
  };

  // ── Render ─────────────────────────────────────────────────────────────────

  const activeTab = allTabs.find((t) => t.id === tab) ?? allTabs[0];

  return (
    <div className="relative flex h-full min-h-0 bg-[#f2f3f6] text-[color:var(--ink)] [--settings-soft:#f6f7f9] dark:bg-[var(--side)] dark:[--settings-soft:var(--sel)]">
      <button
        type="button"
        aria-label={sidebarOpen ? "收起设置侧栏" : "展开设置侧栏"}
        aria-expanded={sidebarOpen}
        aria-controls="settings-sidebar"
        onClick={event => { setSidebarOpen(!sidebarOpen); event.currentTarget.focus(); }}
        className={`absolute top-4 z-10 grid h-8 w-8 place-items-center rounded-lg text-[color:var(--muted)] hover:bg-[var(--panel)] ${elevation} ${sidebarOpen ? "left-[calc(min(32%,238px)-45px)] min-[1121px]:left-[219px]" : "left-4"}`}
      >
        <PanelLeft size={16} />
      </button>
      <aside id="settings-sidebar" hidden={!sidebarOpen} className={`${sidebarOpen ? "flex" : "hidden"} w-[min(32%,238px)] shrink-0 flex-col px-1 sm:px-3 min-[1121px]:w-[264px]`}>
        <div className="min-h-0 flex-1 overflow-y-auto pt-[63px]">
          <h1 className="px-1 pb-[21px] pt-[3px] text-display font-semibold sm:px-[13px]">设置</h1>
          <nav aria-label="设置分类" role="tablist" aria-orientation="vertical" className="space-y-6">
            {tabGroups.map(group => (
              <div key={group.name} role="group" aria-label={group.name}>
                <h2 className="mb-1.5 flex h-[18px] items-center px-1 text-caption font-normal text-[color:var(--muted)] sm:px-[13px]">{group.name}</h2>
                {group.tabs.map(t => {
                  const Icon = t.icon;
                  const selected = t.id === tab;
                  return (
                    <button
                      key={t.id}
                      type="button"
                      role="tab"
                      aria-selected={selected}
                      aria-controls={`settings-panel-${t.id}`}
                      id={`settings-tab-${t.id}`}
                      tabIndex={selected ? 0 : -1}
                      onClick={() => setTab(t.id)}
                      onKeyDown={(event) => {
                        const index = allTabs.indexOf(t);
                        const count = allTabs.length;
                        const next = { ArrowDown: (index + 1) % count, ArrowUp: (index + count - 1) % count, Home: 0, End: count - 1 }[event.key];
                        if (next === undefined) return;
                        event.preventDefault();
                        setTab(allTabs[next].id);
                        document.getElementById(`settings-tab-${allTabs[next].id}`)?.focus();
                      }}
                      title={t.description}
                      className={`my-0.5 flex min-h-[43px] w-full items-center gap-[11px] rounded-[11px] px-1 text-left text-reading hover:bg-[var(--panel)] sm:px-[11px] ${elevation} ${selected ? "bg-[var(--panel)] font-semibold shadow-[0_2px_7px_#232c490a,0_1px_2px_#232c4906]" : "font-normal"}`}
                    >
                      <span
                        className="hidden h-6 w-6 shrink-0 place-items-center rounded-[7px] sm:grid"
                        style={selected
                          ? { background: "#5850df", color: "white" }
                          : { background: `color-mix(in srgb, ${t.tone} 10%, transparent)`, color: `color-mix(in srgb, ${t.tone} 75%, var(--ink))` }}
                      >
                        <Icon aria-hidden size={16} strokeWidth={1.8} />
                      </span>
                      {t.label}
                    </button>
                  );
                })}
              </div>
            ))}
          </nav>
        </div>
        <button type="button" onClick={onBack} className={`mb-4 mt-2.5 min-h-[38px] rounded-[10px] px-1 text-left text-body hover:bg-[var(--panel)] sm:px-3 ${elevation}`}>返回工作区</button>
      </aside>
      <div className="my-2 mr-2 flex min-w-0 flex-1 flex-col overflow-hidden rounded-[19px] bg-white shadow-[0_3px_18px_#222c4305,0_1px_4px_#222c4304] dark:bg-[var(--bg)]">
        <header className="flex min-h-[49px] shrink-0 items-center justify-end px-4 sm:px-6">
          <button type="button" onClick={onBack} aria-label="完成并返回工作区" className={`rounded-[10px] bg-[var(--settings-soft)] px-4 py-1.5 text-note ${elevation}`}>完成</button>
        </header>
        <div
          id={`settings-panel-${activeTab.id}`}
          role="tabpanel"
          aria-labelledby={`settings-tab-${activeTab.id}`}
          key={activeTab.id}
          className="min-w-0 flex-1 overflow-y-auto px-3 pb-6 pt-[9px] sm:px-6 [&_select]:max-w-full [&_select]:cursor-pointer [&_select]:appearance-none [&_select]:rounded-lg [&_select]:border-transparent [&_select]:bg-[var(--panel)] [&_select]:px-3.5 [&_select]:text-center [&_select]:shadow-sm [&_select:focus-visible]:outline [&_select:focus-visible]:outline-2 [&_select:focus-visible]:outline-accent [&_select:hover]:shadow-md"
        >
          <div className="mx-auto max-w-[752px] [&>.max-w-2xl]:max-w-none">
            <h2 id="settings-page-title" className="mb-2 text-display font-semibold">{activeTab.label}</h2>
            <p className="mb-[22px] text-body text-[color:var(--muted)]">{activeTab.description}</p>

        {/* ── Product capabilities moved out of the Workspace toolbar ── */}
        {tab === "capabilities" && (
          <section className="max-w-3xl space-y-4" aria-labelledby="settings-page-title">
            <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
              {([
                { label: "我的画像", description: "查看偏好与可撤销建议", Icon: UserRound, action: onOpenProfile },
                { label: "进化审查", description: "审核会话学习结果与激活候选", Icon: GitPullRequestArrow, action: onOpenEvolution },
                { label: "资源中心", description: "管理技能与构建缓存", Icon: Puzzle, action: onOpenResources },
                { label: "AI Coding OS", description: "检查本地控制平面与同步状态", Icon: ShieldCheck, action: onOpenControlPlane },
              ] as const).map(({ label, description, Icon, action }) => (
                <button
                  key={label}
                  type="button"
                  onClick={action}
                  disabled={!action}
                  className="group flex items-center gap-3 rounded-xl border border-border bg-surface-1 p-3 text-left transition-colors hover:border-accent/40 hover:bg-surface-2 focus:outline-none focus:ring-2 focus:ring-accent/50 disabled:cursor-not-allowed disabled:opacity-50"
                >
                  <span className="flex h-9 w-9 shrink-0 items-center justify-center rounded-lg bg-surface-3 text-gray-300 group-hover:text-accent"><Icon size={16} /></span>
                  <span className="min-w-0 flex-1">
                    <span className="block text-body font-medium text-gray-100">{label}</span>
                    <span className="mt-0.5 block text-caption leading-4 text-gray-400">{description}</span>
                  </span>
                  <ArrowRight size={14} className="shrink-0 text-gray-500 group-hover:text-accent" />
                </button>
              ))}
            </div>
            <div className="rounded-lg border border-border bg-surface-1 px-3 py-2.5 text-caption leading-5 text-gray-400">
              规范随当前代码库存在；任务计划与拆解由会话内部执行，不再提供独立工作台。
            </div>
          </section>
        )}

        {/* ── Usage & budgets ── */}

        {tab === "usage" && (
          <>
            <UsageDashboardSection onOpenSession={onOpenSession} onOpenJobLog={onOpenJobLog} />
            <SubscriptionQuotaSection />
            <OpenAiBudgetUsageSection />
            <ModelUsageWindowsSection />
          </>
        )}

        {/* ── Endpoints ── */}
        {tab === "endpoints" && (
          <div>
            <h3 className={sectionTitle}>模型登录</h3>
            <ChatGptLoginCard />
            <h3 className={sectionTitle}>新会话</h3>
            <div className={card}>
              <label className={row}>
                <span className="min-w-0 flex-1">
                  <span className="block text-body font-medium">默认模型策略</span>
                  <span className="mt-0.5 block text-label text-[color:var(--muted)]">对话中可以手动选择模型。</span>
                </span>
                <select
                  aria-label="新会话默认策略"
                  value={settings.default_model_policy ?? "prefer"}
                  onChange={(event) => {
                    void save({
                      ...settings,
                      default_model_policy: event.target.value as
                        | "fixed"
                        | "prefer"
                        | "auto",
                    });
                  }}
                  className={control}
                >
                  <option value="fixed">固定</option>
                  <option value="prefer">首选</option>
                  <option value="auto">自动</option>
                </select>
              </label>
            </div>

            <div className={`flex flex-wrap items-center justify-between gap-1 ${sectionTitle}`}>
              <h3>API 端点</h3>
              <button
                type="button"
                onClick={() => setShowAddEp(true)}
                className={`flex items-center gap-1 rounded-lg text-note font-medium text-[color:var(--acc)] ${elevation}`}
              >
                <Plus size={14} /> 添加端点
              </button>
            </div>
            <div className={card}>
              {/* The ChatGPT (OAuth) endpoint is managed by ChatGptLoginCard
                  above — hide it from the editable list so its base_url / API
                  key / API-style fields aren't shown (and so a card "Save" can't
                  clobber its api_style back to "openai"). */}
              {endpointDrafts
                .filter((d) => d.key !== CHATGPT_ENDPOINT_KEY)
                .map((d) => (
                  <EndpointCard
                    key={d.key}
                    draft={d}
                    isDefault={settings.default_endpoint === d.key}
                    onSetDefault={() => handleSetDefault(d.key)}
                    onSave={handleSaveEndpoint}
                    onDelete={() => handleDeleteEndpoint(d.key)}
                  />
                ))}

              {endpointDrafts.filter((d) => d.key !== CHATGPT_ENDPOINT_KEY).length === 0 && (
                <p className="text-label text-gray-600">尚未配置自定义 API 端点。</p>
              )}

            </div>
            {showAddEp && (
              <AddEndpointModal
                existing={endpointDrafts.map((d) => d.key)}
                onAdd={handleAddEndpoint}
                onClose={() => setShowAddEp(false)}
              />
            )}
          </div>
        )}

        {/* ── Managed browser sessions ── */}
        {tab === "browser" && <BrowserSessionsTab />}

        {/* ── General ── */}
        {tab === "general" && (
          <div className="max-w-2xl space-y-4">

            <div className="rounded-lg border border-border bg-surface-1 px-3 py-2.5 text-caption text-gray-500 leading-5">
              <span className="text-gray-300 font-medium">当前模型</span> 现在按端点设置。
              在聊天顶栏的模型下拉菜单中选择——每个端点都会记住各自的选择。
              在 <span className="text-gray-300">端点</span> 标签页中管理端点。
            </div>

            <div className="space-y-1">
              <label className="text-label text-gray-500">Shell</label>
              <div className="flex gap-3">
                {SHELL_OPTIONS.map((s) => (
                  <label key={s} className="flex items-center gap-1.5 cursor-pointer">
                    <input
                      type="radio"
                      checked={generalDraft.shell === s}
                      onChange={() => setGeneralDraft({ ...generalDraft, shell: s })}
                    />
                    <span className="text-label text-gray-300">{s}</span>
                  </label>
                ))}
              </div>
            </div>

            <label className="flex items-start gap-3 rounded-lg border border-border bg-surface-1 px-3 py-2.5 cursor-pointer">
              <input
                type="checkbox"
                checked={generalDraft.auto_create_pr}
                onChange={(e) =>
                  setGeneralDraft({ ...generalDraft, auto_create_pr: e.target.checked })
                }
                className="mt-0.5"
              />
              <span>
                <span className="block text-label font-medium text-gray-200">实现完成后自动创建 PR</span>
                <span className="block text-label leading-5 text-gray-500">
                  当规格实现成功完成时自动创建一个拉取请求。
                </span>
              </span>
            </label>

            <label className="flex items-start gap-3 rounded-lg border border-border bg-surface-1 px-3 py-2.5 cursor-pointer">
              <input
                type="checkbox"
                checked={generalDraft.remote_postmortem_enabled}
                onChange={(e) =>
                  setGeneralDraft({ ...generalDraft, remote_postmortem_enabled: e.target.checked })
                }
                className="mt-0.5"
              />
              <span>
                <span className="block text-label font-medium text-gray-200">允许远程会话复盘（发送摘要到模型）</span>
                <span className="block text-label leading-5 text-gray-500">
                  仅控制这一项：会话结束后把有限、脱敏的摘要发送到当前配置的模型以生成候选，默认关闭。本地跨会话挖掘与进化审查是确定性的、不发送任何数据，会话结束后始终自动运行——与此开关无关。
                </span>
              </span>
            </label>

            <div className="space-y-1">
              <label className="text-label text-gray-500">默认思考强度</label>
              <p className="text-caption leading-5 text-gray-600">
                适用于推理模型(ChatGPT / Codex)。每个会话可在聊天顶栏的模型行中单独覆盖。
              </p>
              <select
                value={generalDraft.reasoning_effort ?? "medium"}
                onChange={(e) =>
                  setGeneralDraft({
                    ...generalDraft,
                    reasoning_effort: e.target.value as Settings["reasoning_effort"],
                  })
                }
                className="rounded border border-border bg-surface-2 px-2 py-1 text-label text-gray-300"
              >
                {([
                  ["minimal", "最低"],
                  ["low", "低"],
                  ["medium", "中"],
                  ["high", "高"],
                  ["xhigh", "超高"],
                  ["max", "最大"],
                ] as const).map(([v, label]) => (
                  <option key={v} value={v}>
                    {label}
                  </option>
                ))}
              </select>
            </div>

            <div className="space-y-1">
              <label className="text-label text-gray-500">并行任务上限</label>
              <p className="text-caption leading-5 text-gray-600">
                任务分解后同时运行的子代理数量(1–8)。
              </p>
              <input
                type="number"
                min={1}
                max={8}
                value={generalDraft.max_parallel_tasks}
                onChange={(e) =>
                  setGeneralDraft({
                    ...generalDraft,
                    max_parallel_tasks: Number(e.target.value),
                  })
                }
                className="w-20 rounded border border-border bg-surface-2 px-2 py-1 text-label text-gray-300"
              />
            </div>

            <div className="space-y-1">
              <label className="text-label text-gray-500">子代理磁盘隔离</label>
              <p className="text-caption leading-5 text-gray-600">
                worktree 模式下每个并行任务在独立的 git worktree
                中工作,验证通过后才把改动合并回项目目录;冲突时项目目录保持原样,任务改动保留在分支上。非
                git 项目自动回退到共享目录。
              </p>
              <select
                value={generalDraft.subagent_isolation}
                onChange={(e) =>
                  setGeneralDraft({
                    ...generalDraft,
                    subagent_isolation: e.target
                      .value as NonNullable<Settings["subagent_isolation"]>,
                  })
                }
                className="rounded border border-border bg-surface-2 px-2 py-1 text-label text-gray-300"
              >
                <option value="shared">共享目录(默认)</option>
                <option value="worktree">Git worktree 隔离</option>
              </select>
            </div>

            <div className="space-y-1">
              <label className="text-label text-gray-500">自动交付上限</label>
              <p className="text-caption leading-5 text-gray-600">
                选择代码通过检查后，AI 自动做到哪一步。默认会合并并创建正式版本；也可以只创建合并请求，或等检查通过后由你接手。创建正式版本不等于已经上线。
              </p>
              <select
                value={generalDraft.delivery_ceiling}
                onChange={(e) =>
                  setGeneralDraft({
                    ...generalDraft,
                    delivery_ceiling: e.target
                      .value as NonNullable<Settings["delivery_ceiling"]>,
                  })
                }
                className="rounded border border-border bg-surface-2 px-2 py-1 text-label text-gray-300"
              >
                <option value="off">关闭(不自动交付)</option>
                <option value="pr_only">提交 + 推送 + 开 PR</option>
                <option value="through_ci_green">…并等 CI 通过</option>
                <option value="through_merge">…并合并</option>
                <option value="through_release">…并创建正式发布(默认)</option>
              </select>
            </div>

            <section className="space-y-3 rounded-xl border border-border bg-surface-1 p-3" aria-labelledby="settings-im-title">
              <div className="flex items-start justify-between gap-3">
                <div className="min-w-0">
                  <h3 id="settings-im-title" className="text-body font-semibold text-gray-100">手机通知</h3>
                  <p className="mt-1 text-caption leading-5 text-gray-500">
                    任务完成、失败或等待你批准时，推送到企业微信或飞书。
                  </p>
                </div>
                <span className={`shrink-0 rounded-full px-2 py-0.5 text-caption ${
                  generalDraft.im_webhook_url.trim()
                    ? "bg-green-500/10 text-green-700 dark:text-green-300"
                    : "bg-surface-3 text-gray-500"
                }`}>
                  {generalDraft.im_webhook_url.trim() ? "已配置旧 Webhook" : "未绑定"}
                </span>
              </div>

              <div className="rounded-lg border border-border/70 bg-surface-2 px-3 py-2 text-caption leading-5 text-gray-500">
                新的主路径不是让你手填 URL，而是选择 IM、完成授权/连接、自动发送诊断消息，成功后才保存绑定。
              </div>

              <div className="flex flex-wrap gap-2">
                <button
                  type="button"
                  onClick={() => setShowImBindingDialog(true)}
                  className="rounded bg-accent px-3 py-1.5 text-label font-medium text-white hover:bg-accent-hover"
                >
                  一键绑定 IM
                </button>
                <button
                  type="button"
                  onClick={() => setShowManualImWebhook((value) => !value)}
                  className="rounded border border-border bg-surface-2 px-3 py-1.5 text-label text-gray-300 hover:bg-surface-3"
                >
                  高级：手动 Webhook
                </button>
              </div>

              {showManualImWebhook && (
                <div className="space-y-2 rounded-lg border border-border/70 bg-surface-0 p-3">
                  <p className="text-caption leading-5 text-gray-500">
                    仅在无法一键绑定时使用。保存前请确认机器人已经在目标群内。
                  </p>
                  <div className="flex items-center gap-2">
                    <select
                      value={generalDraft.im_webhook_format}
                      onChange={(e) =>
                        setGeneralDraft({
                          ...generalDraft,
                          im_webhook_format: e.target.value as NonNullable<Settings["im_webhook_format"]>,
                        })
                      }
                      className="rounded border border-border bg-surface-2 px-2 py-1 text-label text-gray-300"
                    >
                      <option value="wecom">企业微信</option>
                      <option value="feishu">飞书</option>
                      <option value="generic">通用 JSON</option>
                    </select>
                    <input
                      value={generalDraft.im_webhook_url}
                      onChange={(e) =>
                        setGeneralDraft({ ...generalDraft, im_webhook_url: e.target.value })
                      }
                      placeholder="https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=…"
                      className="min-w-0 flex-1 rounded border border-border bg-surface-2 px-2 py-1 text-label text-gray-300"
                      aria-label="IM Webhook 地址"
                    />
                  </div>
                </div>
              )}

              {showImBindingDialog && (
                <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4">
                  <div
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="im-binding-dialog-title"
                    className="w-full max-w-md rounded-xl border border-border bg-surface-1 p-4 shadow-xl"
                  >
                    <div className="flex items-start justify-between gap-3">
                      <div>
                        <h3 id="im-binding-dialog-title" className="text-body font-semibold text-gray-100">
                          绑定 IM 通知
                        </h3>
                        <p className="mt-1 text-label leading-5 text-gray-500">
                          CodeFactory 会先发送一条诊断消息，成功后才保存绑定。
                        </p>
                      </div>
                      <button
                        type="button"
                        onClick={() => setShowImBindingDialog(false)}
                        className="rounded px-2 py-1 text-label text-gray-500 hover:bg-surface-3 hover:text-gray-200"
                      >
                        关闭
                      </button>
                    </div>

                    <div className="mt-4 grid grid-cols-1 gap-2 sm:grid-cols-2">
                      {[
                        { id: "wecom", name: "企业微信", description: "推荐用于公司群机器人" },
                        { id: "feishu", name: "飞书", description: "推荐用于飞书项目群" },
                      ].map((provider) => (
                        <button
                          key={provider.id}
                          type="button"
                          aria-label={provider.name}
                          onClick={() => {
                            const providerId = provider.id as "wecom" | "feishu";
                            setSelectedImProvider(providerId);
                            setGeneralDraft({
                              ...generalDraft,
                              im_webhook_format: providerId as NonNullable<Settings["im_webhook_format"]>,
                            });
                          }}
                          className={`rounded-lg border p-3 text-left hover:border-accent/50 hover:bg-surface-3 ${
                            selectedImProvider === provider.id
                              ? "border-accent/60 bg-accent/10"
                              : "border-border bg-surface-2"
                          }`}
                        >
                          <span className="block text-body font-medium text-gray-100">{provider.name}</span>
                          <span className="mt-1 block text-caption leading-5 text-gray-500">
                            {provider.description}
                          </span>
                        </button>
                      ))}
                    </div>

                    {selectedImProvider && (
                      <div className="mt-3 space-y-2 rounded-lg border border-border/70 bg-surface-2 px-3 py-2">
                        <h4 className="text-label font-semibold text-gray-200">
                          {selectedImProvider === "wecom" ? "企业微信绑定步骤" : "飞书绑定步骤"}
                        </h4>
                        <ol className="space-y-1 text-caption leading-5 text-gray-500">
                          <li>
                            {selectedImProvider === "wecom"
                              ? "1. 在企业微信群里添加群机器人。"
                              : "1. 在飞书群里添加自定义机器人。"}
                          </li>
                          <li>2. 复制机器人 Webhook，粘贴到下方。</li>
                          <li>3. CodeFactory 会发送诊断消息，成功后才保存。</li>
                        </ol>
                        <input
                          value={generalDraft.im_webhook_url}
                          onChange={(event) =>
                            setGeneralDraft({ ...generalDraft, im_webhook_url: event.target.value })
                          }
                          placeholder={
                            selectedImProvider === "wecom"
                              ? "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=…"
                              : "https://open.feishu.cn/open-apis/bot/v2/hook/…"
                          }
                          className="w-full rounded border border-border bg-surface-0 px-2 py-1 text-label text-gray-300"
                          aria-label={
                            selectedImProvider === "wecom" ? "企业微信 Webhook 地址" : "飞书 Webhook 地址"
                          }
                        />
                      </div>
                    )}

                    <div className="mt-3 rounded-lg border border-border/70 bg-surface-2 px-3 py-2 text-caption leading-5 text-gray-500">
                      下一步会打开对应 IM 的授权/机器人连接流程；如果当前环境不可用，再回退到高级 Webhook。
                    </div>
                  </div>
                </div>
              )}
            </section>

            <div className="space-y-1">
              <label className="text-label text-gray-500">命令沙箱</label>
              <p className="text-caption leading-5 text-gray-600">
                开启后,AI 执行的每条 shell 命令都在一次性 Docker
                容器中运行,只挂载当前项目目录——本机其它文件对命令不可见。需要本机已安装并启动
                Docker;项目目录需位于 Docker 文件共享范围内(默认包含用户目录)。
              </p>
              <div className="flex items-center gap-2">
                <select
                  value={generalDraft.sandbox_mode}
                  onChange={(e) =>
                    setGeneralDraft({
                      ...generalDraft,
                      sandbox_mode: e.target.value as NonNullable<Settings["sandbox_mode"]>,
                    })
                  }
                  className="rounded border border-border bg-surface-2 px-2 py-1 text-label text-gray-300"
                >
                  <option value="off">关闭(本机执行,默认)</option>
                  <option value="docker">Docker 容器隔离</option>
                </select>
                {generalDraft.sandbox_mode === "docker" && (
                  <input
                    value={generalDraft.sandbox_image}
                    onChange={(e) =>
                      setGeneralDraft({ ...generalDraft, sandbox_image: e.target.value })
                    }
                    placeholder="ubuntu:24.04"
                    className="w-44 rounded border border-border bg-surface-2 px-2 py-1 text-label text-gray-300"
                    aria-label="沙箱镜像"
                  />
                )}
              </div>
            </div>

            {/Mac|Linux/.test(navigator.platform) && (
              <section className="space-y-1">
                <label className="flex items-center gap-2 text-label text-gray-300">
                  <input
                    type="checkbox"
                    checked={generalDraft.dispatch_privileged_ops}
                    onChange={(event) => setGeneralDraft({ ...generalDraft, dispatch_privileged_ops: event.target.checked })}
                  />
                  允许本地派单执行特权操作
                </label>
                <p className="text-caption leading-5 text-gray-600">
                  默认关闭。开启后，持有本地派单令牌的程序可处理审批、停止任务、更改设置、授予交付权限或创建信任会话；仍需遵守原有权限规则。
                </p>
              </section>
            )}

            {/* R9 `trusted_command_sandbox` 是内部回退开关，不是产品选项：
                可信模式下的系统沙箱始终生效，会话内不再暴露"关闭沙箱"的入口。
                设置项本身仍保留在 settings.json，供内部回退与排障使用。 */}

            <div className="flex justify-end">
              <button
                onClick={handleSaveGeneral}
                className="flex items-center gap-1 px-4 py-1.5 rounded bg-accent hover:bg-accent-hover text-label text-white transition-colors"
              >
                {generalSaved ? <><Check size={14} /> 已保存</> : "保存"}
              </button>
            </div>

            <DataSection />
          </div>
        )}

        {/* ── Appearance ── */}
        {tab === "appearance" && <AppearanceTab />}

        {/* ── Hooks ── */}
        {tab === "hooks" && <HooksTab />}

        {/* ── Remotes ── */}
        {tab === "remotes" && <RemotesTab />}

        {/* ── About ── */}
        {tab === "about" && <AboutTab />}
          </div>

        </div>
      </div>
    </div>
  );
}

// ── BrowserSessionsTab ───────────────────────────────────────────────────────

function BrowserSessionsTab() {
  const [sessions, setSessions] = useState<BrowserSession[]>([]);
  const [loading, setLoading] = useState(true);
  const [closing, setClosing] = useState<string | null>(null);
  const [error, setError] = useState("");

  const load = async () => {
    setLoading(true);
    setError("");
    try {
      setSessions(await listBrowserSessions());
    } catch (loadError) {
      setError(String(loadError));
    } finally {
      setLoading(false);
    }
  };

  useEffect(() => {
    void load();
  }, []);

  const close = async (sessionId: string) => {
    setClosing(sessionId);
    setError("");
    try {
      await closeBrowserSession(sessionId);
      await load();
    } catch (closeError) {
      setError(String(closeError));
    } finally {
      setClosing(null);
    }
  };

  return (
    <section aria-label="受管浏览器会话">
      <div className={`flex items-center justify-between gap-2 ${sectionTitle}`}>
        <h3>受管浏览器</h3>
        <button
          type="button"
          onClick={() => void load()}
          disabled={loading || closing !== null}
          className={`flex items-center gap-1 rounded-lg px-2 py-1 text-label font-normal text-[color:var(--muted)] disabled:opacity-50 ${elevation}`}
        >
          <RefreshCw aria-hidden="true" size={14} className={loading ? "animate-spin" : ""} />
          刷新
        </button>
      </div>

      {sessions.length > 0 && (
        <p className="mb-3 text-label leading-5 text-[color:var(--muted)]">
          这里显示 CodeFactory 创建的自动化浏览器和已连接的用户 Chrome。结束受管会话会关闭自动化浏览器；断开连接只会停止控制，不会关闭你的普通 Chrome 窗口。
        </p>
      )}

      {error && (
        <div role="alert" className="rounded-lg border border-red-500/30 bg-red-500/10 px-3 py-2 text-label text-red-700 dark:text-red-300">
          {error}
        </div>
      )}

      {!loading && !error && sessions.length === 0 && (
        <div className={card} role="status">
          <div className="grid justify-items-center gap-[5px] px-3 py-8 text-center text-note text-[color:var(--muted)]">
            <PanelTop aria-hidden="true" className="mb-2.5 mt-1" size={24} strokeWidth={1.35} />
            <strong className="text-body text-[color:var(--ink)]">暂无运行中的会话</strong>
            <span>启动浏览器任务后，可在这里查看和结束会话。</span>
          </div>
        </div>
      )}

      <div className="space-y-2">
        {sessions.map((session) => (
          <div
            key={session.session_id}
            className="flex items-center gap-3 rounded-xl border border-border bg-surface-1 p-3"
          >
            <span
              aria-label={session.expired ? "租约已过期" : "会话活动中"}
              className={`h-2.5 w-2.5 shrink-0 rounded-full ${
                session.expired ? "bg-amber-400" : "bg-emerald-400"
              }`}
            />
            <div className="min-w-0 flex-1">
              <div className="truncate text-label font-medium text-gray-200">
                {session.task_id ? `任务 ${session.task_id}` : `会话 ${session.owner_session_id ?? "未知"}`}
              </div>
              <div className="mt-1 text-caption text-gray-500">
                {session.kind === "attached_chrome" ? "用户 Chrome（复用现有登录）" : "CodeFactory 受管浏览器"}
              </div>
              <div className="mt-1 truncate font-mono text-caption text-gray-500">
                {session.session_id}
              </div>
              <div className="mt-1 text-caption text-gray-500">
                最后活动：{new Date(session.updated_at_unix_secs * 1000).toLocaleString()}
              </div>
            </div>
            <button
              type="button"
              aria-label={`结束浏览器会话 ${session.session_id}`}
              onClick={() => void close(session.session_id)}
              disabled={closing === session.session_id}
              className="rounded border border-red-500/30 px-2.5 py-1.5 text-label text-red-700 hover:bg-red-500/10 disabled:opacity-50 dark:text-red-300"
            >
              {closing === session.session_id
                ? "正在结束…"
                : session.kind === "attached_chrome"
                  ? "断开连接"
                  : "结束会话"}
            </button>
          </div>
        ))}
      </div>
      <div className="mt-6 space-y-4">
        <BrowserBridgePanel />
        <ChromiumFallbackPanel />
      </div>
    </section>
  );
}

// ── HooksTab ──────────────────────────────────────────────────────────────────

const HOOK_EVENTS = [
  "pre_tool", "post_tool", "pre_task", "post_task",
  "session_start", "session_end", "verification_failed",
];

const HOOK_ACTIONS: { value: HookActionType; label: string; placeholder: string }[] = [
  { value: "log_to_file",     label: "记录到文件",               placeholder: "C:\\logs\\codefactory.jsonl" },
  { value: "run_command",     label: "运行命令",                 placeholder: "echo hook fired" },
  { value: "emit_event",      label: "发送 Tauri 事件",          placeholder: "my-hook-event" },
  { value: "auto_git_commit", label: "自动 git 提交(post_task)", placeholder: "chore: {task_title}" },
];

function HooksTab() {
  const [hooks, setHooks] = useState<HookConfig[]>([]);
  const [addOpen, setAddOpen] = useState(false);
  const [testResult, setTestResult] = useState<{ id: string; result: string } | null>(null);

  const load = async () => {
    try { setHooks(await invoke<HookConfig[]>("list_hooks")); } catch {}
  };

  useEffect(() => { load(); }, []);

  const handleToggle = async (h: HookConfig) => {
    await invoke("update_hook", { id: h.id, config: { ...h, enabled: !h.enabled } });
    await load();
  };

  const handleDelete = async (id: string) => {
    await invoke("delete_hook", { id });
    await load();
  };

  const handleTest = async (id: string) => {
    try {
      const result = await invoke<string>("test_hook", { id });
      setTestResult({ id, result });
    } catch (e) {
      setTestResult({ id, result: String(e) });
    }
  };

  return (
    <div className="max-w-2xl space-y-3">
      <div className="flex items-center justify-between">
        <h2 className="text-label font-semibold text-gray-400">钩子</h2>
        <button
          onClick={() => setAddOpen(true)}
          aria-label="打开添加钩子表单"
          className="flex items-center gap-1 px-2 py-1 rounded text-label text-gray-500 hover:text-gray-300 hover:bg-surface-3 border border-border transition-colors"
        >
          <Plus size={14} /> 添加钩子
        </button>
      </div>

      {hooks.length === 0 && <p className="text-label text-gray-600">尚未配置钩子。</p>}

      {hooks.map((hook) => (
        <div key={hook.id} className="rounded-lg border border-border bg-surface-1 px-3 py-2 space-y-1.5">
          <div className="flex items-center gap-2">
            <span className="flex-1 text-label font-medium text-gray-200 truncate">{hook.name}</span>
            <span className="text-caption bg-surface-3 text-gray-500 px-1.5 py-0.5 rounded">{hook.event}</span>
            <button
              onClick={() => handleToggle(hook)}
              aria-label={`${hook.enabled ? "禁用" : "启用"}钩子 ${hook.name}`}
              className={`text-caption px-1.5 py-0.5 rounded transition-colors ${
                hook.enabled ? "bg-accent/20 text-accent" : "bg-surface-3 text-gray-600"
              }`}
            >
              {hook.enabled ? "开" : "关"}
            </button>
            <button
              onClick={() => handleTest(hook.id)}
              aria-label={`测试钩子 ${hook.name}`}
              className="text-caption text-gray-600 hover:text-gray-300 px-1.5 py-0.5 rounded hover:bg-surface-3 transition-colors"
            >
              测试
            </button>
            <button
              onClick={() => handleDelete(hook.id)}
              aria-label={`删除钩子 ${hook.name}`}
              className="text-caption text-red-700 hover:text-red-400 px-1.5 py-0.5 rounded transition-colors"
            >
              <Trash2 size={14} />
            </button>
          </div>
          <div className="text-caption text-gray-600 font-mono truncate">
            {hook.action.type}: {hook.action.path ?? hook.action.command ?? hook.action.event_name ?? hook.action.message_template ?? ""}
          </div>
          {testResult?.id === hook.id && (
            <pre className="text-caption text-gray-400 bg-surface-3 rounded p-1.5 whitespace-pre-wrap max-h-20 overflow-y-auto">
              {testResult.result}
            </pre>
          )}
        </div>
      ))}

      {addOpen && <AddHookForm onAdded={() => { load(); setAddOpen(false); }} onCancel={() => setAddOpen(false)} />}
    </div>
  );
}

function AddHookForm({ onAdded, onCancel }: { onAdded: () => void; onCancel: () => void }) {
  const [name, setName]             = useState("");
  const [event, setEvent]           = useState("post_tool");
  const [actionType, setActionType] = useState<HookActionType>("log_to_file");
  const [actionParam, setActionParam] = useState("");
  const [filter, setFilter]         = useState("");
  const [saving, setSaving]         = useState(false);
  const [err, setErr]               = useState<string | null>(null);

  const currentAction = HOOK_ACTIONS.find((a) => a.value === actionType);

  const buildAction = () => {
    switch (actionType) {
      case "log_to_file":     return { type: "log_to_file" as const,     path: actionParam };
      case "run_command":     return { type: "run_command" as const,     command: actionParam, cwd: null };
      case "emit_event":      return { type: "emit_event" as const,      event_name: actionParam };
      case "auto_git_commit": return { type: "auto_git_commit" as const, message_template: actionParam };
    }
  };

  const handleSave = async () => {
    if (!name.trim() || !actionParam.trim()) { setErr("请填写名称和动作参数。"); return; }
    setSaving(true); setErr(null);
    try {
      await invoke("add_hook", {
        config: {
          id: `hook-${Date.now()}`,
          name: name.trim(), event,
          action: buildAction(),
          enabled: true,
          filter: filter.trim() || null,
        },
      });
      onAdded();
    } catch (e) {
      setErr(String(e));
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="rounded-lg border border-accent/30 bg-surface-1 p-3 space-y-2.5">
      <p className="text-label font-medium text-gray-300">新建钩子</p>
      <div className="grid grid-cols-2 gap-2">
        <div>
          <label className="block text-caption text-gray-500 mb-0.5">名称</label>
          <input aria-label="名称" value={name} onChange={(e) => setName(e.target.value)} placeholder="我的钩子"
            className="w-full bg-surface-3 border border-border rounded px-2 py-1 text-label text-gray-200 placeholder-gray-600 outline-none focus:border-accent/40" />
        </div>
        <div>
          <label className="block text-caption text-gray-500 mb-0.5">事件</label>
          <select aria-label="事件" value={event} onChange={(e) => setEvent(e.target.value)}
            className="w-full bg-surface-3 border border-border rounded px-2 py-1 text-label text-gray-200 outline-none">
            {HOOK_EVENTS.map((ev) => <option key={ev} value={ev}>{ev}</option>)}
          </select>
        </div>
        <div>
          <label className="block text-caption text-gray-500 mb-0.5">动作类型</label>
          <select aria-label="动作类型" value={actionType} onChange={(e) => setActionType(e.target.value as HookActionType)}
            className="w-full bg-surface-3 border border-border rounded px-2 py-1 text-label text-gray-200 outline-none">
            {HOOK_ACTIONS.map((a) => <option key={a.value} value={a.value}>{a.label}</option>)}
          </select>
        </div>
        <div>
          <label className="block text-caption text-gray-500 mb-0.5">过滤器(可选)</label>
          <input aria-label="过滤器(可选)" value={filter} onChange={(e) => setFilter(e.target.value)} placeholder="例如 bash"
            className="w-full bg-surface-3 border border-border rounded px-2 py-1 text-label text-gray-200 placeholder-gray-600 outline-none focus:border-accent/40" />
        </div>
        <div className="col-span-2">
          <label className="block text-caption text-gray-500 mb-0.5">{currentAction?.label ?? "参数"}</label>
          <input aria-label={currentAction?.label ?? "参数"} value={actionParam} onChange={(e) => setActionParam(e.target.value)}
            placeholder={currentAction?.placeholder ?? ""}
            className="w-full bg-surface-3 border border-border rounded px-2 py-1 text-label text-gray-200 placeholder-gray-600 outline-none focus:border-accent/40" />
        </div>
      </div>
      {err && <p className="text-label text-red-400">{err}</p>}
      <div className="flex justify-end gap-2">
        <button onClick={onCancel} className="px-2 py-1 rounded text-label text-gray-500 hover:text-gray-300">取消</button>
        <button onClick={handleSave} disabled={saving}
          className="px-2 py-1 rounded bg-accent hover:bg-accent-hover text-label text-white disabled:opacity-50 transition-colors">
          {saving ? "添加中…" : "添加钩子"}
        </button>
      </div>
    </div>
  );
}

// ── RemotesTab ────────────────────────────────────────────────────────────────

function RemotesTab() {
  const { remotes, loadRemotes, addRemote, deleteRemote, testRemote } = useGitRemoteStore();
  const [addOpen, setAddOpen]       = useState(false);
  const [testResults, setTestResults] = useState<Record<string, string>>({});
  const [testing, setTesting]       = useState<string | null>(null);
  const [githubCli, setGithubCli] = useState<GithubCliCredentialStatus | null>(null);

  useEffect(() => {
    loadRemotes();
    invoke<GithubCliCredentialStatus>("github_cli_credential_status")
      .then(setGithubCli)
      .catch(() => setGithubCli({ installed: false, authenticated: false }));
  }, [loadRemotes]);

  const handleTest = async (id: string) => {
    setTesting(id);
    try {
      const username = await testRemote(id);
      setTestResults((r) => ({ ...r, [id]: `✓ @${username}` }));
    } catch (e) {
      setTestResults((r) => ({ ...r, [id]: `✗ ${String(e)}` }));
    } finally {
      setTesting(null);
    }
  };

  return (
    <div className="max-w-2xl space-y-3">
      <div className="flex items-center justify-between">
        <h2 className="text-label font-semibold text-gray-400">
          Git 远程仓库(GitHub / GitLab)
        </h2>
        <button
          onClick={() => setAddOpen(true)}
          aria-label="打开添加远程仓库表单"
          className="flex items-center gap-1 px-2 py-1 rounded text-label text-gray-500 hover:text-gray-300 hover:bg-surface-3 border border-border transition-colors"
        >
          <Plus size={14} /> 添加远程仓库
        </button>
      </div>

      <div className="rounded-lg border border-border bg-surface-1 px-3 py-2 text-label">
        {githubCli?.authenticated ? (
          <p className="text-green-400">✓ 已登录 GitHub CLI；PR 交付会自动复用该凭据，无需重复配置 Token。</p>
        ) : githubCli?.installed ? (
          <p className="text-amber-400">GitHub CLI 尚未登录；运行 gh auth login，或添加远程仓库令牌。</p>
        ) : (
          <p className="text-gray-500">可添加远程仓库令牌；安装并登录 GitHub CLI 后也会被自动识别。</p>
        )}
      </div>

      {remotes.length === 0 && githubCli && !githubCli.authenticated && (
        <p className="text-label text-gray-600">尚无可用的远程仓库凭据。</p>
      )}

      {remotes.map((remote: GitRemoteConfig) => (
        <div key={remote.id} className="rounded-lg border border-border bg-surface-1 px-3 py-2 space-y-1.5">
          <div className="flex items-center gap-2">
            <span className={`text-caption px-1.5 py-0.5 rounded font-medium ${
              remote.provider === "github" ? "bg-gray-700 text-gray-200" : "bg-orange-900 text-orange-200"
            }`}>
              {remote.provider}
            </span>
            <span className="flex-1 text-label font-medium text-gray-200 truncate">{remote.name}</span>
            {remote.default_repo && (
              <span className="text-caption text-gray-600 font-mono truncate max-w-[120px]">
                {remote.default_repo}
              </span>
            )}
            <button
              onClick={() => handleTest(remote.id)}
              disabled={testing === remote.id}
              aria-label={`测试远程仓库 ${remote.name}`}
              className="text-caption text-gray-600 hover:text-gray-300 px-1.5 py-0.5 rounded hover:bg-surface-3 transition-colors disabled:opacity-50"
            >
              {testing === remote.id ? "…" : "测试"}
            </button>
            <button
              onClick={() => deleteRemote(remote.id)}
              aria-label={`删除远程仓库 ${remote.name}`}
              className="text-caption text-red-700 hover:text-red-400 px-1.5 py-0.5 rounded transition-colors"
            >
              <Trash2 size={14} />
            </button>
          </div>
          {testResults[remote.id] && (
            <div className={`text-caption px-1 ${testResults[remote.id].startsWith("✓") ? "text-green-400" : "text-red-400"}`}>
              {testResults[remote.id]}
            </div>
          )}
        </div>
      ))}

      {addOpen && (
        <AddRemoteForm
          onAdded={() => { loadRemotes(); setAddOpen(false); }}
          onCancel={() => setAddOpen(false)}
          addRemote={addRemote}
        />
      )}
    </div>
  );
}

function AddRemoteForm({
  onAdded, onCancel, addRemote,
}: {
  onAdded: () => void;
  onCancel: () => void;
  addRemote: (config: AddGitRemoteRequest) => Promise<void>;
}) {
  const [name, setName]             = useState("");
  const [provider, setProvider]     = useState<GitProvider>("github");
  const [baseUrl, setBaseUrl]       = useState("https://api.github.com");
  const [token, setToken]           = useState("");
  const [showToken, setShowToken]   = useState(false);
  const [defaultRepo, setDefaultRepo] = useState("");
  const [saving, setSaving]         = useState(false);
  const [err, setErr]               = useState<string | null>(null);

  const handleProviderChange = (p: GitProvider) => {
    setProvider(p);
    setBaseUrl(p === "github" ? "https://api.github.com" : "https://gitlab.com/api/v4");
  };

  const handleSave = async () => {
    if (!name.trim() || !token.trim()) {
      setErr(provider === "github"
        ? "请填写名称和令牌；若已登录 GitHub CLI，则无需新增此配置。"
        : "请填写名称和令牌。");
      return;
    }
    setSaving(true); setErr(null);
    try {
      await addRemote({
        name: name.trim(), provider,
        base_url: baseUrl.trim(), token: token.trim(),
        default_repo: defaultRepo.trim() || null,
      });
      onAdded();
    } catch (e) {
      setErr(String(e));
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="rounded-lg border border-accent/30 bg-surface-1 p-3 space-y-2.5">
      <p className="text-label font-medium text-gray-300">新建远程仓库</p>
      <div className="grid grid-cols-2 gap-2">
        <div>
          <label className="block text-caption text-gray-500 mb-0.5">名称</label>
          <input aria-label="名称" value={name} onChange={(e) => setName(e.target.value)} placeholder="我的 GitHub"
            className="w-full bg-surface-3 border border-border rounded px-2 py-1 text-label text-gray-200 placeholder-gray-600 outline-none focus:border-accent/40" />
        </div>
        <div>
          <label className="block text-caption text-gray-500 mb-0.5">提供商</label>
          <select aria-label="提供商" value={provider} onChange={(e) => handleProviderChange(e.target.value as GitProvider)}
            className="w-full bg-surface-3 border border-border rounded px-2 py-1 text-label text-gray-200 outline-none">
            <option value="github">GitHub</option>
            <option value="gitlab">GitLab</option>
          </select>
        </div>
        <div className="col-span-2">
          <label className="block text-caption text-gray-500 mb-0.5">基础 URL</label>
          <input aria-label="基础 URL" value={baseUrl} onChange={(e) => setBaseUrl(e.target.value)}
            className="w-full bg-surface-3 border border-border rounded px-2 py-1 text-label text-gray-200 outline-none focus:border-accent/40" />
        </div>
        <div className="col-span-2">
          <label className="block text-caption text-gray-500 mb-0.5">个人访问令牌</label>
          <div className="flex gap-1">
            <input aria-label="个人访问令牌" type={showToken ? "text" : "password"} value={token} onChange={(e) => setToken(e.target.value)}
              placeholder="ghp_…"
              className="flex-1 bg-surface-3 border border-border rounded px-2 py-1 text-label text-gray-200 placeholder-gray-600 outline-none focus:border-accent/40" />
            <button onClick={() => setShowToken((v) => !v)}
              className="p-1 rounded border border-border text-gray-500 hover:text-gray-300">
              {showToken ? <EyeOff size={14} /> : <Eye size={14} />}
            </button>
          </div>
        </div>
        <div className="col-span-2">
          <label className="block text-caption text-gray-500 mb-0.5">默认仓库(可选)</label>
          <input aria-label="默认仓库(可选)" value={defaultRepo} onChange={(e) => setDefaultRepo(e.target.value)} placeholder="owner/repo"
            className="w-full bg-surface-3 border border-border rounded px-2 py-1 text-label text-gray-200 placeholder-gray-600 outline-none focus:border-accent/40" />
        </div>
      </div>
      {err && <p className="text-label text-red-400">{err}</p>}
      <div className="flex justify-end gap-2">
        <button onClick={onCancel} className="px-2 py-1 rounded text-label text-gray-500 hover:text-gray-300">取消</button>
        <button onClick={handleSave} disabled={saving}
          className="px-2 py-1 rounded bg-accent hover:bg-accent-hover text-label text-white disabled:opacity-50 transition-colors">
          {saving ? "添加中…" : "添加远程仓库"}
        </button>
      </div>
    </div>
  );
}

// ── AppearanceTab — theme / font / font-size ─────────────────────────────────



import {
  FONT_FAMILIES,
  FONT_FAMILY_LABELS,
  MONO_FONT_FAMILIES,
  MONO_FONT_FAMILY_LABELS,
  FONT_SIZE_MIN,
  FONT_SIZE_MAX,
} from "../../stores/settings";
import type { Theme } from "../../lib/tauri";

function AppearanceTab() {
  const { settings, setTheme, setFontFamily, setMonoFontFamily, setFontSize } = useSettingsStore();
  if (!settings) return null;

  const themeOptions: { value: Theme; label: string }[] = [
    { value: "light", label: "浅色" },
    { value: "dark", label: "深色" },
    { value: "system", label: "跟随系统" },
  ];

  return (
    <div className="max-w-2xl [&>div:not([role])]:grid [&>div:not([role])]:grid-cols-1 sm:[&>div:not([role])]:grid-cols-[35%_minmax(0,1fr)] [&>div:not([role])]:gap-3 [&>div:not([role])]:border-b [&>div:not([role])]:border-border [&>div:not([role])]:py-4 [&_h2]:mb-0 [&_h2>.ml-2]:ml-0 [&_h2>.ml-2]:block [&_.shrink-0]:max-w-full [&_.shrink-0]:break-words">
      <div role="group" aria-label="主题" className="grid grid-cols-3 gap-2 pb-3 sm:gap-3.5">
        {themeOptions.map(({ value, label }) => (
          <button key={value} type="button" aria-pressed={settings.theme === value}
            onClick={() => setTheme(value)} className="min-w-0 text-label aria-pressed:text-accent">
            <span aria-hidden className={`relative mb-2 block h-16 overflow-hidden rounded-xl border border-border sm:h-24 ${settings.theme === value ? "outline outline-2 outline-offset-2 outline-accent" : ""}`}
              style={{ background: value === "dark" ? "linear-gradient(90deg,#121217 27%,#232326 27%)" : value === "system" ? "linear-gradient(90deg,#ededeb 27%,#fafafa 27% 50%,#232326 50%)" : "linear-gradient(90deg,#ededeb 27%,#fafafa 27%)" }}>
              <span className="absolute left-[6%] top-3 h-[5px] w-[15%] rounded bg-[#94959b69] shadow-[0_11px_#97979b38,0_22px_#97979b38]" />
              <span className="absolute left-[38%] right-[10%] top-[17%] h-2.5 rounded bg-[#aaaab344] shadow-[0_17px_#b0b1b426,0_41px_#a2a2b337,0_47px_#a2a2b337]" />
            </span>
            {label}
          </button>
        ))}
      </div>

      {/* Font families — interface and monospace are separate choices. They used
          to be one setting, which let JetBrains Mono be picked as the *UI* font;
          it has no CJK glyphs, so the interface became monospace Latin mixed
          with proportional Chinese. The previews below deliberately include
          Chinese, because that is where the two stacks actually differ. */}
      <div>
        <h2 className="text-label font-semibold text-gray-400 mb-3">界面字体</h2>
        <div className="flex flex-col gap-2">
          {Object.entries(FONT_FAMILY_LABELS).map(([key, label]) => (
            <button
              key={key}
              onClick={() => setFontFamily(key)}
              className={`flex items-center justify-between gap-3 px-3 py-2 rounded-lg border text-label transition-colors ${
                settings.font_family === key
                  ? "border-accent bg-surface-3 text-gray-200"
                  : "border-border bg-surface-2 text-gray-400 hover:border-gray-500 hover:text-gray-300"
              }`}
            >
              <span className="shrink-0">{label}</span>
              <span
                className="truncate text-gray-500"
                style={{ fontFamily: FONT_FAMILIES[key] }}
              >
                Aa Bb Cc 中文示例 123
              </span>
            </button>
          ))}
        </div>
      </div>

      {/* Monospace font */}
      <div>
        <h2 className="text-label font-semibold text-gray-400 mb-3">
          等宽字体
          <span className="ml-2 font-normal text-gray-500">用于代码、路径和终端输出</span>
        </h2>
        <div className="flex flex-col gap-2">
          {Object.entries(MONO_FONT_FAMILY_LABELS).map(([key, label]) => (
            <button
              key={key}
              onClick={() => setMonoFontFamily(key)}
              className={`flex items-center justify-between gap-3 px-3 py-2 rounded-lg border text-label transition-colors ${
                settings.mono_font_family === key
                  ? "border-accent bg-surface-3 text-gray-200"
                  : "border-border bg-surface-2 text-gray-400 hover:border-gray-500 hover:text-gray-300"
              }`}
            >
              <span className="shrink-0">{label}</span>
              <span
                className="truncate text-gray-500"
                style={{ fontFamily: MONO_FONT_FAMILIES[key] }}
              >
                const x = 0;
              </span>
            </button>
          ))}
        </div>
      </div>

      {/* Font size */}
      <div>
        <h2 className="text-label font-semibold text-gray-400 mb-3">
          字号 <span className="text-gray-300 font-mono normal-case font-normal ml-1">{settings.font_size}px</span>
        </h2>
        <div className="flex items-center gap-3">
          <span className="text-label text-gray-500 w-6 text-right">{FONT_SIZE_MIN}</span>
          <input
            aria-label="字号"
            type="range"
            min={FONT_SIZE_MIN}
            max={FONT_SIZE_MAX}
            step={1}
            value={settings.font_size}
            onChange={(e) => setFontSize(Number(e.target.value))}
            className="min-w-0 flex-1 accent-accent"
          />
          <span className="text-label text-gray-500 w-6">{FONT_SIZE_MAX}</span>
        </div>
      </div>
      <section className="pt-4">
        <h2 className="text-body font-medium">示例</h2>
        <p className="mt-2 leading-relaxed" style={{ fontSize: settings.font_size }}>
          会话中断时，贝壳会保留已经完成的操作。
        </p>
      </section>

    </div>
  );
}

// ── BrowserBridgePanel — pairing the extension with the user's own browser ───
//
// Setup used to be four manual steps, one of which needed a repository checkout
// and a build command, and it had to be redone after every restart because both
// the port and the pairing token were per-process. The app now writes the
// extension out itself with the pairing already inside it, so this panel exists
// to do that in one click and then get out of the way.
//
// The one step that cannot be automated is loading an unpacked extension: Chrome
// reserves that for a human on purpose, and the alternatives (an enterprise
// force-install policy, a registry key) need administrator rights. So the panel
// aims to make it the *only* step — open the folder, open the extensions page,
// nothing to type.
export function BrowserBridgePanel() {
  const [state, setState] = useState<{
    dir: string;
    port: number;
    token: string;
    connected: boolean;
    chrome_available: boolean;
    diagnostics?: { events: Array<{ at: number; side: string; event: string; port?: number; code?: number; reason?: string }> };
  } | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [copied, setCopied] = useState<"dir" | "port" | "token" | null>(null);
  const [reconnecting, setReconnecting] = useState(false);
  const loadGeneration = useRef(0);
  const acceptedConnected = useRef(false);
  const consecutiveDisconnectedPolls = useRef(0);

  // Preparing is idempotent and writes only what changed, so it is safe to do on
  // mount: opening this panel is a good enough signal that the user wants the
  // extension ready, and it means the pairing file is refreshed for an extension
  // that is already installed.
  const load = async () => {
    const generation = ++loadGeneration.current;
    try {
      const next = await invoke<NonNullable<typeof state>>("browser_extension_prepare");
      if (generation === loadGeneration.current) {
        if (next.connected) {
          acceptedConnected.current = true;
          consecutiveDisconnectedPolls.current = 0;
          setReconnecting(false);
        } else if (acceptedConnected.current) {
          consecutiveDisconnectedPolls.current += 1;
          if (consecutiveDisconnectedPolls.current < 2) {
            setReconnecting(true);
            setError(null);
            return;
          }
          acceptedConnected.current = false;
          setReconnecting(false);
        }
        setState(next);
        setError(null);
      }
    } catch (loadError) {
      if (generation === loadGeneration.current) setError(String(loadError));
    }
  };

  useEffect(() => {
    let active = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    // Schedule the next poll only after the previous one settles. A fixed
    // interval permanently discarded every response when the command took
    // longer than five seconds, because each result was already an old
    // generation by the time it arrived.
    const poll = async () => {
      await load();
      if (active) timer = setTimeout(() => void poll(), 5000);
    };
    void poll();
    return () => {
      active = false;
      loadGeneration.current += 1;
      if (timer) clearTimeout(timer);
    };
  }, []);

  const copy = async (what: "dir" | "port" | "token", value: string) => {
    await navigator.clipboard.writeText(value);
    setCopied(what);
    setTimeout(() => setCopied(null), 1500);
  };

  const run = async (command: string, failureNote: string) => {
    setNotice(null);
    try {
      await invoke(command);
    } catch (commandError) {
      // A missing Chrome or file manager is a fact to state, not an error that
      // should replace the panel's own status.
      setNotice(`${failureNote}${commandError}`);
    }
  };

  return (
    <div className="space-y-2.5 rounded-lg border border-border bg-surface-1 p-3">
      <div className="flex items-start justify-between gap-3">
        <div>
          <p className="text-body text-gray-200">读取你自己浏览器里已打开的页面</p>
          <p className="mt-0.5 text-label leading-5 text-gray-500">
            装上 CodeFactory 扩展后,agent 就能读你已经登录的站点——不用在别的浏览器里重新登录一次。
          </p>
        </div>
        <span
          className={`shrink-0 rounded-full px-2 py-0.5 text-caption ${
            reconnecting
              ? "bg-amber-500/15 text-amber-700 dark:text-amber-400"
              : state?.connected
              ? "bg-emerald-500/15 text-emerald-700 dark:text-emerald-400"
              : "bg-surface-3 text-gray-500"
          }`}
        >
          {reconnecting ? "重连中" : state?.connected ? "已连接" : "未连接"}
        </span>
      </div>

      {error && <p className="text-label leading-5 text-rose-500">{error}</p>}

      {state && <div className="space-y-2 text-label text-gray-500">
        <div className="flex flex-wrap gap-2">
          <button type="button" className="rounded border border-border px-2 py-1 text-gray-300" onClick={() => void (async () => {
            try {
              await navigator.clipboard.writeText(JSON.stringify({ port: state.port, connected: state.connected, events: state.diagnostics?.events ?? [] }, null, 2));
              setNotice("诊断信息已复制（不含配对码）");
            } catch (copyError) { setNotice(`复制失败：${copyError}`); }
          })()}>复制诊断信息</button>
          <button type="button" className="rounded border border-border px-2 py-1 text-gray-300" onClick={() => void (async () => {
            await run("browser_bridge_reconnect", "重连失败：");
            await load();
          })()}>重新连接</button>
        </div>
        {notice && <p role="status">{notice}</p>}
        <details>
          <summary className="cursor-pointer">最近 50 条连接事件</summary>
          <ol className="mt-2 max-h-52 overflow-auto break-words font-mono text-caption">
            {(state.diagnostics?.events ?? []).slice(-50).map((event, index) => <li key={index}>
              {new Date(event.at).toLocaleTimeString()} {event.side} {event.event} {event.port ?? ""} {event.code ?? ""} {event.reason ?? ""}
            </li>)}
          </ol>
        </details>
      </div>}

      {reconnecting ? (
        <p className="text-label leading-5 text-amber-600 dark:text-amber-400">
          扩展连接短暂中断，正在自动恢复；当前会话和已选标签页会继续保留。
        </p>
      ) : state?.connected ? (
        <p className="text-label leading-5 text-gray-500">
          扩展已连接,配对信息由 CodeFactory 自动维护——重启后会自己恢复,不需要再填端口或配对码。
        </p>
      ) : (
        state && (
          <>
            <p className="text-label leading-5 text-gray-500">
              扩展已准备好(配对信息已经写进去了,不用复制任何东西)。只剩 Chrome 那一步:开启
              「开发者模式」→ 点「加载已解压的扩展程序」→ 选下面这个目录。
            </p>

            <div className="flex items-center gap-2 rounded-lg border border-border/70 bg-surface-2 p-2.5">
              <span className="min-w-0 flex-1 truncate font-mono text-caption text-gray-300">
                {state.dir}
              </span>
              <button
                type="button"
                onClick={() => void copy("dir", state.dir)}
                className="shrink-0 rounded border border-border px-2 py-0.5 text-caption text-gray-400 hover:text-gray-200"
              >
                {copied === "dir" ? "已复制" : "复制路径"}
              </button>
            </div>

            <div className="flex flex-wrap gap-2">
              <button
                type="button"
                onClick={() => void run("browser_open_extensions_page", "打不开 Chrome 扩展页：")}
                className="rounded bg-accent px-2.5 py-1 text-label text-white hover:bg-accent-hover"
              >
                打开 Chrome 扩展页
              </button>
              <button
                type="button"
                onClick={() => void run("browser_extension_reveal", "打不开文件夹：")}
                className="rounded border border-border px-2.5 py-1 text-label text-gray-300 hover:text-gray-100"
              >
                打开扩展文件夹
              </button>
            </div>

            <details className="text-label text-gray-500">
              <summary className="cursor-pointer">手动配对(一般不需要)</summary>
              <div className="mt-2 grid grid-cols-[auto_1fr_auto] items-center gap-2 rounded-lg border border-border/70 bg-surface-2 p-2.5">
                <span className="text-gray-500">端口</span>
                <span className="font-mono text-gray-200">{state.port}</span>
                <button
                  type="button"
                  onClick={() => void copy("port", String(state.port))}
                  className="rounded border border-border px-2 py-0.5 text-caption text-gray-400 hover:text-gray-200"
                >
                  {copied === "port" ? "已复制" : "复制"}
                </button>

                <span className="text-gray-500">配对码</span>
                <span className="truncate font-mono text-gray-200">{state.token}</span>
                <button
                  type="button"
                  onClick={() => void copy("token", state.token)}
                  className="rounded border border-border px-2 py-0.5 text-caption text-gray-400 hover:text-gray-200"
                >
                  {copied === "token" ? "已复制" : "复制"}
                </button>
              </div>
            </details>
          </>
        )
      )}
    </div>
  );
}

// ── ChromiumFallbackPanel — the browser CodeFactory manages itself ───────────
//
// The fallback for when the extension is not installed: it needs nothing set up
// in the user's browser, at the cost of signing in once inside it. The download
// is ~150 MB, so it is opt-in and shows progress rather than blocking.
function ChromiumFallbackPanel() {
  const [status, setStatus] = useState<{
    supported: boolean;
    installed?: boolean;
    version?: string;
    needs_repair?: boolean;
  } | null>(null);
  const [progress, setProgress] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const load = async () => {
    try {
      setStatus(await invoke("browser_chromium_status"));
    } catch (loadError) {
      setError(String(loadError));
    }
  };

  useEffect(() => {
    void load();
    const unlisten = onChromiumProgress((payload) => {
        if (payload.stage === "downloading" && payload.received_bytes) {
          const mb = Math.round(payload.received_bytes / 1_000_000);
          const total = payload.total_bytes
            ? ` / ${Math.round(payload.total_bytes / 1_000_000)} MB`
            : "";
          setProgress(`正在下载 ${mb} MB${total}`);
        } else if (payload.stage === "extracting") {
          setProgress("正在解压…");
        } else if (payload.stage === "done") {
          setProgress(null);
          void load();
        }
    });
    return () => {
      void unlisten.then((off) => off());
    };
  }, []);

  const download = async () => {
    setError(null);
    setProgress("正在准备…");
    try {
      await invoke("browser_download_chromium");
    } catch (downloadError) {
      setError(String(downloadError));
      setProgress(null);
    }
  };

  if (status && !status.supported) {
    return (
      <div className="rounded-lg border border-border bg-surface-1 p-3 text-label text-gray-500">
        这个平台没有可用的 Chromium 构建,只能使用扩展方式。
      </div>
    );
  }

  return (
    <div className="space-y-2 rounded-lg border border-border bg-surface-1 p-3">
      <div className="flex items-start justify-between gap-3">
        <div>
          <p className="text-body text-gray-200">备用:CodeFactory 自带的浏览器</p>
          <p className="mt-0.5 text-label leading-5 text-gray-500">
            没装扩展时用这个。不需要动你的浏览器,代价是要在它里面登录一次。约 150 MB,只下一次。
          </p>
        </div>
        {status?.installed ? (
          <span className="shrink-0 rounded-full bg-emerald-500/15 px-2 py-0.5 text-caption text-emerald-700 dark:text-emerald-400">
            已就绪
          </span>
        ) : null}
      </div>

      {status?.installed ? (
        <p className="text-label text-gray-600">版本 {status.version}</p>
      ) : progress ? (
        <p className="flex items-center gap-1.5 text-label text-gray-400">
          <RefreshCw size={14} className="animate-spin" />
          {progress}
        </p>
      ) : (
        <button
          type="button"
          onClick={() => void download()}
          className="rounded bg-accent px-2.5 py-1 text-label text-white hover:bg-accent-hover"
        >
          {status?.needs_repair ? "重新下载(修复)" : "下载浏览器"}
        </button>
      )}

      {error && <p className="text-label leading-5 text-rose-500">{error}</p>}
    </div>
  );
}

// ── ChatGptLoginCard — "Sign in with ChatGPT" (Codex OAuth) ──────────────────
// Stage-1/3 surface: runs the OAuth login and shows the signed-in account.
// Wiring the signed-in session into model requests (subscription Responses API)
// is handled separately by the request layer.
function ChatGptLoginCard() {
  // undefined = still checking; null = signed out; object = signed in.
  const [account, setAccount] = useState<CodexAccount | null | undefined>(undefined);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [flow, setFlow] = useState<CodexLoginFlow | null>(null);
  const [copied, setCopied] = useState(false);
  // Is ChatGPT the endpoint requests currently route to? Shown explicitly so
  // it's clear whether the subscription or one of the API endpoints is active.
  const isDefault =
    useSettingsStore((s) => s.settings?.default_endpoint) === CHATGPT_ENDPOINT_KEY;

  useEffect(() => {
    codexAccount()
      .then(async (a) => {
        setAccount(a);
        // Already signed in (e.g. from a prior session)? Make sure the ChatGPT
        // endpoint exists so the account is actually usable. Idempotent.
        if (a) await syncChatGptCatalog(true);
      })
      .catch(() => setAccount(null));
  }, []);

  useEffect(() => {
    if (!flow || (flow.status !== "waiting" && flow.status !== "exchanging")) return;
    let cancelled = false;
    const poll = async () => {
      try {
        const next = await codexLoginStatus(flow.flow_id);
        if (cancelled) return;
        setFlow(next);
        if (next.status === "succeeded" && next.account) {
          setAccount(next.account);
          await syncChatGptCatalog(true);
        } else if (next.status === "failed") {
          setError(next.error_message ?? "ChatGPT 验证失败，请重试");
        }
      } catch (pollError) {
        if (!cancelled) {
          setError(pollError instanceof Error ? pollError.message : String(pollError));
        }
      }
    };
    const timer = window.setInterval(() => void poll(), 800);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [flow?.flow_id, flow?.status]);

  const handleLogin = async () => {
    setBusy(true);
    setError(null);
    try {
      setFlow(await codexLoginStart());
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const handleOpenLogin = async () => {
    if (!flow) return;
    setError(null);
    try {
      const next = await codexLoginOpen(flow.flow_id);
      setFlow(next);
      if (next.browser_open_error) setError(next.browser_open_error);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  const handleCopyLogin = async () => {
    if (!flow) return;
    try {
      await navigator.clipboard.writeText(flow.authorization_url);
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1500);
    } catch (e) {
      setError(e instanceof Error ? e.message : "复制验证链接失败");
    }
  };

  const handleCancelLogin = async () => {
    if (!flow) return;
    setBusy(true);
    try {
      setFlow(await codexLoginCancel(flow.flow_id));
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const handleLogout = async () => {
    setBusy(true);
    setError(null);
    try {
      await codexLogout();
      setAccount(null);
      await useSettingsStore.getState().load();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const handleSetDefault = async () => {
    const { settings, save } = useSettingsStore.getState();
    if (!settings) return;
    const ep = settings.endpoints[CHATGPT_ENDPOINT_KEY];
    await save({
      ...settings,
      default_endpoint: CHATGPT_ENDPOINT_KEY,
      default_model: ep?.active_model ?? CHATGPT_DEFAULT_MODEL,
    });
  };

  const loggedIn = account != null;
  const flowActive = flow?.status === "waiting" || flow?.status === "exchanging";

  return (
    <>
      <div className={card}>
        <div className={row}>
          <div className="flex min-w-0 flex-1 basis-[205px] items-center gap-3">
            <div className={mark}>
              <MessageSquare size={16} />
            </div>
            <div className="min-w-0">
              <div className="flex flex-wrap items-center gap-2">
                <p className="text-body font-medium">ChatGPT</p>
                <span
                  className="shrink-0 rounded bg-status-warning-soft px-2 py-0.5 text-label text-status-warning"
                  title="OpenAI 未提供第三方应用使用 ChatGPT 订阅的官方通道"
                >
                  非官方通道
                </span>
              </div>
              {account === undefined ? (
                <p className="text-label text-gray-600">检查登录状态…</p>
              ) : loggedIn ? (
                <p className="truncate text-label text-gray-500">
                  已登录{account.email ? `：${account.email}` : ""}
                  {account.plan ? ` · ${account.plan}` : ""}
                </p>
              ) : (
                <p className="text-label text-gray-600">
                  用 ChatGPT Plus/Pro 订阅，免去手动填 API Key
                </p>
              )}
            </div>
          </div>

          {account === undefined ? null : loggedIn ? (
            <div className="flex flex-wrap items-center gap-2">
              {isDefault ? (
                <span
                  className="rounded bg-status-success-soft px-1.5 py-0.5 text-label text-status-success"
                  title="当前模型请求走 ChatGPT 订阅"
                >
                  默认
                </span>
              ) : (
                <button
                  onClick={handleSetDefault}
                  disabled={busy}
                  className={`${control} disabled:opacity-50`}
                  title="把模型请求切到 ChatGPT 订阅"
                >
                  设为默认
                </button>
              )}
              <button
                onClick={handleLogout}
                disabled={busy}
                className={`rounded-lg px-2 py-1.5 text-note text-[color:var(--muted)] hover:bg-[var(--panel)] disabled:opacity-50 ${elevation}`}
              >
                退出登录
              </button>
            </div>
          ) : flowActive ? null : (
            <button
              onClick={handleLogin}
              disabled={busy}
              className="flex shrink-0 items-center gap-1.5 rounded bg-accent px-2.5 py-1 text-label text-white transition-colors hover:bg-accent-hover disabled:opacity-50"
            >
              {busy ? <RefreshCw size={14} className="animate-spin" /> : <LogIn size={14} />}
              {busy ? "正在准备验证…" : flow?.status === "expired" ? "生成新的验证链接" : "登录"}
            </button>
          )}
        </div>

        {flowActive && !loggedIn && (
          <div role="status" aria-live="polite" className="space-y-2 rounded-lg border border-border/70 bg-surface-2 p-2.5">
            <div>
              <p className="text-label font-medium text-gray-200">
                {flow.status === "exchanging" ? "正在完成 ChatGPT 验证" : "在浏览器中完成 ChatGPT 验证"}
              </p>
              <p className="mt-1 text-label leading-5 text-gray-500">
                若浏览器没有自动打开，可手动打开或复制同一条验证链接。
              </p>
              {flow.browser_open_error && (
                <p className="mt-1 text-label leading-5 text-amber-700 dark:text-amber-300">
                  自动打开失败：{flow.browser_open_error}
                </p>
              )}
            </div>
            <div className="flex flex-wrap gap-2">
              <button
                type="button"
                onClick={() => void handleOpenLogin()}
                disabled={flow.status === "exchanging"}
                className="rounded bg-accent px-2.5 py-1.5 text-label text-white disabled:opacity-50"
              >
                打开验证页面
              </button>
              <button
                type="button"
                onClick={() => void handleCopyLogin()}
                className="rounded border border-border px-2.5 py-1.5 text-label text-gray-300 hover:bg-surface-3"
              >
                {copied ? "已复制" : "复制链接"}
              </button>
              <button
                type="button"
                onClick={() => void handleCancelLogin()}
                disabled={busy || flow.status === "exchanging"}
                className="rounded px-2.5 py-1.5 text-label text-gray-500 hover:bg-surface-3 hover:text-gray-300 disabled:opacity-50"
              >
                取消
              </button>
            </div>
          </div>
        )}
        {error && (
          <p className="flex items-start gap-1.5 text-label leading-5 text-rose-500">
            <AlertCircle size={14} className="mt-0.5 shrink-0" /> {error}
          </p>
        )}

        {/* Honest labelling: OpenAI documents "Sign in with ChatGPT" for its own
            Codex surfaces (CLI, web, IDE extension, app) and offers no sanctioned
            path for third-party apps to spend a user's subscription. This login
            works, but it is not a supported channel and can stop working without
            notice — say so where the user decides, not in a changelog. */}
      </div>
      <p className="mt-3 flex items-start gap-2 px-1 text-label leading-5 text-[color:var(--muted)]">
        <ShieldCheck size={14} className="mt-0.5 shrink-0" />
        订阅登录使用非官方通道，连接可能中断。也可以使用 API 密钥连接模型。
      </p>
    </>
  );
}

// ── AboutTab — app version + in-app updater ──────────────────────────────────

const REPO_URL = "https://github.com/BumStill/CodeFactory";

function AboutTab() {
  const phase = useUpdaterStore((s) => s.phase);
  const currentVersion = useUpdaterStore((s) => s.currentVersion);
  const mode = useUpdaterStore((s) => s.mode);
  const setMode = useUpdaterStore((s) => s.setMode);
  const prepared = useUpdaterStore((s) => s.prepared);
  const lastInstall = useUpdaterStore((s) => s.lastInstall);
  const checkNow = useUpdaterStore((s) => s.checkNow);

  const initialize = useUpdaterStore((s) => s.initialize);

  // Ensure the version is resolved even if the floating UpdaterBanner isn't
  // mounted (e.g. Settings opened very early in the session). initialize() is
  // idempotent — it guards its poll handle and re-reading the version is cheap.
  useEffect(() => {
    void initialize();
  }, [initialize]);

  const busy = phase.kind === "checking" || phase.kind === "ready" ||
    ("update" in phase && (phase.kind !== "available" || prepared));

  return (
    <div className="max-w-2xl space-y-6">
      {/* Identity */}
      <div className="flex items-center gap-3">
        <div className="flex h-12 w-12 items-center justify-center rounded-xl bg-accent/15 text-accent">
          <Package size={20} />
        </div>
        <div>
          <h2 className="text-title font-semibold text-gray-100">贝壳</h2>
          <p className="font-mono text-label text-gray-500">
            {currentVersion ? `v${currentVersion}` : "版本加载中…"}
          </p>
        </div>
      </div>

      {/* Update card */}
      <div className="space-y-3 rounded-lg border border-border bg-surface-1 p-4">
        <div className="flex items-center justify-between">
          <span className="text-label font-semibold text-gray-400">
            软件更新
          </span>
          <button
            onClick={() => void checkNow()}
            disabled={busy}
            className="flex items-center gap-1.5 rounded border border-border px-3 py-1 text-label text-gray-300 transition-colors hover:bg-surface-3 disabled:opacity-50"
          >
            <RefreshCw size={14} className={phase.kind === "checking" ? "animate-spin" : ""} />
            {phase.kind === "checking" ? "检查中…" : "检查更新"}
          </button>
        </div>

        <label className="flex flex-wrap items-center justify-between gap-2 text-label">
          发现新版本时
          <select className="rounded border border-border bg-surface-2 p-2" value={mode}
            onChange={event => setMode(event.target.value as UpdateMode)}>
            <option value="notify">提醒我</option>
            <option value="download">自动下载</option>
            <option value="idle">空闲时自动更新</option>
          </select>
        </label>
        <p className="text-caption text-gray-500">
          {mode === "idle" ? "任务结束且你空闲时，自动保存、安装并重启。" :
            mode === "download" ? "后台下载并校验，确认更新后自动重启。" : "有新版本时在侧栏提示，确认更新后自动重启。"}
        </p>
        {phase.kind === "up_to_date" && <p role="status">已是最新版本</p>}
        <UpdateStatusPill />
        {phase.kind === "downloading" && <UpdateDownloadProgress received={phase.received} total={phase.total} />}
        {lastInstall && <details className="text-caption text-gray-500">
          <summary>最近一次更新</summary>
          <p>贝壳 {lastInstall.target_version} · {lastInstall.state === "applied" ? "已安装" :
            lastInstall.state === "definitely_not_applied" ? "未安装" : "正在核对安装结果"}</p>
        </details>}
      </div>

      {/* Project link — opens the repo in the system browser (never in-webview) */}
      <button
        onClick={() => void invoke("plugin:shell|open", { path: REPO_URL }).catch(() => {})}
        className="flex w-full items-center gap-2 rounded-lg border border-border bg-surface-1 px-4 py-2.5 text-label text-gray-300 transition-colors hover:bg-surface-3"
      >
        <Github size={14} className="text-gray-400" />
        <span className="flex-1 text-left">GitHub 项目主页</span>
        <span className="font-mono text-caption text-gray-500">BumStill/CodeFactory</span>
        <ExternalLink size={14} className="text-gray-500" />
      </button>

      {/* Meta */}
      <p className="text-caption leading-relaxed text-gray-600">
        CodeFactory 是基于 Tauri 的本地 AI 编码工作台。更新通过 GitHub Releases
        分发；点击「检查更新」会与最新发布版本比对，并在确认后下载安装。
      </p>
    </div>
  );
}

// ── DataSection — export / import / show data dir ────────────────────────────

import { save as saveDialog, open as openDialog } from "@tauri-apps/plugin-dialog";
import { Download as DownloadIcon, Upload as UploadIcon, FolderOpen } from "lucide-react";

function DataSection() {
  const [dataDir, setDataDir] = useState<string>("");
  const [busy, setBusy] = useState<"export" | "import" | null>(null);
  const [msg, setMsg] = useState<{ kind: "ok" | "err"; text: string } | null>(null);

  useEffect(() => {
    invoke<string>("get_data_dir").then(setDataDir).catch(() => {});
  }, []);

  const showMsg = (kind: "ok" | "err", text: string) => {
    setMsg({ kind, text });
    setTimeout(() => setMsg(null), 4000);
  };

  const handleExport = async () => {
    const path = await saveDialog({
      defaultPath: `codefactory-backup-${new Date().toISOString().slice(0, 10)}.cfbkp`,
      filters: [{ name: "CodeFactory 备份", extensions: ["cfbkp"] }],
    });
    if (!path) return;
    setBusy("export");
    try {
      const r = await invoke<{ path: string; size_bytes: number }>("export_user_data", {
        targetPath: path,
      });
      showMsg("ok", `已导出 ${(r.size_bytes / 1024 / 1024).toFixed(2)} MB 到 ${r.path}`);
    } catch (e) {
      showMsg("err", String(e));
    } finally {
      setBusy(null);
    }
  };

  const handleImport = async () => {
    const path = await openDialog({
      multiple: false,
      filters: [{ name: "CodeFactory 备份", extensions: ["cfbkp"] }],
    });
    if (!path || typeof path !== "string") return;
    if (
      !confirm(
        "恢复将覆盖当前的设置和会话。旧文件会以 .pre-restore-<timestamp> 后缀保存在数据目录中。是否继续？",
      )
    ) {
      return;
    }
    setBusy("import");
    try {
      const r = await invoke<{ restored_settings: boolean; restored_db: boolean }>(
        "import_user_data",
        { sourcePath: path },
      );
      const parts: string[] = [];
      if (r.restored_settings) parts.push("设置");
      if (r.restored_db) parts.push("会话");
      showMsg(
        "ok",
        `已恢复 ${parts.join(" + ")}。重启应用后生效。`,
      );
    } catch (e) {
      showMsg("err", String(e));
    } finally {
      setBusy(null);
    }
  };

  return (
    <div className="pt-4 mt-4 border-t border-border space-y-3">
      <h2 className="text-label font-semibold text-gray-400">数据</h2>

      <div className="rounded-lg border border-border bg-surface-1 p-3 space-y-2">
        <div className="text-caption text-gray-500">存储位置</div>
        <div className="flex items-center gap-2 font-mono text-caption text-gray-300">
          <FolderOpen size={14} className="text-gray-600 shrink-0" />
          <span className="truncate" title={dataDir}>{dataDir || "加载中…"}</span>
        </div>
        <p className="text-caption text-gray-600 leading-relaxed">
          所有会话、消息和设置都保存在这里。卸载并重装后依然保留。设置备份不包含 API 密钥。
        </p>
      </div>

      <div className="flex gap-2">
        <button
          onClick={handleExport}
          disabled={busy !== null}
          className="flex-1 flex items-center justify-center gap-1.5 px-3 py-2 rounded border border-border bg-surface-1 hover:bg-surface-3 text-label text-gray-200 transition-colors disabled:opacity-50"
        >
          <DownloadIcon size={14} />
          {busy === "export" ? "导出中…" : "导出备份"}
        </button>
        <button
          onClick={handleImport}
          disabled={busy !== null}
          className="flex-1 flex items-center justify-center gap-1.5 px-3 py-2 rounded border border-border bg-surface-1 hover:bg-surface-3 text-label text-gray-200 transition-colors disabled:opacity-50"
        >
          <UploadIcon size={14} />
          {busy === "import" ? "恢复中…" : "从备份恢复"}
        </button>
      </div>

      {msg && (
        <div
          className={`text-caption rounded border px-2.5 py-1.5 ${
            msg.kind === "ok"
              ? "border-green-500/30 bg-green-500/10 text-green-800 dark:text-green-300"
              : "border-red-500/30 bg-red-500/10 text-red-800 dark:text-red-300"
          }`}
        >
          {msg.text}
        </div>
      )}
    </div>
  );
}
