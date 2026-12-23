// SPDX-License-Identifier: Apache-2.0
import { useLayoutEffect, useRef, useState, type ReactNode } from "react";
import "./PmTasks.css";
import type { Frequency, PmSchedule, PmTask, ReportRecord, usePmTasks } from "./usePmTasks";

type Status = PmTask["status"];
type Model = ReturnType<typeof usePmTasks>;
const statusNames = { running: "进行中", attention: "需处理", pending: "待执行", paused: "已暂停", done: "已完成" };
const rank = { attention: 0, running: 1, pending: 2, paused: 3, done: 4 };
const frequencies = { daily: "每天", weekdays: "每个工作日", monday: "每周一" };
const icons = {
  clock: "M12 6v6l4 2m5-2a9 9 0 1 1-18 0 9 9 0 1 1 18 0",
  calendar: "M5 5h14q2 0 2 2v12q0 2-2 2H5q-2 0-2-2V7q0-2 2-2zM3 10h18M7 3v4m10-4v4M8 15h.1m3.9 0h.1m3.9 0h.1",
  search: "M16 16l5 5M17 10a7 7 0 1 1-14 0 7 7 0 1 1 14 0",
  x: "M6 6l12 12M18 6 6 18",
  back: "M15 6l-6 6 6 6",
  right: "M9 6l6 6-6 6",
  task: "M3 6l2 2 4-5M12 6h9M3 15l2 2 4-5M12 15h9",
  check: "M8 12l3 3 5-6M21 12a9 9 0 1 1-18 0 9 9 0 0 1 18 0",
  warn: "M12 7v6m0 3v.1M21 12a9 9 0 1 1-18 0 9 9 0 0 1 18 0",
  doc: "M5 3h10l4 4v14H5zM14 3v6h5M9 13h6M9 17h4",
};

function Icon({ name }: { name: keyof typeof icons }) {
  return <svg aria-hidden="true" viewBox="0 0 24 24"><path d={icons[name]} /></svg>;
}

// Compare calendar dates in the schedule's zone even if the desktop travels.
function timeAt(at: number, zone: string) {
  const format = new Intl.DateTimeFormat("en-GB", {
    year: "numeric", month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit",
    hourCycle: "h23", timeZone: zone === "北京时间" ? "Asia/Shanghai" : zone,
  });
  const fields = (ms: number) => Object.fromEntries(format.formatToParts(ms).map(part => [part.type, part.value]));
  const now = fields(Date.now());
  const date = fields(at);
  const midnight = (d: typeof date) => Date.UTC(+d.year, +d.month - 1, +d.day);
  const offset = (midnight(date) - midnight(now)) / 86400000;
  const day = new Date(midnight(date)).getUTCDay();
  const monday = -((new Date(midnight(now)).getUTCDay() + 6) % 7);
  const when = offset === 0 ? "今天" : offset === 1 ? "明天" : offset === -1 ? "昨天"
    : offset < 0 && offset >= monday - 7 ? (offset < monday ? "上周" : "周") + "日一二三四五六"[day]
    : (date.year === now.year ? "" : date.year + "/") + date.month + "/" + date.day;
  return when + " " + date.hour + ":" + date.minute;
}
const rule = (p: PmSchedule) => frequencies[p.frequency] + " " + p.time;
function next(p: PmSchedule) {
  if (!p.enabled) return "已暂停";
  return p.next_at == null ? "尚未安排" : timeAt(p.next_at, p.timezone);
}
function summary(t: PmTask) {
  const p = t.schedule;
  if (!p) return t.project ? t.project + " · " + t.detail : t.detail;
  if (t.status === "attention") return p.enabled && p.records.some(r => !r.delivered) ? "本次未送达" : "未生效";
  if (t.status === "running") return t.detail;
  return p.enabled && p.next_at != null ? "下次 " + next(p) : next(p);
}

function State({ status }: { status: Status }) {
  const color = { attention: "warm", running: "blue", pending: "muted", paused: "muted", done: "done" };
  return <span className={`unit ${color[status]}`}>
    {status === "running" && <i className="spin" />}
    {status === "attention" && <i className="dot" />}
    {statusNames[status]}
  </span>;
}

export function PmTaskCard({ task, onOpen }: { task: PmTask; onOpen: () => void }) {
  const plan = task.schedule;
  if (!plan) return null;
  const failed = task.status === "attention" && plan.records.find(r => !r.delivered);
  const subtitle = task.status === "attention"
    ? failed ? "发送失败 · " + timeAt(failed.at, plan.timezone) : "未生效 · 暂无下次执行时间"
    : task.status === "paused" ? "已暂停 · 暂无下次执行时间"
    : task.status === "running" ? task.detail
    : plan.enabled && plan.next_at != null ? "下次发送 · " + next(plan) : "尚未生效 · 等待定时服务确认";
  return <button type="button" className="pm-task-card" onClick={onOpen}>
    <span className="badge"><Icon name="calendar" /></span>
    <span><strong>{task.title}</strong><small>{subtitle}</small></span>
    <span className="grow" />{failed && <i className="dot" />}<Icon name="right" />
  </button>;
}

function ScheduleForm({ schedule, title, save, cancel, busy }: {
  schedule: PmSchedule; title: string; save: (frequency: Frequency, time: string) => void; cancel: () => void; busy: boolean;
}) {
  const [time, setTime] = useState(schedule.time);
  const [frequency, setFrequency] = useState(schedule.frequency);
  return <form onSubmit={e => { e.preventDefault(); save(frequency, time); }}>
    <div className="form">
      <b>{title}</b>
      <label htmlFor="pm-rule">重复规则</label>
      <select id="pm-rule" value={frequency} onChange={e => setFrequency(e.target.value as Frequency)}>
        {Object.entries(frequencies).map(([value, label]) => <option key={value} value={value}>{label}</option>)}
      </select>
      <label htmlFor="pm-time">{zoneName(schedule)}</label>
      <input id="pm-time" aria-label="执行时间" required type="time" value={time} onChange={e => setTime(e.target.value)} />
      <label>发送到</label><div>当前对话</div>
    </div>
    <div className="actions">
      <button className="btn primary" disabled={busy} type="submit">保存修改</button>
      <button type="button" disabled={busy} onClick={cancel} className="btn">取消</button>
    </div>
  </form>;
}

function zoneName(p: PmSchedule) {
  return p.timezone === "Asia/Shanghai" ? "北京时间" : p.timezone;
}

function Step({ done, running, title, detail }: { done?: boolean; running?: boolean; title: string; detail: string }) {
  return <div className="step">
    {done ? <span className="logMark"><Icon name="check" /></span> : running ? <span><i className="spin" /></span> : <i />}
    <div>{title}<small>{detail}</small></div>
  </div>;
}

function TaskDetails({ task, owner, model, close, back, openSession }: {
  task: PmTask; owner: string; model: Model; close: () => void; back: () => void; openSession: (id: string) => void;
}) {
  const [view, setView] = useState<"info" | "edit" | "history" | "record" | "report">("info");
  const [record, setRecord] = useState<ReportRecord>();
  const [failed, setFailed] = useState(false);
  const p = task.schedule;
  const { change, writing } = model;
  function show(nextView: typeof view) { setFailed(false); setView(nextView); }
  async function apply(action: Parameters<Model["change"]>[1], freq?: Frequency, time?: string) {
    setFailed(false);
    if (await change(task.id, action, freq, time)) show("info");
    else setFailed(true);
  }
  function goBack() {
    if (view === "info") back();
    else show(view === "report" ? "record" : view === "record" ? "history" : "info");
  }
  const worker = task.worker_session_id;
  const broken = task.status === "attention";
  const missing = broken && !!p && !p.records.some(r => !r.delivered);
  const logs = (records: ReportRecord[]) => records.length ? records.map(r =>
    <button key={r.message_id || r.at} type="button" className="log" onClick={() => { setRecord(r); show("record"); }}>
      {r.delivered ? <span className="logMark"><Icon name="check" /></span> : <span className="warm"><Icon name="warn" /></span>}
      <span><b>{timeAt(r.at, p?.timezone ?? "Asia/Shanghai")}</b><br /><small>{r.delivered ? "已送达本对话" : "未送达 · 可补发"}</small></span>
      <span className="grow" /><Icon name="right" />
    </button>) : <div className="muted">暂无执行记录</div>;
  const heading = { info: "任务详情", edit: "修改计划", history: "执行记录", record: "执行详情", report: "报告预览" }[view];
  const tone = broken ? "warm" : task.status === "paused" ? "muted" : task.status === "running" ? "blue" : "status";
  const currentStatus = missing ? "未生效" : p && task.status === "pending" && p.enabled && p.next_at != null ? "已启用" : statusNames[task.status];
  return <>
    <Header close={close}>
      {view === "info" ? <>
        <button type="button" className="crumb" onClick={goBack}><Icon name="back" />全部任务</button>
        <span className="divider">/</span>
      </> : <button className="ico" aria-label="返回" type="button" onClick={goBack}><Icon name="back" /></button>}
      <b>{heading}</b>
    </Header>
    <div key={view} className="body">
      {failed && <div role="alert" className="note callout">操作未确认，请核对任务状态后重试。</div>}
      {p && view === "edit" && <ScheduleForm schedule={p} title={task.title} busy={writing} save={(f, t) => void apply("edit", f, t)} cancel={() => show("info")} />}
      {p && view === "history" && <>
        <h1>{task.title}</h1><small>{rule(p)} · {zoneName(p)}</small>
        <div className="records">{logs(p.records)}</div>
      </>}
      {p && view === "record" && record && <>
        <h1>{task.title}</h1>
        <div className="info">
          <label>执行时间</label><span>{timeAt(record.at, p.timezone)}</span>
          <label>结果</label><span>{record.delivered ? "已送达" : "未送达"}</span>
          <label>发送到</label><span>当前对话</span>
        </div>
        <div className="section">
          <h2>执行过程</h2>
          {record.delivered && <>
            <Step done title="已汇总本周进展" detail="按项目整理本周的进展和待办" />
            <Step done title="已生成报告" detail="周报已保存" />
          </>}
          <Step done={record.delivered} title={record.delivered ? "发送完成" : "发送失败"} detail={record.delivered ? "已收到送达回执" : task.detail} />
        </div>
        {record.delivered ? <button type="button" className="btn" onClick={() => show("report")}>查看报告</button>
            : broken && <button type="button" className="btn primary" disabled={writing} onClick={() => void apply("resend")}>补发本次</button>}
      </>}
      {view === "report" && <><h1>本周工作进展</h1>{record?.report.split("\n").map((line, i) => {
        const divider = line.indexOf("：");
        return divider < 0 ? <div key={i} className="note">{line}</div>
          : <div key={i} className="section"><h2>{line.slice(0, divider)}</h2><p>{line.slice(divider + 1)}</p></div>;
      })}</>}
      {view === "info" && <>
        <div className="row title">
          <div className="hero"><Icon name={p ? "calendar" : task.status === "done" ? "doc" : "task"} /></div>
          <div><h1>{task.title}</h1><span className={tone}>{currentStatus}</span></div>
        </div>
        <div className="info">
          {!p && <>
            <label>所属项目</label><span>{task.project || "未指定"}</span>
            <label>负责人</label><span>{owner}</span>
          </>}
          <label>执行方式</label><span>{p ? "定时" : "单次任务"}</span>
          {p && <>
            <label>重复规则</label><span>{rule(p)}</span>
            <label>时区</label><span>{zoneName(p)}</span>
            <label>发送到</label><span>当前对话</span>
            <label>下次执行</label><span>{broken ? "尚未安排" : next(p)}</span>
          </>}
        </div>
        {!p && <div className="section">
          <h2>{task.status === "done" ? "执行结果" : "当前进度"}</h2>
          {task.status === "running" ? <>
            <Step done title="已分派执行会话" detail={task.title} />
            <Step running title={task.detail} detail="可在执行会话中查看最新进展" />
            <Step title="汇总检查结果" detail="完成后会在会话中回复" />
          </> : <div className="note">{task.detail}</div>}
        </div>}
        {p && missing ? <div className="section">
          <h2>设置进度</h2>
          <Step done title="已收到要求" detail={frequencies[p.frequency] + timeDescription(p.time) + "发送周报"} />
          <Step title="定时计划未创建" detail={task.detail} />
          <Step title="等待启用" detail="启用后才会显示下次执行时间。" />
        </div> : (p && task.detail && (broken || task.status === "running") &&
          <div className={broken ? "note callout" : "note"}>{task.detail}</div>)}
        <div className="actions">
          {p && <>
            {broken ? <button className="btn primary" type="button" disabled={writing} onClick={() => void apply(missing ? "retry" : "resend")}>{missing ? "重新设置" : "补发本次"}</button>
              : <button className="btn" type="button" disabled={writing} onClick={() => void apply(p.enabled ? "pause" : "resume")}>{p.enabled ? "暂停计划" : "恢复计划"}</button>}
            {!missing && <button className="btn" type="button" disabled={writing} onClick={() => show("edit")}>修改计划</button>}
          </>}
          {worker && <button type="button" className="btn" onClick={() => openSession(worker)}>查看执行会话</button>}
        </div>
        {p && !missing && <div className="section">
          <h2>最近执行<span className="grow" />
            <button type="button" className="link" onClick={() => show("history")}>查看全部<Icon name="right" /></button>
          </h2>
          {logs(p.records.slice(0, 3))}
        </div>}
      </>}
    </div>
  </>;
}

function timeDescription(time: string) {
  const [hour, minutes] = time.split(":").map(Number);
  return hour > 0 && hour < 12 && !minutes ? `早上 ${hour} 点` : ` ${time} `;
}

function Header({ children, close }: { children: ReactNode; close: () => void }) {
  return <div className="hd">
    {children}<span className="grow" />
    <button type="button" data-auxiliary-initial-focus aria-label="收起任务" className="ico" onClick={close}><Icon name="x" /></button>
  </div>;
}

export function PmTasks({ owner, model, selected, select, close, openSession }: {
  owner: string; model: Model; selected: string | null; select: (id: string | null) => void;
  close: () => void; openSession: (id: string) => void;
}) {
  const [query, setQuery] = useState("");
  const [kind, setKind] = useState("all");
  const [filter, setFilter] = useState<Status | "all">("all");
  const scroll = useRef(0);
  const list = useRef<HTMLDivElement>(null);
  const { tasks, loadFailed, refresh } = model;
  const task = tasks?.find(t => t.id === selected);
  useLayoutEffect(() => {
    if (!task && list.current) list.current.scrollTop = scroll.current;
  }, [task]);
  if (task) return <TaskDetails owner={owner} key={task.id} model={model} task={task} close={close} back={() => select(null)} openSession={openSession} />;
  const statuses: (Status | "all")[] = ["all", "running", "attention", "pending", "done"];
  if (tasks?.some(t => t.status === "paused") || filter === "paused") {
    if (tasks?.some(t => t.status === "pending") || filter === "pending") statuses.splice(4, 0, "paused");
    else statuses[3] = "paused";
  }
  const results = (tasks ?? []).filter(t => (filter === "all" || filter === t.status)
    && (kind === "all" || Boolean(t.schedule) === (kind === "scheduled"))
    && t.title.toLowerCase().includes(query.trim().toLowerCase()))
    .sort((a, b) => rank[a.status] - rank[b.status]);
  return <>
    <Header close={close}><b>全部任务</b>
      {tasks && <span className="num">{results.length}{results.length === tasks.length ? "" : " / " + tasks.length}</span>}
    </Header>
    <div className="row filters">
      <label className="find row">
        <Icon name="search" />
        <input aria-label="搜索任务" placeholder="搜索任务" value={query} onChange={e => setQuery(e.target.value)} />
      </label>
      <select aria-label="任务类型" value={kind} onChange={e => setKind(e.target.value)}>
        <option value="all">全部类型</option><option value="single">单次</option><option value="scheduled">定时</option>
      </select>
    </div>
    <div className="states">
      {statuses.map(s => <button key={s} type="button" aria-pressed={filter === s} onClick={() => setFilter(s)}
        className={filter === s ? "chosen" : undefined}>
        {s === "all" ? "全部" : statusNames[s]}
      </button>)}
    </div>
    <div ref={list} className="tasks overflow-auto" onScroll={e => { scroll.current = e.currentTarget.scrollTop; }}>
      {loadFailed ? <div role="alert" className="empty">无法加载任务<button type="button" className="link" onClick={() => void refresh()}>重试</button></div>
        : !tasks ? <div role="status" className="empty">正在加载任务</div>
        : !results.length ? <div className="empty">没有符合条件的任务{tasks.length > 0 &&
          <button type="button" className="link" onClick={() => { setFilter("all"); setKind("all"); setQuery(""); }}>清除筛选</button>}
        </div>
        : results.map(t => <button key={t.id} type="button" className="taskrow" onClick={() => select(t.id)}>
          <span className="grow">
            <b className="label">{t.title}</b>
            <small>{t.schedule && <><Icon name="clock" />{rule(t.schedule)} · </>}{summary(t)}</small>
          </span>
          <State status={t.status} />
        </button>)}
    </div>
  </>;
}
