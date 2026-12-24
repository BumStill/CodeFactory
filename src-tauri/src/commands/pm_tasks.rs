// SPDX-License-Identifier: Apache-2.0
//! Local Router tasks. Report configuration is not a worker or a model turn.
use crate::{errors::AppError, AppState};
use chrono::{Datelike, Days, NaiveTime, TimeZone};
use chrono_tz::Asia::Shanghai;
use serde::Serialize;
use sqlx::{Row, Sqlite, SqlitePool, Transaction};
use std::sync::LazyLock;
use tauri::State;
type Tx<'a> = Transaction<'a, Sqlite>;

pub(super) const SCHEMA: &str = "
 CREATE TABLE IF NOT EXISTS pm_report_plans(
   session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
   frequency TEXT NOT NULL CHECK(frequency IN ('daily','weekdays','monday')),
   time TEXT NOT NULL, enabled INTEGER NOT NULL, next_at INTEGER,
   last_error TEXT, ack_message_id TEXT, updated_at INTEGER NOT NULL);
 CREATE TABLE IF NOT EXISTS pm_report_deliveries(
   session_id TEXT NOT NULL REFERENCES pm_report_plans(session_id) ON DELETE CASCADE,
   day TEXT NOT NULL, sent_at INTEGER NOT NULL, message_id TEXT NOT NULL,
   PRIMARY KEY(session_id,day));";
const REPORT: &str = "weekly-report";
const PM: &str = "SELECT s.cwd FROM sessions s JOIN project_pm_sessions p ON s.id=p.session_id
 WHERE s.id=? AND s.kind='project_pm' AND p.project_identity='local-router' AND p.merged_into IS NULL";

#[derive(Serialize)]
pub struct Task {
    id: String,
    title: String,
    status: String,
    detail: String,
    project: Option<String>,
    worker_session_id: Option<String>,
    schedule: Option<Schedule>,
}
#[derive(Serialize)]
struct Schedule {
    frequency: String,
    time: String,
    timezone: &'static str,
    next_at: Option<i64>,
    enabled: bool,
    records: Vec<Record>,
    ack_message_id: Option<String>,
}
#[derive(Serialize)]
struct Record {
    at: i64,
    delivered: bool,
    report: String,
    message_id: String,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
fn label(f: &str) -> Result<&'static str, AppError> {
    match f {
        "daily" => Ok("每天"),
        "weekdays" => Ok("每个工作日"),
        "monday" => Ok("每周一"),
        _ => Err(AppError::Other("不支持该重复规则".into())),
    }
}
fn local(ms: i64) -> Result<chrono::DateTime<chrono_tz::Tz>, AppError> {
    Shanghai
        .timestamp_millis_opt(ms)
        .single()
        .ok_or_else(invalid)
}
fn invalid() -> AppError {
    AppError::Other("请使用有效的北京时间 HH:MM".into())
}
fn next_due(f: &str, time: &str, ms: i64) -> Result<i64, AppError> {
    label(f)?;
    let clock = NaiveTime::parse_from_str(time, "%H:%M").map_err(|_| invalid())?;
    if clock.format("%H:%M").to_string() != time {
        return Err(invalid());
    }
    let today = local(ms)?.date_naive();
    for add in 0..=7 {
        let day = today.checked_add_days(Days::new(add)).ok_or_else(invalid)?;
        let dow = day.weekday().num_days_from_monday();
        if f == "weekdays" && dow >= 5 || f == "monday" && dow != 0 {
            continue;
        }
        let ts = day
            .and_time(clock)
            .and_local_timezone(Shanghai)
            .single()
            .ok_or_else(invalid)?
            .timestamp_millis();
        if ts > ms {
            return Ok(ts);
        }
    }
    Err(invalid())
}

// Match explicit local delivery requests only. Questions, examples, instructions to
// implement a feature, external recipients and quoted text never configure a plan.
enum Intent {
    Set(&'static str, String),
    Weekdays,
    Pause,
    Resume,
}
fn parse(text: &str) -> Option<Intent> {
    if text.len() > 360 {
        return None;
    }
    let text = text
        .trim()
        .trim_end_matches(['。', '！', '!'])
        .replace([' ', '，', ','], "");
    match text.as_str() {
        "周末不发" | "周末不要发" | "周末不发周报" => return Some(Intent::Weekdays),
        "暂停周报" | "停止发送周报" | "取消定时周报" | "取消周报" => {
            return Some(Intent::Pause)
        }
        "恢复周报" | "恢复发送周报" => return Some(Intent::Resume),
        _ => (),
    }
    static RULE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
        r"^(?:请|帮我|请帮我|小贝)?(?:设置|改成|改为)?(工作日|每个工作日|周一到周五|周一至周五|每日|每天|每周一)(?:早上|上午|北京时间)?([0-9]{1,2}|九)(?:[:：点时]([0-9]{2})分?|点半|点|时)(?:整)?(?:给我)?(?:发送|发给我|发|推送|生成)?(?:一份|一次|本周累计|本周)?周报(?:到当前对话|给我)?(周末不发)?$"
    ).unwrap()
    });
    // A frequency correction can place the clock in a second clause.
    static CORRECTION: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
        r"^(?:每天|每日)(?:发|发送)(?:一份)?周报(?:不是每周)?[。；](?:每天|每日)?((?:早上|上午)?[0-9]{1,2}(?:点|:[0-9]{2}))[吧把]?$"
    ).unwrap()
    });
    let text = CORRECTION.replace(&text, "每天${1}发周报");
    let normalized = text.as_ref();
    let c = RULE.captures(normalized)?;
    let f = if c.get(4).is_some() {
        "weekdays"
    } else {
        match &c[1] {
            "每日" | "每天" => "daily",
            "每周一" => "monday",
            _ => "weekdays",
        }
    };
    let h = if &c[2] == "九" {
        9
    } else {
        c[2].parse::<u8>().ok()?
    };
    let m = c
        .get(3)
        .map(|v| v.as_str())
        .unwrap_or(if normalized.contains("点半") {
            "30"
        } else {
            "00"
        });
    Some(Intent::Set(f, format!("{h:02}:{m}")))
}

async fn set(tx: &mut Tx<'_>, id: &str, f: &str, time: &str, at: i64) -> Result<i64, AppError> {
    let mut next = next_due(f, time, at)?;
    // Editing the time after delivery must not promise a second report today.
    let date = local(next)?.date_naive();
    if sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM pm_report_deliveries WHERE session_id=? AND day=?)",
    )
    .bind(id)
    .bind(date)
    .fetch_one(&mut **tx)
    .await?
    {
        next = next_due(f, time, next)?;
    }
    sqlx::query("INSERT INTO pm_report_plans(session_id,frequency,time,enabled,next_at,updated_at)
        VALUES(?,?,?,1,?,?) ON CONFLICT(session_id) DO UPDATE SET frequency=excluded.frequency,
        time=excluded.time,enabled=1,next_at=excluded.next_at,last_error=NULL,updated_at=excluded.updated_at")
        .bind(id).bind(f).bind(time).bind(next).bind(at).execute(&mut **tx).await?;
    Ok(next)
}
async fn pause(tx: &mut Tx<'_>, id: &str, at: i64) -> Result<(), AppError> {
    sqlx::query("UPDATE pm_report_plans SET enabled=0,next_at=NULL,last_error=NULL,updated_at=? WHERE session_id=?")
        .bind(at).bind(id).execute(&mut **tx).await?;
    Ok(())
}

pub(super) async fn configure(
    tx: &mut Tx<'_>,
    id: &str,
    text: &str,
    at: i64,
) -> Result<Option<String>, AppError> {
    let Some(intent) = parse(text) else {
        return Ok(None);
    };
    if !sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=? AND kind='project_pm')",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await?
    {
        return Ok(None);
    }
    if sqlx::query(PM)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    let (f, time) = match intent {
        Intent::Set(f, t) => (f.to_owned(), t),
        other => {
            let prior: Option<(String, String)> =
                sqlx::query_as("SELECT frequency,time FROM pm_report_plans WHERE session_id=?")
                    .bind(id)
                    .fetch_optional(&mut **tx)
                    .await?;
            let Some((f, time)) = prior else {
                return Ok(None);
            };
            match other {
                Intent::Pause => {
                    pause(tx, id, at).await?;
                    return Ok(Some(
                        "已暂停自动发送。恢复后会从下一次计划时间开始。".into(),
                    ));
                }
                Intent::Weekdays => ("weekdays".into(), time),
                _ => (f, time),
            }
        }
    };
    set(tx, id, &f, &time, at).await?;
    Ok(Some(format!(
        "已安排好。{} {time} 我会把周报发到这个对话里。",
        label(&f)?
    )))
}

async fn report(tx: &mut Tx<'_>, cwd: &str, ms: i64) -> Result<String, AppError> {
    let now = local(ms)?;
    let offset = now.weekday().num_days_from_monday();
    let monday = now
        .date_naive()
        .checked_sub_days(Days::new(offset.into()))
        .ok_or_else(invalid)?;
    let start = monday
        .and_hms_opt(0, 0, 0)
        .ok_or_else(invalid)?
        .and_local_timezone(Shanghai)
        .single()
        .ok_or_else(invalid)?;
    let rows = sqlx::query_as::<_, (String, String, Option<String>)>(
        "SELECT o.status, substr(COALESCE(NULLIF(i.title,''),NULLIF(s.title,''),o.requested_acceptance),1,100), o.failure_code
         FROM objectives o JOIN sessions s ON s.id=o.session_id LEFT JOIN pm_work_items i ON i.worker_session_id=s.id WHERE s.cwd=? AND s.kind IN ('project','pm_worker')
         AND o.status != 'legacy_orphan' AND (CASE WHEN o.status='completed' THEN coalesce(o.completed_at,o.updated_at)
         ELSE o.updated_at END) BETWEEN ? AND ? ORDER BY o.updated_at DESC")
        .bind(cwd).bind(start.timestamp_millis()).bind(ms).fetch_all(&mut **tx).await?;
    let mut report = format!(
        "本周累计执行周报｜{monday} 00:00 至 {}（北京时间）",
        now.format("%F %R")
    );
    let mut groups: [Vec<String>; 5] = Default::default();
    let entries = rows;
    let empty = {
        if entries.is_empty() {
            report.push_str("\n本周执行目标无进展记录");
        }
        for (status, target, failure) in entries {
            match status.as_str() {
                "completed" => groups[0].push(target),
                "active" => {
                    groups[1].push(target.clone());
                    groups[3].push(format!("继续推进 {target}"));
                }
                "cancelled" => groups[2].push(format!("已取消：{target}")),
                "failed" | "waiting_system" => {
                    groups[2].push(format!("{target}（{}）", failure.unwrap_or(status)));
                    groups[3].push(format!("核查 {target} 的阻塞原因"));
                }
                _ => {
                    let reason = match status.as_str() {
                        "waiting_authorization" => "授权",
                        "waiting_business_decision" => "业务决策",
                        _ => "补充输入",
                    };
                    groups[2].push(format!("{target} 等待{reason}"));
                    groups[3].push(format!("{reason}后继续 {target}"));
                    groups[4].push(format!("{reason}：{target}"));
                }
            }
        }
        "暂无记录"
    };
    for (label, items) in ["完成", "进行中", "风险阻塞", "下一步（建议）", "待决策项"]
        .into_iter()
        .zip(groups)
    {
        report.push_str(&format!("\n{label}："));
        if items.is_empty() {
            report.push_str(empty);
        } else {
            report.push_str(&format!(
                "{} 项，{}",
                items.len(),
                items[..items.len().min(5)].join("；")
            ));
        }
    }

    Ok(report)
}

// One transaction owns both the visible message and its per-day delivery receipt.
// An interrupted commit leaves both absent, allowing the same slot to retry safely.
async fn tick(db: &SqlitePool, id: &str, at: i64) -> Result<bool, AppError> {
    let mut tx = crate::storage::db::begin_write(db).await?;
    let Some(cwd) = sqlx::query_scalar::<_, String>(PM)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
    else {
        return Ok(false);
    };
    let current:Option<(String,String,i64)>=sqlx::query_as("SELECT frequency,time,next_at FROM pm_report_plans WHERE session_id=? AND enabled=1 AND next_at<=?")
        .bind(id).bind(at).fetch_optional(&mut *tx).await?;
    let Some((f, t, _)) = current else {
        return Ok(false);
    };
    let day = local(at)?.date_naive();
    let midnight = day
        .and_hms_opt(0, 0, 0)
        .ok_or_else(invalid)?
        .and_local_timezone(Shanghai)
        .single()
        .ok_or_else(invalid)?
        .timestamp_millis();
    let due = next_due(&f, &t, midnight - 1)?;
    let sent: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pm_report_deliveries WHERE session_id=? AND day=?)",
    )
    .bind(id)
    .bind(day)
    .fetch_one(&mut *tx)
    .await?;
    let send = due <= at && !sent;
    if send {
        let body = report(&mut tx, &cwd, at).await?;
        let message = uuid::Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,completion_state,created_at) VALUES(?,?,'system',?,'turn_notice',?)")
            .bind(&message).bind(id).bind(body).bind(at).execute(&mut *tx).await?;
        sqlx::query(
            "INSERT INTO pm_report_deliveries(session_id,day,sent_at,message_id) VALUES(?,?,?,?)",
        )
        .bind(id)
        .bind(day)
        .bind(at)
        .bind(message)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE sessions SET updated_at=? WHERE id=?")
            .bind(at)
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    set(&mut tx, id, &f, &t, at).await?;
    tx.commit().await?;
    crate::agent::turn_view::changed(id);
    Ok(send)
}

async fn sweep(db: &SqlitePool, at: i64) -> Result<(), AppError> {
    let ids=sqlx::query_scalar::<_,String>("SELECT p.session_id FROM pm_report_plans p JOIN project_pm_sessions r ON p.session_id=r.session_id
        WHERE r.merged_into IS NULL AND r.project_identity='local-router' AND p.enabled=1 AND p.next_at<=? AND (p.last_error IS NULL OR p.updated_at<=?)")
        .bind(at).bind(at-300_000).fetch_all(db).await?;
    for id in ids {
        if tick(db, &id, at).await.is_err() {
            tracing::warn!("pm report delivery rolled back");
            sqlx::query("UPDATE pm_report_plans SET last_error='本次周报未送达。系统将在五分钟后自动核对送达记录并补发。',updated_at=? WHERE session_id=? AND enabled=1 AND next_at<=?")
                .bind(at).bind(&id).bind(at).execute(db).await?;
            crate::agent::turn_view::changed(&id);
        }
    }
    Ok(())
}
pub(crate) fn start(db: SqlitePool) {
    tauri::async_runtime::spawn(async move {
        loop {
            if db.is_closed() {
                break;
            }
            if sweep(&db, now()).await.is_err() {
                tracing::warn!("pm report schedule check failed; retrying")
            }
            tokio::time::sleep(std::time::Duration::from_secs(20)).await;
        }
    });
}

async fn list(
    db: &SqlitePool,
    id: &str,
    live: &std::collections::HashSet<String>,
) -> Result<Vec<Task>, AppError> {
    if sqlx::query(PM).bind(id).fetch_optional(db).await?.is_none() {
        return Err(AppError::Other("请在当前小贝中查看任务".into()));
    }
    let mut tasks = vec![];
    if let Some(row) = sqlx::query("SELECT * FROM pm_report_plans WHERE session_id=?")
        .bind(id)
        .fetch_optional(db)
        .await?
    {
        let f: String = row.try_get("frequency")?;
        let t: String = row.try_get("time")?;
        let next: Option<i64> = row.try_get("next_at")?;
        let enabled: bool = row.try_get("enabled")?;
        let error: Option<String> = row.try_get("last_error")?;
        let desc = match next {
            Some(at) => format!("下次 {}", local(at)?.format("%m月%d日 %H:%M")),
            None => "已暂停".into(),
        };
        let mut records = vec![];
        if error.is_some() {
            records.push(Record {
                at: next.unwrap_or_default(),
                delivered: false,
                report: String::new(),
                message_id: String::new(),
            })
        }
        for record in sqlx::query("SELECT sent_at,message_id,m.content FROM pm_report_deliveries d JOIN messages m ON m.id=d.message_id AND m.session_id=d.session_id WHERE d.session_id=? ORDER BY sent_at DESC LIMIT 60").bind(id).fetch_all(db).await?{
            records.push(Record{at:record.try_get("sent_at")?,delivered:true,report:record.try_get("content")?,message_id:record.try_get("message_id")?})
        }
        tasks.push(Task {
            id: REPORT.into(),
            title: match f.as_str() {
                "monday" => "每周一周报",
                "weekdays" => "工作日周报",
                _ => "每日周报",
            }
            .into(),
            status: if !enabled {
                "paused"
            } else if error.is_some() {
                "attention"
            } else {
                "pending"
            }
            .into(),
            detail: format!("{} {} · {}", label(&f)?, t, error.unwrap_or(desc)),
            project: None,
            worker_session_id: None,
            schedule: Some(Schedule {
                frequency: f,
                time: t,
                timezone: "Asia/Shanghai",
                next_at: next,
                enabled,
                records,
                ack_message_id: row.try_get("ack_message_id")?,
            }),
        });
    }
    for r in sqlx::query("SELECT i.id,i.title,i.status,i.repo,i.worker_session_id,t.state,
      EXISTS(SELECT 1 FROM permission_intents a WHERE a.session_id=i.worker_session_id AND a.status='pending') AS approval,
      EXISTS(SELECT 1 FROM pm_decisions d WHERE d.pm_session_id=i.pm_session_id AND d.work_item_id=i.id AND d.status='pending') AS decision
      FROM pm_work_items i LEFT JOIN thin_session_state t ON t.session_id=i.worker_session_id
      WHERE i.pm_session_id=? ORDER BY i.updated_at DESC,i.id").bind(id).fetch_all(db).await?{
        let worker:Option<String>=r.try_get("worker_session_id")?;
        let state:Option<String>=r.try_get("state")?;
        let (status,desc)=match r.try_get::<&str,_>("status")?{
            "done"=>("done","已完成"),
            "failed"=>("attention","执行失败"),
            "review"=>("attention","等待审核"),
            "blocked"=>("attention","任务受阻"),
            _ if r.try_get::<bool,_>("approval")?=>("attention","等待审批"),
            _ if r.try_get::<bool,_>("decision")? || state.as_deref()==Some("waiting_user")=>("attention","等待处理"),
            "running" if worker.as_ref().is_some_and(|w|live.contains(w))=>("running","正在执行"),
            "running" if state.as_deref()==Some("waiting_wake")=>("pending","等待唤醒"),
            "running" if state.as_deref()==Some("ended")=>("attention","执行已结束，等待核对结果"),
            _=>("pending","等待执行"),
        };
        let project = r.try_get::<&str, _>("repo")?
            .rsplit(['/', '\\']).find(|s| !s.is_empty()).map(String::from);
        tasks.push(Task {
            id: r.try_get("id")?,
            title: r.try_get("title")?,
            status: status.into(),
            detail: desc.into(),
            project,
            worker_session_id: worker,
            schedule: None,
        });
    }
    tasks.sort_by_key(|task| match task.status.as_str() {
        "attention" => 0,
        "running" => 1,
        "pending" => 2,
        "paused" => 3,
        _ => 4,
    });
    Ok(tasks)
}

#[tauri::command]
pub async fn pm_task_list(
    session_id: String,
    state: State<'_, AppState>,
) -> Result<Vec<Task>, AppError> {
    let db = state.db.read().await.clone();
    let live = state
        .chat_cancels
        .lock()
        .await
        .iter()
        .filter_map(|(id, c)| {
            let view = c.view.lock().unwrap_or_else(|e| e.into_inner());
            (!c.cancel.load(std::sync::atomic::Ordering::SeqCst)
                && matches!(*view, crate::agent::turn_view::TurnView::Running { .. }))
            .then(|| id.clone())
        })
        .collect();
    list(&db, &session_id, &live).await
}

async fn change(
    db: &SqlitePool,
    id: &str,
    action: &str,
    frequency: Option<&str>,
    time: Option<&str>,
    at: i64,
) -> Result<(), AppError> {
    let mut tx = crate::storage::db::begin_write(db).await?;
    if sqlx::query(PM)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .is_none()
    {
        return Err(invalid());
    }
    let (f, t, failed, enabled): (String, String, bool, bool) = sqlx::query_as(
        "SELECT frequency,time,last_error IS NOT NULL,enabled FROM pm_report_plans WHERE session_id=?",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    match action {
        "pause" => pause(&mut tx, id, at).await?,
        "resume" if !enabled => {
            set(&mut tx, id, &f, &t, at).await?;
        }
        "edit" => {
            set(
                &mut tx,
                id,
                frequency.ok_or_else(invalid)?,
                time.ok_or_else(invalid)?,
                at,
            )
            .await?;
            if !enabled {
                pause(&mut tx, id, at).await?;
            }
        }
        "deliver_due" if failed && enabled => {
            tx.rollback().await?;
            tick(db, id, at).await?;
            return Ok(());
        }
        _ => return Err(AppError::Other("计划状态已变化".into())),
    }
    tx.commit().await?;
    crate::agent::turn_view::changed(id);
    Ok(())
}
#[tauri::command]
pub async fn pm_task_change(
    session_id: String,
    task_id: String,
    action: String,
    frequency: Option<String>,
    time: Option<String>,
    state: State<'_, AppState>,
) -> Result<Vec<Task>, AppError> {
    if task_id != REPORT {
        return Err(AppError::Other("无法变更该任务".into()));
    }
    let db = state.db.read().await.clone();
    change(
        &db,
        &session_id,
        &action,
        frequency.as_deref(),
        time.as_deref(),
        now(),
    )
    .await?;
    pm_task_list(session_id, state).await
}

pub(super) async fn acknowledge(
    tx: &mut Tx<'_>,
    id: &str,
    root: &str,
    objective: &mut crate::agent::objective::ObjectiveSnapshot,
    text: &str,
    at: i64,
) -> Result<(), AppError> {
    use crate::agent::objective::{transition_objective_in_tx, DecisionType, ObjectiveStatus};
    let message = uuid::Uuid::new_v4().to_string();
    let changed=transition_objective_in_tx(tx,&objective.id,"local_router","local_schedule_receipt",at,
        sqlx::query("UPDATE objectives SET status=?,decision_type=?,reached_acceptance=requested_acceptance,revision=revision+1,requires_user_action=0,
        recovery_owner=NULL,remediation_id=NULL,lease_owner=NULL,lease_expires_at=NULL,next_observation_at=NULL,
        completed_at=?,updated_at=?,evidence_ref=? WHERE id=? AND session_id=? AND root_turn_id=? AND revision=? AND status='active' AND revision=1 AND lease_owner IS NULL AND recovery_owner='objective-supervisor:chat'")
        .bind(ObjectiveStatus::Completed.as_str()).bind(DecisionType::Complete.as_str())
        .bind(at).bind(at).bind(&message).bind(&objective.id).bind(id).bind(root).bind(objective.revision)).await?;
    if changed != 1 {
        return Err(AppError::Other("周报设置未提交，当前会话已变化".into()));
    }
    objective.recovery_owner = None;
    objective.next_observation_at = None;
    objective.status = ObjectiveStatus::Completed;
    objective.reached_acceptance = Some(objective.requested_acceptance.clone());
    objective.decision_type = DecisionType::Complete;
    objective.revision += 1;
    objective.completed_at = Some(at);
    objective.updated_at = at;
    objective.evidence_ref = Some(message.clone());
    sqlx::query(
        "INSERT INTO messages(id,session_id,role,content,created_at) VALUES(?,?,'assistant',?,?)",
    )
    .bind(&message)
    .bind(id)
    .bind(text)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    sqlx::query("UPDATE pm_report_plans SET ack_message_id=? WHERE session_id=?")
        .bind(&message)
        .bind(id)
        .execute(&mut **tx)
        .await?;
    sqlx::query("UPDATE chat_turn_state SET status='completed',phase='finalizing',completed_at=?,updated_at=?,objective_revision=?,
     terminal_reason='completed',recent_activity_kind='thin_ended',recent_activity_label='已结束' WHERE session_id=? AND root_turn_id=?")
        .bind(at).bind(at).bind(objective.revision).bind(id).bind(root).execute(&mut **tx).await?;
    sqlx::query("INSERT INTO thin_session_state(session_id,state,reason,outcome_location,updated_at) VALUES(?,'ended','已完成','当前对话',?)
     ON CONFLICT(session_id) DO UPDATE SET state='ended',reason='已完成',outcome_location='当前对话',updated_at=excluded.updated_at,
      waiting_for=NULL,wake_source=NULL,question=NULL,failure_signature=NULL,consecutive_failures=0")
     .bind(id).bind(at).execute(&mut **tx).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn at(s: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(s)
            .unwrap()
            .timestamp_millis()
    }
    const DAY: i64 = 86_400_000;
    async fn seed(db: &SqlitePool, at: i64) -> String {
        let id =
            crate::commands::pm_runtime::ensure_project_pm(db, "/demo", "offline", "standard", 2)
                .await
                .unwrap()
                .session_id;
        let mut tx = crate::storage::db::begin_write(db).await.unwrap();
        let ack = configure(&mut tx, &id, "每天上午九点发周报", at)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ack, "已安排好。每天 09:00 我会把周报发到这个对话里。");
        configure(&mut tx, &id, "周末不要发", at)
            .await
            .unwrap()
            .unwrap();
        tx.commit().await.unwrap();
        id
    }
    #[test]
    fn dot046_scope_and_calendar() {
        for invalid in [
            "做一个每天9点发周报的功能",
            "每天9点发周报吗？",
            "每天9点发周报给客户",
            "不要每天9点发周报",
            "举例：每天9点发周报",
            "每天9点发周报到外部群",
        ] {
            assert!(parse(invalid).is_none(), "{invalid}");
        }
        assert!(
            matches!(parse("每日发送周报。上午8点吧"),Some(Intent::Set("daily",t)) if t=="08:00")
        );
        assert!(
            matches!(parse("周一到周五 09:25 发送周报"),Some(Intent::Set("weekdays",t)) if t=="09:25")
        );
        let fri = at("2027-01-01T09:00:00+08:00");
        assert_eq!(next_due("weekdays", "09:00", fri).unwrap(), fri + 3 * DAY);
        assert_eq!(next_due("daily", "09:00", fri).unwrap(), fri + DAY);
        assert_eq!(
            next_due("monday", "09:00", fri + 3 * DAY).unwrap(),
            fri + 10 * DAY
        );
        for time in ["24:00", "01:60", "9:90", "-1:05"] {
            assert!(next_due("daily", time, fri).is_err());
        }
    }
    // Re-enter only this libtest case, never the desktop executable.
    #[tokio::test]
    async fn dot046_scheduler_process_restart() {
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let child_phase = std::env::var("DOT046_PHASE").ok();
        let root = if child_phase.is_some() {
            std::env::current_dir().unwrap()
        } else {
            dir.path().to_owned()
        };
        let url = format!("sqlite://{}?mode=rwc", root.join("isolated-046.db").display());
        if let Some(phase) = child_phase {
            assert!(matches!(phase.as_str(), "seed" | "restart" | "replay"));
            assert!(root.join("fixture-046").is_file());
            let db = crate::storage::db::connect(&url).await.unwrap();
            if phase == "seed" {
                let id = seed(&db, now()).await;
                let mut tx = crate::storage::db::begin_write(&db).await.unwrap();
                set(&mut tx, &id, "daily", "00:00", now() - DAY).await.unwrap();
                tx.commit().await.unwrap();
                db.close().await;
                std::fs::write(root.join("seeded"), id).unwrap();
                return;
            }
            let id = std::fs::read_to_string(root.join("seeded")).unwrap();
            let due: i64 = sqlx::query_scalar("SELECT next_at FROM pm_report_plans WHERE session_id=?")
                .bind(&id).fetch_one(&db).await.unwrap();
            assert!(due <= now());
            // Exercise the production scheduler, not a direct tick or sweep.
            super::start(db.clone());
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let next: i64 = sqlx::query_scalar("SELECT next_at FROM pm_report_plans WHERE session_id=?")
                        .bind(&id).fetch_one(&db).await.unwrap();
                    if next > due {
                        assert_eq!(next, due + DAY);
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }).await.expect("automatic scheduler never advanced the due slot");
            db.close().await;
            std::fs::write(root.join(phase), due.to_string()).unwrap();
            return;
        }
        std::fs::write(root.join("fixture-046"), b"synthetic").unwrap();
        let run = |phase: &str| {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .current_dir(&root).env("DOT046_PHASE", phase)
                .args(["--exact", "commands::pm_tasks::tests::dot046_scheduler_process_restart", "--nocapture"])
                .status().unwrap();
            assert!(status.success(), "child {phase} failed");
        };
        run("seed");
        let id = std::fs::read_to_string(root.join("seeded")).unwrap();
        for phase in ["restart", "replay"] {
            run(phase);
            let due: i64 = std::fs::read_to_string(root.join(phase)).unwrap().parse().unwrap();
            let db = crate::storage::db::connect(&url).await.unwrap();
            let counts: (i64,i64,i64) = sqlx::query_as("SELECT (SELECT count(*) FROM messages WHERE completion_state='turn_notice'), (SELECT count(*) FROM pm_report_deliveries), (SELECT count(*) FROM pm_report_deliveries d JOIN messages m ON m.id=d.message_id AND m.session_id=d.session_id WHERE d.session_id=? AND d.day=? AND m.role='system' AND m.completion_state='turn_notice' AND m.created_at=d.sent_at AND d.sent_at>=?)")
                .bind(&id).bind(local(due).unwrap().date_naive()).bind(due).fetch_one(&db).await.unwrap();
            assert_eq!(counts, (1,1,1));
            if phase == "restart" {
                // Re-present the same due slot; a skipped startup must not pass.
                sqlx::query("UPDATE pm_report_plans SET next_at=? WHERE session_id=?")
                    .bind(due).bind(&id).execute(&db).await.unwrap();
            }
            db.close().await;
        }
    }

    #[tokio::test]
    async fn dot046_restart_two_ticks_one_delivery_and_no_weekend() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("demo.db").display());
        let db = crate::storage::db::connect(&url).await.unwrap();
        let fri = at("2027-01-01T09:00:00+08:00");
        let id = seed(&db, fri - 10_000).await;
        assert!(!tick(&db, &id, fri - 1).await.unwrap());
        db.close().await;
        let db = crate::storage::db::connect(&url).await.unwrap();
        let (a, b) = tokio::join!(tick(&db, &id, fri), tick(&db, &id, fri));
        assert_ne!(a.unwrap(), b.unwrap());
        db.close().await;
        let db = crate::storage::db::connect(&url).await.unwrap();
        for t in [fri + 3600000, fri + DAY, fri + DAY * 2, fri + DAY * 3 - 1] {
            sweep(&db, t).await.unwrap();
        }
        let tasks = list(&db, &id, &Default::default()).await.unwrap();
        assert_eq!(tasks.len(), 1);
        let plan = tasks[0].schedule.as_ref().unwrap();
        assert_eq!(plan.next_at, Some(fri + 3 * DAY));
        assert_eq!(plan.records.len(), 1);
        assert!(plan.records[0].report.contains("无进展记录"));
        sweep(&db, fri + 3 * DAY + 60000).await.unwrap();
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM messages WHERE completion_state='turn_notice'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(n, 2);
    }
    #[tokio::test]
    async fn dot046_rollback_retry_pause_edit_and_isolation() {
        let db = crate::storage::db::connect("sqlite::memory:")
            .await
            .unwrap();
        let at = at("2027-02-01T09:00:00+08:00");
        let id = seed(&db, at - 60000).await;
        assert!(change(&db, "foreign", "pause", None, None, at)
            .await
            .is_err());
        sqlx::query("CREATE TRIGGER fail_send BEFORE INSERT ON pm_report_deliveries BEGIN SELECT RAISE(ABORT,'demo failure'); END").execute(&db).await.unwrap();
        sweep(&db, at).await.unwrap();
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM messages")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(n, 0);
        assert_eq!(
            list(&db, &id, &Default::default()).await.unwrap()[0].status,
            "attention"
        );
        sqlx::query("DROP TRIGGER fail_send")
            .execute(&db)
            .await
            .unwrap();
        // The timer recovers without a user message or button click.
        sweep(&db, at + 299_999).await.unwrap();
        assert_eq!(
            list(&db, &id, &Default::default()).await.unwrap()[0].status,
            "attention"
        );
        sweep(&db, at + 300_000).await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pm_report_deliveries")
                .fetch_one(&db)
                .await
                .unwrap(),
            1
        );
        assert!(change(&db, &id, "deliver_due", None, None, at + 300_001)
            .await
            .is_err());
        change(&db, &id, "pause", None, None, at + 3).await.unwrap();
        assert!(!tick(&db, &id, at + DAY).await.unwrap());
        change(&db, &id, "resume", None, None, at + DAY + 1)
            .await
            .unwrap();
        change(&db, &id, "edit", Some("daily"), Some("10:00"), at + DAY + 2)
            .await
            .unwrap();
        assert!(tick(&db, &id, at + DAY + 3600000).await.unwrap());
        sqlx::query("UPDATE sessions SET kind='project_pm_archived' WHERE id=?")
            .bind(&id)
            .execute(&db)
            .await
            .unwrap();
        assert!(!tick(&db, &id, at + 2 * DAY + 3600000).await.unwrap());
    }

    #[tokio::test]
    async fn dot046_no_phantom_worker_and_one_plan_for_edits() {
        let db = crate::storage::db::connect("sqlite::memory:")
            .await
            .unwrap();
        let at = at("2027-02-01T09:00:00+08:00");
        let id = seed(&db, at - 1).await;
        sqlx::query("INSERT INTO pm_work_items(id,pm_session_id,client_key,title,status,worker_session_id,created_at,updated_at)
            VALUES('demo',?,'k','任务','running','worker',1,1)").bind(&id).execute(&db).await.unwrap();
        let tasks = list(&db, &id, &Default::default()).await.unwrap();
        assert_eq!(tasks.len(), 2);
        assert!(tasks.iter().all(|t| t.status == "pending"));
        let live = std::collections::HashSet::from(["worker".to_owned()]);
        sqlx::query("UPDATE pm_work_items SET repo='/private/demo' WHERE id='demo'")
            .execute(&db)
            .await
            .unwrap();
        let tasks = list(&db, &id, &live).await.unwrap();
        assert_eq!(serde_json::to_value(&tasks).unwrap()[0]["project"], "demo");
        assert_eq!(tasks[0].status, "running");
        sqlx::query("INSERT INTO pm_decisions(id,pm_session_id,work_item_id,summary,status,created_at) VALUES('a',?,'demo','test','pending',2)").bind(&id).execute(&db).await.unwrap();
        assert_eq!(list(&db, &id, &live).await.unwrap()[0].status, "attention");
        sweep(&db, at).await.unwrap();
        change(&db, &id, "edit", Some("daily"), Some("12:00"), at + 1)
            .await
            .unwrap();
        let tasks = list(&db, &id, &live).await.unwrap();
        assert_eq!(
            tasks[1].schedule.as_ref().unwrap().next_at,
            Some(at + DAY + 10800000)
        );
        change(&db, &id, "pause", None, None, at + 2).await.unwrap();
        change(&db, &id, "edit", Some("monday"), Some("08:30"), at + 3)
            .await
            .unwrap();
        let tasks = list(&db, &id, &live).await.unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[1].status, "paused");
        assert_eq!(tasks[1].schedule.as_ref().unwrap().next_at, None);
    }
}
