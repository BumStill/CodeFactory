// SPDX-License-Identifier: Apache-2.0
//! 按会话读取后台任务和前台命令进度。

import { invoke } from "@tauri-apps/api/core";

export type BackgroundTaskStatus =
  | "running"
  | "exited"
  | "failed"
  | "timed_out"
  | "stopped"
  | "lost";

export type BackgroundTaskSource = "agent_decided" | "user_requested";

export interface BackgroundTaskRow {
  id: string;
  session_id: string;
  command: string;
  cwd: string;
  source: BackgroundTaskSource;
  status: BackgroundTaskStatus;
  exit_code: number | null;
  created_at: number;
  finished_at: number | null;
  timeout_sec: number;
}

export interface ForegroundCommandRow {
  id: string;
  session_id: string;
  command: string;
  /** 最近一次真实输出的秒级时间戳；没有输出时停在启动时间。 */
  last_output_at: number;
}

export interface SessionBackgroundActivity {
  tasks: BackgroundTaskRow[];
  commands: ForegroundCommandRow[];
}

/** 超过这个时长没有任何新输出，才在界面上说“卡住了”。 */
export const SILENT_COMMAND_SEC = 300;

export const BACKGROUND_STATUS_LABEL: Record<BackgroundTaskStatus, string> = {
  running: "运行中",
  exited: "已结束",
  failed: "失败",
  timed_out: "超时",
  stopped: "已停止",
  lost: "状态未知",
};

export function backgroundSourceLabel(source: BackgroundTaskSource): string {
  return source === "user_requested" ? "按你的要求" : "由 agent 启动";
}

export async function listSessionBackgroundActivity(
  sessionId: string,
): Promise<SessionBackgroundActivity> {
  const activity = await invoke<SessionBackgroundActivity | null>(
    "list_session_background_activity",
    { sessionId },
  );
  return {
    tasks: activity?.tasks ?? [],
    commands: activity?.commands ?? [],
  };
}

export async function stopSessionBackgroundTask(
  sessionId: string,
  taskId: string,
): Promise<void> {
  await invoke("stop_session_background_task", { sessionId, taskId });
}
