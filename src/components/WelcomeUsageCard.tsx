// SPDX-License-Identifier: Apache-2.0
import { useCallback, useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { invoke } from "../lib/tauri";
import { useSettingsStore } from "../stores/settings";
import { formatUsageTokens } from "./TokenUsageHeatmap";
import { TokenUsageTrend } from "./TokenUsageTrend";
import { type UsageDashboard, usageCostLabel } from "./UsageDashboardSection";

interface Props {
  anonymous: boolean;
  onOpenUsage?: () => void;
}

/** A local usage read that never answers must not hold the start page in a
 *  loading state forever; it degrades to a quiet unavailable note instead. */
const LOAD_TIMEOUT_MS = 8_000;

export function WelcomeUsageCard({ anonymous, onOpenUsage }: Props) {
  const settings = useSettingsStore((state) => state.settings);
  const [dashboard, setDashboard] = useState<UsageDashboard | null>(null);
  const [failed, setFailed] = useState(false);
  const timezoneOffsetMinutes = -new Date().getTimezoneOffset();

  const reload = useCallback(async () => {
    if (anonymous) {
      setDashboard(null);
      setFailed(false);
      return;
    }
    try {
      const result = await Promise.race([
        invoke<UsageDashboard>("get_usage_dashboard", {
          rangeDays: 28,
          timezoneOffsetMinutes,
        }),
        new Promise<never>((_, reject) => {
          setTimeout(() => reject(new Error("USAGE_LOAD_TIMEOUT")), LOAD_TIMEOUT_MS);
        }),
      ]);
      setDashboard(result);
      setFailed(false);
    } catch {
      // The start page must never be left spinning: an unanswered or slow
      // local read degrades to a quiet "暂不可用" instead of an endless loader
      // that keeps the first impression of a new session in limbo.
      setFailed(true);
    }
  }, [anonymous, timezoneOffsetMinutes]);

  useEffect(() => { void reload(); }, [reload]);
  useEffect(() => {
    if (typeof window === "undefined" || !("__TAURI_INTERNALS__" in window)) return;
    let disposed = false;
    let stop: (() => void) | undefined;
    void listen("model-usage-recorded", () => { if (!disposed) void reload(); }).then((unlisten) => {
      if (disposed) unlisten(); else stop = unlisten;
    });
    return () => { disposed = true; stop?.(); };
  }, [reload]);

  const today = dashboard?.heatmap[dashboard.heatmap.length - 1];
  const todayTokens = today?.total_tokens ?? 0;
  const priorCompleteDays = dashboard?.heatmap
    .slice(-8, -1)
    .filter((day) => day.status === "recorded" && day.total_tokens != null) ?? [];
  const sevenDayAverage = priorCompleteDays.length > 0
    ? priorCompleteDays.reduce((sum, day) => sum + (day.total_tokens ?? 0), 0) / priorCompleteDays.length
    : null;
  const dailyLimit = settings?.usage_budget?.daily_token_limit ?? 0;
  const budgetRatio = dailyLimit > 0 ? todayTokens / dailyLimit : null;
  const costLabel = dashboard ? usageCostLabel(dashboard.summary) : null;

  return (
    <section role="region" aria-label="今日用量与过去 4 周趋势" className="relative rounded-2xl bg-gradient-to-br from-surface-1 to-indigo-500/5 px-5 py-3 transition-shadow hover:shadow-sm">
      <h2 className="mb-1 text-label font-medium text-gray-400">
        <button
          type="button"
          aria-label="查看用量详情"
          onClick={onOpenUsage}
          className="rounded-lg after:absolute after:inset-0 after:rounded-2xl focus:outline-none focus-visible:after:ring-2 focus-visible:after:ring-accent/60"
        >
          今日用量
        </button>
      </h2>

      {anonymous ? (
        <p className="text-label text-status-warning">匿名会话本次临时用量，不计入今日统计</p>
      ) : dashboard ? (
        <div className="grid gap-2 min-[760px]:grid-cols-[minmax(150px,1fr)_minmax(200px,40%)] min-[760px]:items-end min-[760px]:gap-6">
          <div className="min-w-0">
            <div className="flex items-baseline gap-1.5">
              <span className="tabular-nums text-display font-semibold tracking-tight text-gray-100">{formatUsageTokens(todayTokens)}</span>
              <span className="text-caption text-gray-400">Token</span>
            </div>
            <div className="mt-1 flex flex-wrap items-center gap-x-2 text-caption text-gray-400">
              <span>{today?.requests ?? 0} 次请求</span>
              {costLabel && costLabel !== "费用不可用" && <><span aria-hidden>·</span><span>{costLabel}</span></>}
            </div>
            {budgetRatio != null ? (
              <div className="mt-1 text-caption text-gray-400">已使用日预算 {Math.round(budgetRatio * 100)}%</div>
            ) : sevenDayAverage != null ? (
              <div className="mt-1 text-caption text-gray-400">近 7 个完整日均值 {formatUsageTokens(Math.round(sevenDayAverage))}</div>
            ) : null}
          </div>
          <div className="relative min-w-0">
            <div className="mb-1.5 flex items-center justify-between text-caption text-gray-400">
              <span>过去 4 周</span>
              <span aria-hidden>较低 · 较高</span>
            </div>
            <TokenUsageTrend
              days={dashboard.heatmap}
              ariaLabel="过去 4 周 Token 趋势"
              dailyBudgetLimit={dailyLimit}
            />
          </div>
        </div>
      ) : failed ? (
        <p className="text-label text-gray-400">用量统计暂不可用</p>
      ) : (
        <p aria-busy="true" className="text-label text-gray-500">正在读取本机用量…</p>
      )}
    </section>
  );
}
