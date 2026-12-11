// SPDX-License-Identifier: Apache-2.0
import { useEffect, useState } from "react";
import { invoke, onTurnViewChanged } from "./tauri";

export type TurnView =
  | { status: "running"; detail: string; started_at: number }
  | { status: "waiting"; kind?: undefined; on: string; actor: "system" | "user"; until: number | null; started_at: number }
  | { status: "waiting"; kind: "model"; on: string; actor: "system" | "user"; until: number | null; started_at: number }
  | { status: "ended"; reason: string };

export function useTurnView(sessionId: string | null): TurnView | null {
  const [snapshot, setSnapshot] = useState<{ sessionId: string; view: TurnView } | null>(null);
  useEffect(() => {
    if (!sessionId) return;
    let disposed = false;
    let sequence = 0;
    let stop: (() => void) | undefined;
    const refresh = async () => {
      if (disposed) return;
      const request = ++sequence;
      try {
        const view = await invoke<TurnView>("turn_view", { sessionId });
        if (!disposed && sequence === request) setSnapshot(view ? { sessionId, view } : null);
      } catch {
        if (!disposed && sequence === request) setSnapshot(null);
      }
    };
    // Subscribe before fetching; invalidate in-flight reads on new events.
    void Promise.resolve().then(() => onTurnViewChanged(sessionId, refresh))
      .then((unlisten) => { if (disposed) unlisten(); else stop = unlisten; })
      .catch(() => {})
      .then(refresh);
    window.addEventListener("focus", refresh);
    return () => {
      disposed = true;
      stop?.();
      window.removeEventListener("focus", refresh);
    };
  }, [sessionId]);
  return snapshot?.sessionId === sessionId ? snapshot.view : null;
}
