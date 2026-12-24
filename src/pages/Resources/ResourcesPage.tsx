// SPDX-License-Identifier: Apache-2.0
import { ExtensionPage } from "../ExtensionPage";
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
    <ExtensionPage title="资源中心" onBack={onBack}>
      <nav aria-label="资源类型" role="tablist">
        <button type="button" role="tab" aria-selected="true" className="ext-title">技能</button>
      </nav>
      <p className="ext-lead">管理 Agent 使用的技能。</p>
      <SkillsPanel initialSkillId={initialSkillId} onReviewEnabled={onSkillEnabled} />
      <div className="mt-6"><BuildCachePanel /></div>
    </ExtensionPage>
  );
}
