// SPDX-License-Identifier: Apache-2.0
import { useEffect, useState } from "react";
import { invoke } from "../lib/tauri";
import { useSettingsStore } from "../stores/settings";

interface MonthlyStatus {
  endpoint: string;
  monthly_spent_usd: number;
  monthly_remaining_usd: number;
  monthly_reset_at_ms: number | null;
  monthly_pace_usd: number;
  monthly_timezone: string;
}

const usd = new Intl.NumberFormat("en-US", { style: "currency", currency: "USD" });

export function OpenAiBudgetUsageSection() {
  const { settings, save } = useSettingsStore();
  const [status, setStatus] = useState<MonthlyStatus | null>(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const monthly = settings?.openai_api_monthly_cap_usd ?? 100;
  const daily = settings?.openai_api_daily_cap ?? { enabled: false, daily_cap_usd: 3 };
  useEffect(() => {
    let active = true;
    invoke<{ usd_statuses?: MonthlyStatus[] }>("get_endpoint_spend_status").then((report) => {
      if (active) setStatus(report?.usd_statuses?.[0] ?? null);
    }).catch(() => { if (active) setStatus(null); });
    return () => { active = false; };
  }, [monthly]);

  return <form className="space-y-2" onSubmit={async (event) => {
    event.preventDefault();
    const data = new FormData(event.currentTarget);
    setBusy(true);
    setError("");
    try {
      const current = useSettingsStore.getState().settings;
      if (!current) return;
      await save({ ...current,
        openai_api_monthly_cap_usd: Number(data.get("monthly")),
        openai_api_daily_cap: { enabled: data.has("daily-enabled"), daily_cap_usd: Number(data.get("daily")) },
      });
    } catch { setError("保存 OpenAI API 预算失败"); }
    finally { setBusy(false); }
  }}>
    <h3>OpenAI API 月预算</h3>
    <p>按账户时区 Asia/Singapore（UTC+8）的自然月，每月 1 日 00:00 重置。金额为本机估算，不是 OpenAI 账单。</p>
    {status ? <p>本月已用 {usd.format(status.monthly_spent_usd)}，剩余 {usd.format(status.monthly_remaining_usd)}。
      {status.monthly_reset_at_ms !== null && <>重置：{new Intl.DateTimeFormat("zh-CN", { dateStyle: "medium", timeStyle: "short", hourCycle: "h23", timeZone: status.monthly_timezone }).format(status.monthly_reset_at_ms)}。</>}
      建议节奏 {usd.format(status.monthly_pace_usd)} / 天（仅提示）。</p> : <p>暂无月度用量数据。</p>}
    <div className="flex flex-wrap items-center gap-3" key={`${monthly}:${daily.enabled}:${daily.daily_cap_usd}`}>
      <label>每月上限（USD） <input className="w-24" name="monthly" type="number" min="0" step="0.01" required defaultValue={monthly} /></label>
      <label><input name="daily-enabled" type="checkbox" defaultChecked={daily.enabled} /> 启用日上限</label>
      <label>每日上限（USD） <input className="w-24" name="daily" type="number" min="0" step="0.01" required defaultValue={daily.daily_cap_usd} /></label>
      <button type="submit" disabled={busy}>保存 OpenAI API 预算</button>
    </div>
    {error && <p role="alert">{error}</p>}
  </form>;
}
