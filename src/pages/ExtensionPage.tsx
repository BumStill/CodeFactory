// SPDX-License-Identifier: Apache-2.0
import type { ReactNode } from "react";
import "./ExtensionPage.css";

interface ExtensionPageProps {
  title: string;
  children: ReactNode;
  onBack: () => void;
  backLabel?: string;
  actions?: ReactNode;
}

/** The four standalone routes share a workspace surface, not a second router. */
export function ExtensionPage({ title, onBack, backLabel = "返回", actions, children }: ExtensionPageProps) {
  return (
    <div className="extension-frame">
      <div className="extension-page">
        <header className="ext-header">
          <h1>{title}</h1>
          {actions}
          <button type="button" className="ext-back" onClick={onBack} aria-label={backLabel}>返回工作区</button>
        </header>
        <main>
          <div className="ext-column">{children}</div>
        </main>
      </div>
    </div>
  );
}
