// SPDX-License-Identifier: Apache-2.0
import { useEffect, useState } from "react";
import { WorkspacePage } from "./pages/Workspace/WorkspacePage";
import { ResourcesPage } from "./pages/Resources/ResourcesPage";
import { ControlPlanePage } from "./pages/ControlPlane/ControlPlanePage";
import { EvolutionWorkbenchPage } from "./pages/Evolution/EvolutionWorkbenchPage";
import { SettingsPage, type SettingsTab } from "./pages/Settings/SettingsPage";
import { ProfilePage } from "./pages/Profile/ProfilePage";
import { ToastContainer } from "./components/Toast";
import { EvidenceViewer } from "./components/EvidenceViewer";
import { pendingWorkspace, stageWorkspace } from "./lib/updateWorkspace";
import { UpdaterBanner } from "./components/UpdaterBanner";
import { OnboardingWizard } from "./components/OnboardingWizard";
import { useSettingsStore } from "./stores/settings";
import { syncChatGptCatalog } from "./stores/chatgptCatalog";
import {
  resumePendingQueuedDelivery,
  useChatStore,
  openSessionId,
} from "./stores/chat";
import { useAppNavigationStore } from "./stores/appNavigation";
import { useAppDispatchBridge } from "./lib/useAppDispatchBridge";

export type AppView = "workspace" | "resources" | "settings" | "profile" | "control-plane" | "evolution";

export default function App() {
  const [view, setView] = useState<AppView>("workspace");
  useAppDispatchBridge(() => {
    setWorkspaceTaskLogId(null);
    setView("workspace");
  });
  const [settingsInitialTab, setSettingsInitialTab] = useState<SettingsTab | undefined>();
  const [workspaceTaskLogId, setWorkspaceTaskLogId] = useState<string | null>(null);
  const [evolutionCwd, setEvolutionCwd] = useState<string | null>(null);
  const [evidenceViewerPath, setEvidenceViewerPath] = useState<string | null>(null);
  const skillReview = useAppNavigationStore((state) => state.skillReview);
  const skillReviewId = skillReview?.skillId ?? null;
  const clearSkillReview = useAppNavigationStore((state) => state.clearSkillReview);
  const finishSkillReview = useAppNavigationStore((state) => state.finishSkillReview);
  const loadSettings = useSettingsStore((s) => s.load);
  const settings = useSettingsStore((s) => s.settings);
  const { beginDraft, loadSessions, selectSession } = useChatStore();
  // Which conversation is open is DERIVED from the store, never copied into
  // React state. The shell used to hold its own id, which could drift from the
  // store — the chat pane showed one conversation while tasks, git and
  // interjections addressed another (and a stale id produced an unhandled
  // rejection that silently kept the old conversation on screen).
  const openSession = useChatStore(openSessionId);
  // Workspace is the application shell. On first launch, open the most recent
  // persisted session if one exists; only fall back to an in-memory draft when
  // there is no history. This keeps returning users on their latest task
  // without changing the explicit “新会话” action, which still opens a blank
  // draft and does not touch the backend until first send.
  useEffect(() => {
    if (useChatStore.getState().draftSession || useChatStore.getState().activeSession) return;

    let cancelled = false;
    void loadSessions()
      .then(async (sessions) => {
        // M236/T3: a queue that survived a restart owes a delivery; resume it
        // now instead of waiting for a settlement event that already happened.
        void resumePendingQueuedDelivery().catch(() => {});
        if (cancelled) return;
        if (useChatStore.getState().draftSession || useChatStore.getState().activeSession) return;
        const saved = await pendingWorkspace().catch(() => undefined);
        if (cancelled || useChatStore.getState().draftSession || useChatStore.getState().activeSession) return;
        if (saved?.draft && !saved.draft.anonymous && saved.draft.id === saved.id) {
          stageWorkspace(saved);
          useChatStore.setState({ draftSession:saved.draft, activeModel:saved.model });
          return;
        }
        if (saved && sessions.some(s=>s.id===saved.id && s.kind!=="anonymous")) {
          stageWorkspace(saved);
          await selectSession(saved.id);
          if (useChatStore.getState().activeSession?.id === saved.id) useChatStore.getState().setModel(saved.model);
          return;
        }
        const latest = sessions[0];
        if (latest) {
          void selectSession(latest.id);
        } else {
          beginDraft();
        }
      })
      .catch((error) => {
        if (cancelled) return;
        console.error("Failed to load sessions on startup", error);
        if (!useChatStore.getState().draftSession && !useChatStore.getState().activeSession) {
          beginDraft();
        }
      });
    return () => { cancelled = true; };
  }, [beginDraft, loadSessions, selectSession]);

  useEffect(() => {
    const run = () => { void resumePendingQueuedDelivery(); };
    const interval = window.setInterval(run, 5_000);
    return () => window.clearInterval(interval);
  }, []);

  useEffect(() => { loadSettings(); }, [loadSettings]);

  useEffect(() => {
    if (skillReviewId) setView("resources");
  }, [skillReviewId]);

  const settingsLoaded = settings != null;
  useEffect(() => {
    if (settingsLoaded) void syncChatGptCatalog();
  }, [settingsLoaded]);

  // Opening an existing conversation is one act with one entry point: it
  // resolves the session in the store, and the workspace follows because its
  // id is derived from that store.
  const openExistingSession = (sessionId: string) => {
    setWorkspaceTaskLogId(null);
    void selectSession(sessionId);
    setView("workspace");
  };

  const openJobLog = (sessionId: string, taskId: string) => {
    setWorkspaceTaskLogId(taskId);
    void selectSession(sessionId);
    setView("workspace");
  };

  /** Start a blank conversation, optionally scoped to a project directory. */
  const startNewConversation = (cwd?: string | null) => {
    setWorkspaceTaskLogId(null);
    beginDraft({ cwd: cwd ?? null });
    setView("workspace");
  };

  const returnToReviewOrigin = (restoreReceiptFocus: boolean) => {
    const review = restoreReceiptFocus ? finishSkillReview() : skillReview;
    if (!restoreReceiptFocus) clearSkillReview();
    const originSessionId = review?.originSessionId ?? null;
    const showWorkspace = () => setView("workspace");
    if (originSessionId && originSessionId !== openSession) {
      void selectSession(originSessionId).then(showWorkspace, showWorkspace);
    } else {
      showWorkspace();
    }
  };

  const backToWorkspace = () => {
    if (skillReview) {
      returnToReviewOrigin(true);
      return;
    }
    if (!openSession) {
      startNewConversation(null);
      return;
    }
    setView("workspace");
  };

  const openEvolution = (cwd?: string) => {
    setEvolutionCwd(cwd ?? null);
    setView("evolution");
  };

  const openSettings = (tab?: SettingsTab) => {
    // Keep this callback safe when legacy embedders pass it directly to
    // onClick and React supplies a SyntheticEvent instead of a tab id.
    setSettingsInitialTab(typeof tab === "string" ? tab : "capabilities");
    setView("settings");
  };

  const openUsage = () => {
    setSettingsInitialTab("usage");
    setView("settings");
  };

  const onboarding = settings && !settings.onboarded && (
    <OnboardingWizard
      inWorkspace={view === "workspace"}
      modelReady={Object.values(settings.endpoints ?? {}).length > 0}
      ceiling={settings.delivery_ceiling ?? "through_release"}
      onCeilingChange={(ceiling) =>
        void useSettingsStore.getState().save({ ...settings, delivery_ceiling: ceiling, delivery_ceiling_explicit: true })
      }
      onDone={() =>
        void useSettingsStore.getState().save({ ...settings, onboarded: true })
      }
    />
  );

  return (
    <>
      <UpdaterBanner />

      {view === "workspace" && openSession && (
        <WorkspacePage
          sessionId={openSession}
          onNewConversation={startNewConversation}
          onOpenSettings={openSettings}
          onOpenUsage={openUsage}
          onOpenSession={openExistingSession}
          initialTaskLogId={workspaceTaskLogId}
          onboarding={onboarding}
        />
      )}

      {view === "resources" && (
        <ResourcesPage
          onBack={backToWorkspace}
          initialTab={skillReviewId ? "skills" : undefined}
          initialSkillId={skillReviewId}
          onSkillEnabled={() => returnToReviewOrigin(true)}
        />
      )}
      {view === "control-plane" && <ControlPlanePage onBack={backToWorkspace} />}
      {view === "evolution" && <EvolutionWorkbenchPage onBack={backToWorkspace} initialCwd={evolutionCwd} />}
      {view === "profile" && <ProfilePage onBack={backToWorkspace} onOpenEvolution={openEvolution} />}
      {view === "settings" && (
        <SettingsPage
          onBack={backToWorkspace}
          initialTab={settingsInitialTab}
          onOpenSession={openExistingSession}
          onOpenJobLog={openJobLog}
          onOpenResources={() => {
            clearSkillReview();
            setView("resources");
          }}
          onOpenControlPlane={() => setView("control-plane")}
          onOpenProfile={() => setView("profile")}
          onOpenEvolution={() => openEvolution()}
        />
      )}

      {view !== "workspace" && onboarding}
      <ToastContainer onViewPack={(path) => setEvidenceViewerPath(path)} />

      {evidenceViewerPath && (
        <EvidenceViewer
          packPath={evidenceViewerPath}
          onClose={() => setEvidenceViewerPath(null)}
        />
      )}
    </>
  );
}
