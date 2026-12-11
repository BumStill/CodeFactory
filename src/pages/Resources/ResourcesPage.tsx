// SPDX-License-Identifier: Apache-2.0
import { ChevronLeft, Puzzle } from "lucide-react";
import BuildCachePanel from "../../components/BuildCachePanel";
import { SkillsPanel } from "../Skills/SkillsPage";

interface ResourcesPageProps {
  onBack: () => void;
  initialTab?: "skills";
  initialSkillId?: string | null;
  onSkillEnabled?: (id: string) => void;
}

export function ResourcesPage({ onBack, initialSkillId, onSkillEnabled }: ResourcesPageProps) {
  return (
    <div className="flex h-full flex-col bg-surface-0">
      <header className="flex items-center gap-3 border-b border-border bg-surface-1 px-4 py-3">
        <button onClick={onBack} className="rounded p-1 text-gray-500 transition-colors hover:bg-surface-3 hover:text-gray-200" title="返回" aria-label="返回">
          <ChevronLeft size={16} />
        </button>
        <Puzzle size={16} className="text-accent" />
        <div className="min-w-0 flex-1">
          <h1 className="text-body font-semibold text-gray-200">资源中心</h1>
          <p className="text-caption text-gray-600">管理 Agent 使用的技能</p>
        </div>
        <nav aria-label="资源类型" role="tablist">
          <button type="button" role="tab" aria-selected="true" className="rounded bg-accent px-3 py-1.5 text-label text-white">技能</button>
        </nav>
      </header>
      <main className="flex min-h-0 flex-1 flex-col">
        <div className="shrink-0 px-6 pt-4"><BuildCachePanel /></div>
        <div className="min-h-0 flex-1">
          <SkillsPanel initialSkillId={initialSkillId} onReviewEnabled={onSkillEnabled} />
        </div>
      </main>
    </div>
  );
}
