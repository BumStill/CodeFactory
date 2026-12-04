// SPDX-License-Identifier: Apache-2.0
//! 四态由运行事实推导，thin_session_state 只作投影。
use sqlx::SqlitePool;
use super::thin_state::{SessionState, ThinState};
use crate::util::no_window::NoWindow;

async fn has_table(db: &SqlitePool, name: &str) -> sqlx::Result<bool> {
    Ok(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?")
        .bind(name).fetch_one(db).await? != 0)
}

/// 外部事实是有时效的观测，不在 derive_state 中访问网络。
async fn ensure_external(db: &SqlitePool) -> sqlx::Result<()> {
    sqlx::query("CREATE TABLE IF NOT EXISTS thin_external_observations(session_id TEXT PRIMARY KEY,pr_number INTEGER NOT NULL,ceiling TEXT NOT NULL,observed_at INTEGER NOT NULL DEFAULT 0,completed_reason TEXT,closeout_queued INTEGER NOT NULL DEFAULT 0,merged_at INTEGER)")
        .execute(db).await?;
    // M146：历史库没有 merged_at；用它判定「合并之后是否已经收尾过」。
    if !has_column(db, "thin_external_observations", "merged_at").await? {
        sqlx::query("ALTER TABLE thin_external_observations ADD COLUMN merged_at INTEGER")
            .execute(db).await?;
    }
    if !has_column(db, "thin_external_observations", "next_check_at").await? {
        sqlx::query("ALTER TABLE thin_external_observations ADD COLUMN next_check_at INTEGER NOT NULL DEFAULT 0")
            .execute(db).await?;
    }
    for column in ["failure_keys", "release_run_id"] {
        if !has_column(db, "thin_external_observations", column).await? {
            let ty = if column == "release_run_id" { "INTEGER" } else { "TEXT" };
            sqlx::query(&format!("ALTER TABLE thin_external_observations ADD COLUMN {column} {ty}"))
                .execute(db).await?;
        }
    }
    sqlx::query("CREATE TABLE IF NOT EXISTS thin_pr_failure_wakes(session_id TEXT NOT NULL,pr_number INTEGER NOT NULL,event_key TEXT NOT NULL,PRIMARY KEY(session_id,pr_number,event_key))")
        .execute(db).await?;
    Ok(())
}

async fn has_column(db: &SqlitePool, table: &str, column: &str) -> sqlx::Result<bool> {
    let rows: Vec<(String,)> = sqlx::query_as(&format!("SELECT name FROM pragma_table_info('{table}')"))
        .fetch_all(db).await?;
    Ok(rows.iter().any(|row| row.0 == column))
}

/// M158/R3：用户可见的文案里不得出现内部状态词（唤醒源 / 外部事项 / 状态名）。
fn has_internal_wording(text: &str) -> bool {
    ["唤醒源", "外部事项", "waiting_user", "waiting_wake"]
        .iter()
        .any(|token| text.contains(token))
}

/// M158/R2：系统自己盯着的等待。外部对象之外，后台任务 / 定时唤醒这类系统
/// 占位等待同样不属于用户的决定——它只能由系统心跳跟进或结束，不能问用户。
fn is_system_followed(what: &str) -> bool {
    // M197：执行者缺失/回合中断这类由系统自己恢复的占位等待（「系统自动重试/自愈：…」）
    // 也必须算系统自己推进；否则重启对账会把「不确定的 running 投影」误判成要用户决定。
    super::thin::is_external_object(what)
        || what.contains("后台任务")
        || what.contains("定时唤醒")
        || what.contains("系统自动重试")
        || what.contains("系统周期")
}

/// 从一段会话事实里认最后一个 PR 号：`/pull/<n>` 链接，或「PR #<n>」叙述。
fn last_pr_number(text: &str) -> Option<i64> {
    let mut number = None;
    let mut rest = text;
    while let Some(at) = rest.find("/pull/") {
        let tail = &rest[at + "/pull/".len()..];
        let digits: String = tail.chars().take_while(|ch| ch.is_ascii_digit()).collect();
        if let Ok(found) = digits.parse::<i64>() {
            number = Some(found);
        }
        rest = tail;
    }
    if number.is_some() {
        return number;
    }
    let has_pr_word = text.to_lowercase().contains("pr");
    if !has_pr_word {
        return None;
    }
    let mut rest = text;
    while let Some(at) = rest.find('#') {
        let tail = &rest[at + 1..];
        let digits: String = tail.chars().take_while(|ch| ch.is_ascii_digit()).collect();
        if let Ok(found) = digits.parse::<i64>() {
            number = Some(found);
        }
        rest = tail;
    }
    number
}

/// M206: PR identity never comes from transcript text. Only an explicit
/// delivery receipt or a head-branch lookup may establish ownership.
async fn discovered_pr(db: &SqlitePool, session: &str) -> sqlx::Result<Option<i64>> {
    if !has_table(db, "execution_workspaces").await? { return Ok(None); }
    let workspace: Option<(String, String)> = sqlx::query_as("SELECT repo_root,branch_name FROM execution_workspaces WHERE session_id=? AND state<>'closed' ORDER BY updated_at DESC LIMIT 1")
        .bind(session).fetch_optional(db).await?;
    let Some((cwd, branch)) = workspace else { return Ok(None); };
    let output = tokio::task::spawn_blocking(move || observe_command(&cwd, &["pr", "list", "--head", &branch, "--state", "all", "--json", "number,headRefName", "--limit", "20"]).map(|output| (output, branch))).await.ok().flatten();
    let Some((output, branch)) = output else { return Ok(None); };
    let rows: serde_json::Value = serde_json::from_str(&output).unwrap_or_default();
    let found: Vec<i64> = rows.as_array().into_iter().flatten().filter(|row| row["headRefName"].as_str() == Some(branch.as_str())).filter_map(|row| row["number"].as_i64()).collect();
    Ok((found.len() == 1).then(|| found[0]))
}

/// Quarantine only the legacy synthetic `pr-N` association marker. The
/// original rows remain in an append-only archive; transcript history is untouched.
async fn clear_text_pr_association(db: &SqlitePool, session: &str) -> sqlx::Result<()> {
    if !has_table(db, "thin_delivery_refs").await? { return Ok(()); }
    let legacy: Option<i64> = sqlx::query_scalar("SELECT pr_number FROM thin_delivery_refs WHERE session_id=? AND branch='pr-' || pr_number")
        .bind(session).fetch_optional(db).await?;
    let Some(number) = legacy else { return Ok(()); };
    // A matching real workspace branch is explicit ownership, not text inference.
    if has_table(db, "execution_workspaces").await? {
        let owned: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM execution_workspaces WHERE session_id=? AND branch_name=?")
            .bind(session).bind(format!("pr-{number}")).fetch_one(db).await?;
        if owned > 0 { return Ok(()); }
    }
    ensure_external(db).await?;
    let has_wakes = has_table(db, "wakeup_schedules").await?;
    let mut tx = crate::storage::db::begin_write(db).await?;
    sqlx::query("CREATE TABLE IF NOT EXISTS thin_invalid_pr_history(session_id TEXT,pr_number INTEGER,ref_json TEXT,observation_json TEXT,archived_at INTEGER,PRIMARY KEY(session_id,pr_number))").execute(&mut *tx).await?;
    sqlx::query("INSERT OR IGNORE INTO thin_invalid_pr_history SELECT ref.session_id,ref.pr_number,json_object('branch',ref.branch,'ceiling',ref.ceiling),json_object('completed_reason',observation.completed_reason,'observed_at',observation.observed_at,'closeout_queued',observation.closeout_queued,'ceiling',observation.ceiling,'merged_at',observation.merged_at,'next_check_at',observation.next_check_at),? FROM thin_delivery_refs ref LEFT JOIN thin_external_observations observation ON observation.session_id=ref.session_id AND observation.pr_number=ref.pr_number WHERE ref.session_id=? AND ref.branch='pr-' || ref.pr_number")
        .bind(chrono::Utc::now().timestamp_millis()).bind(session).execute(&mut *tx).await?;
    sqlx::query("DELETE FROM thin_external_observations WHERE session_id=? AND pr_number=?").bind(session).bind(number).execute(&mut *tx).await?;
    sqlx::query("DELETE FROM thin_delivery_refs WHERE session_id=? AND branch='pr-' || pr_number").bind(session).execute(&mut *tx).await?;
    if has_wakes {
        for prefix in ["thin-repair", "thin-closeout"] {
            sqlx::query("UPDATE wakeup_schedules SET status='cancelled' WHERE session_id=? AND id=? AND status='pending'")
                .bind(session).bind(format!("{prefix}-{session}-{number}")).execute(&mut *tx).await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

/// M158/R1+R2：授权交付会话开出 PR 后，系统**自己**登记 PR 监视。
/// 先认已有的交付引用；没有时从会话事实里认领 PR 链接，登记默认交付引用
/// （ceiling: merged）并建立观测行，让既有心跳（≥180 秒、遵守 GitHub 配额
/// 策略）立刻接管。这件事绝不再升级成「请选择继续监视或结束任务」。
pub(crate) async fn ensure_pr_monitor(db: &SqlitePool, session: &str) -> sqlx::Result<Option<i64>> {
    clear_text_pr_association(db, session).await?;
    if !has_table(db, "thin_delivery_refs").await? {
        return Ok(None);
    }
    let delivered: Option<(i64, String, String)> = if has_table(db, "tool_calls").await? {
        let rows: Vec<(String,)> = sqlx::query_as("SELECT tool.result FROM tool_calls tool JOIN messages message ON message.id=tool.message_id WHERE message.session_id=? AND tool.tool_name='deliver_changes' AND tool.result IS NOT NULL ORDER BY tool.created_at DESC LIMIT 20")
            .bind(session).fetch_all(db).await?;
        rows.iter().find_map(|(raw,)| {
            let value: serde_json::Value = serde_json::from_str(raw).ok()?;
            let number = value["pr_number"].as_i64()?;
            let branch = value["branch"].as_str()?.to_string();
            let ceiling = value["effective_ceiling"].as_str().unwrap_or("ThroughMerge").to_string();
            Some((number, branch, ceiling))
        })
    } else { None };
    if let Some((number, branch, ceiling)) = delivered {
        // Actual delivery evidence wins over the session's registered worktree
        // branch (including taking over another session's PR).
        sqlx::query("INSERT INTO thin_delivery_refs(session_id,branch,pr_number,ceiling) VALUES (?,?,?,?) ON CONFLICT(session_id) DO UPDATE SET branch=excluded.branch,pr_number=excluded.pr_number,ceiling=excluded.ceiling WHERE thin_delivery_refs.pr_number<>excluded.pr_number OR thin_delivery_refs.branch<>excluded.branch OR thin_delivery_refs.ceiling<>excluded.ceiling")
            .bind(session).bind(branch).bind(number).bind(ceiling).execute(db).await?;
    }
    let existing: Option<(i64, String)> =
        sqlx::query_as("SELECT pr_number,ceiling FROM thin_delivery_refs WHERE session_id=?")
            .bind(session)
            .fetch_optional(db)
            .await?;
    let (number, ceiling) = match existing {
        Some(found) => found,
        None => match discovered_pr(db, session).await? {
            Some(number) => {
                let branch: String = sqlx::query_scalar("SELECT branch_name FROM execution_workspaces WHERE session_id=? AND state<>'closed' ORDER BY updated_at DESC LIMIT 1")
                    .bind(session).fetch_one(db).await?;
                sqlx::query(
                    "INSERT INTO thin_delivery_refs (session_id,branch,pr_number,ceiling) VALUES (?,?,?,'ThroughMerge') ON CONFLICT(session_id) DO NOTHING",
                )
                .bind(session)
                .bind(branch)
                .bind(number)
                .execute(db)
                .await?;
                (number, "ThroughMerge".to_string())
            }
            None => return Ok(None),
        },
    };
    ensure_external(db).await?;
    sqlx::query(
        "INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,closeout_queued) VALUES (?,?,?,0,0) ON CONFLICT(session_id) DO UPDATE SET pr_number=excluded.pr_number,ceiling=excluded.ceiling,observed_at=0,completed_reason=NULL,closeout_queued=0,merged_at=NULL,release_run_id=NULL WHERE thin_external_observations.pr_number<>excluded.pr_number OR thin_external_observations.ceiling<>excluded.ceiling",
    )
    .bind(session)
    .bind(number)
    .bind(&ceiling)
    .execute(db)
    .await?;
    Ok(Some(number))
}

fn completion_reason(pr: &serde_json::Value, ceiling: &str, released: bool, number: i64) -> Option<String> {
    if pr["state"] == "OPEN" {
        let green = pr["statusCheckRollup"].as_array().is_some_and(|checks| {
            !checks.is_empty() && checks.iter().all(|check| {
                check["state"] == "SUCCESS" || (check["status"] == "COMPLETED"
                    && matches!(check["conclusion"].as_str(), Some("SUCCESS" | "NEUTRAL" | "SKIPPED")))
            })
        });
        return green.then(|| format!("PR #{number} 检查已全绿"));
    }
    let terminal = pr["state"] == "MERGED";
    if !terminal || (matches!(ceiling, "ThroughRelease" | "through_release") && !released) {
        return None;
    }
    Some(format!("PR #{number} 已合并"))
}

fn published_release_tag(release: &serde_json::Value) -> Option<&str> {
    if release["draft"] != false || !release["published_at"].is_string() {
        return None;
    }
    release["tag_name"].as_str().filter(|tag| !tag.is_empty())
}

fn completed_release_run(runs: &serde_json::Value, tag: &str) -> Option<u64> {
    let title = format!("Release {tag}");
    let mut matching = runs.as_array()?.iter().filter(|run| run["displayTitle"].as_str() == Some(title.as_str()));
    let run = matching.next()?;
    if matching.next().is_some() || run["status"] != "completed" || run["conclusion"] != "success" {
        return None;
    }
    run["databaseId"].as_u64().filter(|id| *id > 0)
}

#[cfg(test)]
#[test]
fn m314_release_wait_requires_a_single_completed_exact_run() {
    let tag = "v1.158.0";
    let mut release = serde_json::json!({"tag_name":tag,"draft":true,"published_at":null});
    assert_eq!(published_release_tag(&release), None);
    release["draft"] = false.into();
    release["published_at"] = "2026-12-03T04:00:00Z".into();
    assert_eq!(published_release_tag(&release), Some(tag));
    let mut runs = serde_json::json!([
        {"databaseId":314,"displayTitle":"Release v1.158.0","status":"in_progress","conclusion":""},
        {"databaseId":315,"displayTitle":"Release v1.159.0","status":"completed","conclusion":"success"}
    ]);
    assert_eq!(completed_release_run(&runs, tag), None);
    runs[0]["status"] = "completed".into();
    runs[0]["conclusion"] = "success".into();
    assert_eq!(completed_release_run(&runs, tag), Some(314));
    runs[1]["displayTitle"] = "Release v1.158.0".into();
    assert_eq!(completed_release_run(&runs, tag), None);
}

fn observe_pr_and_release(
    ceiling: &str, observe: impl Fn(&[&str]) -> Option<String>, number: i64,
) -> Option<(serde_json::Value, Option<u64>)> {
    let pr: serde_json::Value = serde_json::from_str(&observe(&["pr", "view", &number.to_string(), "--json", "state,headRefOid,comments,mergeCommit,mergedAt,mergeable,mergeStateStatus,labels,statusCheckRollup"])?).ok()?;
    let run = (|| {
        if !matches!(ceiling, "ThroughRelease" | "through_release") || pr["state"] != "MERGED" { return None; }
        let sha = pr["mergeCommit"]["oid"].as_str().filter(|sha| valid_merge_sha(sha))?;
        let release: serde_json::Value = serde_json::from_str(&observe(&["api", "repos/{owner}/{repo}/releases/latest"])?).ok()?;
        let tag = published_release_tag(&release)?;
        let comparison: serde_json::Value = serde_json::from_str(&observe(&["api", &format!("repos/{{owner}}/{{repo}}/compare/{sha}...{tag}")])?).ok()?;
        if !matches!(comparison["status"].as_str(), Some("ahead" | "identical")) { return None; }
        let runs = serde_json::from_str(&observe(&["run", "list", "--workflow", "release.yml", "--limit", "20", "--json", "databaseId,displayTitle,status,conclusion"])?).ok()?;
        let id = completed_release_run(&runs, tag)?;
        let details = serde_json::from_str(&observe(&["run", "view", &id.to_string(), "--json", "databaseId,displayTitle,status,conclusion"])?).ok()?;
        completed_release_run(&serde_json::Value::Array(vec![details]), tag).filter(|actual| *actual == id)
    })();
    Some((pr, run))
}

#[cfg(test)]
#[test]
fn m314_release_lookup_failure_preserves_merge_observation() {
    let pr = serde_json::json!({"state":"MERGED","mergeCommit":{"oid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}});
    let (observed, run) = observe_pr_and_release("ThroughRelease", |args| match args {
        ["pr", ..] => Some(pr.to_string()),
        ["api", "repos/{owner}/{repo}/releases/latest"] => None,
        _ => panic!("unexpected query after release lookup failed: {args:?}"),
    }, 314).unwrap();
    assert_eq!(observed, pr);
    assert_eq!(run, None);
}

#[cfg(test)]
#[test]
fn m314_release_completion_rechecks_the_selected_run_by_id() {
    let pr = serde_json::json!({"state":"MERGED","mergeCommit":{"oid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}});
    for (returned_id, expected) in [(315, None), (314, Some(314))] {
        let (_, run) = observe_pr_and_release("ThroughRelease", |args| match args {
            ["pr", ..] => Some(pr.to_string()),
            ["api", "repos/{owner}/{repo}/releases/latest"] => Some(r#"{"tag_name":"v1.2.3","draft":false,"published_at":"2026-12-03T04:00:00Z"}"#.into()),
            ["api", _] => Some(r#"{"status":"ahead"}"#.into()),
            ["run", "list", ..] => Some(r#"[{"databaseId":314,"displayTitle":"Release v1.2.3","status":"completed","conclusion":"success"}]"#.into()),
            ["run", "view", "314", ..] => Some(serde_json::json!({"databaseId":returned_id,"displayTitle":"Release v1.2.3","status":"completed","conclusion":"success"}).to_string()),
            _ => panic!("unexpected observer call: {args:?}"),
        }, 314).unwrap();
        assert_eq!(run, expected);
    }
}

fn failed_checks(pr: &serde_json::Value) -> Vec<&serde_json::Value> {
    pr["statusCheckRollup"].as_array().into_iter().flatten().filter(|check| {
        matches!(check["conclusion"].as_str(), Some("FAILURE" | "TIMED_OUT" | "CANCELLED" | "ACTION_REQUIRED" | "STARTUP_FAILURE" | "STALE"))
            || matches!(check["state"].as_str(), Some("FAILURE" | "ERROR"))
    }).collect()
}

fn blocked_comment(pr: &serde_json::Value) -> Option<&str> {
    if completion_reason(pr, "ThroughMerge", false, 0).is_some() { return None; }
    // Queue markers identify the head they rejected. Old comments must not
    // make a repaired/new head fail again after the blocked label is lifted.
    pr["comments"].as_array()?.iter().rev().filter_map(|c| c["body"].as_str()).find(|body| {
        body.contains("<!-- merge-queue:blocked") && (!body.contains("head=")
            || pr["headRefOid"].as_str().is_some_and(|head| body.contains(&format!("head={head}"))))
    })
}

fn failure_reason(pr: &serde_json::Value, number: i64) -> Option<String> {
    if pr["state"] == "CLOSED" { return Some(format!("PR #{number} 已关闭但未合并")); }
    if pr["state"] != "OPEN" { return None; }
    let failed: Vec<String> = failed_checks(pr).iter().map(|check| {
        let name = check["name"].as_str().or(check["context"].as_str()).unwrap_or("未知检查");
        let detail = check["detailsUrl"].as_str().or(check["targetUrl"].as_str())
            .filter(|s| !s.is_empty()).unwrap_or_else(|| check["conclusion"].as_str().or(check["state"].as_str()).unwrap_or("失败"));
        format!("{name} ({detail})")
    }).collect();
    let comment = blocked_comment(pr);
    let blocked = pr["labels"].as_array().is_some_and(|labels| labels.iter().any(|l| l["name"] == "merge-queue: blocked"));
    let conflict = pr["mergeable"] == "CONFLICTING" || pr["mergeStateStatus"] == "DIRTY";
    let mut parts = Vec::new();
    if conflict { parts.push("存在合并冲突（mergeable=CONFLICTING）".to_string()); }
    if blocked || comment.is_some() { parts.push("被合并队列退回（merge-queue: blocked）".to_string()); }
    if !failed.is_empty() { parts.push(format!("检查失败：{}", failed.join("、"))); }
    if let Some(body) = comment { parts.push(body.chars().take(2000).collect()); }
    (!parts.is_empty()).then(|| format!("PR #{number} {}", parts.join("；")))
}

fn failure_event_keys(pr: &serde_json::Value) -> Vec<String> {
    if !matches!(pr["state"].as_str(), Some("OPEN" | "CLOSED")) { return Vec::new(); }
    let head = pr["headRefOid"].as_str().unwrap_or("unknown-head");
    if pr["state"] == "CLOSED" { return vec![format!("{head}:closed")]; }
    let mut keys: Vec<String> = failed_checks(pr).iter().map(|c| {
        let name = c["name"].as_str().or(c["context"].as_str()).unwrap_or("未知检查");
        format!("{head}:check:{name}")
    }).collect();
    if keys.is_empty() {
        if pr["state"] == "CLOSED" { keys.push(format!("{head}:closed")); }
        else if failure_reason(pr, 0).is_some() { keys.push(format!("{head}:queue-or-conflict")); }
    }
    keys.sort();
    keys.dedup();
    keys
}

async fn apply_pr_observation(db: &SqlitePool, session: &str, number: i64, ceiling: &str, pr: &serde_json::Value, release_run: Option<u64>) -> sqlx::Result<()> {
    let release_run = release_run.and_then(|id| i64::try_from(id).ok()).filter(|id| *id > 0 && pr["state"] == "MERGED" && matches!(ceiling, "ThroughRelease" | "through_release"));
    let released = release_run.is_some();
    let reason = failure_reason(pr, number).or_else(|| completion_reason(pr, ceiling, released, number));
    let keys = failure_event_keys(pr);
    let mut unseen = false;
    for key in &keys {
        let seen: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM thin_pr_failure_wakes WHERE session_id=? AND pr_number=? AND event_key=?")
            .bind(session).bind(number).bind(key).fetch_one(db).await?;
        unseen |= seen == 0;
    }
    if let Some(run) = release_run {
        super::background_tasks::ensure_schema(db).await?;
        let mut tx = crate::storage::db::begin_write(db).await?;
        let at = chrono::Utc::now().timestamp_millis();
        let task = format!("release-run-{session}-{number}-{run}");
        let inserted = sqlx::query("INSERT OR IGNORE INTO background_tasks(id,session_id,command,cwd,source,status,exit_code,output_path,created_at,finished_at,timeout_sec,wake_state)
            SELECT ?,s.id,?,s.cwd,'pr_event','exited',0,'',?,?,0,'pending' FROM sessions s
            JOIN thin_external_observations o ON o.session_id=s.id
            WHERE o.session_id=? AND o.pr_number=? AND o.ceiling=? AND o.release_run_id IS NULL")
            .bind(&task).bind(format!("发布运行 #{run} 已成功完成；PR #{number} 已合并并已发布。请核对交付事实并执行 §8 收尾，不要重复交付。"))
            .bind(at).bind(at).bind(session).bind(number).bind(ceiling).execute(&mut *tx).await?.rows_affected() != 0;
        sqlx::query("UPDATE thin_external_observations SET release_run_id=?,completed_reason=?,merged_at=COALESCE(?,merged_at),closeout_queued=1 WHERE session_id=? AND pr_number=? AND ceiling=? AND release_run_id IS NULL")
            .bind(run).bind(&reason).bind(merged_at_millis(pr)).bind(session).bind(number).bind(ceiling).execute(&mut *tx).await?;
        tx.commit().await?;
        if inserted { super::background_tasks::WAKE_DISPATCH_READY.notify_one(); }
    } else {
        apply_observation(db, session, number, ceiling, reason.as_deref(), merged_at_millis(pr)).await?;
    }
    // Poll timestamps are not progress. Compare only the observed head and business state.
    let mut checks: Vec<_> = pr["statusCheckRollup"].as_array().into_iter().flatten().map(|check| {
        serde_json::json!([check["name"], check["context"], check["workflowName"], check["status"], check["state"], check["conclusion"]]).to_string()
    }).collect();
    checks.sort_unstable();
    let fingerprint = serde_json::json!([number, pr["headRefOid"], pr["state"], pr["mergeStateStatus"], checks, released]).to_string();
    sqlx::query("CREATE TABLE IF NOT EXISTS thin_pr_progress(session_id TEXT PRIMARY KEY, fingerprint TEXT NOT NULL)")
        .execute(db).await?;
    sqlx::query("INSERT INTO thin_pr_progress(session_id,fingerprint) VALUES (?,?) ON CONFLICT(session_id) DO UPDATE SET fingerprint=excluded.fingerprint WHERE fingerprint<>excluded.fingerprint")
        .bind(session).bind(fingerprint).execute(db).await?;
    sqlx::query("UPDATE thin_external_observations SET failure_keys=?,closeout_queued=CASE WHEN ? THEN 0 WHEN ? THEN 1 ELSE closeout_queued END WHERE session_id=? AND pr_number=?")
        .bind(serde_json::to_string(&keys).unwrap()).bind(unseen).bind(!keys.is_empty()).bind(session).bind(number).execute(db).await?;
    Ok(())
}

fn is_external_failure(reason: &str) -> bool {
    reason.contains("检查已全绿") || reason.contains("检查失败：") || reason.contains("已关闭但未合并") || reason.contains("存在合并冲突") || reason.contains("被合并队列退回")
}

/// M150：把一次观测结果落库。
/// 关键约束：失败原因**只是当下事实的投影**，不是历史资产。当最新观测不再包含
/// 任何失败（典型：PR 已合并，或 PR 从未打开过），旧失败原因必须清除；否则
/// `COALESCE` 会让它永久存活，同时 `closeout_queued` 归零，于是每轮心跳都重排
/// 一次修复唤醒，反复消耗模型与 API 额度（现场：PR #829 合并后仍每 60s 唤醒）。
/// 非失败原因（合并完成）不清除，它代表已经发生的事实。
async fn apply_observation(
    db: &SqlitePool,
    session: &str,
    number: i64,
    ceiling: &str,
    reason: Option<&str>,
    merged_at: Option<i64>,
) -> sqlx::Result<()> {
    let stale_failure = reason.is_none() && sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM thin_external_observations WHERE session_id=? AND (completed_reason NOT LIKE '%已合并%')",
    ).bind(session).fetch_one(db).await? == 1;
    if stale_failure {
        sqlx::query("UPDATE thin_external_observations SET completed_reason=NULL,merged_at=COALESCE(?,merged_at) WHERE session_id=? AND pr_number=? AND ceiling=?")
            .bind(merged_at).bind(session).bind(number).bind(ceiling).execute(db).await?;
        return Ok(());
    }
    sqlx::query("UPDATE thin_external_observations SET closeout_queued=CASE WHEN completed_reason IS ? THEN closeout_queued ELSE 0 END,completed_reason=COALESCE(?,completed_reason),merged_at=COALESCE(?,merged_at) WHERE session_id=? AND pr_number=? AND ceiling=?")
        .bind(reason).bind(reason).bind(merged_at).bind(session).bind(number).bind(ceiling).execute(db).await?;
    Ok(())
}

/// 合并时间（gh `mergedAt`，RFC3339）→ 毫秒；未知即 None（不伪造事实）。
fn merged_at_millis(pr: &serde_json::Value) -> Option<i64> {
    let raw = pr["mergedAt"].as_str()?;
    chrono::DateTime::parse_from_rfc3339(raw).ok().map(|at| at.timestamp_millis())
}

/// M146/R3：同一时刻最多两个收尾/修复回合，避免升级后成批占用模型。
const CLOSEOUT_CONCURRENCY: i64 = 2;
/// 已投递的收尾回合在这个窗口内仍算占用额度（回合本身可能还在跑）。
const CLOSEOUT_WINDOW_SECS: i64 = 600;

async fn closeout_slot_free(db: &SqlitePool, at_ms: i64) -> sqlx::Result<bool> {
    if !has_table(db, "wakeup_schedules").await? { return Ok(true); }
    let active: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM wakeup_schedules WHERE (id LIKE 'thin-closeout-%' OR id LIKE 'thin-repair-%') AND (status='pending' OR (status='done' AND COALESCE(last_fired_at,0)>=?))",
    ).bind(at_ms / 1000 - CLOSEOUT_WINDOW_SECS).fetch_one(db).await?;
    Ok(active < CLOSEOUT_CONCURRENCY)
}

/// M146/R1：收尾回合只给「交付后仍在等待」的会话。已 ended、已 close_objective、
/// 或合并之后已经给过收尾回答的会话不唤醒，只把外部事项标记完成。
async fn closeout_eligible(db: &SqlitePool, session: &str, _merged_at: Option<i64>) -> sqlx::Result<bool> {
    let state = derive_state(db, session).await?;
    // Only the durable closeout wake and its final answer prove §8 was run.
    // An arbitrary post-merge answer may still be the stale waiting message.
    Ok(matches!(state.state, SessionState::WaitingWake | SessionState::WaitingUser))
}

// 进程内共享滚动窗口；同时计入既有全局观测计数，限额耗尽时不发请求。
fn reserve_external_call() -> bool {
    use super::delivery::github_api_budget as budget;
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    static WINDOW: OnceLock<Mutex<(Instant, u64, u64)>> = OnceLock::new();
    let mut window = match WINDOW.get_or_init(|| Mutex::new((Instant::now(), budget::total_gh_calls(), 0))).lock() {
        Ok(window) => window, Err(_) => return false,
    };
    if window.0.elapsed() >= Duration::from_secs(3600) {
        *window = (Instant::now(), budget::total_gh_calls(), 0);
    }
    if !budget::current_rate_limit_policy().allows_observation()
        || window.2.max(budget::total_gh_calls().saturating_sub(window.1)) >= 600 { return false; }
    window.2 += 1;
    budget::record_gh_call(budget::CALLER_OBSERVE);
    true
}

fn observe_command(cwd: &str, args: &[&str]) -> Option<String> {
    if !reserve_external_call() { return None; }
    crate::util::github_cli::admit("thin_pr_observer", false).ok()?;
    super::delivery::bounded_delivery_output(super::delivery::dev_command("gh").current_dir(cwd).args(args)).ok()
}

/// M203：启动对账不能把当前进程新建的会话或 transport 当作存量。
async fn current_process_admission(db: &SqlitePool, session: &str) -> sqlx::Result<bool> {
    let Some(birth) = crate::storage::db::current_process_started_at_ms() else { return Ok(true); };
    let fresh: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE id=? AND created_at>=?")
        .bind(session).bind(birth).fetch_one(db).await?;
    if fresh > 0 { return Ok(true); }
    if !has_table(db, "chat_run_controls").await? { return Ok(false); }
    let owned: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_run_controls WHERE session_id=? AND created_process_instance=? AND status='active'")
        .bind(session).bind(crate::agent::objective::current_process_instance()).fetch_one(db).await?;
    Ok(owned > 0)
}

/// M174: reconcile every persisted waiting session once per process startup.
/// Reuse the bounded, durable observer; no parallel unbudgeted GitHub poller.
pub(crate) async fn reconcile_waiting_on_startup(db: &SqlitePool) -> sqlx::Result<usize> {
    Ok(reconcile_waiting_sources(db, true).await?.scanned)
}

/// M197/R3：`waiting_wake` 的周期对账报告（启动一次 + 之后每 180 秒）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WakeReconcileReport {
    pub scanned: usize,
    pub swept: usize,
    pub still_waiting: usize,
}

/// M197/R1+R3：对账全部 `waiting_wake` 会话，把「无源等待」当场变成
/// 有源等待 / 人话提问 / 已结束；最后跑一次失效守卫 sweep。
/// 全程只读本地持久事实（GH 观测由既有 ≥180s 心跳与配额策略负责），幂等。
pub async fn reconcile_waiting_wake_sources(db: &SqlitePool) -> sqlx::Result<WakeReconcileReport> {
    reconcile_waiting_sources(db, false).await
}

/// M216/R3：纯本地 30 秒巡检，不触发 GitHub 查询，也不等待网络观测。
pub(crate) async fn patrol_waiting_wake_sources(db: &SqlitePool) -> sqlx::Result<()> {
    super::thin_state::ensure(db).await?;
    let sessions: Vec<String> = sqlx::query_scalar("SELECT session_id FROM thin_session_state WHERE state='waiting_wake'").fetch_all(db).await?;
    for session in sessions { repair_waiting_wake_source(db, &session).await?; }
    Ok(())
}

async fn reconcile_waiting_sources(db: &SqlitePool, startup: bool) -> sqlx::Result<WakeReconcileReport> {
    if has_table(db, "thin_delivery_refs").await? {
        let legacy: Vec<String> = sqlx::query_scalar("SELECT session_id FROM thin_delivery_refs WHERE branch='pr-' || pr_number").fetch_all(db).await?;
        for session in legacy { clear_text_pr_association(db, &session).await?; }
    }
    reconcile_orphan_turns(db).await?;
    super::thin_state::ensure(db).await?;
    let sessions: Vec<String> = sqlx::query_scalar("SELECT state.session_id FROM thin_session_state state JOIN sessions session ON session.id=state.session_id WHERE state.state='waiting_wake' AND session.delivery_mode='thin'")
        .fetch_all(db).await?;
    for session in &sessions {
        if startup && current_process_admission(db, session).await? { continue; }
        ensure_pr_monitor(db, session).await?;
        heartbeat_external(db, session).await?;
        repair_waiting_wake_source(db, session).await?;
        refresh(db, session).await?;
    }
    let swept = super::thin_state::sweep(db, chrono::Utc::now().timestamp_millis()).await?;
    let still_waiting: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM thin_session_state WHERE state='waiting_wake'",
    ).fetch_one(db).await.unwrap_or(0);
    Ok(WakeReconcileReport { scanned: sessions.len(), swept, still_waiting: still_waiting.max(0) as usize })
}

/// M183/R3：等待投影不是唤醒源。持久补建只发生在没有执行者和真实来源时。
///
/// M197/R1：这是「`waiting_wake` 必须有具体唤醒源」的唯一落地点，也是 fail-closed
/// 的：没有源时不允许继续停在 `waiting_wake`。系统自己能推进的（PR/CI/后台任务/
/// 定时唤醒）立即补一个真实来源并写明来源（系统自动重试/自愈）；补不出来且自愈
/// 次数用尽的，转成对用户的人话提问；已经无事可做的直接结束。
async fn repair_waiting_wake_source(db: &SqlitePool, session: &str) -> sqlx::Result<()> {
    // M203/R2：首回合 admission 尚未落库，不是中断任务，也没有可补的等待。
    if current_process_admission(db, session).await? {
        let turns: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_turn_state WHERE session_id=?")
            .bind(session).fetch_one(db).await?;
        if turns == 0 { return Ok(()); }
    }
    if crate::session_executor_alive(session) != Some(false) { return Ok(()); }
    let Some(state) = super::thin_state::load(db, session).await? else { return Ok(()) };
    if state.state != SessionState::WaitingWake { return Ok(()); }
    if super::background_tasks::wake_source_cover(db, session).await.is_covered() { return Ok(()); }
    // Bind the projection to the result that still owns the wait. Recheck
    // pending status inside the write so a concurrently delivered result cannot win.
    let bound = sqlx::query("WITH receipt AS (SELECT id FROM background_tasks WHERE session_id=? AND wake_state='pending' ORDER BY finished_at,id LIMIT 1)
        UPDATE thin_session_state SET wake_source=(SELECT '后台任务：' || id FROM receipt)
        WHERE session_id=? AND state='waiting_wake' AND EXISTS(SELECT 1 FROM receipt)")
        .bind(session).bind(session).execute(db).await?;
    if bound.rows_affected() != 0 { return Ok(()); }
    // 未决 PR 由已有持久监视登记负责；已完成的 PR 则必须有真实收尾唤醒。
    if has_table(db, "thin_external_observations").await? {
        let monitor: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM thin_external_observations WHERE session_id=? AND completed_reason IS NULL")
            .bind(session).fetch_one(db).await?;
        if monitor > 0 { return Ok(()); }
    }
    let what = state.waiting_for.clone().unwrap_or_default().trim().to_string();
    if what.contains("本地数据库") {
        ask_user_without_actor(db, session, &what).await?;
        return Ok(());
    }
    if super::usage_windows::model_wait::load(db, session).await?.is_some() {
        ask_user_without_actor(db, session, "模型恢复可用；也可切换模型后继续").await?;
        return Ok(());
    }
    let completed = completed_external(db, session).await?;
    if completed.as_deref().is_some_and(|reason| !is_external_failure(reason))
        && derive_state(db, session).await?.state == SessionState::Ended { return Ok(()); }
    if let Some(reason) = completed {
        // Only redeliver a missing receipt for a recorded PR result, never
        // synthesize a new wake just because the session is still waiting.
        let repair = is_external_failure(&reason);
        let prefix = if repair { "thin-repair-source" } else { "thin-closeout-source" };
        let prompt = if repair {
            format!("{reason}。系统自动重试/自愈：诊断失败检查及队列退回原因，修复后在同一分支重新交付并继续监视，不向用户询问是否继续。")
        } else {
            format!("{reason}。系统自动重试/自愈：核对持久事实并继续原任务；若 PR 已合并，执行任务模板 §8 收尾后给出最终回答，不重复交付。")
        };
        if queue_missing_pr_receipt(db, session, prefix, &prompt).await? {
            audit_wait_guard(db, session, "closeout_wake", &what, 0).await;
            return Ok(());
        }
    }
    ask_user_without_actor(db, session, if what.is_empty() { "原任务继续推进（旧记录未说明在等什么）" } else { &what }).await?;
    Ok(())
}

pub(crate) async fn retire_ownerless_repair_timers(db: &SqlitePool) -> sqlx::Result<()> {
    super::background_tasks::ensure_schema(db).await?;
    super::thin_state::ensure(db).await?;
    ensure_external(db).await?;
    let mut tx = crate::storage::db::begin_write(db).await?;
    let rows: Vec<(String, String, Option<i64>, Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT s.id, COALESCE(NULLIF(state.waiting_for,''),'原任务'), pr.pr_number, pr.ceiling,
                (SELECT task.id FROM background_tasks task WHERE task.session_id=s.id AND (task.status='running' OR task.wake_state='pending') ORDER BY (task.wake_state='pending') DESC, task.id LIMIT 1), state.state
           FROM sessions s LEFT JOIN thin_session_state state ON state.session_id=s.id
           LEFT JOIN thin_delivery_refs pr ON pr.session_id=s.id AND pr.pr_number>0 AND pr.branch<>'pr-' || pr.pr_number
          WHERE s.delivery_mode='thin' AND (state.state IS NULL OR state.state IN ('waiting_wake','running'))
            AND EXISTS (SELECT 1 FROM wakeup_schedules wake WHERE wake.session_id=s.id AND wake.status='pending' AND wake.source='agent_decided')",
    ).fetch_all(&mut *tx).await?;
    let mut handoffs = Vec::new();
    for (session, what, pr, ceiling, task, previous_state) in rows {
        sqlx::query("UPDATE wakeup_schedules SET status='cancelled' WHERE session_id=? AND status='pending' AND source='agent_decided'")
            .bind(&session).execute(&mut *tx).await?;
        if previous_state.as_deref() == Some("running") && crate::session_executor_alive(&session) == Some(true) {
            continue;
        }
        let source = if let (Some(number), Some(ceiling)) = (pr, ceiling) {
            sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling) VALUES (?,?,?) ON CONFLICT(session_id) DO NOTHING")
                .bind(&session).bind(number).bind(ceiling).execute(&mut *tx).await?;
            Some(format!("系统 PR 监视订阅：{session}/PR#{number}"))
        } else { task.map(|id| format!("后台任务：{id}")) };
        let at = chrono::Utc::now().timestamp_millis();
        if let Some(source) = source {
            sqlx::query("INSERT INTO thin_session_state(session_id,state,waiting_for,wake_source,updated_at) VALUES (?,'waiting_wake',?,?,?) ON CONFLICT(session_id) DO UPDATE SET state=excluded.state,waiting_for=excluded.waiting_for,wake_source=excluded.wake_source,updated_at=excluded.updated_at")
                .bind(&session).bind(&what).bind(source).bind(at).execute(&mut *tx).await?;
        } else {
            sqlx::query("INSERT INTO thin_session_state(session_id,state,reason,question,updated_at) VALUES (?,'waiting_user','wait_needs_actor',?,?) ON CONFLICT(session_id) DO UPDATE SET state=excluded.state,waiting_for=NULL,wake_source=NULL,reason=excluded.reason,question=excluded.question,updated_at=excluded.updated_at")
                .bind(&session).bind(no_actor_question(&what)).bind(at).execute(&mut *tx).await?;
            handoffs.push((session, what));
        }
    }
    // Existing user handoffs are authoritative; retire their old timers
    // without overwriting the question or changing their state.
    sqlx::query("UPDATE wakeup_schedules SET status='cancelled' WHERE status='pending' AND source='agent_decided' AND session_id IN (SELECT session_id FROM thin_session_state WHERE state IN ('waiting_user','ended'))")
        .execute(&mut *tx).await?;
    tx.commit().await?;
    for (session, what) in handoffs {
        audit_wait_guard(db, &session, "asked_user_no_actor", &what, 0).await;
        emit_wait_health_event(&session, "waiting_user_no_actor");
        tracing::warn!(session, "EVENT: waiting_user_no_actor");
    }
    Ok(())
}

pub(crate) fn no_actor_question(what: &str) -> String {
    format!("我原本在等「{what}」，但没有正在运行的任务或可跟踪的 PR 能推进这件事。请告诉我应换个办法继续，还是先结束？")
}

pub(super) async fn ask_user_without_actor(db: &SqlitePool, session: &str, what: &str) -> sqlx::Result<ThinState> {
    let question = no_actor_question(what);
    let mut state = ThinState::running();
    state.state = SessionState::WaitingUser;
    state.reason = Some("wait_needs_actor".into());
    state.question = Some(question.clone());
    super::thin_state::save(db, session, &state).await?;
    audit_wait_guard(db, session, "asked_user_no_actor", what, 0).await;
    emit_wait_health_event(session, "waiting_user_no_actor");
    tracing::warn!(session, "EVENT: waiting_user_no_actor");
    Ok(state)
}

#[cfg(test)]
const MAX_SELF_CONTINUE: i64 = 2;

async fn queue_missing_pr_receipt(db: &SqlitePool, session: &str, prefix: &str, prompt: &str) -> sqlx::Result<bool> {
    let at = chrono::Utc::now().timestamp();
    let mut tx = crate::storage::db::begin_write(db).await?;
    let id = format!("{prefix}-{session}-{}", uuid::Uuid::new_v4());
    let inserted = sqlx::query("INSERT INTO wakeup_schedules(id,session_id,prompt,source,next_at,status,created_at)
        SELECT ?,?,?,'pr_event',?,'pending',? WHERE EXISTS (SELECT 1 FROM thin_session_state WHERE session_id=? AND state='waiting_wake')
        AND NOT EXISTS (SELECT 1 FROM wakeup_schedules WHERE session_id=? AND ((status='pending' AND source<>'user_requested') OR (status='done' AND prompt=?)))")
        .bind(&id).bind(session).bind(prompt).bind(at).bind(at).bind(session).bind(session).bind(prompt)
        .execute(&mut *tx).await?.rows_affected() == 1;
    if inserted {
        sqlx::query("UPDATE thin_session_state SET reason=?,wake_source=?,updated_at=? WHERE session_id=? AND state='waiting_wake'")
            .bind(prompt).bind(format!("pending wakeup：{id}")).bind(chrono::Utc::now().timestamp_millis()).bind(session)
            .execute(&mut *tx).await?;
    }
    tx.commit().await?;
    if inserted { super::background_tasks::WAKE_DISPATCH_READY.notify_one(); }
    Ok(inserted)
}

fn append_wait_health_event(path: &std::path::Path, session: &str, kind: &str) -> std::io::Result<()> {
    use std::io::Write;
    let detail = serde_json::json!({"session_id": session, "kind": kind});
    let line = format!("EVENT {} {kind} {detail}\n", chrono::Local::now().format("%H:%M:%S"));
    std::fs::OpenOptions::new().append(true).create(true).open(path)?.write_all(line.as_bytes())
}

#[cfg(not(test))]
pub(crate) fn emit_wait_health_event(session: &str, kind: &'static str) {
    let Some(home) = dirs::home_dir() else { return; };
    let path = home.join(".codefactory/agent-tools/events.log");
    if let Err(error) = append_wait_health_event(&path, session, kind) {
        tracing::debug!(%error, kind, "local health event log unavailable");
    }
}

#[cfg(test)]
pub(crate) fn emit_wait_health_event(_: &str, _: &'static str) {}

async fn audit_wait_guard(db: &SqlitePool, session: &str, action: &str, waiting_for: &str, fired: i64) {
    if !has_table(db, "session_audit_events").await.unwrap_or(false) { return; }
    let detail = serde_json::json!({ "action": action, "waiting_for": waiting_for, "self_continue_fires": fired }).to_string();
    if let Err(error) = sqlx::query(
        "INSERT INTO session_audit_events (id, session_id, kind, actor, detail_json, created_at)
         VALUES (?, ?, 'thin_wait_guard', 'system', ?, CAST(strftime('%s','now') AS INTEGER) * 1000)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(session)
    .bind(&detail)
    .execute(db)
    .await
    {
        tracing::warn!(session, %error, "thin wait guard audit not recorded");
    }
}

/// 心跳先刷新事实，再由持久唤醒入口投递一次 §8 收尾。
/// 查询失败/额度不足不伪造完成；observed_at 在请求前 CAS，重启也遵守 180s。
pub(crate) async fn heartbeat_external(db: &SqlitePool, session: &str) -> sqlx::Result<()> {
    if !super::thin::is_thin(db, session).await { return Ok(()); }
    if crate::session_executor_alive(session) != Some(false) { return Ok(()); }
    // M199: the read-side invariant must not bypass the existing closeout admission gate.
    if has_table(db, "thin_external_observations").await? {
        let unqueued: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM thin_external_observations WHERE session_id=? AND closeout_queued=0 AND completed_reason LIKE '%已合并%'")
            .bind(session).fetch_one(db).await?;
        if unqueued > 0 && !closeout_slot_free(db, chrono::Utc::now().timestamp_millis()).await? { return Ok(()); }
    }
    // M146/R1：用事实判定「还值得观测吗」，不信任可能过期的缓存投影；
    // 已经 ended 的历史会话不再观测，也不再有收尾回合。
    let waiting = derive_state(db, session).await?.state;
    let retry_pending: i64 = if has_table(db, "thin_external_observations").await? {
        sqlx::query_scalar("SELECT COUNT(*) FROM thin_external_observations WHERE session_id=? AND closeout_queued=0 AND completed_reason IS NOT NULL")
            .bind(session).fetch_one(db).await?
    } else { 0 };
    if !matches!(waiting, SessionState::WaitingWake | SessionState::WaitingUser) && retry_pending == 0 {
        return Ok(());
    }
    ensure_external(db).await?;
    super::background_tasks::wake_source_cover(db, session).await;
    // Repair the old silent-closeout receipt: queued=1 without an actual wake
    // is not delivery. An explicit historical §8 final remains terminal.
    if derive_state(db, session).await?.state == SessionState::WaitingWake {
        sqlx::query("UPDATE thin_external_observations SET closeout_queued=0 WHERE session_id=? AND closeout_queued=1 AND release_run_id IS NULL AND completed_reason LIKE '%已合并%' AND NOT EXISTS (SELECT 1 FROM wakeup_schedules wake WHERE wake.session_id=? AND wake.id LIKE 'thin-closeout-%' AND wake.prompt LIKE thin_external_observations.completed_reason || '%')")
            .bind(session).bind(session).execute(db).await?;
    }
    if has_table(db, "chat_session_cancel_intents").await? {
        let stopped: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_session_cancel_intents stop WHERE stop.session_id=? AND NOT EXISTS (SELECT 1 FROM messages user WHERE user.session_id=stop.session_id AND user.role='user' AND user.created_at>stop.requested_at)")
            .bind(session).fetch_one(db).await?;
        if stopped > 0 { return Ok(()); }
    }
    let reference: Option<(i64, String, String)> = sqlx::query_as("SELECT ref.pr_number,ref.ceiling,session.cwd FROM thin_delivery_refs ref JOIN sessions session ON session.id=ref.session_id WHERE ref.session_id=?")
        .bind(session).fetch_optional(db).await?;
    let Some((number, ceiling, cwd)) = reference else { return Ok(()); };
    let revoked = if has_table(db, "thin_delivery_revocations").await? {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM thin_delivery_revocations WHERE session_id=?")
            .bind(session).fetch_one(db).await? > 0
    } else { false };
    let arm_allowed = !revoked && !matches!(ceiling.as_str(), "PrOnly" | "pr_only");
    sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling) VALUES (?,?,?) ON CONFLICT(session_id) DO UPDATE SET pr_number=excluded.pr_number,ceiling=excluded.ceiling,observed_at=0,completed_reason=NULL,closeout_queued=0,merged_at=NULL,release_run_id=NULL WHERE pr_number<>excluded.pr_number OR ceiling<>excluded.ceiling")
        .bind(session).bind(number).bind(&ceiling).execute(db).await?;
    let at = chrono::Utc::now().timestamp_millis();
    let claimed = sqlx::query("UPDATE thin_external_observations SET observed_at=?,next_check_at=? WHERE session_id=? AND (completed_reason IS NULL OR completed_reason NOT LIKE '%已合并%') AND observed_at<=?")
        .bind(at).bind(at + 180_000).bind(session).bind(at - 180_000).execute(db).await?.rows_affected() == 1;
    if claimed {
        let observe_ceiling = ceiling.clone();
        let observed = tokio::task::spawn_blocking(move || {
            observe_pr_and_release(&observe_ceiling, |args| observe_command(&cwd, args), number)
        }).await.ok().flatten();
        if let Some((pr, release_run)) = observed {
            if pr["state"] == "MERGED" {
                if let Some(sha) = pr["mergeCommit"]["oid"].as_str().filter(|sha| valid_merge_sha(sha)) {
                    ensure_closeout_storage(db).await?;
                    sqlx::query("INSERT OR IGNORE INTO thin_session_merge_commits VALUES (?,?,?)")
                        .bind(session).bind(number).bind(sha).execute(db).await?;
                }
            }
            apply_pr_observation(db, session, number, &ceiling, &pr, release_run).await?;
        }
    }
    let pending: Option<(Option<String>, Option<i64>)> = sqlx::query_as(
        "SELECT completed_reason,merged_at FROM thin_external_observations WHERE session_id=? AND closeout_queued=0",
    ).bind(session).fetch_optional(db).await?;
    let Some((Some(reason), merged_at)) = pending else { return Ok(()) };
    {
        let failed = is_external_failure(&reason);
        if failed {
            // M146/R1：失败的会话已经结束（停止/收尾完成）时同样不再起回合。
            if derive_state(db, session).await?.state == SessionState::Ended {
                mark_closeout_silent(db, session).await?;
                return Ok(());
            }
        } else {
            // M146/R1：只有在还等待着的会话才值得一次 §8 收尾回合。
            if !closeout_eligible(db, session, merged_at).await? {
                mark_closeout_silent(db, session).await?;
                return Ok(());
            }
            // M146/R3：收尾回合限流；让出额度时不标记完成，留待下一轮心跳。
            if !closeout_slot_free(db, at).await? { return Ok(()); }
        }
    }
    queue_observed_wake(db, session, number, &reason, at, arm_allowed).await
}

async fn queue_observed_wake(db: &SqlitePool, session: &str, number: i64, reason: &str, at: i64, arm_allowed: bool) -> sqlx::Result<()> {
    {
        super::background_tasks::wake_source_cover(db, session).await;
        // 同一事务写唤醒与去重事实，不留下“标记成功但没排唤醒”的崩溃窗口。
        let mut tx = crate::storage::db::begin_write(db).await?;
        let queued = sqlx::query("UPDATE thin_external_observations SET closeout_queued=1 WHERE session_id=? AND closeout_queued=0")
            .bind(session).execute(&mut *tx).await?.rows_affected() == 1;
        if queued {
            let keys: Option<String> = sqlx::query_scalar("SELECT failure_keys FROM thin_external_observations WHERE session_id=?")
                .bind(session).fetch_one(&mut *tx).await?;
            for key in keys.as_deref().and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok()).unwrap_or_default() {
                sqlx::query("INSERT OR IGNORE INTO thin_pr_failure_wakes(session_id,pr_number,event_key) VALUES (?,?,?)")
                    .bind(session).bind(number).bind(key).execute(&mut *tx).await?;
            }
            let failed = is_external_failure(&reason);
            let prefix = if failed { "thin-repair" } else { "thin-closeout" };
            let prompt = if reason.contains("检查已全绿") && arm_allowed {
                format!("{reason}。系统自动重试/自愈：核对必需检查与交付授权，满足条件后标记 merge-queue: armed，由合并队列合并并继续监视；不要手工合并。")
            } else if reason.contains("检查已全绿") {
                format!("{reason}。当前交付上限为 pr_only 或合并授权已撤回；继续保留 PR 并等待用户新的明确授权，不得重新打 armed。")
            } else if failed {
                format!("{reason}。系统自动重试/自愈：诊断失败检查，修复后在同一分支重新交付并继续监视；修到当前 head 必需检查全绿后移除 merge-queue: blocked，重新标记 merge-queue: armed，由队列合并，不得结束成已交付；PR 关闭时先核查原因再恢复交付。不向用户询问是否继续监视。")
            } else {
                format!("{reason}，交付外部事项已完成。现在执行任务模板 §8 收尾：确认合并与 squash commit、检查并清理远端分支、检查本地未提交/未推送状态、清理本任务产物与后台进程，然后给出收尾回答。不要重复交付；若已无事可做直接报告完成。")
            };
            sqlx::query("INSERT INTO wakeup_schedules(id,session_id,prompt,source,next_at,status,created_at) VALUES (?,?,?,'pr_event',?,'pending',?)")
                .bind(format!("{prefix}-{}", uuid::Uuid::new_v4())).bind(session).bind(prompt)
                .bind(at / 1000).bind(at / 1000).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        if queued {
            super::background_tasks::WAKE_DISPATCH_READY.notify_one();
        }
    }
    Ok(())
}

/// M146/R2：最新用户消息是一条「定时唤醒」文本，且它之后没有任何助手回答，
/// 说明这次唤醒没有真正开始回合（上一回合已结算），不能当作 running。
async fn wake_without_a_turn(db: &SqlitePool, session: &str, latest_user: i64) -> sqlx::Result<bool> {
    if !has_table(db, "messages").await? { return Ok(false); }
    let body: Option<String> = sqlx::query_scalar(
        "SELECT content FROM messages WHERE session_id=? AND role='user' AND created_at=? ORDER BY id DESC LIMIT 1",
    ).bind(session).bind(latest_user).fetch_optional(db).await?;
    let Some(body) = body else { return Ok(false) };
    let shaped = body.trim_start().starts_with("定时唤醒 ") && body.contains("节奏：");
    if !shaped { return Ok(false); }
    let answered: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM messages WHERE session_id=? AND role='assistant' AND created_at>=?",
    ).bind(session).bind(latest_user).fetch_one(db).await?;
    Ok(answered == 0)
}

/// M146/R1：标记外部事项已完成，但不起任何模型回合。
async fn mark_closeout_silent(db: &SqlitePool, session: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE thin_external_observations SET closeout_queued=1 WHERE session_id=? AND closeout_queued=0")
        .bind(session).execute(db).await?;
    Ok(())
}

async fn completed_external(db: &SqlitePool, session: &str) -> sqlx::Result<Option<String>> {
    if !has_table(db, "thin_external_observations").await? { return Ok(None); }
    sqlx::query_scalar("SELECT observation.completed_reason FROM thin_external_observations observation JOIN thin_delivery_refs ref ON ref.session_id=observation.session_id AND ref.pr_number=observation.pr_number AND ref.ceiling=observation.ceiling WHERE observation.session_id=? AND observation.closeout_queued=1")
        .bind(session).fetch_optional(db).await.map(Option::flatten)
}

/// M237/R3：收尾迟迟结束不了时只放慢重排，不结束会话：它可能还有当前任务。
fn closeout_rearm_delay(fires: i64) -> i64 {
    if fires < 2 { 60 } else { (60_i64 << (fires - 1).min(6)).min(3_600) }
}

/// M199/R1-R4: a terminal PR can wait only on a persisted, bounded wake.
/// Commit the wake and its projection together, including when called by a read.
async fn ensure_terminal_wake(db: &SqlitePool, session: &str, reason: &str, prefix: &str) -> sqlx::Result<Result<String, String>> {
    super::background_tasks::ensure_wake_schema(db).await?;
    super::thin_state::ensure(db).await?;
    let merged = reason.contains("已合并");
    let cwd: Option<String> = sqlx::query_scalar("SELECT cwd FROM sessions WHERE id=?")
        .bind(session).fetch_optional(db).await?;
    let mut removed = false;
    // M226/R1：`removed` 用于「上一单收尾做完」的 ended 短句，要求确实存在过工作区；
    // 而判「这是上一单、本会话要继续」时，工作区记录已被清空同样是清理完成的证据。
    let mut cleaned_up = true;
    if merged && has_table(db, "execution_workspaces").await? {
        let paths: Vec<(String, String)> = sqlx::query_as("SELECT worktree_path,state FROM execution_workspaces WHERE session_id=?")
            .bind(session).fetch_all(db).await?;
        cleaned_up = paths.iter().all(|(path, state)| state == "closed" || !std::path::Path::new(path).exists());
        removed = !paths.is_empty() && cleaned_up;
    }
    // Legacy wakes carry the PR fact in their prompt; never spend another PR's budget.
    // M226: these reads and the "may this session end" probe run before the write
    // transaction, so the probe never contends with the open SQLite writer.
    let fires: i64 = sqlx::query_scalar("SELECT COALESCE(SUM(fire_count),0) FROM wakeup_schedules WHERE session_id=? AND id LIKE ? AND prompt LIKE ?")
        .bind(session).bind(prefix).bind(format!("{reason}%")).fetch_one(db).await?;
    let cancelled: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE session_id=? AND id LIKE ? AND prompt LIKE ? AND status='cancelled'")
        .bind(session).bind(prefix).bind(format!("{reason}%")).fetch_one(db).await?;
    // A missing cwd plus a cancelled receipt proves an abandoned legacy closeout.
    removed |= merged && cancelled > 0 && cwd.as_deref().is_some_and(|cwd| !std::path::Path::new(cwd).exists());
    let may_end = delivery_closeout_may_end(db, session).await?;
    let continue_current = merged && cleaned_up && !may_end;
    let note = if merged && removed && may_end { Some("PR 已合并；工作区已清理，§8 收尾已完成".to_string()) }
        else if fires >= 2 && may_end { Some("收尾已尝试 2 次；无需继续自动收尾，保留现有文件与记录".to_string()) }
        else { None };
    let pending: Option<String> = sqlx::query_scalar("SELECT id FROM wakeup_schedules WHERE session_id=? AND id LIKE ? AND prompt LIKE ? AND status='pending' ORDER BY id LIMIT 1")
        .bind(session).bind(prefix).bind(format!("{reason}%")).fetch_optional(db).await?;
    let mut tx = crate::storage::db::begin_write(db).await?;
    let mut changed = false;
    let result = if let Some(note) = note {
        sqlx::query("UPDATE wakeup_schedules SET status='cancelled' WHERE session_id=? AND id LIKE ? AND status='pending'")
            .bind(session).bind(prefix).execute(&mut *tx).await?;
        let text = format!("{reason}；{note}");
        changed = sqlx::query("INSERT INTO thin_session_state(session_id,state,reason,updated_at) VALUES (?,'ended',?,?) ON CONFLICT(session_id) DO UPDATE SET state='ended',reason=excluded.reason,waiting_for=NULL,wake_source=NULL,question=NULL WHERE thin_session_state.state<>'ended' OR thin_session_state.reason IS NOT excluded.reason")
            .bind(session).bind(&text).bind(chrono::Utc::now().timestamp_millis()).execute(&mut *tx).await?.rows_affected() > 0;
        Err(note)
    } else {
        let id = if let Some(id) = pending { id } else {
            let id = format!("{}-{}-{}", prefix.trim_end_matches('%').trim_end_matches('-'), session, last_pr_number(reason).unwrap_or(0));
            // M226/R3：上一单合并而本会话仍在做当前任务时，唤醒词必须是「继续当前任务」，
            // 不能把会话推向收尾。
            let prompt = if continue_current {
                format!("{reason}。系统自动重试/自愈：上一单的 PR 合并只是上一单收尾，本会话仍在做当前任务；请继续当前任务，不要收尾、不要结束会话。")
            } else {
                format!("{reason}。系统自动重试/自愈：执行任务模板 §8 收尾：确认合并与 squash commit、检查并清理远端分支、检查本地未提交/未推送状态、清理本任务产物与后台进程，然后给出收尾回答。不要重复交付；若已无事可做直接报告完成。保留未提交或未推送的文件，不向用户询问是否继续收尾。")
            };
            let now = chrono::Utc::now().timestamp();
            sqlx::query("INSERT INTO wakeup_schedules(id,session_id,prompt,source,next_at,status,created_at) VALUES (?,?,?,'pr_event',?,'pending',?) ON CONFLICT(id) DO UPDATE SET prompt=excluded.prompt,source=excluded.source,after_sec=NULL,every_sec=NULL,next_at=excluded.next_at,status='pending'")
                .bind(&id).bind(session).bind(prompt).bind(now).bind(now).execute(&mut *tx).await?;
            changed = true;
            id
        };
        sqlx::query("INSERT INTO thin_session_state(session_id,state,waiting_for,wake_source,reason,updated_at) VALUES (?,'waiting_wake',?,?,?,?) ON CONFLICT(session_id) DO UPDATE SET state='waiting_wake',waiting_for=excluded.waiting_for,wake_source=excluded.wake_source,question=NULL,reason=excluded.reason")
            .bind(session)
            .bind(if continue_current { format!("{reason}；继续当前任务") } else { format!("{reason}，等待 §8 收尾") })
            .bind(format!("pending wakeup：{id}"))
            .bind(if continue_current { format!("{reason}；继续当前任务") } else { format!("{reason}；系统自动重试/自愈：接续收尾") })
            .bind(chrono::Utc::now().timestamp_millis()).execute(&mut *tx).await?;
        Ok(id)
    };
    sqlx::query("UPDATE thin_external_observations SET closeout_queued=1 WHERE session_id=?")
        .bind(session).execute(&mut *tx).await?;
    tx.commit().await?;
    if changed {
        if result.is_ok() { super::background_tasks::WAKE_DISPATCH_READY.notify_one(); }
        audit_wait_guard(db, session, if result.is_ok() { "m199_closeout_wake" } else { "m199_closeout_ended" }, reason, fires).await;
    }
    Ok(result)
}

/// M211/R1：终态事实必须属于当前 objective / 最新工作区。
/// 同一会话续接新任务时 `thin_delivery_refs` 仍留着上一单的分支与 PR；那条 PR 的
/// 合并只能结束上一单。当前活工作区（active/allocating/delivering）里没有任何一个
/// 等于交付分支时，这条 PR 事实属于上一单，不得参与本单终态推导。
/// 没有活工作区（全部 closed）时保留原有语义，真收尾不受影响。
async fn stale_delivery_scope(db: &SqlitePool, session: &str) -> sqlx::Result<bool> {
    if !has_table(db, "thin_delivery_refs").await?
        || !has_column(db, "thin_delivery_refs", "branch").await?
        || !has_table(db, "execution_workspaces").await? { return Ok(false); }
    let branch: Option<String> = sqlx::query_scalar("SELECT branch FROM thin_delivery_refs WHERE session_id=?")
        .bind(session).fetch_optional(db).await?.flatten();
    let Some(branch) = branch else { return Ok(false); };
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT branch_name,state FROM execution_workspaces WHERE session_id=?")
        .bind(session).fetch_all(db).await?;
    let live = |state: &str| matches!(state, "active" | "allocating" | "delivering");
    Ok(rows.iter().any(|(_, state)| live(state)) && !rows.iter().any(|(name, state)| live(state) && name == &branch))
}

/// M226/R1：一条交付事实（PR 合并/关闭）只结算它自己那一单。要结束会话本身，
/// 必须同时满足三条：当前 objective 已到终态、没有正在运行的回合、没有排队的消息；
/// 另外磁盘上还存在未提交/未推送的工作时同样不得结束——那是在等继续，不是在等收尾。
pub(crate) async fn delivery_closeout_may_end(db: &SqlitePool, session: &str) -> sqlx::Result<bool> {
    if crate::session_executor_alive(session) == Some(true) { return Ok(false); }
    // Durable turn rows may outlive their executor (M188); only a live
    // executor proves a running round. Restart reconciliation owns orphan rows.
    if unanswered_user(db, session).await? { return Ok(false); }
    if has_table(db, "wakeup_schedules").await? {
        // 收尾/修复唤醒本身不算排队中的工作，其它 pending 唤醒都算。
        let queued: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM wakeup_schedules WHERE session_id=? AND status='pending' AND id NOT LIKE 'thin-closeout-%' AND id NOT LIKE 'thin-repair-%'",
        ).bind(session).fetch_one(db).await?;
        if queued > 0 { return Ok(false); }
    }
    if delivery_fact_belongs_to_earlier_objective(db, session).await? { return Ok(false); }
    if has_table(db, "objectives").await?
        && has_column(db, "objectives", "session_id").await? {
        let status: Option<String> = sqlx::query_scalar(
            "SELECT status FROM objectives WHERE session_id=? ORDER BY created_at DESC, rowid DESC LIMIT 1",
        ).bind(session).fetch_optional(db).await?;
        if status.is_some_and(|status| !matches!(status.as_str(), "completed" | "cancelled" | "failed" | "legacy_orphan")) {
            return Ok(false);
        }
    }
    if unfinished_workspace_work(db, session).await? { return Ok(false); }
    Ok(true)
}

/// M226/R1：判断「这条 PR 事实属于当前这一单吗」。会话里存在比 PR 合并时间更新的
/// objective，说明合并之后又开了新目标，那条 PR 事实只结算上一单，不能结束会话。
/// 只有在确实知道合并时间（`merged_at`）时才做这个判断：objective 的 status 生命周期
/// 在历史上并不可靠，拿 status 当唯一依据会把正常收尾永久卡住。
async fn delivery_fact_belongs_to_earlier_objective(db: &SqlitePool, session: &str) -> sqlx::Result<bool> {
    if !has_table(db, "objectives").await?
        || !has_column(db, "objectives", "session_id").await?
        || !has_column(db, "objectives", "created_at").await?
        || !has_table(db, "thin_external_observations").await? { return Ok(false); }
    let merged_at: Option<i64> = sqlx::query_scalar(
        "SELECT MAX(merged_at) FROM thin_external_observations WHERE session_id=?",
    ).bind(session).fetch_one(db).await?;
    let Some(merged_at) = merged_at else { return Ok(false); };
    let newer: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM objectives WHERE session_id=? AND created_at > ? AND status NOT IN ('completed','cancelled','failed','legacy_orphan')",
    ).bind(session).bind(merged_at).fetch_one(db).await?;
    Ok(newer > 0)
}

fn workspace_path_is_dirty(path: &std::path::Path) -> bool {
    let mut command = std::process::Command::new("git").no_window();
    command.current_dir(path)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["status", "--porcelain=v1", "--untracked-files=all"]);
    // An unreadable or timed-out worktree is not evidence of cleanliness.
    crate::agent::delivery::bounded_delivery_output(&mut command)
        .map(|output| !output.is_empty()).unwrap_or(true)
}

/// M226/R1/R2：工作区本身或它内部嵌套的 worktree 里还有未提交内容。
/// 上一单的 PR 合并后继续做新任务时，新工作常常落在嵌套 worktree 里，
/// 父目录的 `git status` 反而是干净的——只看父目录会漏掉真正的在途工作。
fn pending_work_in(paths: &[String]) -> bool {
    for raw in paths {
        let path = std::path::Path::new(raw);
        if !path.exists() { continue; }
        let Ok(canonical) = path.canonicalize() else { return true; };
        let path = canonical.as_path();
        if workspace_path_is_dirty(path) { return true; }
        let mut command = std::process::Command::new("git").no_window();
        command.current_dir(path)
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["worktree", "list", "--porcelain"]);
        let Ok(output) = crate::agent::delivery::bounded_delivery_output(&mut command) else { return true; };
        for block in output.split("\n\n") {
            let Some(nested) = block.lines().find_map(|line| line.strip_prefix("worktree ")) else { continue };
            let nested = std::path::Path::new(nested.trim());
            if !nested.exists() { continue; }
            let Ok(nested) = nested.canonicalize() else { return true; };
            if nested != path && nested.starts_with(path) && workspace_path_is_dirty(&nested) {
                return true;
            }
        }
    }
    false
}

async fn unfinished_workspace_work(db: &SqlitePool, session: &str) -> sqlx::Result<bool> {
    if !has_table(db, "execution_workspaces").await? { return Ok(false); }
    let paths: Vec<String> = sqlx::query_scalar(
        "SELECT worktree_path FROM execution_workspaces WHERE session_id=? ORDER BY updated_at DESC LIMIT 8",
    ).bind(session).fetch_all(db).await?;
    if paths.is_empty() { return Ok(false); }
    static PROBES: std::sync::OnceLock<std::sync::Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    let lane = PROBES.get_or_init(|| std::sync::Arc::new(tokio::sync::Semaphore::new(2))).clone();
    let Ok(permit) = lane.try_acquire_owned() else { return Ok(true); };
    let probe = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        pending_work_in(&paths)
    });
    Ok(match tokio::time::timeout(std::time::Duration::from_secs(35), probe).await {
        Ok(Ok(pending)) => pending,
        _ => true, // Unknown filesystem state must retain work, never clean it.
    })
}

/// M211/R2：助手回合自己声明「还没做完」时，结束前必须先有真实续接唤醒。
fn declares_unfinished(content: &str) -> bool {
    const MARKERS: [&str; 7] = [
        "尚未完成", "还没有完成", "还没完成", "任务未完成", "将继续", "会继续", "自动继续",
    ];
    let text = content.trim();
    if text.is_empty() {
        return false;
    }
    // M276/R2: `尚未提交、未开 PR` declares the same thing as `尚未完成` — the
    // work is not delivered yet — and the incident wording used exactly this.
    MARKERS.iter().any(|marker| text.contains(marker)) || declares_undelivered_work(text)
}

async fn assistant_declared_unfinished(db: &SqlitePool, session: &str) -> sqlx::Result<Option<(i64, String)>> {
    if !has_table(db, "messages").await? || !has_column(db, "messages", "role").await? { return Ok(None); }
    let row: Option<(i64, String)> = sqlx::query_as(
        "SELECT created_at,content FROM messages
          WHERE session_id=? AND role='assistant' AND TRIM(content)<>''
            AND (tool_calls IS NULL OR tool_calls='' OR tool_calls='[]')
            AND (completion_state IS NULL OR completion_state='' OR completion_state='final')
          ORDER BY created_at DESC LIMIT 1",
    ).bind(session).fetch_optional(db).await?;
    Ok(row.filter(|(_, content)| declares_unfinished(content)))
}

/// M269/R3: wording that marks a turn as a blocker summary rather than a finish.
///
/// Only explicit stop/blocked phrases count; an ordinary "done" summary carries
/// none of them, so finished work is never resurrected by the guard below.
const BLOCKED_SUMMARY_MARKERS: &[&str] = &[
    "任务已停止",
    "已停止本次",
    "整单停",
    "无法继续",
    "不能继续",
    "无法推进",
    "被阻塞",
    "审批被拒绝",
    "blocked",
    // M276：会话 afc40ac6 的真实措辞（M269 的清单一个都没命中）。
    "阻塞总结",
    "停在哪一步",
    "需要人工介入",
];

/// M276/R2: how a turn says the work is still un-delivered. `尚未提交、未开 PR`
/// is the incident wording; it declares unfinished work just as plainly as
/// `尚未完成` does, and two separate settlement paths read it.
const UNDELIVERED_WORK_MARKERS: &[&str] = &[
    "尚未提交",
    "没有提交",
    "未提交",
    "尚未开 pr",
    "未开 pr",
    "没有开 pr",
    "未创建 pr",
    "尚未交付",
    "未交付",
    "未完成",
    "尚未完成",
    "还没完成",
];

fn mentions_refusal(text: &str) -> bool {
    ["被拒绝", "被拒", "拒绝执行", "拦下"]
        .iter()
        .any(|marker| text.contains(marker))
}

fn declares_undelivered_work(text: &str) -> bool {
    let lower = text.to_lowercase();
    UNDELIVERED_WORK_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}

fn is_blocked_summary(text: &str) -> bool {
    let lower = text.to_lowercase();
    if BLOCKED_SUMMARY_MARKERS
        .iter()
        .any(|marker| lower.contains(&marker.to_lowercase()))
    {
        return true;
    }
    // M276/R2: `那次调用被拒绝` alone is not a blocker — a finished task can
    // mention a refusal it routed around. It only marks a blocker when the same
    // turn also says the work is still un-delivered; the caller already proved
    // nothing was delivered before this is consulted.
    mentions_refusal(&lower) && declares_undelivered_work(&lower)
}

/// M269/R3: the newest assistant message, read only by the terminal guard.
async fn latest_assistant_text(db: &SqlitePool, session: &str) -> sqlx::Result<Option<String>> {
    if !has_table(db, "messages").await? {
        return Ok(None);
    }
    sqlx::query_scalar(
        "SELECT content FROM messages WHERE session_id=? AND role='assistant' ORDER BY created_at DESC LIMIT 1",
    )
    .bind(session)
    .fetch_optional(db)
    .await
}

/// Unfinished work may wait only for an identifiable PR or background task.
async fn continue_state(db: &SqlitePool, session: &str, _at: i64, why: &str) -> sqlx::Result<Option<ThinState>> {
    if !stale_delivery_scope(db, session).await? && !delivery_fact_belongs_to_earlier_objective(db, session).await? {
        if let Some(number) = unfinished_delivery(db, session).await? {
            return Ok(Some(super::thin_state::after_final(super::thin_state::WaitNeed::External {
                what: format!("PR #{number} 状态变化"), covered: true,
            }, "本会话记录")));
        }
    }
    if live_background_count(db, session).await? > 0 {
        return Ok(Some(super::thin_state::after_final(super::thin_state::WaitNeed::External {
            what: "后台任务完成".into(), covered: true,
        }, "本会话记录")));
    }
    ask_user_without_actor(db, session, &why.chars().take(200).collect::<String>()).await.map(Some)
}

/// M278/R1：本会话里真实发生过的「审批被拒」——`permission_intents` 的 denied 行
/// 是用户当场给出的权限答复，属于结构化事实；助手在回合末尾写了什么词一律不参与。
/// 返回该行时间戳（只用于生成唯一的续接唤醒 id）。
async fn denied_intent_at(db: &SqlitePool, session: &str) -> sqlx::Result<Option<i64>> {
    if !has_table(db, "permission_intents").await? {
        return Ok(None);
    }
    let denied: Option<i64> = sqlx::query_scalar(
        "SELECT MAX(created_at) FROM permission_intents WHERE session_id=? AND status='denied'",
    )
    .bind(session)
    .fetch_optional(db)
    .await?
    .flatten();
    Ok(denied)
}

/// M282/R1：本会话是否已有真实交付事实（PR 已合并或已关闭）。已经交付的任务不再
/// 因为一条旧的拒绝被反复接续。
async fn delivery_settled(db: &SqlitePool, session: &str) -> sqlx::Result<bool> {
    if !has_table(db, "thin_delivery_refs").await?
        || !has_table(db, "thin_external_observations").await?
    {
        return Ok(false);
    }
    let settled: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM thin_external_observations observation JOIN thin_delivery_refs ref ON ref.session_id=observation.session_id AND ref.pr_number=observation.pr_number WHERE observation.session_id=? AND (observation.merged_at IS NOT NULL OR observation.completed_reason LIKE '%已关闭但未合并%')",
    )
    .bind(session)
    .fetch_one(db)
    .await?;
    Ok(settled > 0)
}

/// A recent denial can block unfinished work, but cannot authorize another run.
/// Reuse a real observer or hand the decision back to the user.
pub(crate) async fn denial_continuation(
    db: &SqlitePool,
    session: &str,
) -> sqlx::Result<Option<ThinState>> {
    if has_table(db, "chat_session_cancel_intents").await? {
        let stop: Option<i64> =
            sqlx::query_scalar("SELECT requested_at FROM chat_session_cancel_intents WHERE session_id=?")
                .bind(session)
                .fetch_optional(db)
                .await?;
        if stop.is_some() {
            return Ok(None);
        }
    }
    if delivery_settled(db, session).await? {
        return Ok(None);
    }
    let Some(denied_at) = denied_intent_at(db, session).await? else {
        return Ok(None);
    };
    if has_table(db, "messages").await? {
        unanswered_user(db, session).await?;
        let newer_user: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM messages WHERE session_id=? AND role='user' AND created_at>? AND id NOT IN (SELECT root_turn_id FROM thin_system_wake_roots))")
            .bind(session).bind(denied_at).fetch_one(db).await?;
        if newer_user { return Ok(None); }
    }
    continue_state(db, session, denied_at, "上一回合的审批被拒，任务未交付").await
}

/// Durable receipt keyed to the current merge, not just to the session.
async fn stored_closeout_reason(db: &SqlitePool, session: &str) -> sqlx::Result<Option<String>> {
    if !has_table(db, "thin_closeout_results").await? { return Ok(None); }
    sqlx::query_scalar("SELECT r.reason FROM thin_closeout_results r JOIN thin_external_observations o ON o.session_id=r.session_id AND o.pr_number=r.pr_number AND o.merged_at=r.merged_at WHERE r.session_id=?")
        .bind(session).fetch_optional(db).await
}

async fn ensure_closeout_storage(db: &SqlitePool) -> sqlx::Result<()> {
    sqlx::raw_sql("CREATE TABLE IF NOT EXISTS thin_closeout_results(session_id TEXT NOT NULL, pr_number INTEGER NOT NULL, merged_at INTEGER NOT NULL, reason TEXT NOT NULL, PRIMARY KEY(session_id,pr_number,merged_at));
        CREATE TABLE IF NOT EXISTS thin_merge_commits(repo TEXT NOT NULL, pr_number INTEGER NOT NULL, sha TEXT NOT NULL, PRIMARY KEY(repo,pr_number));
        CREATE TABLE IF NOT EXISTS thin_session_merge_commits(session_id TEXT NOT NULL, pr_number INTEGER NOT NULL, sha TEXT NOT NULL, PRIMARY KEY(session_id,pr_number));")
        .execute(db).await?;
    Ok(())
}

/// Explicit settlement only. Status projection consumes the durable receipt.
#[cfg(test)]
async fn closeout_result(db: &SqlitePool, session: &str, reason: &str) -> String {
    settle_closeout_result(db, session, reason).await.unwrap()
}

pub(crate) async fn settle_closeout_result(db: &SqlitePool, session: &str, reason: &str) -> anyhow::Result<String> {
    settle_closeout_result_with(db, session, reason, || crate::util::github_cli::admit("closeout", false)).await
}

async fn settle_closeout_result_with(db: &SqlitePool, session: &str, reason: &str, admit: impl FnOnce() -> Result<(), String>) -> anyhow::Result<String> {
    static LANE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = LANE.lock().await;
    ensure_closeout_storage(db).await?;
    if let Some(stored) = stored_closeout_reason(db, session).await? { return Ok(stored); }
    let identity: Option<(i64, i64)> = if has_column(db, "thin_external_observations", "merged_at").await? {
        sqlx::query_as("SELECT pr_number,merged_at FROM thin_external_observations WHERE session_id=? AND merged_at IS NOT NULL")
            .bind(session).fetch_optional(db).await?
    } else { None };
    let facts = match closeout_target(db, session).await {
        Ok(Some(target)) => {
            let repo = closeout_git(&target.root, &["config", "--get", &format!("remote.{}.url", target.remote)])
                .ok().and_then(|url| {
                    Some(format!("{}/{}", super::delivery::remote_host(&url)?, super::delivery::parse_owner_repo(&url)?))
                });
            let observed: Option<String> = sqlx::query_scalar("SELECT sha FROM thin_session_merge_commits WHERE session_id=? AND pr_number=?")
                .bind(session).bind(target.pr_number).fetch_optional(db).await?;
            let mut commit = observed.clone().ok_or_else(|| "数据库中没有真实合并提交编号".to_owned());
            if let Some(repo) = repo {
                let repo = repo.to_ascii_lowercase();
                let known: Option<String> = sqlx::query_scalar("SELECT sha FROM thin_merge_commits WHERE repo=? AND pr_number=?")
                    .bind(&repo).bind(target.pr_number).fetch_optional(db).await?;
                commit = match known.or(observed) {
                    Some(sha) => {
                        sqlx::query("INSERT OR IGNORE INTO thin_merge_commits VALUES (?,?,?)")
                            .bind(&repo).bind(target.pr_number).bind(&sha).execute(db).await?;
                        Ok(sha)
                    }
                    None => {
                        admit().map_err(anyhow::Error::msg)?;
                        let number = target.pr_number;
                        let root = target.root.clone();
                        let repo_arg = repo.clone();
                        let result = tokio::task::spawn_blocking(move || closeout_gh_merge_commit(&root, &repo_arg, number)).await?;
                        if let Ok(sha) = &result {
                            sqlx::query("INSERT OR IGNORE INTO thin_merge_commits VALUES (?,?,?)")
                                .bind(&repo).bind(number).bind(sha).execute(db).await?;
                        }
                        result
                    }
                };
            }
            match tokio::time::timeout(
                CLOSEOUT_PROBE_BUDGET,
                tokio::task::spawn_blocking(move || verify_closeout_with(&target, |_| commit.clone())),
            ).await {
                Ok(Ok(items)) => items,
                Ok(Err(_)) => vec!["收尾未核验：检查过程异常退出".to_string()],
                Err(_) => vec!["收尾未核验：检查超时，远端状态未知".to_string()],
            }
        }
        Ok(None) => vec!["收尾未核验：找不到本会话的工作区，无法核对合并提交、远端分支与本地改动".to_string()],
        Err(error) => vec![format!("收尾未核验：{error}")],
    };
    let result = format!("{reason}；{}。", facts.join("；"));
    if let Some((number, merged_at)) = identity {
        sqlx::query("INSERT OR IGNORE INTO thin_closeout_results VALUES (?,?,?,?)")
            .bind(session).bind(number).bind(merged_at).bind(&result).execute(db).await?;
    }
    Ok(result)
}

/// M259：核对收尾所需的仓库坐标，全部来自本会话自己的记录。
pub(crate) struct CloseoutTarget {
    pub(crate) root: std::path::PathBuf,
    /// M264/R1：本单托管工作区。构建目录只在这里面清理，工作区外与共享缓存一律不碰。
    pub(crate) worktree: std::path::PathBuf,
    pub(crate) remote: String,
    pub(crate) default_branch: String,
    pub(crate) branch: String,
    /// M264/R1：分支名来自本会话 `thin_delivery_refs`（同一 pr_number）才允许删。
    pub(crate) branch_recorded: bool,
    pub(crate) pr_number: i64,
}

const CLOSEOUT_GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
/// M262：读合并提交编号是 GitHub API 调用，给它的预算要留在一个整体探测窗口之内。
const CLOSEOUT_GH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12);
const CLOSEOUT_PROBE_BUDGET: std::time::Duration = std::time::Duration::from_secs(45);

fn closeout_git(root: &std::path::Path, args: &[&str]) -> Result<String, String> {
    let mut command = std::process::Command::new("git").no_window();
    command
        .current_dir(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(args);
    crate::agent::delivery::bounded_delivery_output_with_timeout(&mut command, CLOSEOUT_GIT_TIMEOUT)
}

/// M262：这个 PR 真实的合并提交编号。提交信息里带 `(#N)` 并不可靠——本仓库 PR #1031
/// 的合并提交 `139f4488a` 标题和正文都没有 `1031`，按文本匹配会把已合并说成没合并。
fn valid_merge_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|ch| ch.is_ascii_hexdigit())
}

fn closeout_gh_merge_commit(root: &std::path::Path, repo: &str, number: i64) -> Result<String, String> {
    let number = number.to_string();
    let mut command = crate::agent::delivery::dev_command_in("gh", root);
    command
        .current_dir(root)
        .env("GH_PROMPT_DISABLED", "1")
        .args([
            "pr",
            "view",
            number.as_str(),
            "--repo",
            repo,
            "--json",
            "mergeCommit",
            "--jq",
            ".mergeCommit.oid",
        ]);
    let raw = crate::agent::delivery::bounded_delivery_output_with_timeout(
        &mut command,
        CLOSEOUT_GH_TIMEOUT,
    )
    .map_err(|error| format!("读不到 PR #{number} 的合并提交（{error}）"))?;
    let sha = raw.trim().to_string();
    if valid_merge_sha(&sha) {
        Ok(sha)
    } else {
        Err(format!(
            "PR #{number} 没有可用的合并提交编号（gh 返回 {}）",
            if sha.is_empty() { "空" } else { sha.as_str() }
        ))
    }
}

/// M262：合并提交是否已在默认分支上。能用真实合并提交编号就用它判定；取不到编号时才
/// 退回提交信息里的 `(#N)`（查完整历史，不设条数上限）；两样都确认不了就写未核验，
/// 绝不写成「还没有这个 PR 的合并提交」。
fn closeout_merge_commit_fact(
    target: &CloseoutTarget,
    tracked: &str,
    merge_commit: Result<String, String>,
) -> (String, bool) {
    let fallback_reason = match merge_commit {
        Ok(sha) => {
            let default_branch = &target.default_branch;
            match closeout_git(
                &target.root,
                &["branch", "-a", "--contains", &sha, "--format=%(refname)"],
            ) {
                Err(error) => format!("合并提交 {sha} 不在本地仓库对象里（{error}）"),
                Ok(contains) => {
                    let wanted = format!("refs/remotes/{tracked}");
                    let local = format!("refs/heads/{default_branch}");
                    if contains
                        .lines()
                        .map(str::trim)
                        .any(|line| line == wanted || line == local)
                    {
                        return (
                            format!(
                                "合并提交已在 {default_branch} 分支（{}）",
                                &sha[..sha.len().min(8)]
                            ),
                            true,
                        );
                    }
                    return (
                        format!("{default_branch} 分支上还没有这个 PR 的合并提交"),
                        false,
                    );
                }
            }
        }
        Err(error) => error,
    };
    let needle = format!("(#{})", target.pr_number);
    let grep_arg = format!("--grep={needle}");
    match closeout_git(
        &target.root,
        &["log", "--fixed-strings", "--format=%H", &grep_arg, tracked],
    ) {
        Ok(hits) if !hits.trim().is_empty() => (
            format!(
                "合并提交已在 {} 分支（提交信息里的 PR 号）",
                target.default_branch
            ),
            true,
        ),
        Ok(_) => (
            format!(
                "合并提交未核验：{fallback_reason}；{} 的完整历史里也没有带 {needle} 的合并提交",
                target.default_branch
            ),
            false,
        ),
        Err(error) => (
            format!("合并提交未核验：{fallback_reason}；完整历史检索失败（{error}）"),
            false,
        ),
    }
}

/// M264/R1：共享缓存由 CF-BUILD 预算管理，收尾只清理本单自己的构建目录。
const SHARED_BUILD_DIR: &str = "cargo-target";
const TASK_BUILD_DIR_PREFIX: &str = "cargo-target-";
const WORKSPACE_BUILD_CACHE: &str = ".codefactory-cache";

/// cargo 目标目录的指纹结构；`CACHEDIR.TAG` 是 cargo 自己写下的边界标记。
fn looks_like_build_dir(dir: &std::path::Path) -> bool {
    dir.join("CACHEDIR.TAG").is_file()
        || dir.join(".rustc_info.json").is_file()
        || dir.join(".fingerprint").is_dir()
}

/// M264/R1：本单该清理的构建目录。只扫工作区自己，符号链接一律跳过——
/// `src-tauri/target` 通常是指向共享缓存的链接，跟随就会删到共享缓存。
fn build_dirs_to_clean(worktree: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    let cache = worktree.join(WORKSPACE_BUILD_CACHE);
    if let Ok(entries) = std::fs::read_dir(&cache) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let path = entry.path();
            let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
            if !is_dir || name == SHARED_BUILD_DIR {
                continue;
            }
            if name.starts_with(TASK_BUILD_DIR_PREFIX) || looks_like_build_dir(&path) {
                dirs.push(path);
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(worktree) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == ".git" || name == WORKSPACE_BUILD_CACHE {
                continue;
            }
            let path = entry.path();
            let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
            if is_dir && looks_like_build_dir(&path) {
                dirs.push(path);
            }
        }
    }
    dirs.sort();
    dirs
}

fn build_dir_label(worktree: &std::path::Path, path: &std::path::Path) -> String {
    path.strip_prefix(worktree)
        .unwrap_or(path)
        .to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/")
}

/// M264/R2：清理结果就是一句事实——已删、未清理（含原因）、或未核验。
fn clean_build_dirs(
    worktree: &std::path::Path,
    unverified: Option<&str>,
    blocked: Option<&str>,
) -> String {
    let dirs = build_dirs_to_clean(worktree);
    let labels: Vec<String> = dirs
        .iter()
        .map(|path| build_dir_label(worktree, path))
        .collect();
    if let Some(reason) = unverified {
        return if labels.is_empty() {
            format!("构建目录未核验：{reason}")
        } else {
            format!("构建目录 {} 未核验：{reason}", labels.join("、"))
        };
    }
    if let Some(reason) = blocked {
        return if labels.is_empty() {
            "构建目录无需清理".to_string()
        } else {
            format!("构建目录 {} 未清理：{reason}", labels.join("、"))
        };
    }
    if labels.is_empty() {
        return "构建目录无需清理".to_string();
    }
    let mut removed = Vec::new();
    let mut failed = Vec::new();
    for (path, label) in dirs.iter().zip(labels) {
        match std::fs::remove_dir_all(path) {
            Ok(_) => removed.push(label),
            Err(error) => failed.push(format!("{label} 未清理：{error}")),
        }
    }
    let mut parts = Vec::new();
    if !removed.is_empty() {
        parts.push(format!("构建目录 {} 已由系统删除", removed.join("、")));
    }
    parts.extend(failed);
    parts.join("；")
}

/// M259/R1/R2/R3：逐项核对，返回按固定顺序排列的事实句。
#[cfg(test)]
fn verify_closeout(target: &CloseoutTarget) -> Vec<String> {
    verify_closeout_with(target, |_| Err("数据库中没有真实合并提交编号".into()))
}

fn verify_closeout_with(
    target: &CloseoutTarget,
    merge_commit_of: impl Fn(&CloseoutTarget) -> Result<String, String>,
) -> Vec<String> {
    let mut facts = Vec::new();
    if !target.root.join(".git").exists() {
        let why = "未找到目标工作区的 Git 元数据";
        return vec![format!("合并提交未核验：{why}"), format!("工作区状态未核验：{why}"), format!("远端分支 {} 未核验：{why}", target.branch), format!("构建目录未核验：{why}")];
    }
    let tracked = format!("{}/{}", target.remote, target.default_branch);
    // M264/R2：无法核对的项写「未核验」，核对了但不该删的写「未清理」，两者分开。
    let mut unverified: Option<String> = None;
    let mut blocked: Option<String> = None;
    // 1. 合并提交是否已经在默认分支上（需要先更新远端引用，否则看到的是旧历史）。
    let merged = match closeout_git(&target.root, &["fetch", "--prune", &target.remote, &target.default_branch]) {
        Err(error) => {
            facts.push(format!("合并提交未核验：{error}"));
            unverified = Some(format!("合并提交未核验：{error}"));
            false
        }
        Ok(_) => {
            let (fact, merged) = closeout_merge_commit_fact(
                target,
                &tracked,
                merge_commit_of(target),
            );
            facts.push(fact);
            merged
        }
    };
    if !merged && blocked.is_none() {
        blocked = Some(format!("合并提交未确认在 {} 分支上", target.default_branch));
    }
    // 2. 本地未提交 / 未推送改动：只报告，不清理；有改动就让下面的清理一步都不走。
    match closeout_git(&target.root, &["status", "--porcelain=v1", "-uall"]) {
        Err(error) => {
            facts.push(format!("工作区状态未核验：{error}"));
            if unverified.is_none() {
                unverified = Some(format!("工作区状态未核验：{error}"));
            }
        }
        Ok(status) => {
            let dirty: Vec<&str> = status.lines().filter(|line| !line.trim().is_empty()).collect();
            if dirty.is_empty() {
                facts.push("工作区没有未提交改动".to_string());
            } else {
                let names: Vec<String> = dirty
                    .iter()
                    .take(3)
                    .map(|line| line.get(3..).unwrap_or(line).trim().to_string())
                    .collect();
                let more = if dirty.len() > names.len() { " 等" } else { "" };
                facts.push(format!(
                    "工作区还有 {} 处未提交改动（{}{more}），已原样保留",
                    dirty.len(),
                    names.join("、")
                ));
                if blocked.is_none() {
                    blocked = Some("工作区还有未提交改动".to_string());
                }
            }
            if closeout_git(&target.root, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{upstream}"]).is_err() {
                facts.push("未推送提交未核验：本地分支没有上游跟踪".to_string());
            } else {
                match closeout_git(&target.root, &["rev-list", "--count", "@{upstream}..HEAD"]) {
                    Err(error) => facts.push(format!("未推送提交未核验：{error}")),
                    Ok(count) => match count.trim().parse::<usize>() {
                        Ok(0) => facts.push("没有未推送的提交".to_string()),
                        Ok(ahead) => {
                            facts.push(format!("还有 {ahead} 个提交没有推送，已原样保留"));
                            if blocked.is_none() {
                                blocked = Some(format!("还有 {ahead} 个提交没有推送"));
                            }
                        }
                        Err(_) => facts.push(format!("未推送提交未核验：git 返回了无法解析的计数")),
                    },
                }
            }
        }
    }
    // 3. 远端分支：本会话自己的、且已在交付记录里的分支才删除（M257 授权边界不变）。
    let own_branch = !target.branch.is_empty()
        && target.branch != target.default_branch
        && target.branch != "HEAD";
    if !own_branch {
        facts.push("远端分支无需清理".to_string());
    } else if !target.branch_recorded {
        facts.push(format!(
            "远端分支 {} 未清理：本会话交付记录里没有这个分支",
            target.branch
        ));
    } else if let Some(reason) = &unverified {
        facts.push(format!("远端分支 {} 未核验：{reason}", target.branch));
    } else if let Some(reason) = &blocked {
        facts.push(format!("远端分支 {} 未清理：{reason}", target.branch));
    } else {
        match closeout_git(&target.root, &["ls-remote", "--heads", &target.remote, &target.branch]) {
            Ok(out) if out.trim().is_empty() => {
                facts.push(format!("远端分支 {} 已清理", target.branch));
            }
            Ok(_) => {
                match closeout_git(&target.root, &["push", &target.remote, "--delete", &target.branch]) {
                    Ok(_) => facts.push(format!("远端分支 {} 还在，已由系统删除", target.branch)),
                    Err(error) => facts.push(format!("远端分支 {} 还在，系统删除失败：{error}", target.branch)),
                }
            }
            Err(error) => facts.push(format!("远端分支 {} 未核验：{error}", target.branch)),
        }
    }
    // 4. 本单构建目录：共享缓存归 CF-BUILD 预算，有阻塞项时一步都不动。
    facts.push(clean_build_dirs(
        &target.worktree,
        unverified.as_deref(),
        blocked.as_deref(),
    ));
    facts
}

async fn closeout_target(db: &SqlitePool, session: &str) -> Result<Option<CloseoutTarget>, String> {
    if !has_table(db, "thin_external_observations").await.map_err(|e| e.to_string())? {
        return Ok(None);
    }
    let pr_number: Option<i64> = sqlx::query_scalar(
        "SELECT pr_number FROM thin_external_observations WHERE session_id=? AND merged_at IS NOT NULL",
    )
    .bind(session)
    .fetch_optional(db)
    .await
    .map_err(|e| e.to_string())?;
    let Some(pr_number) = pr_number else { return Ok(None) };
    if !has_table(db, "execution_workspaces").await.map_err(|e| e.to_string())?
        || !has_column(db, "execution_workspaces", "worktree_path").await.map_err(|e| e.to_string())?
    {
        return Ok(None);
    }
    // M273/R3：收尾已经删掉工作区时，核对仍要能从本会话记录的仓库根继续。
    let select = if has_column(db, "execution_workspaces", "repo_root")
        .await
        .map_err(|e| e.to_string())?
    {
        "SELECT worktree_path,branch_name,COALESCE(repo_root,'') FROM execution_workspaces WHERE session_id=? ORDER BY updated_at DESC LIMIT 1"
    } else {
        "SELECT worktree_path,branch_name,'' FROM execution_workspaces WHERE session_id=? ORDER BY updated_at DESC LIMIT 1"
    };
    let workspace: Option<(String, String, String)> = sqlx::query_as(select)
        .bind(session)
        .fetch_optional(db)
        .await
        .map_err(|e| e.to_string())?;
    let Some((path, workspace_branch, repo_root)) = workspace else {
        return Ok(None);
    };
    let recorded: Option<String> = if has_table(db, "thin_delivery_refs").await.map_err(|e| e.to_string())? {
        sqlx::query_scalar("SELECT branch FROM thin_delivery_refs WHERE session_id=? AND pr_number=?")
            .bind(session)
            .bind(pr_number)
            .fetch_optional(db)
            .await
            .map_err(|e| e.to_string())?
    } else {
        None
    };
    // M264/R1：只有交付记录里明确记着这个 PR 的分支名才允许删远端分支。
    let branch_recorded = recorded
        .as_deref()
        .is_some_and(|branch| !branch.trim().is_empty());
    let repo = crate::agent::delivery::resolve_repo(std::path::Path::new(&path), None)
        .or_else(|first| {
            if repo_root.trim().is_empty() {
                return Err(first);
            }
            crate::agent::delivery::resolve_repo(std::path::Path::new(&repo_root), None)
                .map_err(|_| first)
        })
        .map_err(|error| format!("无法读取工作区的 git 信息（{path}）：{error}"))?;
    Ok(Some(CloseoutTarget {
        worktree: std::path::PathBuf::from(&path),
        root: repo.root,
        remote: repo.remote,
        default_branch: repo.default_branch,
        branch: recorded.filter(|branch| !branch.trim().is_empty()).unwrap_or(workspace_branch),
        branch_recorded,
        pr_number,
    }))
}

/// A successful tool receipt plus an explicit closeout final is stronger than
/// a bare 'done'. Keep the final report as the outcome location, not a promise.
pub(crate) async fn closeout_report(db: &SqlitePool, session: &str) -> sqlx::Result<Option<String>> {
    if !has_table(db, "tool_calls").await? { return Ok(None); }
    sqlx::query_scalar("SELECT answer.content FROM messages answer JOIN thin_external_observations observation ON observation.session_id=answer.session_id WHERE answer.session_id=? AND answer.role='assistant' AND answer.created_at>=observation.merged_at AND answer.content LIKE '%§8 收尾完成%' AND EXISTS (SELECT 1 FROM tool_calls tool JOIN messages owner ON owner.id=tool.message_id WHERE owner.session_id=answer.session_id AND tool.created_at>=observation.merged_at AND tool.created_at<=answer.created_at AND tool.status='done' AND tool.error IS NULL AND tool.result IS NOT NULL) ORDER BY answer.created_at DESC LIMIT 1")
        .bind(session).fetch_optional(db).await
}

/// M255: one post-merge budget across all recovery sources, including legacy
/// rows whose prompt does not name the PR. Count actual fires, never row count.
pub(crate) async fn merged_closeout_fact(db: &SqlitePool, session: &str) -> sqlx::Result<Option<(String, i64)>> {
    if !has_table(db, "thin_external_observations").await?
        || !has_column(db, "thin_external_observations", "merged_at").await?
        || stale_delivery_scope(db, session).await?
        || delivery_fact_belongs_to_earlier_objective(db, session).await? { return Ok(None); }
    let fact: Option<(i64, i64)> = sqlx::query_as("SELECT observation.pr_number,observation.merged_at FROM thin_external_observations observation JOIN thin_delivery_refs ref ON ref.session_id=observation.session_id AND ref.pr_number=observation.pr_number WHERE observation.session_id=? AND observation.merged_at IS NOT NULL AND (ref.ceiling NOT IN ('ThroughRelease','through_release') OR observation.completed_reason LIKE '%已合并%')")
        .bind(session).fetch_optional(db).await?;
    let Some((number, merged_at)) = fact else { return Ok(None); };
    let fires = if has_table(db, "wakeup_schedules").await? {
        sqlx::query_scalar("SELECT COALESCE(SUM(fire_count),0) FROM wakeup_schedules WHERE session_id=? AND last_fired_at*1000>=? AND (id LIKE 'thin-closeout-%' OR id LIKE 'thin-source-repair-%' OR id LIKE 'thin-repair-%' OR id LIKE 'thin-continue-%' OR id LIKE 'continue-%')")
            .bind(session).bind(merged_at).fetch_one(db).await?
    } else { 0 };
    Ok(Some((format!("PR #{number} 已合并"), fires + i64::from(release_receipt(db, session).await?.is_some_and(|(_, state)| state == "enqueued")))))
}

pub(super) async fn release_receipt_is_current(db: &SqlitePool, session: &str, id: &str) -> sqlx::Result<bool> {
    if stale_delivery_scope(db, session).await? || delivery_fact_belongs_to_earlier_objective(db, session).await? {
        return Ok(false);
    }
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM thin_external_observations o
        JOIN thin_delivery_refs r ON r.session_id=o.session_id AND r.pr_number=o.pr_number AND r.ceiling=o.ceiling
        WHERE o.session_id=? AND 'release-run-' || o.session_id || '-' || o.pr_number || '-' || o.release_run_id=?)")
        .bind(session).bind(id).fetch_one(db).await
}

async fn release_receipt(db: &SqlitePool, session: &str) -> sqlx::Result<Option<(String, String)>> {
    if !has_column(db, "thin_external_observations", "release_run_id").await? || !has_table(db, "background_tasks").await? { return Ok(None); }
    sqlx::query_as("SELECT task.id,task.wake_state FROM thin_external_observations o JOIN background_tasks task
        ON task.id='release-run-' || o.session_id || '-' || o.pr_number || '-' || o.release_run_id
        WHERE o.session_id=?").bind(session).fetch_optional(db).await
}

/// 唯一四态判定。缓存中的 state/question/reason 不参与事实选择。
/// M148/R3：未完成的已交付 PR —— 有引用、且没有被成功关闭（closeout 未入队或
/// 观测结果是故障）—— 就是「外部进行中事项」。只要它还在，会话就不能被判 ended，
/// 否则 M142 的系统 PR 监视随 waiting 一起停摆，PR 失败无人处理。
pub(crate) async fn unfinished_delivery(db: &SqlitePool, session: &str) -> sqlx::Result<Option<i64>> {
    if !has_table(db, "thin_delivery_refs").await? {
        return Ok(None);
    }
    let number: Option<i64> = sqlx::query_scalar("SELECT pr_number FROM thin_delivery_refs WHERE session_id=?")
        .bind(session).fetch_optional(db).await?;
    let Some(number) = number else { return Ok(None) };
    if !has_table(db, "thin_external_observations").await? {
        return Ok(Some(number));
    }
    let row: Option<(Option<String>, i64)> = sqlx::query_as(
        "SELECT completed_reason, COALESCE(closeout_queued,0) FROM thin_external_observations WHERE session_id=? AND pr_number=?",
    ).bind(session).bind(number).fetch_optional(db).await?;
    Ok(match row {
        None => Some(number),
        Some((reason, queued)) => {
            let finished = queued == 1
                && reason.as_deref().is_some_and(|reason| !is_external_failure(reason));
            (!finished).then_some(number)
        }
    })
}

/// M210：会话里还没结算的回合，用于给模型可用性唤醒挂上正确的 `root_turn_id`。
async fn open_root_turn(db: &SqlitePool, session: &str) -> sqlx::Result<Option<String>> {
    if !has_table(db, "chat_turn_state").await? { return Ok(None); }
    sqlx::query_scalar(
        "SELECT root_turn_id FROM chat_turn_state
          WHERE session_id=? AND completed_at IS NULL
          ORDER BY updated_at DESC LIMIT 1",
    )
    .bind(session)
    .fetch_optional(db)
    .await
}

/// M188: only process-local ownership is execution evidence. Persisted rows
/// survive a restart and must never manufacture an executor.
async fn has_active_work(_db: &SqlitePool, session: &str) -> sqlx::Result<bool> {
    // A retained cancellation handle is not an executor: callers can keep it
    // after unregistering a completed run (including the real liveness smoke).
    Ok(crate::session_executor_alive(session) == Some(true))
}

async fn live_background_count(db: &SqlitePool, session: &str) -> sqlx::Result<i64> {
    if !has_table(db, "background_tasks").await?
        || !has_column(db, "background_tasks", "pid").await?
        || !has_column(db, "background_tasks", "process_started_at").await? { return Ok(0); }
    let processes: Vec<(Option<i64>, Option<String>)> = sqlx::query_as("SELECT pid,process_started_at FROM background_tasks WHERE session_id=? AND status='running'")
        .bind(session).fetch_all(db).await?;
    Ok(processes.into_iter().filter(|(pid, marker)| {
        pid.and_then(|pid| u32::try_from(pid).ok())
            .and_then(super::background_tasks::process_start_marker)
            .zip(marker.as_ref()).is_some_and(|(current, recorded)| &current == recorded)
    }).count() as i64)
}

/// M206: conservative transcript guard shared by every terminal writer.
/// System-wake roots are durably tagged at admission, never identified by prose.
pub(crate) async fn unanswered_user(db: &SqlitePool, session: &str) -> sqlx::Result<bool> {
    if !has_table(db, "messages").await? || !has_column(db, "messages", "role").await? {
        return Ok(false);
    }
    sqlx::query("CREATE TABLE IF NOT EXISTS thin_system_wake_roots(root_turn_id TEXT PRIMARY KEY)").execute(db).await?;
    let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages user WHERE user.session_id=? AND user.role='user' AND NOT EXISTS (SELECT 1 FROM thin_system_wake_roots wake WHERE wake.root_turn_id=user.id) AND NOT EXISTS (SELECT 1 FROM messages answer WHERE answer.session_id=user.session_id AND answer.role='assistant' AND answer.created_at>=user.created_at)")
        .bind(session).fetch_one(db).await?;
    Ok(pending > 0)
}

/// Atomically retire abandoned turns before deriving any session projection.
/// Snapshot exact roots so concurrent admission cannot sweep a newly created turn.
pub(crate) async fn reconcile_orphan_turns(db: &SqlitePool) -> sqlx::Result<u64> {
    if !has_table(db, "chat_turn_state").await? { return Ok(0); }
    let rows: Vec<(String, String, i64)> = sqlx::query_as("SELECT root_turn_id,session_id,revision FROM chat_turn_state WHERE completed_at IS NULL AND terminal_reason IS NULL")
        .fetch_all(db).await?;
    let mut retired = 0;
    let mut orphaned = Vec::new();
    let has_interruptions = has_table(db, "thin_restart_interruptions").await?;
    let has_wakes = has_table(db, "wakeup_schedules").await?;
    for (root, session, revision) in rows {
        let Some(birth) = crate::storage::db::current_process_started_at_ms() else { continue; };
        let has_controls = has_table(db, "chat_run_controls").await?;
        if has_controls {
            let owned: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_run_controls WHERE root_turn_id=? AND created_process_instance=?")
                .bind(&root).bind(crate::agent::objective::current_process_instance()).fetch_one(db).await?;
            if owned > 0 { continue; }
        }
        let activity: i64 = sqlx::query_scalar("SELECT MAX(updated_at) FROM chat_turn_state WHERE session_id=?")
            .bind(&session).fetch_one(db).await?;
        let message_activity: Option<i64> = if has_table(db, "messages").await? {
            sqlx::query_scalar("SELECT MAX(created_at) FROM messages WHERE session_id=?").bind(&session).fetch_one(db).await?
        } else { None };
        if activity.max(message_activity.unwrap_or(0)) >= birth || unanswered_user(db, &session).await? { continue; }
        // M200/R1: a durable wake owns the interrupted root after the restart
        // claim has been consumed. A cached waiting state alone is not evidence.
        if has_wakes {
            let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE session_id=? AND root_turn_id=? AND status='pending'")
                .bind(&session).bind(&root).fetch_one(db).await?;
            if pending > 0 { continue; }
        }
        // Retain the interrupted root; the user handoff owns resumption.
        if super::usage_windows::model_wait::load(db, &session).await?.is_some() {
            continue;
        }
        if has_interruptions {
            let interrupted: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM thin_restart_interruptions WHERE root_turn_id=?")
                .bind(&root).fetch_one(db).await?;
            if interrupted > 0 { continue; }
        }
        if crate::session_executor_alive(&session) != Some(false)
            || has_active_work(db, &session).await? { continue; }
        orphaned.push((root, revision));
    }
    let mut tx = db.begin().await?;
    for (root, revision) in orphaned {
        let now = chrono::Utc::now().timestamp_millis();
        let result = sqlx::query("UPDATE chat_turn_state SET phase='settled',status='completed',revision=revision+1,terminal_reason='orphaned_by_restart',completed_at=?,updated_at=? WHERE root_turn_id=? AND revision=? AND completed_at IS NULL AND terminal_reason IS NULL")
            .bind(now).bind(now).bind(&root).bind(revision).execute(&mut *tx).await?;
        retired += result.rows_affected();
    }
    tx.commit().await?;
    Ok(retired)
}

/// M188: repair every phantom running projection on startup and once per minute.
pub(crate) async fn reconcile_running_liveness(db: &SqlitePool) -> sqlx::Result<()> {
    reconcile_orphan_turns(db).await?;
    super::thin_state::ensure(db).await?;
    let sessions: Vec<String> = sqlx::query_scalar("SELECT session_id FROM thin_session_state WHERE state='running'").fetch_all(db).await?;
    for session in sessions {
        if current_process_admission(db, &session).await? { continue; }
        if crate::session_executor_alive(&session) != Some(false) { continue; }
        tracing::warn!(session, "running without executor; automatic recovery rederives projection");
        refresh(db, &session).await?;
    }
    // M211/R4：被上一单 PR 合并误判结束的续接会话重新开张，并挂一条新的续接唤醒。
    // 只碰「交付范围已过期 + 最新助手回答声明未完成」的 ended 会话，真收尾不受影响。
    let ended: Vec<String> = sqlx::query_scalar("SELECT session_id FROM thin_session_state WHERE state='ended' AND reason LIKE '%已合并%'")
        .fetch_all(db).await?;
    for session in ended {
        if current_process_admission(db, &session).await? { continue; }
        if crate::session_executor_alive(&session) != Some(false) { continue; }
        if !stale_delivery_scope(db, &session).await? { continue; }
        if assistant_declared_unfinished(db, &session).await?.is_none() { continue; }
        tracing::warn!(session, "reopening continuation mis-ended by a previous objective PR merge");
        refresh(db, &session).await?;
    }
    Ok(())
}

pub async fn derive_state(db: &SqlitePool, session: &str) -> sqlx::Result<ThinState> {
    let mut state = derive_candidate(db, session).await?;
    if state.state != SessionState::WaitingWake { return Ok(state); }
    let previous = super::thin_state::load(db, session).await?;
    if let Some(old) = previous.as_ref().filter(|old| old.state == state.state) {
        state.updated_at = old.updated_at;
    }
    // M202/R1: one boundary for every WaitingWake branch. No prose-only source
    // may escape. Persist the exact row reference with the projection atomically.
    super::background_tasks::ensure_schema(db).await?;
    super::thin_state::ensure(db).await?;
    ensure_pr_monitor(db, session).await?;
    let has_monitor = has_table(db, "thin_external_observations").await?;
    let mut tx = crate::storage::db::begin_write(db).await?;
    let wake: Option<String> = sqlx::query_scalar("SELECT id FROM wakeup_schedules WHERE session_id=? AND status='pending' AND source<>'user_requested' ORDER BY next_at,id LIMIT 1")
        .bind(session).fetch_optional(&mut *tx).await?;
    let monitor: Option<i64> = if has_monitor {
        sqlx::query_scalar("SELECT pr_number FROM thin_external_observations WHERE session_id=? AND (completed_reason IS NULL OR completed_reason NOT LIKE '%已合并%')")
            .bind(session).fetch_optional(&mut *tx).await?
    } else { None };
    let task: Option<String> = sqlx::query_scalar("SELECT id FROM background_tasks WHERE session_id=? AND (status='running' OR wake_state='pending') LIMIT 1")
        .bind(session).fetch_optional(&mut *tx).await?;
    state.wake_source = Some(if let Some(id) = wake {
        format!("pending wakeup：{id}")
    } else if let Some(number) = monitor {
        sqlx::query("UPDATE thin_external_observations SET next_check_at=MAX(next_check_at,observed_at+180000) WHERE session_id=?")
            .bind(session).execute(&mut *tx).await?;
        format!("系统 PR 监视订阅：{session}/PR#{number}")
    } else if let Some(id) = task {
        format!("后台任务：{id}")
    } else {
        tx.rollback().await?;
        return ask_user_without_actor(db, session, state.waiting_for.as_deref().unwrap_or("原任务")).await;
    });
    sqlx::query("INSERT INTO thin_session_state(session_id,state,waiting_for,wake_source,reason,updated_at) VALUES (?,'waiting_wake',?,?,?,?) ON CONFLICT(session_id) DO UPDATE SET state='waiting_wake',waiting_for=excluded.waiting_for,wake_source=excluded.wake_source,reason=excluded.reason,updated_at=excluded.updated_at")
        .bind(session).bind(&state.waiting_for).bind(&state.wake_source).bind(&state.reason).bind(state.updated_at).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(state)
}

async fn derive_candidate(db: &SqlitePool, session: &str) -> sqlx::Result<ThinState> {
    // M230/R3: re-reading historical delivery receipts is not new input. Preserve
    // the entire ended projection until a newer message/objective/observation or
    // an explicitly admitted executor/wake exists. observed_at is only a poll time.
    if let Some(previous) = super::thin_state::load(db, session).await?
        .filter(|state| state.state == SessionState::Ended
            && !state.reason.as_deref().is_some_and(|reason| reason.starts_with("cancelled"))) {
        let mut fresh = crate::session_executor_alive(session) == Some(true);
        for (table, query) in [
            ("messages", "SELECT COUNT(*) FROM messages WHERE session_id=? AND created_at>?"),
            ("objectives", "SELECT COUNT(*) FROM objectives WHERE session_id=? AND created_at>? AND status NOT IN ('completed','cancelled','failed','legacy_orphan')"),
            ("thin_external_observations", "SELECT COUNT(*) FROM thin_external_observations WHERE session_id=? AND merged_at>?"),
            ("wakeup_schedules", "SELECT COUNT(*) FROM wakeup_schedules WHERE session_id=? AND status='pending' AND created_at*1000>?"),
        ] {
            if has_table(db, table).await? {
                let count: i64 = sqlx::query_scalar(query).bind(session).bind(previous.updated_at).fetch_one(db).await?;
                fresh |= count > 0;
            }
        }
        // Preserve M211's narrowly scoped recovery of a proven mis-ended
        // continuation, not a generic reopening based on an old PR receipt.
        let interrupted_continuation = stale_delivery_scope(db, session).await?
            && assistant_declared_unfinished(db, session).await?.is_some();
        if !fresh && !interrupted_continuation { return Ok(previous); }
    }
    clear_text_pr_association(db, session).await?;
    super::workspace_recovery_budget::ensure(db).await?;
    // M211/R1：上一单 objective 的 PR 与收尾结算不代表本单做完。
    let stale_scope = stale_delivery_scope(db, session).await?;
    let settled: Option<String> = sqlx::query_scalar("SELECT settled_reason FROM workspace_recovery_budget WHERE session_id=?")
        .bind(session).fetch_optional(db).await?.flatten();
    let at = chrono::Utc::now().timestamp_millis();
    if has_table(db, "chat_session_cancel_intents").await? {
        let stop: Option<i64> = sqlx::query_scalar("SELECT requested_at FROM chat_session_cancel_intents WHERE session_id=?")
            .bind(session).fetch_optional(db).await?;
        if let Some(stop) = stop {
            let newer_user: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE session_id=? AND role='user' AND created_at>?")
                .bind(session).bind(stop).fetch_one(db).await?;
            if newer_user == 0 {
                return Ok(ThinState::ended("cancelled：用户已停止会话", "本会话记录"));
            }
        }
    }
    // M139: permission waits are facts even while the executor is alive.
    // Cancellation above remains authoritative; resolved/expired prompts do not wait.
    if has_table(db, "permission_intents").await? {
        let pending: Option<(String, String)> = sqlx::query_as(
            "SELECT tool_name,prompt_args_json FROM permission_intents WHERE session_id=? AND status='pending' AND expires_at>? ORDER BY created_at DESC LIMIT 1",
        ).bind(session).bind(at).fetch_optional(db).await?;
        if let Some((tool, args)) = pending {
            let args = serde_json::from_str::<serde_json::Value>(&args).unwrap_or_default();
            let summary = args.get("command").and_then(serde_json::Value::as_str).unwrap_or(&tool);
            let summary: String = summary.chars().take(240).collect();
            return Ok(ThinState {
                state: SessionState::WaitingUser,
                question: Some(format!("需要你批准执行：{summary}")),
                ..ThinState::running()
            });
        }
    }
    if has_active_work(db, session).await? {
        tracing::warn!(session, "active work protects session from terminal projection");
        return Ok(ThinState::running());
    }
    if unanswered_user(db, session).await? {
        let user_at: Option<i64> = sqlx::query_scalar("SELECT MAX(created_at) FROM messages WHERE session_id=? AND role='user'").bind(session).fetch_one(db).await?;
        if let Some(wait) = super::thin_state::load(db, session).await?.filter(|state| state.state == SessionState::WaitingUser && state.updated_at >= user_at.unwrap_or(0) && state.question.is_some()) {
            return Ok(wait);
        }
        return Ok(executor_missing_state());
    }
    // M226/R1：交付类结算事实先过「本会话是否真的结束了」这一关。
    let settled = match settled.filter(|reason| !(stale_scope && reason.contains("PR #"))) {
        Some(reason) if reason.contains("PR #") && !delivery_closeout_may_end(db, session).await? => None,
        other => other,
    };
    if let Some(reason) = settled {
        return Ok(ThinState::ended(&reason, "本会话记录"));
    }
    match crate::session_executor_alive(session) {
        Some(true) => return Ok(ThinState::running()),
        None => return Ok(ThinState {
            state: SessionState::WaitingWake,
            waiting_for: Some("系统自动重试/自愈：重新核对执行者".into()),
            wake_source: Some("系统周期活性检查".into()),
            ..ThinState::running()
        }),
        Some(false) => {}
    }
    // M255: same-PR post-merge recovery is bounded before any source-repair
    // or assistant-declared-unfinished branch can rearm a model round.
    if let Some((reason, fires)) = merged_closeout_fact(db, session).await? {
        if fires > 0 {
            let result = if let Some(stored) = stored_closeout_reason(db, session).await? {
                stored
            } else if closeout_report(db, session).await?.is_some() {
                format!("{reason}；收尾已完成，明细见本会话工具记录")
            } else { reason };
            return Ok(ThinState::ended(&result, "本会话记录"));
        }
        if let Some((_, receipt)) = release_receipt(db, session).await? {
            if receipt == "pending" {
                return Ok(super::thin_state::after_final(super::thin_state::WaitNeed::External {
                    what: "等待发布运行完成通知".into(), covered: true,
                }, "本会话记录"));
            }
        }
        // Recover the recorded merge reason for older merge-only observations.
        sqlx::query("UPDATE thin_external_observations SET completed_reason=? WHERE session_id=? AND completed_reason IS NULL")
            .bind(&reason).bind(session).execute(db).await?;
    }
    // Keep a wake guard handoff visible across projection refreshes, but never
    // let it swallow a newer human message or a proven merge closeout.
    if let Some(wait) = super::thin_state::load(db, session).await?.filter(|state| state.state == SessionState::WaitingUser) {
        if wait.reason.as_deref() == Some("wait_needs_actor") {
            let newer_user: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM messages WHERE session_id=? AND role='user' AND created_at>? AND id NOT IN (SELECT root_turn_id FROM thin_system_wake_roots))")
                .bind(session).bind(wait.updated_at).fetch_one(db).await?;
            if !newer_user && unfinished_delivery(db, session).await?.is_none() && live_background_count(db, session).await? == 0 {
                return Ok(wait);
            }
        }
        if merged_closeout_fact(db, session).await?.is_none() && has_table(db, "messages").await? && has_table(db, "thin_wake_streak").await? {
            let newer_user: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM messages WHERE session_id=? AND role='user' AND created_at>? AND id NOT IN(SELECT root_turn_id FROM thin_system_wake_roots))")
                .bind(session).bind(wait.updated_at).fetch_one(db).await?;
            if !newer_user && (wait.question.as_deref().is_some_and(|q| q.starts_with("自动继续连续 3 次没有产生进展"))
                || (wait.question.is_some() && super::background_tasks::final_user_request(db, session).await? == wait.question)) {
                return Ok(wait);
            }
        }
    }
    // M211/R2：回合自己说「还没做完」不能被翻译成「任务结束」；必须有真实续接唤醒。
    if let Some((at_answer, why)) = assistant_declared_unfinished(db, session).await? {
        if let Some(state) = continue_state(db, session, at_answer, &why).await? { return Ok(state); }
    }
    let pending_background: i64 = if has_table(db, "background_tasks").await? {
        sqlx::query_scalar("SELECT COUNT(*) FROM background_tasks WHERE session_id=? AND wake_state='pending'")
            .bind(session).fetch_one(db).await?
    } else { 0 };
    let due_wakes: i64 = if has_table(db, "wakeup_schedules").await? {
        sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE session_id=? AND status='pending' AND source<>'user_requested' AND next_at<=?")
            .bind(session).bind(at / 1000).fetch_one(db).await?
    } else { 0 };
    let tasks = live_background_count(db, session).await?;
    if tasks > 0 {
        return Ok(super::thin_state::after_final(super::thin_state::WaitNeed::External {
            what: "后台任务".into(), covered: true,
        }, "本会话记录"));
    }
    let wakes: i64 = if has_table(db, "wakeup_schedules").await? {
        sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE session_id=? AND status='pending' AND source<>'user_requested' AND next_at>?")
            .bind(session).bind(at / 1000).fetch_one(db).await?
    } else { 0 };
    // M211/R1：上一单的 closeout 完成事实同样只对本单有效。
    let completed = completed_external(db, session).await?
        .filter(|reason| !(stale_scope && reason.contains("PR #")));
    // M174: terminal PR facts outrank a cached waiting_wake projection. Keep
    // waiting for the durable closeout/closed-PR turn, never for another merge.
    let terminal_pr: Option<(String, i64)> = if has_table(db, "thin_external_observations").await? {
        sqlx::query_as("SELECT observation.completed_reason,observation.closeout_queued FROM thin_external_observations observation JOIN thin_delivery_refs ref ON ref.session_id=observation.session_id AND ref.pr_number=observation.pr_number AND ref.ceiling=observation.ceiling WHERE observation.session_id=? AND (observation.completed_reason LIKE '%已合并%' OR observation.completed_reason LIKE '%已关闭但未合并%')")
            .bind(session).fetch_optional(db).await?
    } else { None };
    let terminal_pr = terminal_pr.filter(|(reason, _)| !(stale_scope && reason.contains("PR #")));
    if let Some((reason, queued)) = terminal_pr {
        let prefix = if reason.contains("已关闭但未合并") { "thin-repair-%" } else { "thin-closeout-%" };
        let answered: i64 = if has_table(db, "wakeup_schedules").await? {
            sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules wake JOIN messages answer ON answer.session_id=wake.session_id AND answer.role='assistant' AND answer.created_at>=wake.last_fired_at*1000 AND TRIM(answer.content)<>'' AND (answer.tool_calls IS NULL OR answer.tool_calls='' OR answer.tool_calls='[]') AND (answer.completion_state IS NULL OR answer.completion_state='' OR answer.completion_state='final') WHERE wake.session_id=? AND wake.id LIKE ? AND wake.status='done' AND wake.prompt LIKE ? AND NOT EXISTS (SELECT 1 FROM messages user WHERE user.session_id=answer.session_id AND user.role='user' AND user.created_at>answer.created_at)")
                .bind(session).bind(prefix).bind(format!("{reason}%")).fetch_one(db).await?
        } else { 0 };
        let legacy_closed_out: i64 = if reason.contains("已合并") && has_table(db, "messages").await? {
            sqlx::query_scalar("SELECT COUNT(*) FROM messages answer JOIN thin_external_observations observation ON observation.session_id=answer.session_id WHERE answer.session_id=? AND observation.merged_at IS NOT NULL AND answer.created_at>=observation.merged_at AND answer.role='assistant' AND answer.content LIKE '%§8 收尾完成%' AND (answer.tool_calls IS NULL OR answer.tool_calls='' OR answer.tool_calls='[]') AND (answer.completion_state IS NULL OR answer.completion_state='' OR answer.completion_state='final') AND NOT EXISTS (SELECT 1 FROM messages user WHERE user.session_id=answer.session_id AND user.role='user' AND user.created_at>answer.created_at)")
                .bind(session).fetch_one(db).await?
        } else { 0 };
        let may_end = delivery_closeout_may_end(db, session).await?;
        if (legacy_closed_out > 0 || (queued == 1 && answered > 0)) && may_end {
            return Ok(ThinState::ended(&reason, "本会话记录"));
        }
        let closeout_source = ensure_terminal_wake(db, session, &reason, prefix).await?;
        if let Err(note) = closeout_source {
            return Ok(ThinState::ended(&format!("{reason}；{note}"), "本会话记录"));
        }
        // M226/R1/R3：合并只结算上一单；本会话仍在做当前任务时，状态和措辞都必须是
        // 「继续当前任务」，不能把用户推向 §8 收尾。
        if !may_end {
            return Ok(ThinState {
                state: SessionState::WaitingWake,
                waiting_for: Some(format!("{reason}；继续当前任务")),
                wake_source: Some(format!("pending wakeup：{}", closeout_source.unwrap())),
                reason: Some(format!("{reason}；继续当前任务")),
                ..ThinState::running()
            });
        }
        return Ok(ThinState {
            state: SessionState::WaitingWake,
            waiting_for: Some(format!("{reason}，等待 §8 收尾")),
            wake_source: Some(format!("pending wakeup：{}", closeout_source.unwrap())),
            reason: Some(format!("{reason}；系统自动重试/自愈：接续收尾")),
            ..ThinState::running()
        });
    }
    if let Some(reason) = completed.as_ref().filter(|reason| !is_external_failure(reason)) {
        let final_after_wake: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules wake JOIN messages answer ON answer.session_id=wake.session_id AND answer.role='assistant' AND answer.created_at>=wake.last_fired_at*1000 AND TRIM(answer.content)<>'' AND (answer.tool_calls IS NULL OR answer.tool_calls='' OR answer.tool_calls='[]') AND (answer.completion_state IS NULL OR answer.completion_state='' OR answer.completion_state='final') WHERE wake.session_id=? AND wake.id LIKE 'thin-closeout-%' AND wake.status='done' AND NOT EXISTS (SELECT 1 FROM messages user WHERE user.session_id=answer.session_id AND user.role='user' AND user.created_at>answer.created_at)")
            .bind(session).fetch_one(db).await?;
        if final_after_wake > 0 {
            return Ok(ThinState::ended(reason, "本会话记录"));
        }
    }
    let mut terminal: Option<(i64, String)> = None;
    let mut stopped_at = 0;
    if has_table(db, "chat_session_cancel_intents").await? {
        let stop: Option<i64> = sqlx::query_scalar("SELECT requested_at FROM chat_session_cancel_intents WHERE session_id=?")
            .bind(session).fetch_optional(db).await?;
        stopped_at = stop.unwrap_or(0);
        terminal = stop.map(|time| (time, "cancelled：用户已停止会话".into()));
    }
    if has_table(db, "chat_turn_state").await? {
        // 阶段 2 P0/R1：只有真实终止事实才算数。`objective_already_terminal` 与
        // `superseded_at_startup` 是 legacy 目标收敛在重启时写给回合投影的，
        // 不代表 thin 会话结束——v1.91.7 就是这样把还在跑 `sleep 60` 的会话判成
        // “已结束（目标已终态）”。已写坏的投影在这里被忽略。
        let end: Option<(i64, String)> = sqlx::query_as(
            "SELECT COALESCE(completed_at,updated_at),terminal_reason FROM chat_turn_state WHERE session_id=? AND terminal_reason IS NOT NULL AND terminal_reason NOT IN ('objective_already_terminal','superseded_at_startup') ORDER BY COALESCE(completed_at,updated_at) DESC LIMIT 1",
        ).bind(session).fetch_optional(db).await?;
        if let Some(end) = end { if terminal.as_ref().is_none_or(|old| end.0 > old.0) { terminal = Some(end); } }
    }
    if terminal.as_ref().is_some_and(|(_, reason)| reason == "delivery_pending") {
        if let Some(state) = super::thin_state::load(db, session).await?.filter(|state| state.state == SessionState::WaitingUser) {
            return Ok(state);
        }
    }
    // M278/R1 + M282/R1：判定已下沉到 `denial_continuation`，回合结束结算走同一个函数。
    if completed.is_none() && !stale_scope {
        if let Some(state) = denial_continuation(db, session).await? {
            return Ok(state);
        }
    }
    let mut pending_question_at = 0;
    if has_table(db, "thin_wait_notes").await? {
        pending_question_at = sqlx::query_scalar::<_, Option<i64>>("SELECT MAX(question.created_at) FROM thin_wait_notes note JOIN messages question ON question.id=note.root_turn_id WHERE note.session_id=? AND NOT EXISTS (SELECT 1 FROM messages answer WHERE answer.session_id=note.session_id AND answer.role='user' AND answer.created_at>question.created_at)")
            .bind(session).fetch_one(db).await?.unwrap_or(0);
    }
    if has_table(db, "messages").await? {
        let answer: Option<i64> = sqlx::query_scalar(
            "SELECT created_at FROM messages WHERE session_id=? AND role='assistant' AND TRIM(content)<>'' AND (tool_calls IS NULL OR tool_calls='' OR tool_calls='[]') AND (completion_state IS NULL OR completion_state='' OR completion_state='final') ORDER BY created_at DESC LIMIT 1",
        ).bind(session).fetch_optional(db).await?;
        if let Some(time) = answer.filter(|_| pending_question_at == 0) { if terminal.as_ref().is_none_or(|old| time > old.0) { terminal = Some((time, "最终回答已完成".into())); } }
    }
    // M142：已交付引用本身就是系统心跳监视源；最终回答不终止未达 ceiling 的 PR。
    // 真实提问仍由下面的未回答问题事实处理，审批和停止已在最前面处理。
    if completed.as_deref().is_some_and(is_external_failure) {
        let repaired: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules wake JOIN messages answer ON answer.session_id=wake.session_id AND answer.role='assistant' AND answer.created_at>=wake.last_fired_at*1000 AND TRIM(answer.content)<>'' AND (answer.tool_calls IS NULL OR answer.tool_calls='' OR answer.tool_calls='[]') AND (answer.completion_state IS NULL OR answer.completion_state='' OR answer.completion_state='final') WHERE wake.session_id=? AND wake.id LIKE 'thin-repair-%' AND wake.status='done' AND wake.prompt LIKE (SELECT completed_reason || '%' FROM thin_external_observations WHERE session_id=?)")
            .bind(session).bind(session).fetch_one(db).await?;
        if repaired == 0 && pending_question_at == 0 {
            return Ok(ThinState {
                state: SessionState::WaitingWake,
                waiting_for: Some("系统自动重试/自愈：接续 PR 检查结果".into()),
                wake_source: Some("持久投递器自动重试".into()),
                ..ThinState::running()
            });
        }
    }
    // M148/R3：未完成的已交付 PR 是外部进行中事项——只要它还在，下面的终态推导
    // 不得结束会话。v1.91.x 的现场：等待 PR 的会话被写成
    // `ended/superseded_by_user_reprompt`，M142 的系统 PR 监视随之停摆，PR 失败
    // 无人处理。真实提问（pending_question_at）仍然优先，停止/审批已在最前面处理。
    if pending_question_at == 0 && !stale_scope {
        if let Some(number) = unfinished_delivery(db, session).await? {
            return Ok(ThinState {
                state: SessionState::WaitingWake,
                waiting_for: Some(format!("等 PR #{number} 合并/CI")),
                wake_source: Some("系统 PR 监视（心跳，间隔不少于 180 秒）".into()),
                reason: Some("PR 未合并前不结束会话".into()),
                ..ThinState::running()
            });
        }
    }
    if pending_question_at == 0 && !stale_scope
        && (completed.is_none() || completed.as_deref().is_some_and(is_external_failure))
        && has_table(db, "thin_delivery_refs").await? {
        let number: Option<i64> = sqlx::query_scalar("SELECT pr_number FROM thin_delivery_refs WHERE session_id=?")
            .bind(session).fetch_optional(db).await?;
        if let Some(number) = number {
            return Ok(ThinState {
                state: SessionState::WaitingWake,
                waiting_for: Some(format!("等 PR #{number} 合并/CI")),
                wake_source: Some("系统 PR 监视（心跳，间隔不少于 180 秒）".into()),
                ..ThinState::running()
            });
        }
    }
    let latest_user: Option<i64> = if has_table(db, "messages").await? {
        sqlx::query_scalar("SELECT MAX(created_at) FROM messages WHERE session_id=? AND role='user'")
            .bind(session).fetch_one(db).await?
    } else { None };
    let cutoff = terminal.as_ref().map_or(0, |end| end.0);
    if latest_user.is_some_and(|time| time > cutoff) {
        // M146/R2：定时唤醒写入的用户消息如果没有回合真正开始（执行者已死、也没有
        // 助手回答），不能把会话永久投影成 running。v1.91.15 现场（d632e17a）就是这样
        // 唤醒后 running 30 分钟、零助手回复。
        if latest_user.is_some_and(|time| time > cutoff)
            && wake_without_a_turn(db, session, latest_user.unwrap_or_default()).await? {
            // M209: absence of an assistant is missing execution, not completion.
            return Ok(executor_missing_state());
        }
        // A newly admitted message is a fact even before the transport is registered.
        if terminal.is_some() && pending_background + due_wakes == 0 {
            return Ok(executor_missing_state());
        }
    } else if let Some((_, reason)) = &terminal {
        // M269/R3：被拒/受阻后模型写的「阻断总结」不是终态事实。会话 833ac8cb 里一次
        // 审批拒绝让模型写下「任务已停止」，派生随即把会话结成 ended，尽管改动已回滚、
        // 只差读测试结果与提交。未交付（无真实完成事实）、没有停止意图、最新回合是
        // 阻断措辞时，挂一条真实续接唤醒，让系统自己把剩余工作接回来。
        if reason == "最终回答已完成"
            && stopped_at == 0
            && completed.as_deref().is_none_or(is_external_failure)
            && latest_assistant_text(db, session)
                .await?
                .is_some_and(|text| is_blocked_summary(&text))
        {
            let at = terminal.as_ref().map_or(0, |end| end.0);
            if let Some(state) = continue_state(
                db,
                session,
                at,
                "上一回合以阻断总结结束，任务尚未交付：接续剩余工作",
            )
            .await?
            {
                return Ok(state);
            }
        }
        if completed.as_deref().is_some_and(|value| !is_external_failure(value))
            && unfinished_delivery(db, session).await?.is_none() {
            return Ok(ThinState::ended(reason, "本会话记录"));
        }
        let previous = super::thin_state::load(db, session).await?;
        // A final answer may deliberately settle to waiting_wake. A stop never does.
        // M158/R3：历史上写进库里的「没有活着的唤醒源」问题（waiting_user +
        // 内部用词）同样不算终态，交给下面的派生重新登记监视。
        let still_waiting = previous.as_ref().is_some_and(|state| {
            state.state == SessionState::WaitingWake
                || (state.state == SessionState::WaitingUser
                    && state.question.as_deref().is_some_and(has_internal_wording))
        });
        if stopped_at > 0 || !still_waiting {
            return Ok(ThinState::ended(reason, "本会话记录"));
        }
    }
    if tasks + wakes > 0 {
        return Ok(super::thin_state::after_final(super::thin_state::WaitNeed::External {
            what: "后台任务或未来定时唤醒".into(), covered: true,
        }, "本会话记录"));
    }
    if has_table(db, "thin_wait_notes").await? {
        // A note names an observed question; a subsequent user answer consumes it.
        let note: Option<(String, Option<String>)> = sqlx::query_as("SELECT waiting_for,root_turn_id FROM thin_wait_notes WHERE session_id=?")
            .bind(session).fetch_optional(db).await?;
        if let Some((what, Some(root))) = note {
            let unanswered: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages question WHERE question.id=? AND question.session_id=? AND question.created_at>? AND NOT EXISTS (SELECT 1 FROM messages answer WHERE answer.session_id=question.session_id AND answer.role='user' AND answer.created_at>question.created_at)")
                .bind(root).bind(session).bind(cutoff).fetch_one(db).await?;
            if unanswered > 0 && !super::thin::is_external_object(&what) {
                return Ok(ThinState { state: SessionState::WaitingUser, question: Some(what), ..ThinState::running() });
            }
        }
    }
    if due_wakes > 0 && pending_background == 0
        && terminal.as_ref().is_some_and(|(_, reason)| reason == "最终回答已完成")
        && latest_user.is_none_or(|time| time <= cutoff) {
        return Ok(ThinState::ended("最终回答已完成", "本会话记录"));
    }
    if pending_background + due_wakes > 0 {
        return Ok(ThinState {
            state: SessionState::WaitingWake,
            waiting_for: Some("系统自动重试/自愈：接续后台结果".into()),
            wake_source: Some("持久投递器自动重试".into()),
            ..ThinState::running()
        });
    }
    if let Some(previous) = super::thin_state::load(db, session).await? {
        // M158/R1+R2+R3：还在等外部事项（PR / CI / 发版）时，系统自己登记监视，
        // 状态是 waiting_wake；只有真的等用户决定时才问用户，而且用他能回答的话。
        // 历史上那条「没有活着的唤醒源，请选择继续监视或结束任务」的内部问题
        // 也在这里被重新派生掉，不让它永久粘在界面上。
        let internal_limbo = previous.state == SessionState::WaitingUser
            && previous
                .question
                .as_deref()
                .is_some_and(has_internal_wording);
        if previous.state == SessionState::WaitingWake || internal_limbo {
            let monitored = if stale_scope { None } else { ensure_pr_monitor(db, session).await? };
            if let Some(number) = monitored {
                return Ok(ThinState {
                    state: SessionState::WaitingWake,
                    waiting_for: Some(format!("等 PR #{number} 的 CI 结果与合并")),
                    wake_source: Some("系统自动监视（心跳，间隔不少于 180 秒）".into()),
                    reason: Some(format!("PR #{number} 还没合并，系统会自动跟进，不需要你回复")),
                    ..ThinState::running()
                });
            }
            if let Some(what) = previous
                .waiting_for
                .clone()
                .filter(|what| is_system_followed(what))
            {
                return Ok(ThinState {
                    state: SessionState::WaitingWake,
                    waiting_for: Some(what),
                    wake_source: Some("系统自动监视（心跳，间隔不少于 180 秒）".into()),
                    reason: Some("外部事项仍未完成，系统会自动跟进".into()),
                    ..ThinState::running()
                });
            }
            let what = previous
                .waiting_for
                .clone()
                .unwrap_or_else(|| "下一步".to_string());
            return Ok(ThinState {
                state: SessionState::WaitingUser,
                waiting_for: Some(what.clone()),
                question: Some(format!("还在等「{what}」。要我继续等，还是先结束这个任务？")),
                ..ThinState::running()
            });
        }
        // M151/R2：缓存说 running，但这里已经没有任何活着的执行者。回合结束会
        // 注销执行者，进程重启/崩溃也会让执行者消失；此时把 running 原样返回，
        // 界面就永远显示「正在做」，用户发不出下一条消息，也不知道依赖是什么。
        // 终态之外一律降级成可解释的「已结束」，而不是让缓存自持。
        if previous.state == SessionState::Running
            && super::objective_diagnostics::dead_process_run_control(db, session).await?
        {
            return Ok(ThinState::ended(
                "上一回合的执行者已随进程退出（遗留运行控制行），可重置会话状态后重新开始",
                "本会话记录",
            ));
        }
        return Ok(if previous.state == SessionState::Running { executor_missing_state() } else { previous });
    }
    if latest_user.is_some() {
        return Ok(executor_missing_state());
    }
    Ok(ThinState::ended(terminal.as_ref().map_or("无活跃执行者或未决等待", |end| end.1.as_str()), "本会话记录"))
}

fn executor_missing_state() -> ThinState {
    ThinState {
        state: SessionState::WaitingWake,
        waiting_for: Some("系统自动重试/自愈：接续中断回合".into()),
        wake_source: Some("系统周期恢复扫描".into()),
        ..ThinState::running()
    }
}

/// 读取端刷新缓存；不受旧缓存的取消保护约束，事实才是权威。
pub async fn refresh(db: &SqlitePool, session: &str) -> sqlx::Result<ThinState> {
    let mut state = derive_state(db, session).await?;
    if let Some(previous) = super::thin_state::load(db, session).await? {
        if state.state == previous.state {
            state.updated_at = previous.updated_at;
        }
    }
    // M199: ensure_terminal_wake already committed this projection with its wake.
    // Do not write a stale waiting projection a second time after another writer cancels it.
    if state.state == SessionState::WaitingWake
        && state.wake_source.as_deref().is_some_and(|source| source.starts_with("pending wakeup：") || source.starts_with("系统 PR 监视订阅：") || source.starts_with("后台任务：")) {
        return Ok(state);
    }
    super::thin_state::ensure(db).await?;
    sqlx::query("INSERT INTO thin_session_state(session_id,state,waiting_for,wake_source,question,reason,outcome_location,consecutive_failures,updated_at) VALUES (?,?,?,?,?,?,?,0,?) ON CONFLICT(session_id) DO UPDATE SET state=excluded.state,waiting_for=excluded.waiting_for,wake_source=excluded.wake_source,question=excluded.question,reason=excluded.reason,outcome_location=excluded.outcome_location,updated_at=excluded.updated_at")
        .bind(session).bind(state.state.as_str()).bind(&state.waiting_for).bind(&state.wake_source).bind(&state.question).bind(&state.reason).bind(&state.outcome_location).bind(state.updated_at).execute(db).await?;
    if state.state == SessionState::WaitingWake
        && state.wake_source.as_deref() == Some("系统周期恢复扫描") {
        repair_waiting_wake_source(db, session).await?;
    }
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn m314_merge_observation_does_not_complete_a_pending_release() {
        let db = fixture().await;
        ensure_external(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',314,'ThroughRelease')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling) VALUES ('derive',314,'ThroughRelease')").execute(&db).await.unwrap();
        let merged = serde_json::json!({"state":"MERGED","mergedAt":"2026-12-03T04:00:00Z"});
        apply_pr_observation(&db, "derive", 314, "ThroughRelease", &merged, None).await.unwrap();
        assert!(merged_closeout_fact(&db, "derive").await.unwrap().is_none());
        assert_eq!(unfinished_delivery(&db, "derive").await.unwrap(), Some(314));
        apply_pr_observation(&db, "derive", 314, "ThroughRelease", &merged, Some(2718)).await.unwrap();
        assert!(merged_closeout_fact(&db, "derive").await.unwrap().is_some());
        let run: i64 = sqlx::query_scalar("SELECT release_run_id FROM thin_external_observations WHERE session_id='derive' AND pr_number=314").fetch_one(&db).await.unwrap();
        assert_eq!(run, 2718);
        apply_pr_observation(&db, "derive", 314, "ThroughRelease", &merged, Some(2718)).await.unwrap();
        let receipts: Vec<String> = sqlx::query_scalar("SELECT id FROM background_tasks WHERE session_id='derive' AND wake_state='pending'").fetch_all(&db).await.unwrap();
        assert_eq!(receipts, vec!["release-run-derive-314-2718"]);
        let state = refresh(&db, "derive").await.unwrap();
        assert_eq!(state.wake_source.as_deref(), Some("后台任务：release-run-derive-314-2718"));
        struct ReleaseSink;
        impl super::super::background_tasks::WakeSink for ReleaseSink {
            fn enqueue(&self, session: String, text: String) -> super::super::background_tasks::WakeFuture {
                assert_eq!(session, "derive");
                assert!(text.contains("发布运行 #2718") && text.contains("§8 收尾"), "{text}");
                Box::pin(async { true })
            }
        }
        assert_eq!(super::super::background_tasks::drain_pending_wakes(&db, &ReleaseSink).await, 1);
        heartbeat_external(&db, "derive").await.unwrap();
        assert_eq!(super::super::background_tasks::drain_pending_wakes(&db, &ReleaseSink).await, 0);
        assert!(super::super::background_tasks::list_wakeups(&db, "derive").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn m314_old_release_receipt_does_not_wake_replacement_delivery() {
        let db = fixture().await;
        ensure_external(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',314,'ThroughRelease')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling) VALUES ('derive',314,'ThroughRelease')").execute(&db).await.unwrap();
        let merged = serde_json::json!({"state":"MERGED","mergedAt":"2026-12-03T04:00:00Z"});
        apply_pr_observation(&db, "derive", 314, "ThroughRelease", &merged, Some(2718)).await.unwrap();
        sqlx::query("UPDATE thin_delivery_refs SET pr_number=315 WHERE session_id='derive'").execute(&db).await.unwrap();
        struct NoWake;
        impl super::super::background_tasks::WakeSink for NoWake {
            fn enqueue(&self, _: String, _: String) -> super::super::background_tasks::WakeFuture {
                panic!("a superseded release must not wake the replacement delivery")
            }
        }
        assert_eq!(super::super::background_tasks::drain_pending_wakes(&db, &NoWake).await, 0);
        let state: String = sqlx::query_scalar("SELECT wake_state FROM background_tasks WHERE id='release-run-derive-314-2718'").fetch_one(&db).await.unwrap();
        assert_eq!(state, "cancelled");
    }

    #[tokio::test]
    async fn m255_merge_budget_counts_fires_not_rows_and_respects_new_work() {
        let db = fixture().await;
        ensure_external(&db).await.unwrap();
        ensure_wake_table(&db).await;
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',42,'ThroughRelease')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,merged_at,completed_reason) VALUES ('derive',42,'ThroughRelease',100000,'PR #42 已合并')").execute(&db).await.unwrap();
        for (id, fires, last) in [("thin-source-repair-one", 7, 200), ("thin-closeout-old", 9, 50), ("thin-repair-new", 0, 0)] {
            sqlx::query("INSERT INTO wakeup_schedules(id,session_id,prompt,source,next_at,status,fire_count,created_at,last_fired_at) VALUES (?,'derive','synthetic','agent_decided',1,'done',?,1,?)")
                .bind(id).bind(fires).bind(last).execute(&db).await.unwrap();
        }
        assert_eq!(merged_closeout_fact(&db, "derive").await.unwrap(), Some(("PR #42 已合并".into(), 7)));
        assert!(closeout_report(&db, "derive").await.unwrap().is_none());
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('report','derive','assistant','§8 收尾完成',201000)").execute(&db).await.unwrap();
        assert!(closeout_report(&db, "derive").await.unwrap().is_none(), "text alone is not tool evidence");
        sqlx::query("INSERT INTO tool_calls(id,message_id,tool_name,arguments,result,status,created_at) VALUES ('receipt','report','bash','{}','verified','done',200000)").execute(&db).await.unwrap();
        assert!(closeout_report(&db, "derive").await.unwrap().is_some());
        sqlx::query("INSERT INTO objectives(id,kind,session_id,root_turn_id,status,decision_type,domain,requested_acceptance,created_at,updated_at) VALUES ('new-work','local_mutation','derive','new-root','active','continue','chat','validated_change',300000,300000)").execute(&db).await.unwrap();
        assert!(merged_closeout_fact(&db, "derive").await.unwrap().is_none(), "old merge cannot end a newer objective");
    }

    /// M269/R3: an undelivered task whose turn ends with a blocked summary must
    /// not be settled to `ended`. Session 833ac8cb: a denied command made the
    /// model write a blocker summary; the derive path saw "final answer" and
    /// closed the session even though nothing had been delivered.
    #[tokio::test]
    async fn m269_a_blocked_summary_on_undelivered_work_keeps_the_session_alive() {
        let db = fixture().await;
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m269-task','derive','user','修复 M269',100),('m269-blocked','derive','assistant','任务已停止：审批被拒绝，改动已回滚，需要你先看后台测试结果。',200)")
            .execute(&db).await.unwrap();
        let state = refresh(&db, "derive").await.unwrap();
        assert_ne!(state.state, SessionState::Ended, "blocked summary must not end undelivered work");
        assert_eq!(state.state, SessionState::WaitingUser);
        assert!(state.question.is_some());
        assert!(state.wake_source.is_none());
        assert!(super::super::background_tasks::list_wakeups(&db, "derive").await.unwrap().is_empty());
    }

    /// M269/R2: a user stop is still the only way to end the whole task. A
    /// blocked summary next to a real stop intent must keep ending the session.
    #[tokio::test]
    async fn m269_a_real_stop_still_ends_despite_a_blocked_summary() {
        let db = fixture().await;
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m269-task','derive','user','修复 M269',100),('m269-blocked','derive','assistant','任务已停止：审批被拒绝，需要你先看结果。',200)")
            .execute(&db).await.unwrap();
        sqlx::query("INSERT INTO chat_session_cancel_intents(session_id,status,requested_at,updated_at) VALUES ('derive','requested',150,150)")
            .execute(&db).await.unwrap();
        let state = refresh(&db, "derive").await.unwrap();
        assert_eq!(state.state, SessionState::Ended);
        assert!(state.reason.unwrap_or_default().contains("用户已停止会话"));
    }

    /// M269/R3: an ordinary completion summary is not a blocked summary and must
    /// keep settling the session, so the guard does not resurrect finished work.
    #[tokio::test]
    async fn m269_an_ordinary_completion_summary_still_ends() {
        let db = fixture().await;
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m269-task','derive','user','回答一个问题',100),('m269-done','derive','assistant','已完成：测试全部通过，无遗留项。',200)")
            .execute(&db).await.unwrap();
        assert_eq!(refresh(&db, "derive").await.unwrap().state, SessionState::Ended);
    }

    /// M276/R2+R5: the wording of the real M274 incident (session afc40ac6) must
    /// keep the session alive. Title `阻塞总结`, then `那次调用被拒绝` and
    /// `尚未提交、未开 PR` — none of the M269 markers matched, so v1.115.0 settled
    /// a merely-denied operation into `ended`.
    #[tokio::test]
    async fn m276_the_m274_blocker_summary_keeps_the_session_alive() {
        let db = fixture().await;
        let summary = "## 阻塞总结\n\n**停在哪一步**：交付前校验。`deliver_changes` 被 scenario 注册表门禁拒绝 ——\n需要为这个新文件声明 `Scenario-Test: <IDs>`；我读取注册表的那次调用被拒绝，因此没有可用的既有 ID 依据。代码本身已改完并验证，但**尚未提交、未开 PR**。";
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m276-task','derive','user','修复 M274',100),('m276-blocked','derive','assistant',?,200)")
            .bind(summary)
            .execute(&db).await.unwrap();
        let state = refresh(&db, "derive").await.unwrap();
        assert_ne!(state.state, SessionState::Ended, "a denied operation must not end undelivered work");
        assert_eq!(state.state, SessionState::WaitingUser);
        assert!(state.question.is_some());
        assert!(state.wake_source.is_none());
        assert!(super::super::background_tasks::list_wakeups(&db, "derive").await.unwrap().is_empty());
    }

    /// M276/R2: the two independent settlement paths both recognise the incident
    /// wording. M211's declared-unfinished check must read `尚未提交、未开 PR` as
    /// unfinished work, not only `尚未完成`.
    #[tokio::test]
    async fn m276_undelivered_wording_counts_as_declared_unfinished() {
        let db = fixture().await;
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m276-task','derive','user','修复 M274',100),('m276-blocked','derive','assistant','代码已改完并验证，但尚未提交、未开 PR。',200)")
            .execute(&db).await.unwrap();
        let declared = assistant_declared_unfinished(&db, "derive").await.unwrap();
        assert!(
            declared.as_ref().is_some_and(|(_, text)| text.contains("未开 PR")),
            "undelivered wording must count as unfinished: {declared:?}"
        );
    }

    /// M276/R2: a refusal that did not leave work undelivered is not a blocker.
    /// A finished summary that mentions a denial must still settle, otherwise the
    /// widened markers would resurrect completed work.
    #[tokio::test]
    async fn m276_a_resolved_refusal_still_ends() {
        let db = fixture().await;
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m276-task','derive','user','整理一份说明',100),('m276-done','derive','assistant','已完成：读取注册表的调用被拒绝后改用工单接口，全部内容已整理并交付。',200)")
            .execute(&db).await.unwrap();
        assert_eq!(refresh(&db, "derive").await.unwrap().state, SessionState::Ended);
    }

    #[test]
    fn m237_closeout_rearm_backs_off_after_two_fires() {
        let delays: Vec<i64> = [0, 1, 2, 3, 7, 87].into_iter().map(super::closeout_rearm_delay).collect();
        assert_eq!(delays, vec![60, 60, 120, 240, 3_600, 3_600]);
    }

    #[tokio::test]
    async fn m206_output_numbers_never_claim_pr() {
        let db = fixture().await;
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('noise','derive','tool','source M188 line 188- PR #188 https://example.invalid/pull/188',100)")
            .execute(&db).await.unwrap();
        assert_eq!(ensure_pr_monitor(&db, "derive").await.unwrap(), None);
    }

    #[tokio::test]
    async fn m206_new_user_outranks_old_merge_and_settlement() {
        let db = fixture().await;
        ensure_external(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',917,'ThroughMerge')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,completed_reason,closeout_queued) VALUES ('derive',917,'ThroughMerge','PR #917 已合并',1)").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('old-answer','derive','assistant','§8 收尾完成',100),('new-task','derive','user','synthetic next task',200)").execute(&db).await.unwrap();
        super::super::thin_state::save(&db, "derive", &ThinState::running()).await.unwrap();
        merged_settlement::settle_merged_sessions(&db).await.unwrap();
        assert_ne!(super::super::thin_state::load(&db,"derive").await.unwrap().unwrap().state, SessionState::Ended);
        assert_ne!(refresh(&db,"derive").await.unwrap().state, SessionState::Ended);
        super::super::thin_state::save(&db,"derive", &ThinState::ended("old terminal", "fixture")).await.unwrap();
        assert_ne!(super::super::thin_state::load(&db,"derive").await.unwrap().unwrap().state, SessionState::Ended);
    }

    /// M211 fixture: one session, two objectives — the old delivery branch is
    /// closed, the continuation branch is the live workspace and has no PR.
    async fn m211_fixture() -> SqlitePool {
        let db = fixture().await;
        super::super::execution_workspace::ensure_schema(&db).await.unwrap();
        ensure_external(&db).await.unwrap();
        db
    }

    async fn m211_workspace(db: &SqlitePool, id: &str, branch: &str, state: &str, materialize: bool) {
        let path = std::env::temp_dir().join(format!("m211-{}-{id}", std::process::id()));
        if materialize { std::fs::create_dir_all(&path).unwrap(); }
        // Only the columns the live schema actually requires: the same minimal
        // parent row the other workspace fixtures create.
        let objective = format!("objective-{id}");
        sqlx::query("INSERT INTO objectives(id,kind,session_id,root_turn_id,status,decision_type,domain,requested_acceptance,created_at,updated_at) VALUES (?,'local_mutation','derive',?,'active','continue','chat','validated_change',1,1)")
            .bind(&objective).bind(&objective).execute(db).await.unwrap();
        sqlx::query("INSERT INTO execution_workspaces(id,objective_id,session_id,repo_identity,repo_root,git_common_dir,worktree_path,worktree_identity,branch_name,base_ref,base_sha,head_sha,state,created_at,updated_at) VALUES (?,?, 'derive','synthetic','/synthetic','/synthetic/.git',?,?,?,'HEAD','sha','sha',?,1,1)")
            .bind(format!("ws-{id}")).bind(&objective).bind(path.to_string_lossy().to_string()).bind(format!("wt-{id}")).bind(branch).bind(state).execute(db).await.unwrap();
    }

    async fn m211_merged_previous_objective(db: &SqlitePool) {
        m211_workspace(db, "old", "feat/m194", "closed", false).await;
        m211_workspace(db, "new", "feat/m196", "active", false).await;
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','feat/m194',917,'ThroughMerge')").execute(db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,completed_reason,closeout_queued) VALUES ('derive',917,'ThroughMerge',100,'PR #917 已合并',1)").execute(db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m194-answer','derive','assistant','§8 收尾完成',150),('m196-task','derive','user','M196 新任务',300),('m196-answer','derive','assistant','M196 任务尚未完成：还有 3 项验收未做，我会继续。',400)")
            .execute(db).await.unwrap();
    }

    /// M226/R4：上一单已合并、同会话新目标在嵌套 worktree 留有未跟踪工作；
    /// thin 派生不得 ended，清理快照后即使目录消失也可从永久 ref 还原内容。
    #[tokio::test]
    async fn m226_continuation_timeline_nested_work_survives_cleanup() {
        let db = m211_fixture().await;
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |cwd: &std::path::Path, args: &[&str]| {
            let out = std::process::Command::new("git").no_window().current_dir(cwd).args(args).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        run(&repo, &["init", "-b", "main"]);
        run(&repo, &["config", "user.name", "Synthetic"]);
        run(&repo, &["config", "user.email", "synthetic@example.invalid"]);
        std::fs::write(repo.join(".gitignore"), ".claude/\n").unwrap();
        run(&repo, &["add", "."]); run(&repo, &["commit", "-m", "base"]);
        let outer = temp.path().join("task");
        run(&repo, &["worktree", "add", "-b", "task-a", outer.to_str().unwrap()]);
        let nested = outer.join(".claude/task-b");
        std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
        run(&repo, &["worktree", "add", "-b", "task-b", nested.to_str().unwrap()]);
        std::fs::write(nested.join("continuation.txt"), "synthetic continuation work").unwrap();
        m211_merged_previous_objective(&db).await;
        sqlx::query("UPDATE execution_workspaces SET worktree_path=? WHERE id='ws-new'")
            .bind(outer.to_string_lossy().as_ref()).execute(&db).await.unwrap();
        let state = refresh(&db, "derive").await.unwrap();
        assert_ne!(state.state, SessionState::Ended);
        super::super::execution_workspace::rescue_removal_subtree(&outer).unwrap();
        let refs = run(&repo, &["for-each-ref", "--format=%(refname)", "refs/codefactory/rescue/"]);
        std::fs::remove_dir_all(&outer).unwrap();
        let restored = refs.lines().any(|reference| {
            let out = std::process::Command::new("git").no_window().current_dir(&repo)
                .args(["show", &format!("{reference}:continuation.txt")]).output().unwrap();
            out.status.success() && out.stdout == b"synthetic continuation work"
        });
        assert!(restored, "nested untracked work must remain recoverable after cleanup");
    }

    pub(super) async fn m230_legacy_fixture() -> SqlitePool {
        let db = m211_fixture().await;
        super::super::background_tasks::ensure_wake_schema(&db).await.unwrap();
        m211_workspace(&db, "history", "feat/history", "closed", false).await;
        sqlx::query("UPDATE objectives SET status='legacy_orphan' WHERE session_id='derive'").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','feat/history',42,'ThroughMerge')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,completed_reason,closeout_queued,merged_at) VALUES ('derive',42,'ThroughMerge',100,'PR #42 已合并',1,100)").execute(&db).await.unwrap();
        db
    }

    #[tokio::test]
    async fn m230_legacy_orphan_is_not_current_work_even_when_newer_than_merge() {
        let db = m230_legacy_fixture().await;
        for created_at in [1, 200] {
            sqlx::query("UPDATE objectives SET created_at=?").bind(created_at).execute(&db).await.unwrap();
            assert!(delivery_closeout_may_end(&db, "derive").await.unwrap(), "legacy_orphan at {created_at} must not revive work");
            let state = refresh(&db, "derive").await.unwrap();
            assert_eq!(state.state, SessionState::Ended, "{state:?}");
            assert!(!state.reason.unwrap_or_default().contains("用户已停止"));
            let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE status='pending'").fetch_one(&db).await.unwrap();
            assert_eq!(pending, 0);
        }
    }

    #[tokio::test]
    async fn m230_ended_batch_restart_is_a_noop_but_new_input_resumes() {
        let db = m230_legacy_fixture().await;
        for i in 0..8 {
            let session = format!("history-{i}");
            sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES (?,'synthetic','/synthetic','model',1,1,'thin')").bind(&session).execute(&db).await.unwrap();
            sqlx::query("INSERT INTO thin_delivery_refs VALUES (?,'feat/history',42,'ThroughMerge')").bind(&session).execute(&db).await.unwrap();
            sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,completed_reason,closeout_queued,merged_at) VALUES (?,42,'ThroughMerge',100,'PR #42 已合并',1,100)").bind(&session).execute(&db).await.unwrap();
            sqlx::query("INSERT INTO thin_session_state(session_id,state,reason,outcome_location,updated_at) VALUES (?,'ended','交付收尾完成','本会话记录',200)").bind(&session).execute(&db).await.unwrap();
        }
        let before: Vec<(String, String, String, i64)> = sqlx::query_as("SELECT session_id,state,reason,updated_at FROM thin_session_state ORDER BY session_id").fetch_all(&db).await.unwrap();
        reconcile_running_liveness(&db).await.unwrap();
        for (session, _, _, _) in &before { assert_eq!(refresh(&db, session).await.unwrap().state, SessionState::Ended); }
        let after: Vec<(String, String, String, i64)> = sqlx::query_as("SELECT session_id,state,reason,updated_at FROM thin_session_state ORDER BY session_id").fetch_all(&db).await.unwrap();
        assert_eq!(before, after, "historical facts must not mutate ended projections");
        let wakes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules").fetch_one(&db).await.unwrap();
        assert_eq!(wakes, 0);
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('new-input','history-0','user','new synthetic task',300)").execute(&db).await.unwrap();
        assert_ne!(refresh(&db, "history-0").await.unwrap().state, SessionState::Ended);
    }

    #[tokio::test]
    async fn m230_startup_repairs_unloaded_history_without_erasing_records() {
        let db = m230_legacy_fixture().await;
        // No in-memory/front-end session registration: repair must use durable IDs.
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('history-answer','derive','assistant','交付完成',110)").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_session_state(session_id,state,reason,updated_at) VALUES ('derive','waiting_wake','PR #42 已合并；继续当前任务',200)").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO wakeup_schedules(id,session_id,prompt,source,next_at,status,created_at) VALUES ('thin-closeout-derive-42','derive','PR #42 已合并。系统自动重试/自愈：请继续当前任务，不要收尾、不要结束会话。','agent_decided',9999999999,'pending',200)").execute(&db).await.unwrap();
        let before: (i64, i64, i64) = sqlx::query_as("SELECT (SELECT COUNT(*) FROM messages),(SELECT COUNT(*) FROM objectives),(SELECT COUNT(*) FROM execution_workspaces)").fetch_one(&db).await.unwrap();
        merged_settlement::settle_merged_sessions(&db).await.unwrap();
        let state = super::super::thin_state::load(&db, "derive").await.unwrap().unwrap();
        assert_eq!(state.state, SessionState::Ended, "{state:?}");
        assert!(state.reason.as_deref().unwrap().contains("PR #42 已合并"));
        assert!(!state.reason.as_deref().unwrap().contains("用户已停止"));
        assert_eq!(refresh(&db, "derive").await.unwrap().state, SessionState::Ended);
        merged_settlement::settle_merged_sessions(&db).await.unwrap();
        let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE status='pending'").fetch_one(&db).await.unwrap();
        assert_eq!(pending, 0);
        let after: (i64, i64, i64) = sqlx::query_as("SELECT (SELECT COUNT(*) FROM messages),(SELECT COUNT(*) FROM objectives),(SELECT COUNT(*) FROM execution_workspaces)").fetch_one(&db).await.unwrap();
        assert_eq!(before, after);
        let turns: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_turn_state").fetch_one(&db).await.unwrap();
        assert_eq!(turns, 0);
    }

    #[tokio::test]
    async fn m230_completed_newer_objective_is_not_active_but_queued_input_is() {
        let db = m230_legacy_fixture().await;
        sqlx::query("UPDATE objectives SET status='cancelled',decision_type='cancelled',cancellation_provenance='explicit_cancel',completed_at=200,created_at=200").execute(&db).await.unwrap();
        assert!(delivery_closeout_may_end(&db, "derive").await.unwrap());
        sqlx::query("UPDATE objectives SET status='active'").execute(&db).await.unwrap();
        assert!(!delivery_closeout_may_end(&db, "derive").await.unwrap());
        sqlx::query("UPDATE objectives SET status='legacy_orphan'").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('queued','derive','user','synthetic continuation',300)").execute(&db).await.unwrap();
        assert!(!delivery_closeout_may_end(&db, "derive").await.unwrap());
        assert_ne!(refresh(&db, "derive").await.unwrap().state, SessionState::Ended);
    }

    #[tokio::test]
    async fn m226_active_current_objective_blocks_terminal_delivery_even_before_merge() {
        let db = m211_fixture().await;
        m211_workspace(&db, "current", "feat/current", "closed", false).await;
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','feat/current',42,'ThroughMerge')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,completed_reason,closeout_queued,merged_at) VALUES ('derive',42,'ThroughMerge',100,'PR #42 已合并',1,100)").execute(&db).await.unwrap();
        assert!(!super::delivery_closeout_may_end(&db, "derive").await.unwrap(), "R1: current objective is active, even though it predates merge");
        sqlx::query("UPDATE objectives SET status='completed', decision_type='complete', evidence_ref='synthetic:m226', reached_acceptance='validated_change', completed_at=200 WHERE session_id='derive'").execute(&db).await.unwrap();
        assert!(super::delivery_closeout_may_end(&db, "derive").await.unwrap());
    }

    #[tokio::test]
    async fn m226_previous_pr_merge_never_ends_session_that_started_new_objective() {
        let db = m211_fixture().await;
        // M226 现场：上一单（M191）的工作区已经随合并清理完毕，没有活工作区，
        // 于是 M211 的「交付分支作用域」保护本身失效——会话被上一单的 PR 判成 ended。
        m211_workspace(&db, "old", "feat/m191", "closed", false).await;
        // 续接的新目标是在 PR 合并之后创建的。
        sqlx::query("INSERT INTO objectives(id,kind,session_id,root_turn_id,status,decision_type,domain,requested_acceptance,created_at,updated_at) VALUES ('m192-objective','local_mutation','derive','derive','active','continue','chat','validated_change',600,600)")
            .execute(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','feat/m191',923,'ThroughMerge')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,completed_reason,closeout_queued,merged_at) VALUES ('derive',923,'ThroughMerge',400,'PR #923 已合并',1,450)")
            .execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m191-closeout','derive','assistant','§8 收尾完成',460),('m192-task','derive','user','M192：修复知识库中文检索',600),('m192-answer','derive','assistant','M192 的三项改造已经确认，接下来按顺序实现。',700)")
            .execute(&db).await.unwrap();
        let state = refresh(&db, "derive").await.unwrap();
        assert_ne!(state.state, SessionState::Ended, "reason={:?}", state.reason);
        assert_eq!(state.state, SessionState::WaitingWake, "reason={:?}", state.reason);
        let reason = state.reason.clone().unwrap_or_default();
        // R3：措辞必须说明是上一单合并 + 继续当前任务，而不是「无需收尾」。
        assert!(reason.contains("PR #923 已合并"), "{reason}");
        assert!(reason.contains("继续当前任务"), "{reason}");
        assert!(!reason.contains("无需收尾"), "{reason}");
        let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE session_id='derive' AND status='pending' AND prompt LIKE '%继续当前任务%'")
            .fetch_one(&db).await.unwrap();
        assert_eq!(pending, 1);
    }

    #[tokio::test]
    async fn m211_previous_objective_merge_never_ends_continuation() {
        let db = m211_fixture().await;
        m211_merged_previous_objective(&db).await;
        let state = refresh(&db, "derive").await.unwrap();
        assert_eq!(state.state, SessionState::WaitingUser, "reason={:?}", state.reason);
        assert!(state.wake_source.is_none());
        let question = state.question.as_deref().expect("unfinished work needs a user handoff");
        assert!(!question.contains("PR #917"), "the old PR must not own new work");
        let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE session_id='derive' AND status='pending'").fetch_one(&db).await.unwrap();
        assert_eq!(pending, 0);
    }

    #[tokio::test]
    async fn m211_reconcile_reopens_session_mis_ended_by_previous_merge() {
        let db = m211_fixture().await;
        m211_merged_previous_objective(&db).await;
        super::super::thin_state::ensure(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_session_state(session_id,state,reason,updated_at) VALUES ('derive','ended','PR #917 已合并；工作区已清理，无需收尾',500)")
            .execute(&db).await.unwrap();
        super::reconcile_running_liveness(&db).await.unwrap();
        let state = super::super::thin_state::load(&db, "derive").await.unwrap().unwrap();
        assert_eq!(state.state, SessionState::WaitingUser, "reason={:?}", state.reason);
        assert!(state.question.is_some());
    }

    #[tokio::test]
    async fn m211_unfinished_answer_hands_off_without_any_pr() {
        let db = fixture().await;
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('task','derive','user','做三件事',100),('answer','derive','assistant','第一件事做完，其余尚未完成，我会继续。',200)")
            .execute(&db).await.unwrap();
        let state = refresh(&db, "derive").await.unwrap();
        assert_eq!(state.state, SessionState::WaitingUser, "reason={:?}", state.reason);
        assert!(state.question.is_some());
        let again = refresh(&db, "derive").await.unwrap();
        assert_eq!(again, state);
        let wakes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE session_id='derive' AND status='pending'").fetch_one(&db).await.unwrap();
        assert_eq!(wakes, 0, "same assistant message must not schedule a continuation");
    }

    #[tokio::test]
    async fn m211_completed_answer_still_ends() {
        let db = fixture().await;
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('task','derive','user','做一件事',100),('answer','derive','assistant','已完成，全部验收通过。',200)")
            .execute(&db).await.unwrap();
        assert_eq!(refresh(&db, "derive").await.unwrap().state, SessionState::Ended);
    }

    #[tokio::test]
    async fn m211_current_workspace_merge_still_gets_closeout() {
        let db = m211_fixture().await;
        m211_workspace(&db, "live", "feat/m196", "active", true).await;
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','feat/m196',918,'ThroughMerge')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,completed_reason,closeout_queued) VALUES ('derive',918,'ThroughMerge',100,'PR #918 已合并',0)").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('task','derive','user','做一件事',100),('answer','derive','assistant','PR 已交付',150)")
            .execute(&db).await.unwrap();
        let state = refresh(&db, "derive").await.unwrap();
        assert_eq!(state.state, SessionState::WaitingWake, "reason={:?}", state.reason);
        assert!(state.wake_source.as_deref().is_some_and(|source| source.contains("thin-closeout-")), "source={:?}", state.wake_source);
    }

    #[tokio::test]
    async fn m206_quarantines_only_text_inferred_observation_and_preserves_history() {
        let db = fixture().await;
        ensure_external(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','pr-188',188,'ThroughMerge')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,completed_reason) VALUES ('derive',188,'ThroughMerge','PR #188 已关闭但未合并')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('noise','derive','tool','PR #188 source M188',100)").execute(&db).await.unwrap();
        assert_eq!(ensure_pr_monitor(&db,"derive").await.unwrap(), None);
        assert_eq!(ensure_pr_monitor(&db,"derive").await.unwrap(), None);
        let counts: (i64,i64,i64,i64) = sqlx::query_as("SELECT (SELECT COUNT(*) FROM thin_delivery_refs),(SELECT COUNT(*) FROM thin_external_observations),(SELECT COUNT(*) FROM thin_invalid_pr_history),(SELECT COUNT(*) FROM messages WHERE id='noise')").fetch_one(&db).await.unwrap();
        assert_eq!(counts,(0,0,1,1));
    }

    #[tokio::test]
    async fn m206_terminal_writer_family_preserves_unanswered_user() {
        for route in ["refresh", "save", "settle_final", "settle_error", "closeout", "missing_workspace", "orphan", "reset"] {
            let db = fixture().await;
            sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('pending-user','derive','user','synthetic pending work',100)").execute(&db).await.unwrap();
            sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at) VALUES ('pending-user','derive','working','active',100,100)").execute(&db).await.unwrap();
            super::super::thin_state::save(&db,"derive",&ThinState::running()).await.unwrap();
            match route {
                "refresh" => { refresh(&db,"derive").await.unwrap(); }
                "save" => { super::super::thin_state::save(&db,"derive",&ThinState::ended("stale terminal","fixture")).await.unwrap(); }
                "settle_final" => { super::super::thin_state::settle_final(&db,"derive","pending-user",None).await.unwrap(); }
                "settle_error" => {
                    for _ in 0..3 { super::super::thin_state::settle_error(&db,"derive","pending-user","synthetic technical failure").await.unwrap(); }
                }
                "closeout" => { merged_settlement::settle_ended_and_cancel(&db,"derive","old PR merged","fixture").await.unwrap(); }
                "missing_workspace" => { assert!(!super::super::execution_workspace::settle_missing_terminal_workspace(&db,"derive").await.unwrap()); }
                "orphan" => { assert_eq!(reconcile_orphan_turns(&db).await.unwrap(),0); }
                "reset" => { super::super::objective_diagnostics::reset_session_state(&db,"derive").await.unwrap(); }
                _ => unreachable!(),
            }
            assert_ne!(super::super::thin_state::load(&db,"derive").await.unwrap().unwrap().state,SessionState::Ended,"route {route}");
            let reason: Option<String> = sqlx::query_scalar("SELECT terminal_reason FROM chat_turn_state WHERE root_turn_id='pending-user'").fetch_one(&db).await.unwrap();
            assert_eq!(reason,None,"route {route}");
        }
    }

    #[tokio::test]
    async fn m206_same_process_answered_activity_also_blocks_orphan_label() {
        let db = fixture().await;
        let at = chrono::Utc::now().timestamp_millis();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('old-user','derive','user','synthetic',1),('current-answer','derive','assistant','synthetic response',?)").bind(at).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at) VALUES ('old-user','derive','working','active',1,1)").execute(&db).await.unwrap();
        assert_eq!(reconcile_orphan_turns(&db).await.unwrap(),0);
    }

    #[tokio::test]
    async fn m206_same_process_unanswered_turn_never_orphaned() {
        let db = fixture().await;
        let at = chrono::Utc::now().timestamp_millis();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('fresh-user','derive','user','synthetic new task',?)").bind(at).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at) VALUES ('fresh-user','derive','working','active',?,?)").bind(at).bind(at).execute(&db).await.unwrap();
        assert_eq!(reconcile_orphan_turns(&db).await.unwrap(), 0);
        let reason: Option<String> = sqlx::query_scalar("SELECT terminal_reason FROM chat_turn_state WHERE root_turn_id='fresh-user'").fetch_one(&db).await.unwrap();
        assert_eq!(reason, None);
    }

    #[tokio::test]
    async fn m202_all_waiting_fixtures_require_queryable_source() {
        for kind in ["pr", "interrupted", "system_wait"] {
            let db = fixture().await;
            match kind {
                "pr" => {
                    sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',202,'ThroughMerge')")
                        .execute(&db).await.unwrap();
                }
                "interrupted" => {
                    sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m202-user','derive','user','synthetic task',100)")
                        .execute(&db).await.unwrap();
                }
                _ => m197_wait("derive", &db, "系统自动重试/自愈：继续任务").await,
            }
            let state = derive_state(&db, "derive").await.unwrap();
            if state.state == SessionState::WaitingWake {
                let cover = super::super::background_tasks::wake_source_cover(&db, "derive").await;
                assert!(cover.is_covered(), "{kind}: waiting without durable fact: {state:?}");
                assert!(state.wake_source.as_deref().is_some_and(|source| source.contains("：")), "{state:?}");
            }
        }
    }
    #[tokio::test]
    async fn m202_pending_failure_subscription_survives_restart() {
        use super::super::background_tasks::{WakeSink, WakeFuture, drain_due_wakeups_at};
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("m202.sqlite").display());
        let db = crate::storage::db::connect(&url).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('derive','synthetic','/synthetic','model',1,1,'thin')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',202,'ThroughMerge')").execute(&db).await.unwrap();
        let state = refresh(&db, "derive").await.unwrap();
        assert_eq!(state.state, SessionState::WaitingWake);
        let subscription: (i64,i64,i64) = sqlx::query_as("SELECT pr_number,observed_at,next_check_at FROM thin_external_observations WHERE session_id='derive'").fetch_one(&db).await.unwrap();
        assert_eq!(subscription.0, 202);
        db.close().await;
        let db = crate::storage::db::connect(&url).await.unwrap();
        let reopened: (i64,i64,i64) = sqlx::query_as("SELECT pr_number,observed_at,next_check_at FROM thin_external_observations WHERE session_id='derive'").fetch_one(&db).await.unwrap();
        assert_eq!(subscription, reopened);
        let at = chrono::Utc::now().timestamp_millis();
        // Synthetic GitHub responses enter the same reducer as the bounded observer.
        let pending = serde_json::json!({"state":"OPEN", "statusCheckRollup":[{"name":"check-rust","status":"IN_PROGRESS"}]});
        assert!(failure_reason(&pending, 202).is_none());
        apply_observation(&db, "derive", 202, "ThroughMerge", None, None).await.unwrap();
        let failed = serde_json::json!({"state":"OPEN", "statusCheckRollup":[{"name":"check-rust","status":"COMPLETED","conclusion":"FAILURE"}]});
        let reason = failure_reason(&failed, 202).unwrap();
        apply_observation(&db, "derive", 202, "ThroughMerge", Some(&reason), None).await.unwrap();
        // Reserve the current interval, so this offline test never invokes real gh.
        sqlx::query("UPDATE thin_external_observations SET observed_at=?,next_check_at=? WHERE session_id='derive'").bind(at).bind(at+180000).execute(&db).await.unwrap();
        heartbeat_external(&db, "derive").await.unwrap();
        let due: i64 = sqlx::query_scalar("SELECT next_at FROM wakeup_schedules WHERE session_id='derive' AND status='pending'").fetch_one(&db).await.unwrap();
        assert!(due * 1000 - at <= 300000);
        struct Sink;
        impl WakeSink for Sink {
            fn enqueue(&self, session: String, text: String) -> WakeFuture {
                assert_eq!(session, "derive");
                assert!(text.contains("check-rust") && text.contains("同一分支"), "{text}");
                Box::pin(async { true })
            }
        }
        assert_eq!(drain_due_wakeups_at(&db, &Sink, due).await, 1);
        assert_eq!(drain_due_wakeups_at(&db, &Sink, due).await, 0);
        db.close().await;
    }

    #[tokio::test]
    async fn m310b_ci_change_is_progress_but_reordering_and_polling_are_not() {
        let db = fixture().await;
        ensure_external(&db).await.unwrap();
        let mut pr = serde_json::json!({"state":"OPEN", "headRefOid":"synthetic", "statusCheckRollup":[{"name":"test","status":"IN_PROGRESS"},{"name":"lint","status":"COMPLETED","conclusion":"SUCCESS"}]});
        apply_pr_observation(&db, "derive", 91, "ThroughMerge", &pr, None).await.unwrap();
        let read = || async { sqlx::query_scalar::<_, String>("SELECT fingerprint FROM thin_pr_progress WHERE session_id='derive'").fetch_one(&db).await.unwrap() };
        let initial = read().await;
        pr["statusCheckRollup"].as_array_mut().unwrap().reverse();
        apply_pr_observation(&db, "derive", 91, "ThroughMerge", &pr, None).await.unwrap();
        assert_eq!(read().await, initial);
        pr["statusCheckRollup"][1]["status"] = serde_json::json!("COMPLETED");
        pr["statusCheckRollup"][1]["conclusion"] = serde_json::json!("SUCCESS");
        apply_pr_observation(&db, "derive", 91, "ThroughMerge", &pr, None).await.unwrap();
        assert_ne!(read().await, initial);
    }

    async fn m199_merged_fixture(db: &SqlitePool, cwd: &str, fires: i64) {
        sqlx::query("UPDATE sessions SET cwd=? WHERE id='derive'").bind(cwd).execute(db).await.unwrap();
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',908,'ThroughMerge')").execute(db).await.unwrap();
        ensure_external(db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,completed_reason,closeout_queued) VALUES ('derive',908,'ThroughMerge',?,'PR #908 已合并',1)")
            .bind(chrono::Utc::now().timestamp_millis()).execute(db).await.unwrap();
        ensure_wake_table(db).await;
        sqlx::query("INSERT INTO wakeup_schedules(id,session_id,prompt,source,next_at,status,fire_count,created_at) VALUES ('thin-closeout-cancelled','derive','PR #908 已合并，执行 §8 收尾','agent_decided',1,'cancelled',?,1)")
            .bind(fires).execute(db).await.unwrap();
        m197_wait("derive", db, "PR #908 已合并，等待 §8 收尾").await;
    }

    #[tokio::test]
    async fn m199_cancelled_closeout_reconcile_is_fact_backed_and_idempotent() {
        let db = fixture().await;
        let dir = tempfile::tempdir().unwrap();
        m199_merged_fixture(&db, dir.path().to_str().unwrap(), 0).await;
        // Reading/refreshing alone must repair the phantom source, not wait for startup.
        let state = refresh(&db, "derive").await.unwrap();
        let source = state.wake_source.unwrap();
        let pending: Vec<String> = sqlx::query_scalar("SELECT id FROM wakeup_schedules WHERE session_id='derive' AND status='pending' AND id LIKE 'thin-closeout-%'").fetch_all(&db).await.unwrap();
        assert_eq!(pending.len(), 1, "a waiting projection must commit a real closeout wake");
        assert!(source.contains(&pending[0]), "source must name the queryable wake: {source}");
        for _ in 0..2 { reconcile_waiting_wake_sources(&db).await.unwrap(); }
        let after: Vec<String> = sqlx::query_scalar("SELECT id FROM wakeup_schedules WHERE session_id='derive' AND status='pending' AND id LIKE 'thin-closeout-%'").fetch_all(&db).await.unwrap();
        assert_eq!(pending, after);
    }

    #[tokio::test]
    async fn m199_exhausted_or_removed_workspace_ends_without_question() {
        for removed in [false, true] {
            let db = fixture().await;
            let dir = tempfile::tempdir().unwrap();
            let cwd = if removed { dir.path().join("removed") } else { dir.path().to_path_buf() };
            m199_merged_fixture(&db, cwd.to_str().unwrap(), if removed { 0 } else { 2 }).await;
            for _ in 0..2 { reconcile_waiting_wake_sources(&db).await.unwrap(); }
            let state = refresh(&db, "derive").await.unwrap();
            assert_eq!(state.state, SessionState::Ended, "{state:?}");
            assert!(state.question.is_none());
            assert!(state.reason.unwrap().contains("PR #908 已合并"));
            let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE session_id='derive' AND status='pending'").fetch_one(&db).await.unwrap();
            assert_eq!(pending, 0);
        }
    }

    #[tokio::test]
    async fn m199_question_does_not_cancel_pending_closeout() {
        let db = fixture().await;
        let dir = tempfile::tempdir().unwrap();
        m199_merged_fixture(&db, dir.path().to_str().unwrap(), 0).await;
        queue_missing_pr_receipt(&db, "derive", "thin-closeout-source", "PR #908 已合并，执行 §8 收尾").await.unwrap();
        merged_settlement::ask_user_and_cancel(&db, "derive", "合成问题").await.unwrap();
        let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE session_id='derive' AND status='pending'").fetch_one(&db).await.unwrap();
        assert_eq!(pending, 1, "only terminal settlement or explicit stop may cancel");
    }

    // ── M197：`waiting_wake` 必须有具体唤醒源 ──────────────────────────────────
    async fn m197_wait(session: &str, db: &SqlitePool, what: &str) {
        // M231/R5: inject a legacy corrupt row, not an admitted new wait.
        // Production save must reject this exact fixture under R4.
        super::super::thin_state::ensure(db).await.unwrap();
        sqlx::query("INSERT INTO thin_session_state(session_id,state,waiting_for,wake_source,updated_at) VALUES (?,'waiting_wake',?,'legacy missing source',0) ON CONFLICT(session_id) DO UPDATE SET state='waiting_wake',waiting_for=excluded.waiting_for,wake_source=excluded.wake_source")
            .bind(session).bind(what).execute(db).await.unwrap();
    }

    #[tokio::test]
    async fn m314_unfinished_turn_without_actor_does_not_schedule_a_retry() {
        let db = fixture().await;
        let state = continue_state(&db, "derive", 1000, "还没完成本地验证")
            .await.unwrap().unwrap();
        assert_eq!(state.state, SessionState::WaitingUser);
        assert!(state.question.unwrap().contains("本地验证"));
        assert!(super::super::background_tasks::list_wakeups(&db, "derive").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn m314_save_rejects_a_pr_mentioned_without_an_observer() {
        let db = fixture().await;
        super::super::background_tasks::ensure_wake_schema(&db).await.unwrap();
        sqlx::query("INSERT INTO wakeup_schedules(id,session_id,prompt,source,next_at,status,created_at) VALUES ('m314-independent','derive','提醒我开会','user_requested',9999999999,'pending',1)")
            .execute(&db).await.unwrap();
        assert!(!super::super::background_tasks::wake_source_cover(&db, "derive").await.is_covered());
        let waiting = super::super::thin_state::after_final(
            super::super::thin_state::WaitNeed::External { what: "PR #314 CI".into(), covered: true },
            "合成记录",
        );
        assert!(super::super::thin_state::save(&db, "derive", &waiting).await.is_err());
        assert_eq!(super::super::background_tasks::list_wakeups(&db, "derive").await.unwrap().len(), 1);
    }

    #[test]
    fn m314_health_events_append_single_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.log");
        append_wait_health_event(&path, "fixture\nspoofed", "waiting_user_no_actor").unwrap();
        append_wait_health_event(&path, "fixture", "repeated_tool_error").unwrap();
        let contents = std::fs::read_to_string(path).unwrap();
        let lines: Vec<_> = contents.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("EVENT ") && lines[0].contains("waiting_user_no_actor"));
        assert!(lines[1].starts_with("EVENT ") && lines[1].contains("repeated_tool_error"));
    }

    #[tokio::test]
    async fn m314_patrol_keeps_waiting_for_pending_background_result() {
        let db = fixture().await;
        m197_wait("derive", &db, "等待后台测试结果").await;
        super::super::background_tasks::ensure_schema(&db).await.unwrap();
        sqlx::query("INSERT INTO background_tasks(id,session_id,command,cwd,source,status,output_path,created_at,timeout_sec,wake_state) VALUES ('finished-m314','derive','test','/synthetic','agent_decided','exited','/synthetic/output',1,60,'pending')")
            .execute(&db).await.unwrap();
        patrol_waiting_wake_sources(&db).await.unwrap();
        let state = super::super::thin_state::load(&db, "derive").await.unwrap().unwrap();
        assert_eq!(state.state, SessionState::WaitingWake);
        assert_eq!(state.wake_source.as_deref(), Some("后台任务：finished-m314"));
        assert!(state.question.is_none());
        assert!(super::super::background_tasks::list_wakeups(&db, "derive").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn m314_missing_wait_description_does_not_end_work() {
        let db = fixture().await;
        m197_wait("derive", &db, "").await;
        patrol_waiting_wake_sources(&db).await.unwrap();
        let state = super::super::thin_state::load(&db, "derive").await.unwrap().unwrap();
        assert_eq!(state.state, SessionState::WaitingUser);
        assert!(state.question.is_some());
    }

    #[tokio::test]
    async fn m314_ownerless_wait_never_arms_a_fresh_repair_timer() {
        let db = fixture().await;
        m197_wait("derive", &db, "PR #314 CI 检查").await;
        reconcile_waiting_wake_sources(&db).await.unwrap();
        let handoff = super::super::thin_state::load(&db, "derive").await.unwrap().unwrap();
        assert_eq!(handoff.state, SessionState::WaitingUser, "{handoff:?}");
        for _ in 0..3 {
            let state = derive_state(&db, "derive").await.unwrap();
            assert_eq!(state.state, SessionState::WaitingUser, "{state:?}");
            assert!(state.question.is_some(), "missing actionable question: {state:?}");
        }
        let timers: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM wakeup_schedules WHERE session_id='derive' AND source='agent_decided'",
        ).fetch_one(&db).await.unwrap();
        assert_eq!(timers, 0, "an ownerless wait must not start another model round");
    }

    #[tokio::test]
    async fn m314_startup_retires_legacy_ownerless_repair_timers_without_ending_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = format!("sqlite://{}", dir.path().join("m314.db").display());
        let db = crate::storage::db::connect(&path).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('m314','synthetic','/synthetic','model',1,1,'thin')")
            .execute(&db).await.unwrap();
        m197_wait("m314", &db, "本地构建环境恢复").await;
        super::super::background_tasks::ensure_wake_schema(&db).await.unwrap();
        sqlx::query("WITH RECURSIVE wake(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM wake WHERE n<964) INSERT INTO wakeup_schedules(id,session_id,prompt,source,next_at,status,created_at,fire_count) SELECT 'thin-source-repair-m314-'||n,'m314','本地构建环境恢复','agent_decided',1,CASE WHEN n=964 THEN 'pending' ELSE 'done' END,1,CASE WHEN n=964 THEN 0 ELSE 1 END FROM wake")
            .execute(&db).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('m314-pr','synthetic','/synthetic','model',1,1,'thin')")
            .execute(&db).await.unwrap();
        sqlx::query("INSERT INTO wakeup_schedules(id,session_id,prompt,source,next_at,status,created_at) VALUES ('wk-m314-agent','m314','等本地构建','agent_decided',1,'pending',1),('wk-m314-reminder','m314','用户提醒','user_requested',1,'pending',1),('unknown-m314-agent','m314','旧版未知自动计划','agent_decided',1,'pending',1)")
            .execute(&db).await.unwrap();
        m197_wait("m314-pr", &db, "PR #314").await;
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('m314-pr','synthetic',314,'PrOnly')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO wakeup_schedules(id,session_id,prompt,source,next_at,status,created_at) VALUES ('thin-source-repair-m314-pr','m314-pr','legacy recovery','agent_decided',1,'pending',1)").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('m314-unprojected','synthetic','/synthetic','model',1,1,'thin')").execute(&db).await.unwrap();
        super::super::thin_state::save(&db, "m314-unprojected", &ThinState::running()).await.unwrap();
        // Old versions inferred these references from prose. They cannot own a wait.
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('m314-unprojected','pr-999',999,'PrOnly')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO wakeup_schedules(id,session_id,prompt,source,next_at,status,created_at) VALUES ('m314-running-timer','m314-unprojected','old timer','agent_decided',1,'pending',1)").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('m314-already-user','synthetic','/synthetic','model',1,1,'thin')").execute(&db).await.unwrap();
        super::super::thin_state::ask_user(&db, "m314-already-user", "请提供新的授权").await.unwrap();
        sqlx::query("INSERT INTO wakeup_schedules(id,session_id,prompt,source,next_at,status,created_at) VALUES ('m314-already-user-timer','m314-already-user','old timer','agent_decided',1,'pending',1)").execute(&db).await.unwrap();
        db.close().await;

        let db = crate::storage::db::connect_startup(&path).await.unwrap();
        let existing = super::super::thin_state::load(&db, "m314-already-user").await.unwrap().unwrap();
        assert_eq!(existing.state, SessionState::WaitingUser);
        assert_eq!(existing.question.as_deref(), Some("请提供新的授权"));
        let stale_status: String = sqlx::query_scalar("SELECT status FROM wakeup_schedules WHERE id='m314-already-user-timer'").fetch_one(&db).await.unwrap();
        assert_eq!(stale_status, "cancelled");
        let unprojected = super::super::thin_state::load(&db, "m314-unprojected").await.unwrap().unwrap();
        assert_eq!(unprojected.state, SessionState::WaitingUser);
        assert!(unprojected.question.is_some());
        let pr = super::super::thin_state::load(&db, "m314-pr").await.unwrap().unwrap();
        assert_eq!(pr.state, SessionState::WaitingWake);
        assert!(pr.wake_source.unwrap().contains("PR#314"));
        let pr_timer: String = sqlx::query_scalar("SELECT status FROM wakeup_schedules WHERE id='thin-source-repair-m314-pr'").fetch_one(&db).await.unwrap();
        assert_eq!(pr_timer, "cancelled");
        let state = super::super::thin_state::load(&db, "m314").await.unwrap().unwrap();
        assert_eq!(state.state, SessionState::WaitingUser, "{state:?}");
        assert!(state.question.unwrap().contains("本地构建环境恢复"));
        let status: String = sqlx::query_scalar("SELECT status FROM wakeup_schedules WHERE id='thin-source-repair-m314-964'")
            .fetch_one(&db).await.unwrap();
        assert_eq!(status, "cancelled");
        let rows: Vec<(String, String)> = sqlx::query_as("SELECT id,status FROM wakeup_schedules WHERE id IN ('wk-m314-agent','wk-m314-reminder') ORDER BY id").fetch_all(&db).await.unwrap();
        assert_eq!(rows, vec![("wk-m314-agent".into(), "cancelled".into()), ("wk-m314-reminder".into(), "pending".into())]);
        let unknown: String = sqlx::query_scalar("SELECT status FROM wakeup_schedules WHERE id='unknown-m314-agent'").fetch_one(&db).await.unwrap();
        assert_eq!(unknown, "cancelled", "an unknown legacy timer cannot own a wait");
        let refreshed = refresh(&db, "m314").await.unwrap();
        assert_eq!(refreshed.state, SessionState::WaitingUser, "{refreshed:?}");
        assert!(refreshed.question.unwrap().contains("本地构建环境恢复"));
    }

    #[tokio::test]
    async fn m314_startup_rebinds_a_background_task_pending_reconciliation() {
        let dir = tempfile::tempdir().unwrap();
        let path = format!("sqlite://{}", dir.path().join("m314-bg.db").display());
        let db = crate::storage::db::connect(&path).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('m314-bg','synthetic','/synthetic','model',1,1,'thin')").execute(&db).await.unwrap();
        m197_wait("m314-bg", &db, "后台测试完成").await;
        super::super::background_tasks::ensure_schema(&db).await.unwrap();
        sqlx::query("INSERT INTO background_tasks(id,session_id,command,cwd,source,status,output_path,created_at,timeout_sec) VALUES ('m314-task','m314-bg','test','/synthetic','agent_decided','running','/synthetic/output',1,60)")
            .execute(&db).await.unwrap();
        sqlx::query("INSERT INTO wakeup_schedules(id,session_id,prompt,source,next_at,status,created_at) VALUES ('old-bg','m314-bg','legacy','agent_decided',1,'pending',1)").execute(&db).await.unwrap();
        db.close().await;
        let db = crate::storage::db::connect_startup(&path).await.unwrap();
        let state = super::super::thin_state::load(&db, "m314-bg").await.unwrap().unwrap();
        assert_eq!(state.state, SessionState::WaitingWake);
        assert_eq!(state.wake_source.as_deref(), Some("后台任务：m314-task"));
        let report = super::super::background_tasks::reconcile(&db).await.unwrap();
        assert_eq!(report.lost, 1);
        let task = super::super::background_tasks::get(&db, "m314-task").await.unwrap().unwrap();
        assert_eq!(task.wake_state, "pending");
        let status: String = sqlx::query_scalar("SELECT status FROM wakeup_schedules WHERE id='old-bg'").fetch_one(&db).await.unwrap();
        assert_eq!(status, "cancelled");
    }

    #[tokio::test]
    async fn m314_cancelling_the_last_timer_never_creates_a_replacement_timer() {
        let db = fixture().await;
        m197_wait("derive", &db, "本地构建环境恢复").await;
        super::super::background_tasks::ensure_wake_schema(&db).await.unwrap();
        sqlx::query("INSERT INTO wakeup_schedules(id,session_id,prompt,source,next_at,status,created_at) VALUES ('legacy-m314','derive','等待本地构建','agent_decided',1,'pending',1)")
            .execute(&db).await.unwrap();
        super::super::background_tasks::cancel_wakeup(&db, "derive", "legacy-m314").await.unwrap();
        let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE session_id='derive' AND status='pending'")
            .fetch_one(&db).await.unwrap();
        assert_eq!(pending, 0, "cancellation must not generate another model round");
        let state = super::super::thin_state::load(&db, "derive").await.unwrap().unwrap();
        assert_eq!(state.state, SessionState::WaitingUser, "{state:?}");
    }

    async fn m197_fired_repair(db: &SqlitePool, session: &str, fire_count: i64) {
        super::super::background_tasks::ensure_wake_schema(db).await.unwrap();
        sqlx::query("INSERT INTO wakeup_schedules(id,session_id,prompt,source,next_at,status,fire_count,created_at) VALUES (?,?,'repair','agent_decided',1,'done',?,1) ON CONFLICT(id) DO UPDATE SET status='done',fire_count=excluded.fire_count")
            .bind(format!("thin-source-repair-{session}")).bind(session).bind(fire_count)
            .execute(db).await.unwrap();
    }

    /// R1/R5：唤醒已经触发完、又没挂新唤醒的会话，不会永远停在 `waiting_wake`：
    /// 系统自己能推进的立即补一个真实来源（系统自动重试/自愈），不是问用户。
    #[tokio::test]
    async fn m216_cancelled_ci_and_blocked_are_reconciled_and_delivered() {
        let db = fixture().await;
        ensure_external(&db).await.unwrap();
        super::super::background_tasks::ensure_wake_schema(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',42,'ThroughMerge')").execute(&db).await.unwrap();
        let at = chrono::Utc::now().timestamp_millis();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,completed_reason,closeout_queued) VALUES ('derive',42,'ThroughMerge',?,'PR #42 被合并队列退回（merge-queue: blocked）',1)")
            .bind(at).execute(&db).await.unwrap();
        for (id, reason) in [("thin-repair-ci", "PR #42 检查失败：check-rust"), ("thin-repair-blocked", "PR #42 被合并队列退回（merge-queue: blocked）")] {
            sqlx::query("INSERT INTO wakeup_schedules(id,session_id,prompt,source,next_at,status,created_at) VALUES (?,'derive',?,'agent_decided',1,'cancelled',1)")
                .bind(id).bind(reason).execute(&db).await.unwrap();
        }
        m197_wait("derive", &db, "PR #42 修复").await;
        super::super::workspace_recovery_budget::ensure(&db).await.unwrap();
        sqlx::query("INSERT INTO workspace_recovery_budget(session_id,attempts,next_at,last_error) VALUES ('derive',3,0,'唤醒投递失败；系统自动重试/自愈')").execute(&db).await.unwrap();
        patrol_waiting_wake_sources(&db).await.unwrap();
        patrol_waiting_wake_sources(&db).await.unwrap();
        let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE status='pending'").fetch_one(&db).await.unwrap();
        assert_eq!(pending, 1, "cancelled receipts and a consumed subscription cannot cover waiting_wake");
        let audit: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM session_audit_events WHERE session_id='derive' AND kind='thin_wait_guard'").fetch_one(&db).await.unwrap();
        assert!(audit > 0, "automatic repair must be auditable");
        struct Repair;
        impl super::super::background_tasks::WakeSink for Repair {
            fn enqueue(&self, _: String, text: String) -> super::super::background_tasks::WakeFuture {
                assert!(text.contains("修复") && text.contains("blocked"));
                assert!(!text.contains("现在执行任务模板 §8 收尾"));
                Box::pin(async { true })
            }
        }
        assert_eq!(super::super::background_tasks::drain_due_wakeups_at(&db, &Repair, at / 1000 + 120).await, 1);
        let fires: i64 = sqlx::query_scalar("SELECT SUM(fire_count) FROM wakeup_schedules WHERE status='done'").fetch_one(&db).await.unwrap();
        assert_eq!(fires, 1);
        let messages: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE session_id='derive'").fetch_one(&db).await.unwrap();
        assert_eq!(messages, 0, "local patrol must not write internal messages into chat");
    }

    #[tokio::test]
    async fn m209_reopened_repair_uses_fresh_identity() {
        let db = fixture().await;
        m197_fired_repair(&db, "derive", 1).await;
        m197_wait("derive", &db, "PR 修复").await;
        assert!(queue_missing_pr_receipt(&db, "derive", "thin-repair", "resume").await.unwrap());
        let old: (String, i64) = sqlx::query_as("SELECT status,fire_count FROM wakeup_schedules WHERE id='thin-source-repair-derive'").fetch_one(&db).await.unwrap();
        assert_eq!(old, ("done".into(), 1), "historical firing receipt must remain immutable");
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE status='pending' AND fire_count=0").fetch_one(&db).await.unwrap();
        assert_eq!(count, 1);
        assert!(!queue_missing_pr_receipt(&db, "derive", "thin-repair", "resume").await.unwrap());
        let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE status='pending'").fetch_one(&db).await.unwrap();
        assert_eq!(pending, 1, "reconcile is idempotent while a wake is pending");
    }

    #[tokio::test]
    async fn m209_unanswered_system_wake_is_recovered_not_ended() {
        let db = fixture().await;
        sqlx::raw_sql("CREATE TABLE IF NOT EXISTS thin_system_wake_roots(root_turn_id TEXT PRIMARY KEY); INSERT INTO thin_system_wake_roots VALUES ('wake'); INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('old','derive','assistant','done',100),('wake','derive','user','定时唤醒 synthetic：resume\n节奏：一次性',200);").execute(&db).await.unwrap();
        let state = refresh(&db, "derive").await.unwrap();
        assert_eq!(state.state, SessionState::WaitingUser, "interrupted work must not be marked complete: {state:?}");
        assert!(state.question.as_deref().is_some_and(|question| question.contains("接续中断回合")));
        assert!(!super::super::background_tasks::wake_source_cover(&db, "derive").await.is_covered());
        let again = refresh(&db, "derive").await.unwrap();
        assert_eq!(again.question, state.question);
        assert!(super::super::background_tasks::list_wakeups(&db, "derive").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn m231_patrol_replaces_expired_reason_without_reviving_terminal_sessions() {
        let db = fixture().await;
        super::super::background_tasks::ensure_wake_schema(&db).await.unwrap();
        m197_wait("derive", &db, "本地数据库写锁释放").await;
        sqlx::query("UPDATE thin_session_state SET reason='订阅额度 10:52 重置（已过期）' WHERE session_id='derive'").execute(&db).await.unwrap();
        patrol_waiting_wake_sources(&db).await.unwrap();
        let state = super::super::thin_state::load(&db, "derive").await.unwrap().unwrap();
        assert_eq!(state.state, SessionState::WaitingUser);
        assert_eq!(state.reason.as_deref(), Some("wait_needs_actor"));
        assert!(state.question.as_deref().is_some_and(|question| question.contains("本地数据库写锁释放") && !question.contains("10:52")));
        assert_eq!(super::super::background_tasks::wake_source_cover(&db, "derive").await.pending_wakeups, 0);
        super::super::thin_state::save(&db, "derive", &ThinState::ended("cancelled：用户停止", "本会话记录")).await.unwrap();
        patrol_waiting_wake_sources(&db).await.unwrap();
        assert_eq!(super::super::thin_state::load(&db, "derive").await.unwrap().unwrap().state, SessionState::Ended);
        let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE session_id='derive' AND status='pending'").fetch_one(&db).await.unwrap();
        assert_eq!(pending, 0);
    }

    #[tokio::test]
    async fn m197_wake_without_source_is_never_left_waiting() {
        let db = fixture().await;
        m197_wait("derive", &db, "PR #77 合并/CI").await;
        // S1: a PR mentioned in text cannot supply a wake. Use a recorded
        // delivery identity and verify reconciliation attaches its observer.
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',77,'PrOnly')")
            .execute(&db).await.unwrap();
        let report = reconcile_waiting_wake_sources(&db).await.unwrap();
        assert_eq!(report.scanned, 1, "{report:?}");
        let state = super::super::thin_state::load(&db, "derive").await.unwrap().unwrap();
        assert_eq!(state.state, SessionState::WaitingWake, "{state:?}");
        let cover = super::super::background_tasks::wake_source_cover(&db, "derive").await;
        assert!(cover.is_covered(), "no real wake source after reconcile: {cover:?}");
        assert!(state.question.is_none(), "system-followable wait must not ask the user: {state:?}");
        assert!(state.wake_source.as_deref().is_some_and(|source| source.contains("PR#77")));
        assert_eq!(cover.pending_wakeups, 0, "PR observation must not create a timer");
    }

    /// R1/R5：自愈有界。同一会话自动补过两次仍然没有推进对象时，必须变成人话提问，
    /// 不允许无限补来源、也不允许继续停在 `waiting_wake`。
    #[tokio::test]
    async fn m197_self_continue_is_bounded_then_asks_user() {
        let db = fixture().await;
        m197_wait("derive", &db, "PR #77 合并/CI").await;
        m197_fired_repair(&db, "derive", MAX_SELF_CONTINUE).await;
        reconcile_waiting_wake_sources(&db).await.unwrap();
        let state = super::super::thin_state::load(&db, "derive").await.unwrap().unwrap();
        assert_eq!(state.state, SessionState::WaitingUser, "{state:?}");
        let question = state.question.expect("escalation must carry a question");
        assert!(question.contains("PR #77"), "{question}");
        for internal in ["唤醒源", "外部事项", "waiting_wake", "waiting_user"] {
            assert!(!question.contains(internal), "internal wording in {question}");
        }
        let pending: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM wakeup_schedules WHERE session_id='derive' AND status='pending'",
        ).fetch_one(&db).await.unwrap();
        assert_eq!(pending, 0, "bounded self-continue must not keep arming");
    }

    /// R2：PR 已合并 → 立刻挂出收尾唤醒，而不是没有源的等待。
    #[tokio::test]
    async fn m197_merged_pr_gets_closeout_wake() {
        let db = fixture().await;
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',73,'ThroughMerge')")
            .execute(&db).await.unwrap();
        ensure_external(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,completed_reason,closeout_queued) VALUES ('derive',73,'ThroughMerge',1,'PR #73 已合并',0)")
            .execute(&db).await.unwrap();
        m197_wait("derive", &db, "PR #73 合并/CI").await;
        reconcile_waiting_wake_sources(&db).await.unwrap();
        let cover = super::super::background_tasks::wake_source_cover(&db, "derive").await;
        assert!(cover.is_covered(), "{cover:?}");
        let (prompt, source, delay): (String, String, i64) = sqlx::query_as(
            "SELECT prompt,source,next_at-created_at FROM wakeup_schedules WHERE session_id='derive' AND status='pending' ORDER BY created_at DESC LIMIT 1",
        ).fetch_one(&db).await.unwrap();
        assert!(prompt.contains("已合并"), "{prompt}");
        assert!(prompt.contains("§8 收尾"), "{prompt}");
        assert_eq!((source.as_str(), delay), ("pr_event", 0));
    }

    /// R2：活着的外部观测本身就是唤醒源；收尾入队之后再算账。
    #[tokio::test]
    async fn m197_active_observation_counts_as_wake_source() {
        let db = fixture().await;
        ensure_external(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,closeout_queued) VALUES ('derive',73,'ThroughMerge',0,0)")
            .execute(&db).await.unwrap();
        let live = super::super::background_tasks::wake_source_cover(&db, "derive").await;
        assert_eq!(live.external_observations, 1, "{live:?}");
        assert!(live.is_covered(), "{live:?}");
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',73,'ThroughMerge')")
            .execute(&db).await.unwrap();
        sqlx::query("UPDATE thin_external_observations SET completed_reason='PR #73 已合并', closeout_queued=1 WHERE session_id='derive'")
            .execute(&db).await.unwrap();
        let done = super::super::background_tasks::wake_source_cover(&db, "derive").await;
        assert_eq!(done.external_observations, 0, "{done:?}");
    }

    /// R3/R5：重启对账把存量脏状态一次修完，而且幂等。
    #[tokio::test]
    async fn m197_stock_dirty_states_repaired_and_idempotent() {
        let db = fixture().await;
        for (id, title) in [("a", "a"), ("b", "b")] {
            sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES (?,'synthetic','/synthetic','model',1,1,'thin')")
                .bind(id).bind(title).execute(&db).await.unwrap();
        }
        // a：系统能推进（PR 已合并的收尾事实缺失）→ 补来源
        m197_wait("a", &db, "PR #91 合并/CI").await;
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('a','synthetic',91,'ThroughMerge')")
            .execute(&db).await.unwrap();
        ensure_external(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,completed_reason,closeout_queued) VALUES ('a',91,'ThroughMerge',1,'PR #91 已合并',0)")
            .execute(&db).await.unwrap();
        // b：等的是一个人的决定 → 必须变成人话提问
        m197_wait("b", &db, "是否继续这次重构").await;

        let first = reconcile_waiting_wake_sources(&db).await.unwrap();
        assert_eq!(first.scanned, 2, "{first:?}");
        let mut uncovered = Vec::new();
        for session in ["a", "b"] {
            let state = super::super::thin_state::load(&db, session).await.unwrap().unwrap();
            let covered = super::super::background_tasks::wake_source_cover(&db, session).await.is_covered();
            if state.state == SessionState::WaitingWake && !covered { uncovered.push(session); }
        }
        assert!(uncovered.is_empty(), "uncovered waiting_wake survived reconcile: {uncovered:?}");

        let b = super::super::thin_state::load(&db, "b").await.unwrap().unwrap();
        assert_eq!(b.state, SessionState::WaitingUser, "{b:?}");
        assert!(!b.question.unwrap_or_default().contains("唤醒源"));

        let pending_first: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE status='pending'")
            .fetch_one(&db).await.unwrap();
        let second = reconcile_waiting_wake_sources(&db).await.unwrap();
        let pending_second: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE status='pending'")
            .fetch_one(&db).await.unwrap();
        assert_eq!(pending_first, pending_second, "reconcile must be idempotent");
        assert_eq!(second.still_waiting, second.scanned, "no silent uncovered leftover: {second:?}");
    }

    #[tokio::test]
    async fn m183_startup_repairs_waiting_wake_without_a_source() {
        let db = fixture().await;
        // The historical row mentions a task but has no actual task receipt.
        m197_wait("derive", &db, "等待后台任务完成").await;
        reconcile_waiting_on_startup(&db).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE session_id='derive' AND status='pending'")
            .fetch_one(&db).await.unwrap();
        assert_eq!(count, 0, "startup must not create a timer without an owner");
        let handoff = super::super::thin_state::load(&db, "derive").await.unwrap().unwrap();
        assert_eq!(handoff.state, SessionState::WaitingUser);
        assert!(handoff.question.is_some());
        reconcile_waiting_on_startup(&db).await.unwrap();
        assert_eq!(super::super::thin_state::load(&db, "derive").await.unwrap(), Some(handoff));
    }

    #[tokio::test]
    async fn m188_running_requires_executor_not_cached_or_durable_activity() {
        let db = fixture().await;
        super::super::thin_state::save(&db, "derive", &ThinState::running()).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m188-user','derive','user','synthetic task',100)").execute(&db).await.unwrap();
        let state = refresh(&db, "derive").await.unwrap();
        assert_ne!(state.state, SessionState::Running, "without executor: {state:?}");
        assert!(state.state != SessionState::WaitingUser || state.question.as_ref().is_some_and(|text| !text.is_empty()));
    }

    #[tokio::test]
    async fn m188_cross_process_orphans_settle_and_live_bash_survives() {
        use crate::util::no_window::NoWindow;
        const CHILD: &str = "CODEFACTORY_M188_SYNTHETIC_DB";
        if let Ok(url) = std::env::var(CHILD) {
            let db = crate::storage::db::connect(&url).await.unwrap();
            let started = std::time::Instant::now();
            reconcile_waiting_on_startup(&db).await.unwrap();
            merged_settlement::settle_merged_sessions(&db).await.unwrap();
            assert!(started.elapsed() < std::time::Duration::from_secs(60));
            assert_eq!(super::super::thin_state::load(&db, "derive").await.unwrap().unwrap().state, SessionState::Ended);
            let reasons: Vec<String> = sqlx::query_scalar("SELECT terminal_reason FROM chat_turn_state WHERE session_id='derive'").fetch_all(&db).await.unwrap();
            assert_eq!(reasons, vec!["orphaned_by_restart"; 18]);
            reconcile_waiting_on_startup(&db).await.unwrap();
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_turn_state WHERE completed_at IS NULL AND session_id='derive'").fetch_one(&db).await.unwrap();
            assert_eq!(count, 0);
            let control = crate::ChatRunControl::pending();
            crate::register_session_executor("derive", &control);
            #[cfg(unix)]
            let mut bash = tokio::process::Command::new("bash").no_window().args(["-c", "sleep 2; printf M188-LIVE"]).stdout(std::process::Stdio::piped()).spawn().unwrap();
            #[cfg(windows)]
            let mut bash = tokio::process::Command::new("powershell").no_window().args(["-NoProfile", "-Command", "Start-Sleep -Seconds 2; Write-Output M188-LIVE"]).stdout(std::process::Stdio::piped()).spawn().unwrap();
            assert!(bash.try_wait().unwrap().is_none());
            sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at) VALUES ('m188-live','derive','working','active',1,1)").execute(&db).await.unwrap();
            reconcile_waiting_on_startup(&db).await.unwrap();
            merged_settlement::settle_ended_and_cancel(&db, "derive", "old PR 已合并", "synthetic").await.unwrap();
            assert_eq!(refresh(&db, "derive").await.unwrap().state, SessionState::Running);
            let reason: Option<String> = sqlx::query_scalar("SELECT terminal_reason FROM chat_turn_state WHERE root_turn_id='m188-live'").fetch_one(&db).await.unwrap();
            assert!(reason.is_none());
            let output = bash.wait_with_output().await.unwrap();
            assert!(output.status.success());
            assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "M188-LIVE");
            crate::unregister_session_executor("derive", &control);
            drop(control);
            merged_settlement::settle_merged_sessions(&db).await.unwrap();
            assert_eq!(super::super::thin_state::load(&db, "derive").await.unwrap().unwrap().state, SessionState::Ended);
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("m188.sqlite").display());
        let db = crate::storage::db::connect(&url).await.unwrap();
        ensure_external(&db).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('derive','synthetic','/synthetic','model',1,1,'thin')").execute(&db).await.unwrap();
        super::super::thin_state::save(&db, "derive", &ThinState::running()).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,completed_reason) VALUES ('derive',188,'ThroughMerge','PR #188 已合并')").execute(&db).await.unwrap();
        for index in 0..18 {
            sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at) VALUES (?,'derive','working','active',1,1)").bind(format!("orphan-{index}")).execute(&db).await.unwrap();
        }
        db.close().await;
        let output = std::process::Command::new(std::env::current_exe().unwrap()).env(CHILD, &url).args(["m188_cross_process_orphans_settle_and_live_bash_survives", "--nocapture"]).output().unwrap();
        assert!(output.status.success(), "M188 worker failed: {}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    }

    /// M187/R2/R4: durable rows alone are not live; current executor owns work.
    #[tokio::test]
    async fn m187_cross_process_active_facts_prevent_terminal_projection() {
        const CHILD: &str = "CODEFACTORY_M187_SYNTHETIC_DB";
        if let Ok(url) = std::env::var(CHILD) {
            let db = crate::storage::db::connect(&url).await.unwrap();
            sqlx::query("INSERT INTO thin_delivery_refs VALUES ('new-delivery','synthetic',188,'ThroughMerge')")
                .execute(&db).await.unwrap();
            for index in 0..26 {
                let session = format!("merged-idle-{index}");
                sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES (?,'synthetic','/synthetic','model',1,1,'thin')")
                    .bind(&session).execute(&db).await.unwrap();
                let mut waiting = ThinState::running();
                waiting.state = SessionState::WaitingWake;
                m197_wait(&session, &db, "").await;
                sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,completed_reason) VALUES (?,187,'ThroughMerge','PR #187 已合并')")
                    .bind(&session).execute(&db).await.unwrap();
            }
            let controls: Vec<_> = ["tool-pending", "tool-running", "thinking", "background"].into_iter().map(|session| {
                let control = crate::ChatRunControl::pending();
                crate::register_session_executor(session, &control);
                (session, control)
            }).collect();
            let batch = merged_settlement::settle_merged_sessions(&db).await.unwrap();
            assert_eq!(batch.settled, 26, "M187 idle merged backlog must settle: {batch:?}");
            for index in 0..26 {
                let state = super::super::thin_state::load(&db, &format!("merged-idle-{index}")).await.unwrap().unwrap();
                assert_eq!(state.state, SessionState::Ended);
            }
            for (session, control) in controls {
                let state = refresh(&db, session).await.unwrap();
                assert_ne!(state.state, SessionState::Ended, "M187 active {session}: {state:?}");
                merged_settlement::settle_merged_sessions(&db).await.unwrap();
                let state = super::super::thin_state::load(&db, session).await.unwrap().unwrap();
                assert_ne!(state.state, SessionState::Ended, "M187 sweep ended {session}");
                merged_settlement::settle_ended_and_cancel(&db, session, "stale closeout", "synthetic").await.unwrap();
                let state = super::super::thin_state::load(&db, session).await.unwrap().unwrap();
                assert_ne!(state.state, SessionState::Ended, "M187 direct settlement ended {session}");
                super::super::workspace_recovery_budget::ensure(&db).await.unwrap();
                sqlx::query("INSERT INTO workspace_recovery_budget(session_id,settled_reason) VALUES (?,'stale missing workspace')")
                    .bind(session).execute(&db).await.unwrap();
                let state = refresh(&db, session).await.unwrap();
                assert_ne!(state.state, SessionState::Ended, "M187 stale workspace receipt ended {session}");
                crate::unregister_session_executor(session, &control);
            }
            // A new delivery must never be settled by an older PR receipt.
            let mut waiting = ThinState::running();
            waiting.state = SessionState::WaitingWake;
            m197_wait("new-delivery", &db, "").await;
            merged_settlement::settle_merged_sessions(&db).await.unwrap();
            let state = super::super::thin_state::load(&db, "new-delivery").await.unwrap().unwrap();
            assert_ne!(state.state, SessionState::Ended, "M187 stale PR settled new delivery");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("m187.sqlite").display());
        let db = crate::storage::db::connect(&url).await.unwrap();
        ensure_external(&db).await.unwrap();
        for session in ["tool-pending", "tool-running", "thinking", "background", "new-delivery"] {
            sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES (?, 'synthetic','/synthetic','model',1,1,'thin')")
                .bind(session).execute(&db).await.unwrap();
            sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES (?,?,'assistant','working',1)")
                .bind(session).bind(session).execute(&db).await.unwrap();
            let mut waiting = ThinState::running();
            waiting.state = SessionState::WaitingWake;
            m197_wait(session, &db, "").await;
            sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,completed_reason) VALUES (?,187,'ThroughMerge','PR #187 已合并')")
                .bind(session).execute(&db).await.unwrap();
        }
        for (session, status) in [("tool-pending", "pending"), ("tool-running", "running")] {
            sqlx::query("INSERT INTO tool_calls(id,message_id,tool_name,arguments,status,created_at) VALUES (?,?,'bash','{}',?,1)")
                .bind(session).bind(session).bind(status).execute(&db).await.unwrap();
        }
        sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,revision,phase,status,started_at,updated_at) VALUES ('thinking','thinking',1,'model_request','active',1,1)")
            .execute(&db).await.unwrap();
        // A minimal historical schema is sufficient for the running-task fact.
        sqlx::query("CREATE TABLE IF NOT EXISTS background_tasks(id TEXT PRIMARY KEY,session_id TEXT,status TEXT,wake_state TEXT)")
            .execute(&db).await.unwrap();
        sqlx::query("INSERT INTO background_tasks(id,session_id,status,wake_state) VALUES ('background','background','running','none')")
            .execute(&db).await.unwrap();
        db.close().await;
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .env(CHILD, &url).args(["m187_cross_process_active_facts_prevent_terminal_projection", "--nocapture"])
            .output().unwrap();
        assert!(output.status.success(), "M187 worker failed: {}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    }

    #[tokio::test]
    async fn m174_cross_process_merged_wait_is_closed_out() {
        use super::super::background_tasks::{WakeSink, WakeFuture, drain_due_wakeups_at};
        const CHILD: &str = "CODEFACTORY_M174_SYNTHETIC_DB";
        if let Ok(url) = std::env::var(CHILD) {
            let db = crate::storage::db::connect(&url).await.unwrap();
            super::super::background_tasks::wake_source_cover(&db, "derive").await;
            assert_eq!(reconcile_waiting_on_startup(&db).await.unwrap(), 2);
            for session in ["derive", "adopted"] {
                heartbeat_external(&db, session).await.unwrap();
                let waiting = refresh(&db, session).await.unwrap();
                assert_eq!(waiting.state, SessionState::WaitingWake);
                assert!(!waiting.reason.as_deref().unwrap_or("").contains("还没合并"), "{waiting:?}");
            }
            struct Sink;
            impl WakeSink for Sink {
                fn enqueue(&self, _: String, text: String) -> WakeFuture {
                    assert!(text.contains("§8 收尾"));
                    assert!(text.contains("已合并"));
                    Box::pin(async { true })
                }
            }
            let due: i64 = sqlx::query_scalar("SELECT MAX(next_at) FROM wakeup_schedules WHERE status='pending'")
                .fetch_one(&db).await.unwrap();
            assert_eq!(drain_due_wakeups_at(&db, &Sink, due).await, 2);
            for session in ["derive", "adopted"] {
                sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES (?,?, 'assistant','§8 收尾完成',?)")
                    .bind(format!("final-{session}")).bind(session).bind(due * 1000 + 1).execute(&db).await.unwrap();
                let ended = refresh(&db, session).await.unwrap();
                assert_eq!(ended.state, SessionState::Ended, "{ended:?}");
                assert!(ended.reason.unwrap().contains("已合并"));
                heartbeat_external(&db, session).await.unwrap();
            }
            assert_eq!(drain_due_wakeups_at(&db, &Sink, due + 1).await, 0);
            db.close().await;
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("fixture.sqlite").display());
        let db = crate::storage::db::connect(&url).await.unwrap();
        for (session, branch, number) in [("derive", "own-branch", 174), ("adopted", "another-delivered-branch", 175)] {
            sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES (?, 'synthetic','/synthetic','model',1,1,'thin')")
                .bind(session).execute(&db).await.unwrap();
            m197_wait(session, &db, "PR / CI").await;
            sqlx::query("INSERT INTO thin_delivery_refs VALUES (?,?,?,'ThroughMerge')")
                .bind(session).bind(branch).bind(number).execute(&db).await.unwrap();
            ensure_pr_monitor(&db, session).await.unwrap();
            if session == "adopted" {
                sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('delivery-owner','adopted','assistant','',1)").execute(&db).await.unwrap();
                sqlx::query("INSERT INTO tool_calls(id,message_id,tool_name,arguments,result,status,created_at) VALUES ('delivery-result','delivery-owner','deliver_changes','{}',?,'done',1)")
                    .bind(serde_json::json!({"pr_number":number,"branch":branch,"effective_ceiling":"ThroughMerge"}).to_string()).execute(&db).await.unwrap();
                sqlx::query("UPDATE thin_delivery_refs SET branch='registered-worktree',pr_number=999,ceiling='pr_only' WHERE session_id='adopted'").execute(&db).await.unwrap();
                // Even when branch/number were repaired earlier, the actual delivery
                // ceiling must replace the stale registered-worktree ceiling.
                sqlx::query("UPDATE thin_delivery_refs SET branch=?,pr_number=? WHERE session_id='adopted'")
                    .bind(branch).bind(number).execute(&db).await.unwrap();
                assert_eq!(ensure_pr_monitor(&db, session).await.unwrap(), Some(number));
                let ceiling: String = sqlx::query_scalar("SELECT ceiling FROM thin_delivery_refs WHERE session_id='adopted'")
                    .fetch_one(&db).await.unwrap();
                assert_eq!(ceiling, "ThroughMerge");
            }
            apply_observation(&db, session, number, "ThroughMerge", Some(&format!("PR #{number} 已合并")), Some(100)).await.unwrap();
            sqlx::query("UPDATE thin_external_observations SET closeout_queued=1 WHERE session_id=?")
                .bind(session).execute(&db).await.unwrap();
            // A final answer after merge is not proof that §8 was executed.
            sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES (?,?, 'assistant','继续等待系统自动跟进',101)")
                .bind(format!("stale-{session}")).bind(session).execute(&db).await.unwrap();
        }
        db.close().await;
        let output = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["m174_cross_process_merged_wait_is_closed_out", "--nocapture"])
            .env(CHILD, &url).output().await.unwrap();
        assert!(output.status.success(), "child failed: {} {}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    }

    #[tokio::test]
    async fn m174_merge_during_wait_crosses_process_and_closes_out() {
        const CHILD: &str = "CODEFACTORY_M174_LIVE_WAIT_DB";
        if let Ok(url) = std::env::var(CHILD) {
            let db = crate::storage::db::connect(&url).await.unwrap();
            let stage = std::env::var("CODEFACTORY_M174_STAGE").unwrap();
            if stage == "wait" {
                ensure_pr_monitor(&db, "derive").await.unwrap();
                assert_eq!(refresh(&db, "derive").await.unwrap().state, SessionState::WaitingWake);
            } else if stage == "merge" {
                // An independent observer process writes the external merge fact
                // while the persisted session is waiting, without an app restart.
                let pr = serde_json::json!({"state":"MERGED","mergedAt":"2026-01-01T00:00:00Z"});
                let reason = completion_reason(&pr, "through_merge", false, 314).unwrap();
                apply_observation(&db, "derive", 314, "through_merge", Some(&reason), merged_at_millis(&pr)).await.unwrap();
            } else {
                use super::super::background_tasks::{WakeSink, WakeFuture, drain_due_wakeups_at};
                heartbeat_external(&db, "derive").await.unwrap();
                let state = refresh(&db, "derive").await.unwrap();
                assert!(state.reason.as_deref().unwrap().contains("已合并"));
                struct Sink;
                impl WakeSink for Sink {
                    fn enqueue(&self, _: String, text: String) -> WakeFuture {
                        assert!(text.contains("§8 收尾"));
                        assert!(text.contains("清理远端分支"));
                        Box::pin(async { true })
                    }
                }
                let due: i64 = sqlx::query_scalar("SELECT next_at FROM wakeup_schedules WHERE id LIKE 'thin-closeout-%'")
                    .fetch_one(&db).await.unwrap();
                assert_eq!(drain_due_wakeups_at(&db, &Sink, due).await, 1);
                sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('closeout-final','derive','assistant','核查及清理完成',?)")
                    .bind(due * 1000 + 1).execute(&db).await.unwrap();
                assert_eq!(refresh(&db, "derive").await.unwrap().state, SessionState::Ended);
                heartbeat_external(&db, "derive").await.unwrap();
                assert_eq!(drain_due_wakeups_at(&db, &Sink, due + 1).await, 0);
            }
            db.close().await;
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("live.sqlite").display());
        let db = crate::storage::db::connect(&url).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('derive','synthetic','/synthetic','model',1,1,'thin')")
            .execute(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','adopted-synthetic',314,'through_merge')")
            .execute(&db).await.unwrap();
        db.close().await;
        for stage in ["wait", "merge", "closeout"] {
            let output = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args(["m174_merge_during_wait_crosses_process_and_closes_out", "--nocapture"])
                .env(CHILD, &url).env("CODEFACTORY_M174_STAGE", stage).output().await.unwrap();
            assert!(output.status.success(), "{stage}: {} {}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        }
    }

    #[tokio::test]
    async fn m174_closed_pr_final_settles_instead_of_waiting_forever() {
        let db = fixture().await;
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','adopted',176,'ThroughMerge')").execute(&db).await.unwrap();
        ensure_pr_monitor(&db, "derive").await.unwrap();
        super::super::background_tasks::wake_source_cover(&db, "derive").await;
        apply_observation(&db, "derive", 176, "ThroughMerge", Some("PR #176 已关闭但未合并"), None).await.unwrap();
        sqlx::query("UPDATE thin_external_observations SET closeout_queued=1").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO wakeup_schedules(id,session_id,prompt,source,after_sec,next_at,status,created_at,last_fired_at) VALUES ('thin-repair-closed','derive','PR #176 已关闭但未合并','agent_decided',60,1,'done',1,1)").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('closed-final','derive','assistant','PR 已关闭，核查完成，结束任务',1001)").execute(&db).await.unwrap();
        let state = refresh(&db, "derive").await.unwrap();
        assert_eq!(state.state, SessionState::Ended, "{state:?}");
        assert!(state.reason.unwrap().contains("已关闭但未合并"));
    }

    #[tokio::test]
    async fn m168_pending_pr_wake_without_executor_is_not_running() {
        let db = fixture().await;
        super::super::background_tasks::wake_source_cover(&db, "derive").await;
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',73,'ThroughMerge')").execute(&db).await.unwrap();
        ensure_external(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,completed_reason) VALUES ('derive',73,'ThroughMerge',?,'PR #73 检查失败：synthetic-ci')")
            .bind(chrono::Utc::now().timestamp_millis() + 3_600_000).execute(&db).await.unwrap();
        heartbeat_external(&db, "derive").await.unwrap();
        assert_eq!(derive_state(&db, "derive").await.unwrap().state, SessionState::WaitingWake);
    }

    #[tokio::test]
    async fn m168_cross_process_pr_ci_failure_is_delivered_after_restart() {
        use super::super::background_tasks::{WakeSink, WakeFuture, drain_due_wakeups_at};
        const CHILD: &str = "CODEFACTORY_M168_PR_FIXTURE";
        if let Ok(url) = std::env::var(CHILD) {
            let db = crate::storage::db::connect(&url).await.unwrap();
            heartbeat_external(&db, "derive").await.unwrap();
            struct Sink;
            impl WakeSink for Sink {
                fn enqueue(&self, session: String, text: String) -> WakeFuture {
                    assert_eq!(session, "derive");
                    assert!(text.contains("synthetic-ci"));
                    assert!(text.contains("系统自动重试/自愈"));
                    Box::pin(async { true })
                }
            }
            let due: i64 = sqlx::query_scalar("SELECT next_at FROM wakeup_schedules WHERE status='pending'")
                .fetch_one(&db).await.unwrap();
            assert_eq!(drain_due_wakeups_at(&db, &Sink, due).await, 1);
            assert_eq!(drain_due_wakeups_at(&db, &Sink, due + 1).await, 0);
            db.close().await;
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("fixture.sqlite").display());
        let db = crate::storage::db::connect(&url).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('derive','synthetic','/synthetic','model',1,1,'thin')")
            .execute(&db).await.unwrap();
        m197_wait("derive", &db, "PR / CI").await;
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',73,'ThroughMerge')").execute(&db).await.unwrap();
        ensure_pr_monitor(&db, "derive").await.unwrap();
        let reason = failure_reason(&serde_json::json!({"state":"OPEN", "statusCheckRollup":[{"name":"synthetic-ci","conclusion":"FAILURE"}]}), 73).unwrap();
        apply_observation(&db, "derive", 73, "ThroughMerge", Some(&reason), None).await.unwrap();
        // The observation was persisted, but the app died before queuing its wake.
        sqlx::query("UPDATE thin_external_observations SET observed_at=?")
            .bind(chrono::Utc::now().timestamp_millis() + 3_600_000).execute(&db).await.unwrap();
        db.close().await;
        let output = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["m168_cross_process_pr_ci_failure_is_delivered_after_restart", "--nocapture"])
            .env(CHILD, &url).output().await.unwrap();
        assert!(output.status.success(), "child failed: {} {}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        let reopened = crate::storage::db::connect(&url).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE status='done' AND fire_count=1")
            .fetch_one(&reopened).await.unwrap();
        assert_eq!(count, 1);
        heartbeat_external(&reopened, "derive").await.unwrap();
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules").fetch_one(&reopened).await.unwrap();
        assert_eq!(total, 1);
        reopened.close().await;
    }

    #[test]
    fn m168_all_green_ci_is_a_wake_condition() {
        let pr = serde_json::json!({"state":"OPEN", "statusCheckRollup":[
            {"name":"synthetic-test", "status":"COMPLETED", "conclusion":"SUCCESS"},
            {"context":"synthetic-status", "state":"SUCCESS"}
        ]});
        assert_eq!(completion_reason(&pr, "ThroughMerge", false, 168).as_deref(), Some("PR #168 检查已全绿"));
        let pending = serde_json::json!({"state":"OPEN", "statusCheckRollup":[
            {"name":"synthetic-test", "status":"IN_PROGRESS", "conclusion":""}
        ]});
        assert!(completion_reason(&pending, "ThroughMerge", false, 168).is_none());
        assert!(completion_reason(&serde_json::json!({"state":"OPEN", "statusCheckRollup":[]}), "ThroughMerge", false, 168).is_none());
    }

    #[tokio::test]
    async fn m168_pending_wake_without_executor_is_not_running() {
        let db = fixture().await;
        super::super::background_tasks::schedule_wakeup(&db,
            super::super::background_tasks::WakeupRequest {
                session_id: "derive".into(), root_turn_id: None, prompt: "synthetic".into(),
                source: super::super::background_tasks::TaskSource::AgentDecided,
                after_sec: Some(60), every_sec: None,
            }).await.unwrap();
        sqlx::query("UPDATE wakeup_schedules SET next_at=1").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m168-user','derive','user','synthetic',1)")
            .execute(&db).await.unwrap();
        let state = derive_state(&db, "derive").await.unwrap();
        assert_eq!(state.state, SessionState::WaitingWake);
    }

    #[tokio::test]
    async fn m203_current_process_turn_survives_startup_admission_gap() {
        let db = fixture().await;
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at) VALUES ('m203-root','derive','working','active',?,?)")
            .bind(now).bind(now).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO chat_run_controls(run_instance_id,session_id,root_turn_id,status,created_process_instance,created_at,updated_at) VALUES ('m203-run','derive','m203-root','active',?,?,?)")
            .bind(crate::agent::objective::current_process_instance()).bind(now).bind(now).execute(&db).await.unwrap();
        assert_eq!(reconcile_orphan_turns(&db).await.unwrap(), 0);
        let reason: Option<String> = sqlx::query_scalar("SELECT terminal_reason FROM chat_turn_state WHERE root_turn_id='m203-root'").fetch_one(&db).await.unwrap();
        assert!(reason.is_none());
    }

    #[tokio::test]
    async fn m203_first_turn_not_started_gets_no_source_repair() {
        let db = fixture().await;
        super::super::background_tasks::ensure_wake_schema(&db).await.unwrap();
        sqlx::query("UPDATE sessions SET created_at=? WHERE id='derive'")
            .bind(chrono::Utc::now().timestamp_millis()).execute(&db).await.unwrap();
        m197_wait("derive", &db, "系统自动重试/自愈：接续中断回合").await;
        repair_waiting_wake_source(&db, "derive").await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE session_id='derive' AND id LIKE 'thin-source-repair-%'")
            .fetch_one(&db).await.unwrap();
        assert_eq!(count, 0, "first admission is not a stock interrupted wait");
    }

    fn m203_executor_session() -> String {
        format!("derive-m203-first-executor-{}", uuid::Uuid::new_v4())
    }

    #[test]
    fn m256_startup_fixture_cannot_claim_another_fixtures_executor() {
        let control = crate::ChatRunControl::pending();
        let session_id = m203_executor_session();
        let session = session_id.as_str();
        crate::register_session_executor(session, &control);
        let unrelated_alive = crate::session_executor_alive("derive");
        crate::unregister_session_executor(session, &control);
        assert_eq!(unrelated_alive, Some(false),
            "startup fixture must not make the independent m202 database look Running");
    }

    #[tokio::test]
    async fn m203_startup_skips_fresh_session_then_first_executor_runs() {
        let db = fixture().await;
        let session_id = m203_executor_session();
        let session = session_id.as_str();
        // Rename before creating dependent rows: foreign keys stay enabled.
        sqlx::query("UPDATE sessions SET id=? WHERE id='derive'")
            .bind(session).execute(&db).await.unwrap();
        super::super::background_tasks::ensure_wake_schema(&db).await.unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query("UPDATE sessions SET created_at=? WHERE id=?").bind(now).bind(session).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m203-user',?,'user','synthetic create_and_send',?)")
            .bind(session).bind(now).execute(&db).await.unwrap();
        m197_wait(session, &db, "系统自动重试/自愈：接续中断回合").await;
        for _ in 0..2 { reconcile_waiting_on_startup(&db).await.unwrap(); }
        let wakes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE session_id=?").bind(session).fetch_one(&db).await.unwrap();
        assert_eq!(wakes, 0);
        sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at) VALUES ('m203-user',?,'working','active',?,?)")
            .bind(session).bind(now).bind(now).execute(&db).await.unwrap();
        let control = crate::ChatRunControl::pending();
        crate::register_session_executor(session, &control);
        reconcile_waiting_on_startup(&db).await.unwrap();
        let state = refresh(&db, session).await.unwrap();
        crate::unregister_session_executor(session, &control);
        assert_eq!(state.state, SessionState::Running);
        let reason: Option<String> = sqlx::query_scalar("SELECT terminal_reason FROM chat_turn_state WHERE root_turn_id='m203-user'").fetch_one(&db).await.unwrap();
        assert!(reason.is_none());
    }

    async fn fixture() -> SqlitePool {
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('derive','synthetic','/synthetic','model',1,1,'thin')")
            .execute(&db).await.unwrap();
        db
    }
    #[tokio::test]
    async fn m142_delivered_pr_is_a_system_wake_source_even_after_final() {
        let db = fixture().await;
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',73,'ThroughMerge')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('delivered','derive','assistant','PR 已交付',100)").execute(&db).await.unwrap();
        let state = refresh(&db, "derive").await.unwrap();
        assert_eq!(state.state, SessionState::WaitingWake);
        assert_eq!(state.waiting_for.as_deref(), Some("等 PR #73 合并/CI"));
        assert!(state.wake_source.unwrap().contains("系统 PR 监视"));
        assert!(state.question.is_none());
    }

    /// With no remaining executor, a real denial must surface an actionable
    /// handoff without copying the assistant's proposed workaround.
    #[tokio::test]
    async fn m278_denied_approval_hands_off_from_structured_facts() {
        let db = fixture().await;
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('q','derive','user','把这个改完',?)")
            .bind(now - 60_000).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('a','derive','assistant','当前权限被拒绝。需要你做一件事：手动跑一次登录，然后我继续。',?)")
            .bind(now - 30_000).execute(&db).await.unwrap();
        sqlx::raw_sql("DROP TABLE permission_intents; CREATE TABLE permission_intents(session_id TEXT, status TEXT, expires_at INTEGER, created_at INTEGER, tool_name TEXT, prompt_args_json TEXT);").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO permission_intents VALUES ('derive','denied',?,?,'bash','{}')")
            .bind(now + 600_000).bind(now - 40_000).execute(&db).await.unwrap();
        let state = refresh(&db, "derive").await.unwrap();
        assert_eq!(state.state, SessionState::WaitingUser, "{state:?}");
        let question = state.question.as_deref().unwrap();
        assert!(question.contains("审批被拒"));
        assert!(!question.contains("手动跑一次登录"));
        assert!(super::super::background_tasks::list_wakeups(&db, "derive").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn m314_denied_approval_without_actor_hands_off_instead_of_scheduling() {
        let db = fixture().await;
        sqlx::raw_sql("DROP TABLE permission_intents; CREATE TABLE permission_intents(session_id TEXT, status TEXT, expires_at INTEGER, created_at INTEGER, tool_name TEXT, prompt_args_json TEXT); INSERT INTO permission_intents VALUES ('derive','denied',100,10,'bash','{}');").execute(&db).await.unwrap();
        let state = denial_continuation(&db, "derive").await.unwrap().unwrap();
        assert_eq!(state.state, SessionState::WaitingUser);
        assert!(state.question.as_deref().is_some_and(|q| q.contains("审批")));
        assert!(super::super::background_tasks::list_wakeups(&db, "derive").await.unwrap().is_empty());
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('new-request','derive','user','新的任务',11)").execute(&db).await.unwrap();
        assert!(denial_continuation(&db, "derive").await.unwrap().is_none());
    }

    /// M278/R1 反证：没有审批被拒这件事时，不凭空造续接唤醒。
    #[tokio::test]
    async fn m278_question_without_denial_arms_no_wake() {
        let db = fixture().await;
        super::super::background_tasks::ensure_wake_schema(&db).await.unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('q2','derive','user','把这个改完',?)")
            .bind(now - 60_000).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('a2','derive','assistant','需要你做一件事：手动跑一次登录，然后我继续。',?)")
            .bind(now - 30_000).execute(&db).await.unwrap();
        let _ = refresh(&db, "derive").await.unwrap();
        let wakes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE session_id='derive' AND id LIKE 'thin-continue-%'")
            .fetch_one(&db).await.unwrap();
        assert_eq!(wakes, 0, "M278/R1: 没有被拒事实就不该自作主张接续");
    }

    /// M278/R1：同一条拒绝只接续一次——已兑现的唤醒不再重排，也不会把会话变成
    /// 无限自动重试。
    #[tokio::test]
    async fn m278_denied_approval_continues_only_once() {
        let db = fixture().await;
        let now = chrono::Utc::now().timestamp_millis();
        let denied_at = now - 40_000;
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('q3','derive','user','把这个改完',?)")
            .bind(now - 60_000).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('a3','derive','assistant','当前权限被拒绝。需要你做一件事。',?)")
            .bind(now - 30_000).execute(&db).await.unwrap();
        super::super::background_tasks::ensure_wake_schema(&db).await.unwrap();
        sqlx::raw_sql("DROP TABLE permission_intents; CREATE TABLE permission_intents(session_id TEXT, status TEXT, expires_at INTEGER, created_at INTEGER, tool_name TEXT, prompt_args_json TEXT);").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO permission_intents VALUES ('derive','denied',?,?,'bash','{}')")
            .bind(now + 600_000).bind(denied_at).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO wakeup_schedules(id,session_id,prompt,source,next_at,status,created_at,last_fired_at) VALUES (?, 'derive', '继续原任务', 'agent_decided', ?, 'done', ?, ?)")
            .bind(format!("thin-continue-derive-{denied_at}"))
            .bind(now - 1000).bind(now - 2000).bind(now - 1000)
            .execute(&db).await.unwrap();
        let _ = refresh(&db, "derive").await.unwrap();
        let rows: Vec<(String, String, i64)> = sqlx::query_as("SELECT id,status,next_at FROM wakeup_schedules WHERE session_id='derive' ORDER BY id")
            .fetch_all(&db).await.unwrap();
        let pending: Vec<&(String, String, i64)> = rows.iter()
            .filter(|(id, status, _)| id.starts_with("thin-continue-") && status == "pending")
            .collect();
        assert!(pending.is_empty(), "M278/R1: 同一条拒绝只接续一次，已兑现的唤醒不应重排：{rows:?}");
    }

    /// M282/R3：回合结束的真实入口是 `settle_final`，不是 `refresh`。现场会话
    /// ebe54c65：审批被拒、任务未交付、助手以「需要你做一件事」收尾，`settle_final`
    /// 却写成 `ended / 任务已结束` 并让触发器取消全部 pending 唤醒。
    #[tokio::test]
    async fn m282_settle_final_continues_after_denied_approval() {
        let db = fixture().await;
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m282-q','derive','user','把这个改完',?)")
            .bind(now - 60_000).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m282-a','derive','assistant','阻断总结：需要你做一件事：手工补三行。',?)")
            .bind(now - 30_000).execute(&db).await.unwrap();
        sqlx::raw_sql("DROP TABLE permission_intents; CREATE TABLE permission_intents(session_id TEXT, status TEXT, expires_at INTEGER, created_at INTEGER, tool_name TEXT, prompt_args_json TEXT);").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO permission_intents VALUES ('derive','denied',?,?,'bash','{}')")
            .bind(now + 600_000).bind(now - 40_000).execute(&db).await.unwrap();
        let state = crate::agent::thin_state::settle_final(&db, "derive", "m282-turn", None).await.unwrap();
        assert_eq!(state.state, SessionState::WaitingUser, "M282/R3: {state:?}");
        assert!(state.question.as_deref().is_some_and(|question| question.contains("审批被拒")));
        assert!(super::super::background_tasks::list_wakeups(&db, "derive").await.unwrap().is_empty());
        let stored: String = sqlx::query_scalar("SELECT state FROM thin_session_state WHERE session_id='derive'")
            .fetch_one(&db).await.unwrap();
        assert_ne!(stored, "ended", "M282/R3: 被拒且未交付的回合不能被写成 ended");
    }

    /// M282/R4 反例：没有被拒事实时，`settle_final` 按原规则结算，不造接续唤醒。
    #[tokio::test]
    async fn m282_settle_final_without_denial_still_settles_by_rule() {
        let db = fixture().await;
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m282-q4','derive','user','把这个改完',?)")
            .bind(now - 60_000).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m282-a4','derive','assistant','需要你做一件事：手工补三行。',?)")
            .bind(now - 30_000).execute(&db).await.unwrap();
        let _ = crate::agent::thin_state::settle_final(&db, "derive", "m282-turn-4", None).await.unwrap();
        let wakes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE session_id='derive' AND id LIKE 'thin-continue-%'")
            .fetch_one(&db).await.unwrap();
        assert_eq!(wakes, 0, "M282/R4: 没有被拒事实就不该接续");
    }

    /// M282/R4 反例：用户主动停止会话后，被拒的历史不覆盖用户决定。
    #[tokio::test]
    async fn m282_settle_final_respects_user_stop() {
        let db = fixture().await;
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query("INSERT INTO chat_session_cancel_intents(session_id,status,requested_at,updated_at) VALUES ('derive','requested',?,?)")
            .bind(now - 10_000).bind(now - 10_000).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m282-q5','derive','user','停下',?)")
            .bind(now - 60_000).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m282-a5','derive','assistant','需要你做一件事：手工补三行。',?)")
            .bind(now - 30_000).execute(&db).await.unwrap();
        sqlx::raw_sql("DROP TABLE permission_intents; CREATE TABLE permission_intents(session_id TEXT, status TEXT, expires_at INTEGER, created_at INTEGER, tool_name TEXT, prompt_args_json TEXT);").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO permission_intents VALUES ('derive','denied',?,?,'bash','{}')")
            .bind(now + 600_000).bind(now - 40_000).execute(&db).await.unwrap();
        let state = crate::agent::thin_state::settle_final(&db, "derive", "m282-turn-5", None).await.unwrap();
        let wakes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE session_id='derive' AND id LIKE 'thin-continue-%'")
            .fetch_one(&db).await.unwrap();
        assert_eq!(wakes, 0, "M282/R4: 用户已停止，不接续");
        assert_eq!(state.state, SessionState::Ended, "M282/R4: {state:?}");
    }

    /// M282/R4 反例：已交付（PR 合并）之后，旧拒绝不再触发接续。
    #[tokio::test]
    async fn m282_settle_final_skips_continuation_after_delivery() {
        let db = fixture().await;
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m282-q6','derive','user','把这个改完',?)")
            .bind(now - 60_000).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m282-a6','derive','assistant','需要你做一件事：手工补三行。',?)")
            .bind(now - 30_000).execute(&db).await.unwrap();
        sqlx::raw_sql("DROP TABLE permission_intents; CREATE TABLE permission_intents(session_id TEXT, status TEXT, expires_at INTEGER, created_at INTEGER, tool_name TEXT, prompt_args_json TEXT);").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO permission_intents VALUES ('derive','denied',?,?,'bash','{}')")
            .bind(now + 600_000).bind(now - 40_000).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',73,'ThroughMerge')").execute(&db).await.unwrap();
        ensure_external(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,completed_reason,merged_at) VALUES ('derive',73,'ThroughMerge',?,'PR #73 已合并',?)")
            .bind(now - 5_000).bind(now - 5_000).execute(&db).await.unwrap();
        let _ = crate::agent::thin_state::settle_final(&db, "derive", "m282-turn-6", None).await.unwrap();
        let wakes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE session_id='derive' AND id LIKE 'thin-continue-%'")
            .fetch_one(&db).await.unwrap();
        assert_eq!(wakes, 0, "M282/R4: 已交付的任务不再为旧拒绝接续");
    }

    #[test]
    fn m142_closed_pr_is_failure_not_successful_closeout() {
        assert!(completion_reason(&serde_json::json!({"state":"CLOSED"}), "ThroughMerge", false, 73).is_none());
    }

    #[tokio::test]
    async fn m142_failed_check_wakes_for_repair_once_and_resumes_system_watch() {
        let db = fixture().await;
        m197_wait("derive", &db, "PR / CI").await;
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',73,'ThroughMerge')").execute(&db).await.unwrap();
        ensure_external(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,completed_reason) VALUES ('derive',73,'ThroughMerge',?,'PR #73 检查失败：unit-tests')")
            .bind(chrono::Utc::now().timestamp_millis()).execute(&db).await.unwrap();
        heartbeat_external(&db, "derive").await.unwrap();
        heartbeat_external(&db, "derive").await.unwrap();
        assert_eq!(refresh(&db, "derive").await.unwrap().state, SessionState::WaitingWake);
        struct Sink;
        impl super::super::background_tasks::WakeSink for Sink {
            fn enqueue(&self, _: String, text: String) -> super::super::background_tasks::WakeFuture {
                assert!(text.contains("unit-tests"));
                assert!(text.contains("修复"));
                assert!(!text.contains("§8 收尾"));
                Box::pin(async { true })
            }
        }
        let due: i64 = sqlx::query_scalar("SELECT next_at FROM wakeup_schedules").fetch_one(&db).await.unwrap();
        assert_eq!(super::super::background_tasks::drain_due_wakeups_at(&db, &Sink, due).await, 1);
        assert_eq!(super::super::background_tasks::drain_due_wakeups_at(&db, &Sink, due + 1).await, 0);
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('repair','derive','assistant','修复并重新交付',?)")
            .bind(due * 1000 + 1).execute(&db).await.unwrap();
        assert_eq!(refresh(&db, "derive").await.unwrap().state, SessionState::WaitingWake);
    }

    #[test]
    fn m142_check_names_and_closed_failure_ignore_merged_stale_checks() {
        for conclusion in ["FAILURE", "TIMED_OUT", "CANCELLED", "ACTION_REQUIRED", "STARTUP_FAILURE", "STALE"] {
            let mut pr = serde_json::json!({"state":"OPEN","statusCheckRollup":[{"name":"synthetic-build","conclusion":conclusion},{"context":"legacy-ci","state":"ERROR"}]});
            let reason = failure_reason(&pr, 91).unwrap();
            assert!(reason.contains("synthetic-build") && reason.contains("legacy-ci"));
            pr["state"] = "MERGED".into();
            assert!(failure_reason(&pr, 91).is_none());
        }
        for conclusion in ["SUCCESS", "NEUTRAL", "SKIPPED", ""] {
            assert!(failure_reason(&serde_json::json!({"state":"OPEN","statusCheckRollup":[{"name":"ok","conclusion":conclusion}]}), 91).is_none());
        }
        assert!(failure_reason(&serde_json::json!({"state":"CLOSED"}), 91).unwrap().contains("未合并"));
    }

    #[tokio::test]
    async fn m142_real_question_and_stop_override_system_monitor() {
        let db = fixture().await;
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',73,'ThroughMerge')").execute(&db).await.unwrap();
        sqlx::raw_sql("CREATE TABLE IF NOT EXISTS thin_wait_notes(session_id TEXT PRIMARY KEY,root_turn_id TEXT,waiting_for TEXT,hinted INTEGER);
            INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('human-question','derive','assistant','请选择目标目录',100);
            INSERT INTO thin_wait_notes VALUES ('derive','human-question','请选择目标目录',1);").execute(&db).await.unwrap();
        assert_eq!(refresh(&db, "derive").await.unwrap().state, SessionState::WaitingUser);
        sqlx::query("INSERT INTO chat_session_cancel_intents(session_id,status,requested_at,updated_at) VALUES ('derive','requested',200,200)").execute(&db).await.unwrap();
        assert_eq!(refresh(&db, "derive").await.unwrap().state, SessionState::Ended);
        heartbeat_external(&db, "derive").await.unwrap();
        assert!(!has_table(&db, "thin_external_observations").await.unwrap());
    }

    /// A real PR identity can own a wait; a description alone cannot.
    #[tokio::test]
    async fn m158_external_wait_requires_a_live_monitor() {
        let db = fixture().await;
        let waiting = super::super::thin_state::after_final(
            super::super::thin_state::WaitNeed::External { what: "交付 PR / CI".into(), covered: false }, "");
        super::super::thin_state::save(&db, "derive", &waiting).await.unwrap();
        let unwatched = refresh(&db, "derive").await.unwrap();
        assert_eq!(unwatched.state, SessionState::WaitingUser, "{unwatched:?}");
        assert!(unwatched.question.is_some());
        assert!(!super::super::background_tasks::wake_source_cover(&db, "derive").await.is_covered());
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',158,'ThroughMerge')")
            .execute(&db).await.unwrap();
        for _ in 0..2 {
            let watched = refresh(&db, "derive").await.unwrap();
            assert_eq!(watched.state, SessionState::WaitingWake, "{watched:?}");
            assert_eq!(watched.wake_source.as_deref(), Some("系统 PR 监视订阅：derive/PR#158"));
            assert!(watched.question.is_none());
        }
        assert!(super::super::background_tasks::list_wakeups(&db, "derive").await.unwrap().is_empty());
    }

    /// M158/R3：历史上写进库里的内部问题（waiting_user + 内部用词）不得永久粘在
    /// 界面上；派生层用用户能回答的话重写它，且不再出现内部状态词。
    #[tokio::test]
    async fn m158_legacy_internal_question_is_rewritten_without_internal_wording() {
        let db = fixture().await;
        super::super::thin_state::save(&db, "derive", &ThinState {
            state: SessionState::WaitingUser,
            waiting_for: Some("目标目录确认".into()),
            question: Some("没有活着的唤醒源，请选择继续监视或结束任务".into()),
            ..ThinState::running()
        })
        .await
        .unwrap();
        let state = refresh(&db, "derive").await.unwrap();
        assert_eq!(state.state, SessionState::WaitingUser, "{state:?}");
        let question = state.question.clone().unwrap_or_default();
        assert!(question.contains("目标目录确认"), "{question}");
        assert!(!has_internal_wording(&question), "{question}");
    }

    /// Placeholders are not evidence of a system executor.
    #[tokio::test]
    async fn m158_system_placeholder_wait_hands_off_without_an_actor() {
        for what in ["后台任务或未来定时唤醒", "定时唤醒（十分钟后）", "PR / CI 监视"] {
            let db = fixture().await;
            m197_wait("derive", &db, what).await;
            let state = refresh(&db, "derive").await.unwrap();
            assert_eq!(state.state, SessionState::WaitingUser, "{what}: {state:?}");
            assert!(state.question.as_deref().is_some_and(|question| question.contains(what)));
            assert!(super::super::background_tasks::list_wakeups(&db, "derive").await.unwrap().is_empty());
        }
    }

    #[test]
    fn m140_ceiling_requires_release_and_ignores_stale_ci_after_merge() {
        for number in [7, 42, 913] {
            for state in ["OPEN", "MERGED", "CLOSED", "UNKNOWN"] {
                let pr = serde_json::json!({"state":state,"statusCheckRollup":[{"status":"IN_PROGRESS"}]});
                let terminal = state == "MERGED";
                assert_eq!(completion_reason(&pr, "ThroughMerge", false, number).is_some(), terminal);
                assert!(completion_reason(&pr, "ThroughRelease", false, number).is_none());
                assert_eq!(completion_reason(&pr, "ThroughRelease", true, number).is_some(), terminal);
            }
        }
    }

    #[tokio::test]
    async fn m140_completed_pr_wakes_once_then_final_answer_ends() {
        let db = fixture().await;
        let waiting = super::super::thin_state::after_final(
            super::super::thin_state::WaitNeed::External { what: "交付 PR / CI".into(), covered: false }, "");
        m197_wait("derive", &db, "交付 PR / CI").await;
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',42,'ThroughMerge')").execute(&db).await.unwrap();
        ensure_external(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,completed_reason) VALUES ('derive',42,'ThroughMerge',1,'PR #42 已合并')")
            .execute(&db).await.unwrap();
        heartbeat_external(&db, "derive").await.unwrap();
        heartbeat_external(&db, "derive").await.unwrap();
        let wakes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE id LIKE 'thin-closeout-%'").fetch_one(&db).await.unwrap();
        assert_eq!(wakes, 1);
        assert_eq!(refresh(&db, "derive").await.unwrap().state, SessionState::WaitingWake);
        struct Sink;
        impl super::super::background_tasks::WakeSink for Sink {
            fn enqueue(&self, session: String, text: String) -> super::super::background_tasks::WakeFuture {
                assert_eq!(session, "derive");
                assert!(text.contains("§8 收尾"));
                Box::pin(async { true })
            }
        }
        assert_eq!(super::super::background_tasks::drain_due_wakeups_at(&db, &Sink, 1).await, 0);
        let due: i64 = sqlx::query_scalar("SELECT next_at FROM wakeup_schedules").fetch_one(&db).await.unwrap();
        assert_eq!(super::super::background_tasks::drain_due_wakeups_at(&db, &Sink, due).await, 1);
        assert_eq!(super::super::background_tasks::drain_due_wakeups_at(&db, &Sink, due + 1).await, 0);
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('closeout','derive','assistant','§8 收尾完成',?)")
            .bind(due * 1000 + 1).execute(&db).await.unwrap();
        let ended = refresh(&db, "derive").await.unwrap();
        assert_eq!(ended.state, SessionState::Ended);
        assert_eq!(ended.reason.as_deref(), Some("PR #42 已合并"));
        heartbeat_external(&db, "derive").await.unwrap();
        let wakes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules").fetch_one(&db).await.unwrap();
        assert_eq!(wakes, 1);
    }

    #[tokio::test]
    async fn m139_pending_approval_overrides_live_executor_and_resumes() {
        let db = fixture().await;
        sqlx::query("UPDATE sessions SET id='derive-approval' WHERE id='derive'").execute(&db).await.unwrap();
        let control = crate::ChatRunControl::pending();
        crate::register_session_executor("derive-approval", &control);
        sqlx::raw_sql("DROP TABLE permission_intents; CREATE TABLE permission_intents(session_id TEXT, status TEXT, expires_at INTEGER, created_at INTEGER, tool_name TEXT, prompt_args_json TEXT);
            INSERT INTO permission_intents VALUES ('derive-approval','pending',9223372036854775807,100,'bash','{\"command\":\"rm -rf generated\"}');")
            .execute(&db).await.unwrap();
        let waiting = refresh(&db, "derive-approval").await.unwrap();
        assert_eq!(waiting.state, SessionState::WaitingUser);
        assert_eq!(waiting.question.as_deref(), Some("需要你批准执行：rm -rf generated"));
        sqlx::query("UPDATE permission_intents SET status='allowed'").execute(&db).await.unwrap();
        let resumed = refresh(&db, "derive-approval").await.unwrap();
        assert_eq!(resumed.state, SessionState::Running);
        assert!(resumed.question.is_none());
        crate::unregister_session_executor("derive-approval", &control);
    }

    #[tokio::test]
    async fn facts_override_poisoned_cache_and_dead_process_controls() {
        let db = fixture().await;
        sqlx::query("UPDATE sessions SET id='derive-live' WHERE id='derive'").execute(&db).await.unwrap();
        super::super::thin_state::save(&db, "derive-live", &ThinState::running()).await.unwrap();
        let control = crate::ChatRunControl::pending();
        crate::register_session_executor("derive-live", &control);
        assert_eq!(derive_state(&db, "derive-live").await.unwrap().state, SessionState::Running);
        sqlx::query("INSERT INTO chat_run_controls(run_instance_id,session_id,status,created_process_instance,created_at,updated_at) VALUES (?,'derive-live','active',?,1,1)")
            .bind(&control.run_instance_id).bind(crate::agent::objective::current_process_instance()).execute(&db).await.unwrap();
        assert_eq!(derive_state(&db, "derive-live").await.unwrap().state, SessionState::Running);
        let waiting = ThinState { state: SessionState::WaitingUser, question: Some("失效的缓存问题".into()), ..ThinState::running() };
        super::super::thin_state::save(&db, "derive-live", &waiting).await.unwrap();
        assert_eq!(derive_state(&db, "derive-live").await.unwrap().state, SessionState::Running);
        assert_eq!(refresh(&db, "derive-live").await.unwrap().state, SessionState::Running);
        assert_eq!(super::super::thin_state::load(&db, "derive-live").await.unwrap().unwrap().state, SessionState::Running);
        crate::unregister_session_executor("derive-live", &control);
        drop(control);
        assert_eq!(derive_state(&db, "derive-live").await.unwrap().state, SessionState::WaitingUser);
    }
    #[tokio::test]
    async fn future_wakes_and_unanswered_questions_follow_fact_precedence() {
        let db = fixture().await;
        sqlx::raw_sql("INSERT INTO wakeup_schedules(id,session_id,status,next_at,prompt,source,created_at)
            VALUES ('future','derive','pending',9223372036854775807,'synthetic wake','agent_decided',1);
            CREATE TABLE IF NOT EXISTS thin_wait_notes(session_id TEXT PRIMARY KEY,root_turn_id TEXT,waiting_for TEXT,hinted INTEGER);
            INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('question','derive','user','选择目录',100);
            INSERT INTO thin_wait_notes VALUES ('derive','question','等你确认目录',1);")
            .execute(&db).await.unwrap();
        assert_eq!(derive_state(&db, "derive").await.unwrap().state, SessionState::WaitingWake);
        sqlx::query("UPDATE wakeup_schedules SET next_at=1").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('ask-text','derive','assistant','请选择目录',150)")
            .execute(&db).await.unwrap();
        assert_eq!(derive_state(&db, "derive").await.unwrap().state, SessionState::WaitingUser);
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('answer','derive','user','使用 synthetic',200)")
            .execute(&db).await.unwrap();
        assert_eq!(derive_state(&db, "derive").await.unwrap().state, SessionState::WaitingWake);
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('final','derive','assistant','完成',300)")
            .execute(&db).await.unwrap();
        assert_eq!(derive_state(&db, "derive").await.unwrap().reason.as_deref(), Some("最终回答已完成"));
    }

    /// 阶段 2 P0/R1：legacy 目标收敛在重启时写进回合投影的原因不是 thin 的终止
    /// 事实。v1.91.7 现场（会话 `0dcf23e1`）就是这样把还在跑 `sleep 60` 的会话
    /// 判成 `ended / objective_already_terminal`。
    #[tokio::test]
    async fn legacy_convergence_reasons_never_end_a_running_thin_session() {
        let db = fixture().await;
        super::super::thin_state::save(&db, "derive", &ThinState::running())
            .await
            .unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('mid-turn','derive','user','只读演练：用 bash 执行 sleep 60',1000)")
            .execute(&db)
            .await
            .unwrap();
        for reason in ["objective_already_terminal", "superseded_at_startup"] {
            sqlx::raw_sql("DELETE FROM chat_turn_state")
                .execute(&db)
                .await
                .unwrap();
            sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at,completed_at,terminal_reason) VALUES ('turn','derive','settled','completed',1000,2000,2000,?)")
                .bind(reason)
                .execute(&db)
                .await
                .unwrap();
            let derived = derive_state(&db, "derive").await.unwrap();
            assert_eq!(
                derived.state,
                SessionState::WaitingUser,
                "{reason} 无 executor 时应向用户说明阻碍（reason={:?}）",
                derived.reason
            );
        }
    }

    /// M148/R3：等 PR 的会话不得因为「回合被取代 / 最终回答已完成」而结束——那会让
    /// M142 的系统 PR 监视停摆，PR 失败无人处理。这里用「已合并但 closeout 未入队」
    /// 的观测：前面的 M142 分支不覆盖它，只有 unfinished_delivery 守卫能拦住。
    #[tokio::test]
    async fn unfinished_delivery_keeps_a_delivered_session_waiting() {
        let db = fixture().await;
        sqlx::raw_sql(
            "CREATE TABLE IF NOT EXISTS thin_external_observations(session_id TEXT PRIMARY KEY,pr_number INTEGER NOT NULL,ceiling TEXT NOT NULL,observed_at INTEGER NOT NULL DEFAULT 0,completed_reason TEXT,closeout_queued INTEGER NOT NULL DEFAULT 0,merged_at INTEGER);
             CREATE TABLE IF NOT EXISTS wakeup_schedules(id TEXT PRIMARY KEY,session_id TEXT,status TEXT,next_at INTEGER,last_fired_at INTEGER,prompt TEXT);
             DELETE FROM chat_turn_state",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at,completed_at,terminal_reason) VALUES ('turn','derive','settled','completed',1000,2000,2000,'superseded_by_user_reprompt')")
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO thin_delivery_refs(session_id,branch,pr_number,ceiling) VALUES ('derive','feat/m148',305,'merged')")
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,completed_reason,closeout_queued) VALUES ('derive',305,'merged',2500,'merged',0)")
            .execute(&db)
            .await
            .unwrap();

        let derived = derive_state(&db, "derive").await.unwrap();
        assert_eq!(
            derived.state,
            SessionState::WaitingWake,
            "未关闭的 PR 必须让会话保持等待（reason={:?}）",
            derived.reason
        );
        assert_eq!(
            derived.wake_source.as_deref(),
            Some("系统 PR 监视订阅：derive/PR#305")
        );

        // 边界：closeout 已入队（PR 真正收口）后，同一个终态事实照旧结束会话。
        sqlx::query("UPDATE thin_external_observations SET closeout_queued=1")
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(
            derive_state(&db, "derive").await.unwrap().state,
            SessionState::Ended
        );
    }

    /// R1 的另一半：真实终止事实仍然结束会话（停止意图 + 三次真实失败）。
    #[tokio::test]
    async fn real_termination_still_ends_a_thin_session() {
        let db = fixture().await;
        sqlx::query("INSERT INTO chat_session_cancel_intents(session_id,status,requested_at,updated_at) VALUES ('derive','requested',50,50)")
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(
            derive_state(&db, "derive").await.unwrap().state,
            SessionState::Ended
        );
    }

    #[tokio::test]
    async fn terminal_facts_invalidate_old_questions_and_background_work() {
        let db = fixture().await;
        sqlx::raw_sql("CREATE TABLE IF NOT EXISTS thin_wait_notes(session_id TEXT PRIMARY KEY,root_turn_id TEXT,waiting_for TEXT,hinted INTEGER);
            INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('old-question','derive','user','选择目录',100);
            INSERT INTO thin_wait_notes VALUES ('derive','old-question','等你确认目录',1);
            INSERT INTO chat_session_cancel_intents(session_id,status,requested_at,updated_at,settled_at) VALUES ('derive','settled',200,200,200);
            INSERT INTO wakeup_schedules(id,session_id,status,next_at,prompt,source,created_at)
            VALUES ('old-wake','derive','pending',9223372036854775807,'synthetic wake','agent_decided',1);")
            .execute(&db).await.unwrap();
        for _ in 0..3 {
            assert_eq!(refresh(&db, "derive").await.unwrap().state, SessionState::Ended);
        }
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('new-user','derive','user','新任务',300)")
            .execute(&db).await.unwrap();
        assert_eq!(refresh(&db, "derive").await.unwrap().state, SessionState::WaitingWake);
    }

    #[tokio::test]
    async fn uncertain_running_projection_is_not_ended_or_retimestamped() {
        let db = fixture().await;
        let mut state = ThinState::running();
        state.updated_at = 123;
        super::super::thin_state::save(&db, "derive", &state).await.unwrap();
        let mut repaired_at = None;
        for _ in 0..3 {
            let derived = refresh(&db, "derive").await.unwrap();
            assert_eq!(derived.state, SessionState::WaitingUser);
            assert!(derived.question.is_some());
            assert_eq!(*repaired_at.get_or_insert(derived.updated_at), derived.updated_at);
        }
    }

    async fn ensure_wake_table(db: &SqlitePool) {
        sqlx::raw_sql("CREATE TABLE IF NOT EXISTS wakeup_schedules(id TEXT PRIMARY KEY,session_id TEXT,root_turn_id TEXT,prompt TEXT NOT NULL,source TEXT NOT NULL,after_sec INTEGER,every_sec INTEGER,next_at INTEGER NOT NULL,status TEXT NOT NULL,fire_count INTEGER NOT NULL DEFAULT 0,created_at INTEGER NOT NULL,last_fired_at INTEGER);")
            .execute(db).await.unwrap();
    }

    /// M146/R1：升级回填不得给早已收尾的历史会话起模型回合。
    /// 现场 v1.91.14：升级后 01:12:35–01:13:20 一次性唤醒 23 个已 ended 的旧会话。
    #[tokio::test]
    async fn m146_historical_closed_out_session_is_marked_without_a_turn() {
        let db = fixture().await;
        ensure_wake_table(&db).await;
        m197_wait("derive", &db, "PR / CI").await;
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',776,'ThroughMerge')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('closeout','derive','assistant','§8 收尾完成：分支已清理',2000)")
            .execute(&db).await.unwrap();
        ensure_external(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,completed_reason,merged_at) VALUES ('derive',776,'ThroughMerge',1,'PR #776 已合并',1000)")
            .execute(&db).await.unwrap();
        heartbeat_external(&db, "derive").await.unwrap();
        let wakes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules").fetch_one(&db).await.unwrap();
        assert_eq!(wakes, 0, "已收尾的历史会话不得再被收尾唤醒");
        let queued: i64 = sqlx::query_scalar("SELECT closeout_queued FROM thin_external_observations").fetch_one(&db).await.unwrap();
        assert_eq!(queued, 1, "外部事项仍要标记完成，只是不起回合");
        assert_ne!(refresh(&db, "derive").await.unwrap().state, SessionState::Running);
    }

    /// M146/R1 的反面：合并之后还没有任何回答的等待会话，仍要唤醒收尾一次。
    #[tokio::test]
    async fn m146_waiting_session_gets_closeout_wake_when_answer_predates_merge() {
        let db = fixture().await;
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',776,'ThroughMerge')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('delivered','derive','assistant','PR 已交付，等待合并监视',100)")
            .execute(&db).await.unwrap();
        ensure_external(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,completed_reason,merged_at) VALUES ('derive',776,'ThroughMerge',1,'PR #776 已合并',5000)")
            .execute(&db).await.unwrap();
        heartbeat_external(&db, "derive").await.unwrap();
        let wakes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE id LIKE 'thin-closeout-%'").fetch_one(&db).await.unwrap();
        assert_eq!(wakes, 1);
    }

    /// M146/R2：定时唤醒写入的用户消息如果没有回合真正开始，不能把会话永久投影成
    /// running。现场 d632e17a：01:12:51 唤醒后 running 30 分钟、零助手回复。
    #[tokio::test]
    async fn m146_wake_message_without_a_turn_is_not_running() {
        let db = fixture().await;
        ensure_wake_table(&db).await;
        sqlx::raw_sql("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('answer','derive','assistant','最终回答',100);
            INSERT INTO wakeup_schedules(id,session_id,prompt,source,after_sec,next_at,status,created_at,last_fired_at) VALUES ('thin-closeout-synthetic','derive','PR #776 已合并，交付外部事项已完成。','agent_decided',60,150,'done',150,150);")
            .execute(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',776,'ThroughMerge')").execute(&db).await.unwrap();
        ensure_external(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,completed_reason,closeout_queued) VALUES ('derive',776,'ThroughMerge',1,'PR #776 已合并',1)")
            .execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('wake','derive','user','定时唤醒 thin-closeout-synthetic：PR #776 已合并\n节奏：一次性 after_sec=60',200)")
            .execute(&db).await.unwrap();
        let state = refresh(&db, "derive").await.unwrap();
        assert_ne!(state.state, SessionState::Running, "没有回合在跑就不能显示 running（{:?}）", state.reason);
    }

    #[tokio::test]
    async fn m285_revoked_or_pr_only_green_wake_never_requests_armed() {
        let db = fixture().await;
        ensure_external(&db).await.unwrap();
        super::super::background_tasks::ensure_wake_schema(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,completed_reason) VALUES ('derive',91,'pr_only','PR #91 检查已全绿')").execute(&db).await.unwrap();
        queue_observed_wake(&db, "derive", 91, "PR #91 检查已全绿", 180_000, false).await.unwrap();
        let prompt: String = sqlx::query_scalar("SELECT prompt FROM wakeup_schedules WHERE session_id='derive' ORDER BY created_at DESC LIMIT 1").fetch_one(&db).await.unwrap();
        assert!(prompt.contains("不得重新打 armed"), "{prompt}");
        assert!(!prompt.contains("满足条件后标记 merge-queue: armed"), "{prompt}");
    }

    #[tokio::test]
    async fn m229_pending_to_blocked_wakes_once_and_new_head_rearms() {
        let db = fixture().await;
        ensure_external(&db).await.unwrap();
        super::super::background_tasks::ensure_wake_schema(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',91,'ThroughMerge')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling) VALUES ('derive',91,'ThroughMerge')").execute(&db).await.unwrap();
        let mut pr = serde_json::json!({"state":"OPEN","headRefOid":"head-a","labels":[{"name":"merge-queue: armed"}],"statusCheckRollup":[{"name":"check-rust","status":"IN_PROGRESS"}]});
        apply_pr_observation(&db, "derive", 91, "ThroughMerge", &pr, None).await.unwrap();
        let reason: Option<String> = sqlx::query_scalar("SELECT completed_reason FROM thin_external_observations WHERE session_id='derive'").fetch_one(&db).await.unwrap();
        assert!(reason.is_none());
        pr["labels"] = serde_json::json!([{"name":"merge-queue: blocked"}]);
        pr["statusCheckRollup"] = serde_json::json!([{"name":"check-rust","status":"COMPLETED","conclusion":"FAILURE","detailsUrl":"https://example.invalid/runs/19"}]);
        for expected in [1_i64, 1] {
            apply_pr_observation(&db, "derive", 91, "ThroughMerge", &pr, None).await.unwrap();
            let reason = failure_reason(&pr, 91).unwrap();
            queue_observed_wake(&db, "derive", 91, &reason, 180_000, true).await.unwrap();
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE id LIKE 'thin-repair-%'").fetch_one(&db).await.unwrap();
            assert_eq!(count, expected);
        }
        let prompt: String = sqlx::query_scalar("SELECT prompt FROM wakeup_schedules WHERE id LIKE 'thin-repair-%'").fetch_one(&db).await.unwrap();
        assert!(prompt.contains("check-rust") && prompt.contains("https://example.invalid/runs/19"));
        assert!(prompt.contains("全绿后移除 merge-queue: blocked") && prompt.contains("merge-queue: armed"));
        assert_ne!(derive_state(&db, "derive").await.unwrap().state, SessionState::Ended);
        // Even a changed queue summary/run URL must not repeat this check/head.
        pr["statusCheckRollup"][0]["detailsUrl"] = serde_json::json!("https://example.invalid/runs/20");
        apply_pr_observation(&db, "derive", 91, "ThroughMerge", &pr, None).await.unwrap();
        let queued: i64 = sqlx::query_scalar("SELECT closeout_queued FROM thin_external_observations WHERE session_id='derive'").fetch_one(&db).await.unwrap();
        assert_eq!(queued, 1);
        pr["headRefOid"] = serde_json::json!("head-b");
        apply_pr_observation(&db, "derive", 91, "ThroughMerge", &pr, None).await.unwrap();
        queue_observed_wake(&db, "derive", 91, &failure_reason(&pr, 91).unwrap(), 360_000, true).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE id LIKE 'thin-repair-%'").fetch_one(&db).await.unwrap();
        assert_eq!(count, 2, "a new head must get a fresh repair turn");
        let keys: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM thin_pr_failure_wakes").fetch_one(&db).await.unwrap();
        assert_eq!(keys, 2);
    }

    #[tokio::test]
    async fn m314_green_transition_queues_one_immediately_due_notification() {
        use super::super::background_tasks::{drain_due_wakeups_at, WakeFuture, WakeSink};
        #[derive(Default)]
        struct Delivered(std::sync::Mutex<Vec<(String, String)>>);
        impl WakeSink for Delivered {
            fn enqueue(&self, session: String, text: String) -> WakeFuture {
                self.0.lock().unwrap().push((session, text));
                Box::pin(async { true })
            }
        }
        let db = fixture().await;
        ensure_external(&db).await.unwrap();
        super::super::background_tasks::ensure_schema(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',314,'ThroughMerge')")
            .execute(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,completed_reason,closeout_queued) VALUES ('derive',314,'ThroughMerge','PR #314 检查失败：check-rust',1)")
            .execute(&db).await.unwrap();
        let at = 1_000_000;
        let reason = "PR #314 检查已全绿";
        for _ in 0..2 {
            apply_observation(&db, "derive", 314, "ThroughMerge", Some(reason), None).await.unwrap();
            queue_observed_wake(&db, "derive", 314, reason, at, true).await.unwrap();
        }
        let rows: Vec<(i64, String)> = sqlx::query_as("SELECT next_at,source FROM wakeup_schedules WHERE session_id='derive'")
            .fetch_all(&db).await.unwrap();
        assert_eq!(rows, vec![(at / 1000, "pr_event".into())]);
        let sink = Delivered::default();
        assert_eq!(drain_due_wakeups_at(&db, &sink, at / 1000).await, 1);
        assert_eq!(drain_due_wakeups_at(&db, &sink, at / 1000).await, 0);
        let delivered = sink.0.lock().unwrap();
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].0, "derive");
        assert!(delivered[0].1.contains(reason));
        assert!(!delivered[0].1.contains("定时唤醒"));
    }

    #[test]
    fn m229_queue_drop_includes_failed_check_and_run() {
        let pr = serde_json::json!({"state":"OPEN","headRefOid":"head-a","labels":[{"name":"merge-queue: blocked"}],"statusCheckRollup":[{"name":"check-rust","status":"COMPLETED","conclusion":"FAILURE","detailsUrl":"https://example.invalid/runs/17"}]});
        let reason = failure_reason(&pr, 91).unwrap();
        assert!(reason.contains("check-rust"), "{reason}");
        assert!(reason.contains("https://example.invalid/runs/17"), "{reason}");
    }

    #[test]
    fn m229_comment_and_cancelled_and_closed_are_repair_events() {
        let comment = serde_json::json!({"state":"OPEN","comments":[{"body":"<!-- merge-queue:blocked --> required check scenario-gate-pr failed"}],"statusCheckRollup":[]});
        let reason = failure_reason(&comment, 91).expect("queue comment must wake");
        assert!(reason.contains("scenario-gate-pr"));
        let cancelled = serde_json::json!({"state":"OPEN","statusCheckRollup":[{"name":"check-rust","conclusion":"CANCELLED","detailsUrl":"https://example.invalid/runs/18"}]});
        assert!(failure_reason(&cancelled, 91).unwrap().contains("https://example.invalid/runs/18"));
        assert!(failure_reason(&serde_json::json!({"state":"CLOSED"}), 91).unwrap().contains("未合并"));
        let mut closed = cancelled.clone();
        closed["state"] = serde_json::json!("CLOSED");
        assert_ne!(failure_event_keys(&closed), failure_event_keys(&cancelled));
        let repaired = serde_json::json!({"state":"OPEN","headRefOid":"head-new","labels":[],"comments":[{"body":"<!-- merge-queue:blocked head=head-old --> check-rust failed"}],"statusCheckRollup":[{"name":"check-rust","status":"COMPLETED","conclusion":"SUCCESS"}]});
        assert!(failure_reason(&repaired, 91).is_none(), "old comments cannot block a green repaired head");
        for empty in [serde_json::json!({}), serde_json::json!({"state":"OPEN","statusCheckRollup":[]})] {
            assert!(completion_reason(&empty, "ThroughMerge", false, 91).is_none());
        }
    }

    /// M146/R4：PR 冲突或被合并队列退回复活会话也要带原因唤醒。
    #[test]
    fn m146_conflicting_and_queue_blocked_prs_wake_with_reason() {
        let conflict = failure_reason(&serde_json::json!({"state":"OPEN","mergeable":"CONFLICTING","statusCheckRollup":[]}), 91).unwrap();
        assert!(conflict.contains("合并冲突") && conflict.contains("#91"));
        assert!(is_external_failure(&conflict));
        let dirty = failure_reason(&serde_json::json!({"state":"OPEN","mergeable":"UNKNOWN","mergeStateStatus":"DIRTY"}), 91).unwrap();
        assert!(dirty.contains("合并冲突"));
        let blocked = failure_reason(&serde_json::json!({"state":"OPEN","mergeable":"MERGEABLE","labels":[{"name":"merge-queue: blocked"}]}), 91).unwrap();
        assert!(blocked.contains("合并队列") && blocked.contains("blocked"));
        assert!(is_external_failure(&blocked));
        assert!(failure_reason(&serde_json::json!({"state":"OPEN","mergeable":"MERGEABLE","labels":[{"name":"merge-queue: armed"}]}), 91).is_none());
    }

    /// M146/R3：同一时刻最多 2 个收尾回合，升级后不再成批占用模型。
    #[tokio::test]
    async fn m146_closeout_turns_are_throttled_to_two() {
        let db = fixture().await;
        ensure_wake_table(&db).await;
        for id in ["derive-b", "derive-c"] {
            sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES (?,'synthetic','/synthetic','model',1,1,'thin')")
                .bind(id).execute(&db).await.unwrap();
        }
        sqlx::raw_sql("INSERT INTO wakeup_schedules(id,session_id,prompt,source,after_sec,next_at,status,created_at) VALUES ('thin-closeout-running-1','derive-b','synthetic','agent_decided',60,99999999999,'pending',1);
            INSERT INTO wakeup_schedules(id,session_id,prompt,source,after_sec,next_at,status,created_at) VALUES ('thin-closeout-running-2','derive-c','synthetic','agent_decided',60,99999999999,'pending',1);")
            .execute(&db).await.unwrap();
        ensure_external(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',776,'ThroughMerge')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,completed_reason,merged_at) VALUES ('derive',776,'ThroughMerge',1,'PR #776 已合并',5000)")
            .execute(&db).await.unwrap();
        heartbeat_external(&db, "derive").await.unwrap();
        let mine: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE session_id='derive'").fetch_one(&db).await.unwrap();
        assert_eq!(mine, 0, "已有 2 个收尾回合在排队时必须让出额度");
        let queued: i64 = sqlx::query_scalar("SELECT closeout_queued FROM thin_external_observations WHERE session_id='derive'").fetch_one(&db).await.unwrap();
        assert_eq!(queued, 0, "被限流的会话要留待下一轮，不得静默标记完成");
    }

    /// M150：PR 已合并、但 ceiling 是 ThroughRelease 且还没发布时，新观测既不是失败
    /// 也不是完成。旧失败原因必须被清除——否则 COALESCE 会永久保留它、同时把
    /// closeout_queued 重置为 0，于是每轮心跳都重排一次 thin-repair 唤醒
    /// （现场：PR #829 合并后仍每 60s 收到同一条失败唤醒）。
    #[tokio::test]
    async fn m150_terminal_pr_clears_stale_failure_instead_of_requeueing_repair() {
        let db = fixture().await;
        ensure_external(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',829,'ThroughRelease')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,completed_reason,closeout_queued) VALUES ('derive',829,'ThroughRelease',1,'PR #829 检查失败：scenario-gate-pr',1)")
            .execute(&db).await.unwrap();
        apply_observation(&db, "derive", 829, "ThroughRelease", None, Some(1_792_622_995_000)).await.unwrap();
        let row: (Option<String>, i64, Option<i64>) = sqlx::query_as(
            "SELECT completed_reason,closeout_queued,merged_at FROM thin_external_observations WHERE session_id='derive'",
        ).fetch_one(&db).await.unwrap();
        assert_eq!(row.0, None, "合并后旧失败原因必须清除");
        assert_eq!(row.1, 1, "清除失败不得把 closeout_queued 归零，否则会再排一次修复唤醒");
        assert_eq!(row.2, Some(1_792_622_995_000), "合并时间仍要落库");
    }

    /// M150 的反向保护：PR 仍开着且出现新失败时，必须照旧重新排队一次修复回合。
    #[tokio::test]
    async fn m150_live_pr_new_failure_still_requeues() {
        let db = fixture().await;
        ensure_external(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',829,'ThroughMerge')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,completed_reason,closeout_queued) VALUES ('derive',829,'ThroughMerge',1,'PR #829 检查失败：unit-tests',1)")
            .execute(&db).await.unwrap();
        apply_observation(&db, "derive", 829, "ThroughMerge", Some("PR #829 检查失败：scenario-gate-pr"), None).await.unwrap();
        let row: (Option<String>, i64) = sqlx::query_as(
            "SELECT completed_reason,closeout_queued FROM thin_external_observations WHERE session_id='derive'",
        ).fetch_one(&db).await.unwrap();
        assert_eq!(row.0.as_deref(), Some("PR #829 检查失败：scenario-gate-pr"));
        assert_eq!(row.1, 0, "新失败必须重新排队一次修复回合");
    }

    /// M146/R4+R5 的唤醒侧：此前的用例只断言 `failure_reason` 的文案，没有断言冲突
    /// 事实真的排出了一次唤醒。冲突必须带原因排一次修复唤醒（thin-repair）。
    #[tokio::test]
    async fn m146_conflicting_pr_queues_one_repair_wake_with_reason() {
        let db = fixture().await;
        ensure_wake_table(&db).await;
        m197_wait("derive", &db, "PR / CI").await;
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',776,'ThroughMerge')").execute(&db).await.unwrap();
        ensure_external(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,completed_reason) VALUES ('derive',776,'ThroughMerge',1,'PR #776 存在合并冲突（mergeable=CONFLICTING），需要解决冲突后重新交付')")
            .execute(&db).await.unwrap();
        heartbeat_external(&db, "derive").await.unwrap();
        let wakes: Vec<(String, String)> = sqlx::query_as(
            "SELECT id,prompt FROM wakeup_schedules WHERE session_id='derive' ORDER BY id",
        ).fetch_all(&db).await.unwrap();
        assert_eq!(wakes.len(), 1, "冲突必须唤醒会话一次：{wakes:?}");
        assert!(wakes[0].0.starts_with("thin-repair-"), "冲突是外部失败，走修复唤醒：{}", wakes[0].0);
        assert!(wakes[0].1.contains("合并冲突"), "唤醒必须带原因：{}", wakes[0].1);
    }

    /// M146/R1+R5 的「一次」：合并后的同一份观测重复心跳，收尾唤醒只排一次。
    #[tokio::test]
    async fn m146_closeout_wake_is_queued_only_once() {
        let db = fixture().await;
        ensure_wake_table(&db).await;
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('derive','synthetic',776,'ThroughMerge')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('delivered','derive','assistant','PR 已交付，等待合并监视',100)")
            .execute(&db).await.unwrap();
        ensure_external(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,completed_reason,merged_at) VALUES ('derive',776,'ThroughMerge',1,'PR #776 已合并',5000)")
            .execute(&db).await.unwrap();
        for round in 1..=3 {
            heartbeat_external(&db, "derive").await.unwrap();
            let wakes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE session_id='derive' AND id LIKE 'thin-closeout-%'")
                .fetch_one(&db).await.unwrap();
            assert_eq!(wakes, 1, "第 {round} 次心跳重复唤醒了收尾回合");
        }
    }

    #[tokio::test]
    async fn stop_reason_is_a_fact_even_when_cache_says_running() {
        let db = fixture().await;
        sqlx::query("INSERT INTO chat_session_cancel_intents(session_id,status,requested_at,updated_at) VALUES ('derive','requested',50,50)")
            .execute(&db).await.unwrap();
        let state = derive_state(&db, "derive").await.unwrap();
        assert_eq!(state.state, SessionState::Ended);
        assert!(state.reason.unwrap().contains("cancelled"));
    }

    /// M158/R1+R2+R3（现场：会话 816bc573 / 9161c74a 开完 PR 后停在
    /// 「外部事项尚无法确认完成，且没有活着的唤醒源。请选择继续监视或结束任务。」）：
    /// 交付回合结束时，系统必须自己登记 PR 监视，派生 waiting_wake，
    /// 并且绝不把内部状态词变成给用户的问题。
    #[tokio::test]
    async fn m158_opened_pr_registers_system_monitor_instead_of_asking_the_user() {
        let db = fixture().await;
        m197_wait("derive", &db, "PR / CI").await;
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('created','derive','assistant','已开 PR：https://github.com/BumStill/CodeFactory/pull/846',100)")
            .execute(&db).await.unwrap();
        sqlx::query("INSERT INTO tool_calls(id,message_id,tool_name,arguments,result,status,created_at) VALUES ('m158-delivery','created','deliver_changes','{}',?,'done',101)")
            .bind(serde_json::json!({"pr_number":846,"branch":"synthetic-delivered","effective_ceiling":"ThroughMerge"}).to_string()).execute(&db).await.unwrap();
        let state = refresh(&db, "derive").await.unwrap();
        assert_eq!(state.state, SessionState::WaitingWake, "开完 PR 不得停在 waiting_user：{state:?}");
        assert!(state.question.is_none(), "不得把内部决策变成给用户的问题：{:?}", state.question);
        assert!(state.waiting_for.as_deref().unwrap_or_default().contains("#846"), "{:?}", state.waiting_for);
        let reference: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM thin_delivery_refs WHERE session_id='derive' AND pr_number=846",
        ).fetch_one(&db).await.unwrap();
        assert_eq!(reference, 1, "PR 监视必须真的登记成交付引用");
        let observed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM thin_external_observations WHERE session_id='derive' AND pr_number=846",
        ).fetch_one(&db).await.unwrap();
        assert_eq!(observed, 1, "登记之后必须有可被心跳观测的行");
        for text in [state.waiting_for, state.question, state.reason, state.wake_source].into_iter().flatten() {
            assert!(!has_internal_wording(&text), "用户可见文案不得含内部词：{text}");
        }
    }

    /// M158/R3：已经落库的「没有活着的唤醒源」这一行会被重新派生掉。
    #[tokio::test]
    async fn m158_legacy_limbo_row_is_rederived_into_a_system_monitor() {
        let db = fixture().await;
        let mut limbo = super::super::thin_state::after_final(
            super::super::thin_state::WaitNeed::External { what: "PR / CI".into(), covered: false }, "");
        limbo.state = SessionState::WaitingUser;
        limbo.question = Some("外部事项尚无法确认完成，且没有活着的唤醒源。请选择继续监视或结束任务。".into());
        super::super::thin_state::save(&db, "derive", &limbo).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('created','derive','assistant','PR #846 已开，等 CI',100)")
            .execute(&db).await.unwrap();
        sqlx::query("INSERT INTO tool_calls(id,message_id,tool_name,arguments,result,status,created_at) VALUES ('m158-delivery','created','deliver_changes','{}',?,'done',101)")
            .bind(serde_json::json!({"pr_number":846,"branch":"synthetic-delivered","effective_ceiling":"ThroughMerge"}).to_string()).execute(&db).await.unwrap();
        let state = refresh(&db, "derive").await.unwrap();
        assert_eq!(state.state, SessionState::WaitingWake, "{state:?}");
        assert!(state.question.is_none(), "内部问题必须消失：{:?}", state.question);
        assert!(state.waiting_for.as_deref().unwrap_or_default().contains("#846"));
    }

    /// M158/R3：真的等用户时，问题写成用户能回答的一句，且不含内部词。
    #[tokio::test]
    async fn m158_user_wait_question_uses_plain_wording() {
        let db = fixture().await;
        super::super::thin_state::save(&db, "derive", &super::super::thin_state::after_final(
            super::super::thin_state::WaitNeed::Unwatched { what: "客户的回复".into() }, ""))
            .await.unwrap();
        let state = refresh(&db, "derive").await.unwrap();
        assert_eq!(state.state, SessionState::WaitingUser, "{state:?}");
        let question = state.question.clone().unwrap_or_default();
        assert!(question.contains("客户的回复"), "{question}");
        assert!(!has_internal_wording(&question), "内部词不得出现在问题里：{question}");
        assert!(state.wake_source.is_none() || !has_internal_wording(&state.wake_source.clone().unwrap_or_default()));
    }
}

/// M186：已合并/已关闭的等待会话必须被结算，绝不能留下「唤醒已取消 + waiting_wake」
/// 这种既不会醒也无人负责的组合。逻辑放在这个已登记的场景文件里（HLT-004），
/// 因为新增独立模块需要同时修改场景登记表——那是信任根，普通 PR 不得自我修改。
pub(crate) mod merged_settlement {
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicI64, Ordering};

    use anyhow::Result;
    use sqlx::SqlitePool;

    use crate::agent::thin_state;
    use crate::util::no_window::NoWindow;

    /// M186/R3：终端状态与「取消该会话全部 pending 唤醒」在同一事务内提交。
    /// 缺陷正是这两件事分开写造成的：cancelled 唤醒旁边留着 waiting_wake，
    /// 既不会醒，也再没有任何路径会来结算它。
    pub(crate) async fn settle_ended_and_cancel(
        db: &SqlitePool,
        session_id: &str,
        reason: &str,
        location: &str,
    ) -> Result<()> {
        write_state_and_cancel(
            db,
            session_id,
            &thin_state::ThinState::ended(reason, location),
        )
        .await
    }

    /// M186/R3：问用户与取消唤醒同样原子，问题落定后不留陈旧唤醒。
    pub(crate) async fn ask_user_and_cancel(
        db: &SqlitePool,
        session_id: &str,
        question: &str,
    ) -> Result<()> {
        let next = thin_state::ThinState {
            state: thin_state::SessionState::WaitingUser,
            waiting_for: None,
            wake_source: None,
            question: Some(question.to_string()),
            ..thin_state::ThinState::running()
        };
        write_state_and_cancel(db, session_id, &next).await
    }

    async fn write_state_and_cancel(
        db: &SqlitePool,
        session_id: &str,
        state: &thin_state::ThinState,
    ) -> Result<()> {
        // M275/R2：收尾未核验的结束会在同一事务里取消 pending 唤醒，所以不能
        // 被「有排队唤醒就不能结束」这一子守卫挡回 running；其余守卫保持原样。
        let closeout_unverified = state
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("收尾未核验"));
        if state.state == thin_state::SessionState::Ended
            && !closeout_unverified
            && state.reason.as_deref().is_some_and(|reason| reason.contains("PR #"))
            && !super::delivery_closeout_may_end(db, session_id).await? {
            thin_state::save(db, session_id, &thin_state::ThinState::running()).await?;
            return Ok(());
        }
        if state.state == thin_state::SessionState::Ended && super::unanswered_user(db, session_id).await? {
            thin_state::save(db, session_id, &thin_state::ThinState::running()).await?;
            return Ok(());
        }
        if state.state == thin_state::SessionState::Ended
            && (super::has_active_work(db, session_id).await?
                || super::live_background_count(db, session_id).await? > 0) {
            tracing::warn!(session_id, "terminal settlement rejected: live work; automatic recovery retains ownership");
            let next = if super::has_active_work(db, session_id).await? {
                thin_state::ThinState::running()
            } else {
                thin_state::after_final(thin_state::WaitNeed::External {
                    what: "后台任务".into(), covered: true,
                }, "本会话记录")
            };
            thin_state::save(db, session_id, &next).await?;
            return Ok(());
        }
        thin_state::ensure(db).await?;
        crate::agent::background_tasks::ensure_wake_schema(db).await?;
        let mut tx = db.begin().await?;
        sqlx::query(
            "INSERT INTO thin_session_state
             (session_id, state, waiting_for, wake_source, question, reason,
              outcome_location, failure_signature, consecutive_failures, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(session_id) DO UPDATE SET
               state=excluded.state, waiting_for=excluded.waiting_for,
               wake_source=excluded.wake_source, question=excluded.question,
               reason=excluded.reason, outcome_location=excluded.outcome_location,
               failure_signature=excluded.failure_signature,
               consecutive_failures=excluded.consecutive_failures,
               updated_at=excluded.updated_at
             WHERE NOT (thin_session_state.state='ended'
                        AND thin_session_state.reason LIKE 'cancelled%')",
        )
        .bind(session_id)
        .bind(state.state.as_str())
        .bind(&state.waiting_for)
        .bind(&state.wake_source)
        .bind(&state.question)
        .bind(&state.reason)
        .bind(&state.outcome_location)
        .bind(&state.failure_signature)
        .bind(state.consecutive_failures)
        .bind(state.updated_at)
        .execute(&mut *tx)
        .await?;
        if state.state == thin_state::SessionState::Ended {
            sqlx::query(
                "UPDATE wakeup_schedules SET status='cancelled'
                 WHERE session_id=? AND status='pending'",
            )
            .bind(session_id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// R4: the periodic sweep may run at most this often; the supervisor polls much
    /// faster, so this is a budget gate rather than the cadence.
    pub const SETTLE_TICK_INTERVAL_MS: i64 = 60_000;

    static LAST_TICK_MS: AtomicI64 = AtomicI64::new(0);

    #[derive(Debug, Default, PartialEq, Eq)]
    pub struct SettleSummary {
        pub settled: usize,
        /// M275/R2：收尾路径不再提问；保留字段只用于旧日志兼容。
        pub asked_user: usize,
        /// M275/R2：确有未保存内容，已以 ended 写明现场、需要保留的会话数。
        pub unverified: usize,
        pub skipped: usize,
    }

    #[derive(Debug, Clone)]
    struct TerminalWorkspace {
        worktree_path: PathBuf,
        repo_root: PathBuf,
        branch_name: String,
    }

    /// R3/R4: budgeted safety tick for the supervisor poll loop.
    pub async fn safety_tick(pool: &SqlitePool) -> Result<SettleSummary> {
        if !tick_due(chrono::Utc::now().timestamp_millis()) {
            return Ok(SettleSummary::default());
        }
        let summary = settle_merged_sessions(pool).await?;
        super::reconcile_running_liveness(pool).await?;
        Ok(summary)
    }

    fn tick_due(now: i64) -> bool {
        let last = LAST_TICK_MS.load(Ordering::SeqCst);
        if last != 0 && now.saturating_sub(last) < SETTLE_TICK_INTERVAL_MS {
            return false;
        }
        LAST_TICK_MS
            .compare_exchange(last, now, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    /// M275/R3：收尾范围的持久边界。首次扫描时写入，此后不前移——多次重启
    /// 不能让「上次运行中刚结束、尚未收尾」的会话掉出范围。边界之前结束的
    /// 历史会话永远不进候选，不会被重新打开。
    ///
    /// 回看 10 分钟覆盖「进程已起来、首次安全 tick 之前自己结束」的会话；
    /// 历史残留（天级）依然被排除。
    const CLOSEOUT_SCOPE_GRACE_MS: i64 = 10 * 60 * 1000;

    pub(crate) async fn closeout_scope_boundary(pool: &SqlitePool) -> Result<i64> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS closeout_scope_boundary (id INTEGER PRIMARY KEY CHECK (id = 1), installed_at INTEGER NOT NULL)",
        )
        .execute(pool)
        .await?;
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query("INSERT OR IGNORE INTO closeout_scope_boundary(id, installed_at) VALUES (1, ?)")
            .bind(now.saturating_sub(CLOSEOUT_SCOPE_GRACE_MS))
            .execute(pool)
            .await?;
        Ok(sqlx::query_scalar(
            "SELECT installed_at FROM closeout_scope_boundary WHERE id = 1",
        )
        .fetch_one(pool)
        .await?)
    }

    /// R1/R2: settle every `waiting_wake` session whose external work concluded.
    /// Deterministic — this never asks a model to finish the task.
    pub async fn settle_merged_sessions(pool: &SqlitePool) -> Result<SettleSummary> {
        thin_state::ensure(pool).await?;
        super::reconcile_orphan_turns(pool).await?;
        let scope_boundary = closeout_scope_boundary(pool).await?;
        let mut sessions: Vec<String> =
            sqlx::query_scalar("SELECT session_id FROM thin_session_state WHERE state IN ('waiting_wake','running')")
                .fetch_all(pool)
                .await?;
        // M273/R2：会话自己写完报告就结束（状态是它自己投影的 ended）时，M264 清理
        // 与 M259 逐项核对同样必须执行一次。用户主动停止的会话不在候选里。
        if has_table(pool, "thin_external_observations").await? {
            let unclosed: Vec<String> = sqlx::query_scalar(
                "SELECT state.session_id FROM thin_session_state state
                  WHERE state.state='ended'
                    AND state.updated_at >= ?
                    AND COALESCE(state.reason,'') NOT LIKE 'cancelled%'
                    AND COALESCE(state.reason,'') NOT LIKE '%系统已自动完成收尾%'
                    AND COALESCE(state.reason,'') NOT LIKE '%收尾已完成%'
                    AND COALESCE(state.reason,'') NOT LIKE '%收尾未核验%'
                    AND EXISTS (SELECT 1 FROM thin_external_observations observation
                                WHERE observation.session_id=state.session_id
                                  AND observation.completed_reason IS NOT NULL
                                  AND (observation.completed_reason LIKE '%已合并%'
                                       OR observation.completed_reason LIKE '%已关闭%'))",
            )
            .bind(scope_boundary)
            .fetch_all(pool)
            .await?;
            for session in unclosed {
                if !sessions.contains(&session) {
                    sessions.push(session);
                }
            }
        }

        let mut summary = SettleSummary::default();
        for session in sessions {
            // A live executor owns its own settlement; never race it.
            if crate::session_executor_alive(&session) != Some(false)
                || super::live_background_count(pool, &session).await? > 0 {
                summary.skipped += 1;
                continue;
            }
            if super::unanswered_user(pool, &session).await? {
                summary.skipped += 1;
                continue;
            }
            let Some(reason) = terminal_reason(pool, &session).await? else {
                summary.skipped += 1;
                continue;
            };
            // M273/R2：已经由会话自己结束的行，要用 M259 的逐项事实改写原因。
            let self_ended = thin_state::load(pool, &session)
                .await?
                .is_some_and(|state| state.state == thin_state::SessionState::Ended);
            // M230/R2/R4: gate before touching workspace rows or the filesystem.
            // Scan durable IDs, including history outside dispatch's 200-row list.
            if super::has_column(pool, "objectives", "session_id").await?
                && (!super::delivery_closeout_may_end(pool, &session).await?
                    || super::stale_delivery_scope(pool, &session).await?) {
                summary.skipped += 1;
                continue;
            }
            let verified = if self_ended {
                match super::settle_closeout_result(pool, &session, &reason).await {
                    Ok(verified) => Some(verified),
                    Err(error) => {
                        tracing::warn!(session, %error, "closeout deferred; system will retry");
                        summary.skipped += 1;
                        continue;
                    }
                }
            } else { None };
            let workspaces = terminal_workspaces(pool, &session).await?;
            static CLOSEOUT_LANE: std::sync::OnceLock<std::sync::Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
            let lane = CLOSEOUT_LANE.get_or_init(|| std::sync::Arc::new(tokio::sync::Semaphore::new(1))).clone();
            let Ok(Ok(permit)) = tokio::time::timeout(std::time::Duration::from_secs(2), lane.acquire_owned()).await else {
                summary.skipped += 1;
                continue;
            };
            let closeout = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                closeout_all(&workspaces)
            });
            // Never detach a mutating closeout and then launch another one for
            // the same workspace. The single lane stays owned by the worker.
            let result = match tokio::time::timeout(std::time::Duration::from_secs(120), closeout).await {
                Ok(result) => result.unwrap_or_else(|error| Err(format!("closeout worker failed: {error}"))),
                Err(_) => Err("timeout: closeout remains owned by its bounded worker".into()),
            };
            match result {
                Ok(note) => {
                    let text = if let Some(verified) = verified {
                        format!("{verified}系统已自动完成收尾：{note}。")
                    } else {
                        format!("{reason}。系统已自动完成收尾：{note}。任务已结束。")
                    };
                    settle_ended_and_cancel(pool, &session, &text, &note).await?;
                    close_workspace_rows(pool, &session).await?;
                    tracing::info!(session, %note, "merged/closed session settled after restart");
                    summary.settled += 1;
                }
                Err(failure) if failure.contains("timeout") || failure.contains("worker failed") => {
                    // A technical probe failure is not a product decision.
                    // Retain state and workspaces; a later safety tick retries.
                    tracing::warn!(session, %failure, "closeout probe deferred; system will retry");
                    summary.skipped += 1;
                }
                Err(failure) => {
                    // M275/R2：收尾不能为了收尾去问用户。确实有内容不在默认分支时，
                    // 写清楚现场，直接以结束状态写明；不再进入 waiting_user。
                    let text = format!(
                        "{reason}；收尾未核验：{failure}。任务已结束，系统未做删除，已保留本地工作区、分支与远端分支。"
                    );
                    settle_ended_and_cancel(pool, &session, &text, &failure).await?;
                    tracing::warn!(session, %failure, "merged session closeout ended with preserved evidence");
                    summary.unverified += 1;
                }
            }
        }
        Ok(summary)
    }

    /// R4 invariant probe: `waiting_wake` rows no wake source can ever cover.
    pub async fn waiting_wake_without_wake_source(pool: &SqlitePool) -> Vec<String> {
        let Ok(sessions) = sqlx::query_scalar::<_, String>(
            "SELECT session_id FROM thin_session_state WHERE state='waiting_wake'",
        )
        .fetch_all(pool)
        .await
        else {
            return Vec::new();
        };
        let mut orphaned = Vec::new();
        for session in sessions {
            if crate::agent::background_tasks::wake_source_cover(pool, &session)
                .await
                .is_covered()
            {
                continue;
            }
            orphaned.push(session);
        }
        orphaned
    }

    async fn terminal_reason(pool: &SqlitePool, session: &str) -> Result<Option<String>> {
        if !has_table(pool, "thin_external_observations").await? {
            return Ok(None);
        }
        if has_table(pool, "thin_delivery_refs").await? {
            let mismatched: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM thin_delivery_refs ref WHERE ref.session_id=?
                 AND NOT EXISTS (SELECT 1 FROM thin_external_observations observation
                     WHERE observation.session_id=ref.session_id
                       AND observation.pr_number=ref.pr_number
                       AND observation.ceiling=ref.ceiling)",
            ).bind(session).fetch_one(pool).await?;
            if mismatched > 0 {
                tracing::warn!(session, "stale terminal PR observation cannot settle current delivery");
                return Ok(None);
            }
        }
        let reason: Option<String> = sqlx::query_scalar(
            "SELECT completed_reason FROM thin_external_observations
             WHERE session_id=? AND completed_reason IS NOT NULL
               AND (completed_reason LIKE '%已合并%' OR completed_reason LIKE '%已关闭%')
             ORDER BY rowid DESC LIMIT 1",
        )
        .bind(session)
        .fetch_optional(pool)
        .await?;
        Ok(reason)
    }

    async fn terminal_workspaces(pool: &SqlitePool, session: &str) -> Result<Vec<TerminalWorkspace>> {
        if !has_table(pool, "execution_workspaces").await? {
            return Ok(Vec::new());
        }
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT worktree_path, repo_root, branch_name FROM execution_workspaces
             WHERE session_id=? AND state<>'closed'",
        )
        .bind(session)
        .fetch_all(pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(
                |(worktree_path, repo_root, branch_name)| TerminalWorkspace {
                    worktree_path: PathBuf::from(worktree_path),
                    repo_root: PathBuf::from(repo_root),
                    branch_name,
                },
            )
            .collect())
    }

    async fn close_workspace_rows(pool: &SqlitePool, session: &str) -> Result<()> {
        if !has_table(pool, "execution_workspaces").await? {
            return Ok(());
        }
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query(
            "UPDATE execution_workspaces
             SET state='closed', failure_code=NULL, failure_detail=NULL,
                 lease_owner=NULL, lease_expires_at=NULL, closed_at=?, updated_at=?
             WHERE session_id=? AND state<>'closed'",
        )
        .bind(now)
        .bind(now)
        .bind(session)
        .execute(pool)
        .await?;
        Ok(())
    }

    async fn has_table(pool: &SqlitePool, name: &str) -> Result<bool> {
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?")
                .bind(name)
                .fetch_one(pool)
                .await?;
        Ok(count > 0)
    }

    /// M275/R1：默认分支引用。真实安装先看 `origin/HEAD`，再用常见远端/本地
    /// 名称；都取不到时上层退回「提交号可达」判定。
    fn default_branch_ref(repo: &Path) -> Option<String> {
        ["origin/HEAD", "origin/main", "origin/master", "main", "master"]
            .into_iter()
            .find(|name| super::closeout_git(repo, &["rev-parse", "--verify", "--quiet", name]).is_ok())
            .map(str::to_string)
    }

    /// M275/R1：给一段补丁算稳定的 patch-id。空补丁或 git 失败返回 None。
    fn closeout_patch_id(cwd: &Path, patch: &str) -> Option<String> {
        use std::io::Write;
        if patch.trim().is_empty() {
            return None;
        }
        let mut child = Command::new("git")
            .no_window()
            .current_dir(cwd)
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["patch-id", "--stable"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        child.stdin.take()?.write_all(patch.as_bytes()).ok()?;
        let output = child.wait_with_output().ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        text.split_whitespace().next().map(str::to_string)
    }

    /// M275/R1：压缩合并保留内容、丢弃提交号。先比整树（树相同即已保存）；
    /// 树不同再比补丁内容：分支自合并基点的聚合补丁，与默认分支自同一基点起
    /// 的某个非合并提交（GitHub 的 squash 提交）补丁相同，即说明分支内容已经
    /// 在默认分支里。只比提交号会把压缩合并误报成「未推送」。
    fn closeout_content_saved(
        workspace: &TerminalWorkspace,
        default_ref: &str,
    ) -> Result<bool, String> {
        if super::closeout_git(
            &workspace.worktree_path,
            &["diff", "--quiet", default_ref, "HEAD"],
        )
        .is_ok()
        {
            return Ok(true);
        }
        let base = super::closeout_git(
            &workspace.worktree_path,
            &["merge-base", default_ref, "HEAD"],
        )?;
        let branch_patch = super::closeout_git(
            &workspace.worktree_path,
            &["diff", &base, "HEAD"],
        )?;
        let Some(branch_id) = closeout_patch_id(&workspace.worktree_path, &branch_patch) else {
            return Ok(false);
        };
        let range = format!("{base}..{default_ref}");
        let commits = super::closeout_git(
            &workspace.worktree_path,
            &["rev-list", "--no-merges", "--max-count=200", &range],
        )?;
        for commit in commits.lines().map(str::trim).filter(|line| !line.is_empty()) {
            let patch = super::closeout_git(
                &workspace.worktree_path,
                &["show", "--format=", "--patch", commit],
            )?;
            if closeout_patch_id(&workspace.worktree_path, &patch).as_deref()
                == Some(branch_id.as_str())
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// M275/R2：确实没有进默认分支时，写清楚是哪些提交、在哪个分支。
    fn unsaved_commit_listing(
        workspace: &TerminalWorkspace,
        default_ref: Option<&str>,
    ) -> String {
        let excluded = format!("--exclude={}", workspace.branch_name);
        let listing = match default_ref {
            Some(default_ref) => super::closeout_git(
                &workspace.worktree_path,
                &["log", "--oneline", "--max-count=5", "HEAD", "--not", default_ref],
            ),
            None => super::closeout_git(
                &workspace.worktree_path,
                &[
                    "log",
                    "--oneline",
                    "--max-count=5",
                    "HEAD",
                    "--not",
                    "--remotes",
                    "--branches",
                    &excluded,
                ],
            ),
        };
        match listing {
            Ok(text) if !text.trim().is_empty() => text.replace('\n', "、"),
            Ok(_) => "（提交列表为空）".to_string(),
            Err(error) => format!("（提交列表不可用：{error}）"),
        }
    }

    /// R1: no workspace left → nothing to close out. R2: workspace still there →
    /// deterministic §8 closeout, or a plain reason for the user.
    fn closeout_all(workspaces: &[TerminalWorkspace]) -> Result<String, String> {
        if workspaces.is_empty() {
            return Ok("本地工作区已不存在".to_string());
        }
        let mut notes = Vec::new();
        for workspace in workspaces {
            notes.push(closeout_workspace(workspace)?);
        }
        Ok(notes.join("；"))
    }

    fn closeout_workspace(workspace: &TerminalWorkspace) -> Result<String, String> {
        // Destructive local Git surgery: refuse anything outside the reserved
        // namespace or pointing at the repository itself.
        if !workspace.branch_name.starts_with("codefactory/objective-") {
            return Err(format!(
                "分支 {} 不在 CodeFactory 保留命名空间内，系统不会删除",
                workspace.branch_name
            ));
        }
        let canonical_repo = workspace
            .repo_root
            .canonicalize()
            .map_err(|error| format!("仓库根目录不可用：{error}"))?;
        if let Ok(canonical_worktree) = workspace.worktree_path.canonicalize() {
            if canonical_worktree == canonical_repo {
                return Err("工作区路径指向仓库根目录，系统不会删除".to_string());
            }
        }

        let mut notes = Vec::new();
        if workspace.worktree_path.exists() {
            let dirty = git(&workspace.worktree_path, &["status", "--porcelain"]).map_err(|error| {
                format!(
                    "无法确认工作区 {} 是否干净：{error}",
                    workspace.worktree_path.display()
                )
            })?;
            if !dirty.is_empty() {
                let count = dirty.lines().count();
                return Err(format!(
                    "本地工作区 {} 里还有 {count} 项未提交改动",
                    workspace.worktree_path.display()
                ));
            }
            // M187/R3: clean does not imply published. M275/R1: a squash merge
            // keeps the branch content but not its commit ids, so compare content
            // (tree, then patch) instead of commit ids alone.
            let default_ref = default_branch_ref(&workspace.repo_root);
            let content_saved = match default_ref.as_deref() {
                Some(default_ref) => closeout_content_saved(workspace, default_ref)?,
                None => false,
            };
            let preserved_by_other_ref = super::closeout_git(
                &workspace.worktree_path,
                &[
                    "rev-list",
                    "--count",
                    "HEAD",
                    "--not",
                    "--remotes",
                    &format!("--exclude={}", workspace.branch_name),
                    "--branches",
                ],
            )
            .map(|count| count.trim() == "0")
            .unwrap_or(false);
            if !content_saved && !preserved_by_other_ref {
                let listing = unsaved_commit_listing(workspace, default_ref.as_deref());
                let target = default_ref.as_deref().unwrap_or("默认分支");
                return Err(format!(
                    "分支 {} 还有未进入 {} 的提交：{listing}；系统未做删除，已保留工作区、本地分支与远端分支",
                    workspace.branch_name, target
                ));
            }
            let path = workspace.worktree_path.to_string_lossy().to_string();
            git(
                &workspace.repo_root,
                &["worktree", "remove", "--force", &path],
            )
            .or_else(|_| git(&workspace.repo_root, &["worktree", "remove", &path]))
            .map_err(|error| {
                format!(
                    "删除本地工作区 {} 失败：{error}",
                    workspace.worktree_path.display()
                )
            })?;
            notes.push("已删除本地工作区".to_string());
        } else {
            notes.push("本地工作区已不存在".to_string());
        }
        let _ = git(&workspace.repo_root, &["worktree", "prune"]);

        match git(
            &workspace.repo_root,
            &["branch", "-D", &workspace.branch_name],
        ) {
            Ok(_) => notes.push("已删除本地分支".to_string()),
            Err(error) if error.contains("not found") => notes.push("本地分支已不存在".to_string()),
            Err(error) => {
                return Err(format!(
                    "删除本地分支 {} 失败：{error}",
                    workspace.branch_name
                ))
            }
        }

        match remote_branch_state(&workspace.repo_root, &workspace.branch_name) {
            Some(true) => {
                git(
                    &workspace.repo_root,
                    &["push", "origin", "--delete", &workspace.branch_name],
                )
                .map_err(|error| {
                    format!(
                        "删除已合并的远端分支 {} 失败：{error}",
                        workspace.branch_name
                    )
                })?;
                notes.push("已删除已合并远端分支".to_string());
            }
            Some(false) => notes.push("远端分支已不存在".to_string()),
            // Offline or no `origin`: a network read must never decide a session's
            // fate. The merge is already recorded and the local closeout is done.
            None => notes.push("远端分支状态未知，未做远端删除".to_string()),
        }
        Ok(notes.join("，"))
    }

    fn remote_branch_state(repo: &Path, branch: &str) -> Option<bool> {
        let mut command = Command::new("git").no_window();
        command.current_dir(repo)
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["ls-remote", "--heads", "origin", branch]);
        crate::agent::delivery::bounded_delivery_output(&mut command).ok()
            .map(|output| !output.is_empty())
    }

    fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
        let mut command = Command::new("git").no_window();
        command.current_dir(cwd)
            .env("GIT_TERMINAL_PROMPT", "0").args(args);
        crate::agent::delivery::bounded_delivery_output(&mut command)
    }


    #[cfg(test)]
    mod tests {
        use super::*;
        use std::time::{SystemTime, UNIX_EPOCH};

        fn scratch_dir(tag: &str) -> PathBuf {
            let dir = std::env::temp_dir().join(format!(
                "cf-m186-{tag}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        fn git_ok(cwd: &Path, args: &[&str]) -> String {
            git(cwd, args).expect("git")
        }

        /// A real repository with one worktree per synthetic session. The child
        /// process builds it so the parent only sees durable state written by a
        /// previous process — exactly the restart the defect needs.
        fn build_fixture(dir: &Path) -> (PathBuf, String, PathBuf, String) {
            let repo = dir.join("repo");
            std::fs::create_dir_all(&repo).unwrap();
            git_ok(&repo, &["init", "-q"]);
            git_ok(&repo, &["config", "user.name", "Synthetic"]);
            git_ok(
                &repo,
                &["config", "user.email", "synthetic@example.invalid"],
            );
            std::fs::write(repo.join("tracked.txt"), "base").unwrap();
            git_ok(&repo, &["add", "."]);
            git_ok(&repo, &["commit", "-qm", "synthetic base"]);

            let missing = dir.join("ws-missing");
            git_ok(
                &repo,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "codefactory/objective-m186a",
                    &missing.to_string_lossy(),
                    "HEAD",
                ],
            );
            git_ok(
                &repo,
                &["worktree", "remove", "--force", &missing.to_string_lossy()],
            );
            let _ = std::fs::remove_dir_all(&missing);
            assert!(!missing.exists());

            let alive = dir.join("ws-alive");
            git_ok(
                &repo,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "codefactory/objective-m186b",
                    &alive.to_string_lossy(),
                    "HEAD",
                ],
            );
            (
                repo,
                "codefactory/objective-m186a".into(),
                alive,
                "codefactory/objective-m186b".into(),
            )
        }

        async fn open_db(dir: &Path) -> SqlitePool {
            let options = sqlx::sqlite::SqliteConnectOptions::new()
                .filename(dir.join("app.db"))
                .create_if_missing(true);
            SqlitePool::connect_with(options).await.unwrap()
        }

        async fn seed_state(dir: &Path) -> SqlitePool {
            let pool = open_db(dir).await;
            sqlx::query("CREATE TABLE IF NOT EXISTS objectives (id TEXT PRIMARY KEY, status TEXT)")
                .execute(&pool)
                .await
                .unwrap();
            thin_state::ensure(&pool).await.unwrap();
            crate::agent::background_tasks::ensure_wake_schema(&pool)
                .await
                .unwrap();
            crate::agent::execution_workspace::ensure_schema(&pool)
                .await
                .unwrap();
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS thin_external_observations (
                    session_id TEXT NOT NULL,
                    completed_reason TEXT,
                    observed_at INTEGER)",
            )
            .execute(&pool)
            .await
            .unwrap();
            pool
        }

        /// Child-process re-entry: writes the durable restart fixture and exits.
        #[test]
        fn fixture_writer() {
            let Ok(dir) = std::env::var("M186_FIXTURE_DIR") else {
                return;
            };
            let dir = PathBuf::from(dir);
            let marker = dir.join("app.db");
            let (repo, branch_a, alive, branch_b) = build_fixture(&dir);
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let pool = seed_state(&dir).await;
                for (session, objective, path, branch) in [
                    ("sess-a", "obj-a", dir.join("ws-missing"), branch_a.as_str()),
                    ("sess-b", "obj-b", alive.clone(), branch_b.as_str()),
                ] {
                    let mut state = thin_state::ThinState::running();
                    state.state = crate::agent::thin_state::SessionState::WaitingWake;
                    state.waiting_for = Some("PR #186 合并".into());
                    state.wake_source = Some("已登记的唤醒源：PR #186 合并".into());
                    // Legacy restart signature includes a cancelled wake, not a new wait.
                    sqlx::query("INSERT INTO thin_session_state(session_id,state,waiting_for,wake_source,updated_at) VALUES (?,'waiting_wake','PR #186 合并','legacy cancelled wake',0)")
                        .bind(session).execute(&pool).await.unwrap();
                    sqlx::query(
                        "INSERT INTO thin_external_observations(session_id, completed_reason, observed_at)
                         VALUES (?, 'PR #186 已合并', 1)",
                    )
                    .bind(session)
                    .execute(&pool)
                    .await
                    .unwrap();
                    // The defect signature: the wake was cancelled, `fire_count=0`.
                    sqlx::query(
                        "INSERT INTO wakeup_schedules(id, session_id, prompt, source, next_at, status, created_at)
                         VALUES (?, ?, 'repair', 'agent_decided', 1, 'cancelled', 1)",
                    )
                    .bind(format!("thin-source-repair-{session}"))
                    .bind(session)
                    .execute(&pool)
                    .await
                    .unwrap();
                    sqlx::query("INSERT INTO objectives(id, status) VALUES (?, 'completed')")
                        .bind(objective)
                        .execute(&pool)
                        .await
                        .unwrap();
                    sqlx::query(
                        "INSERT INTO execution_workspaces
                         (id, objective_id, session_id, repo_identity, repo_root, git_common_dir,
                          worktree_path, branch_name, base_ref, base_sha, state, created_at, updated_at)
                         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'HEAD', 'deadbeef', 'active', 1, 1)",
                    )
                    .bind(format!("ws-{session}"))
                    .bind(objective)
                    .bind(session)
                    .bind(repo.to_string_lossy().to_string())
                    .bind(repo.to_string_lossy().to_string())
                    .bind(repo.join(".git").to_string_lossy().to_string())
                    .bind(path.to_string_lossy().to_string())
                    .bind(branch)
                    .execute(&pool)
                    .await
                    .unwrap();
                }
                pool.close().await;
            });
            assert!(marker.exists());
        }

        /// R4: two states built by another process, then a fresh start settles both
        /// within the first tick (no waiting for a 30-minute heartbeat).
        #[tokio::test]
        async fn r1_r2_merged_sessions_settle_on_restart() {
            let dir = scratch_dir("restart");
            let child = Command::new(std::env::current_exe().unwrap())
                .env("M186_FIXTURE_DIR", &dir)
                .args(["--test-threads", "1", "fixture_writer"])
                .output()
                .unwrap();
            assert!(
                child.status.success(),
                "fixture child failed: {}",
                String::from_utf8_lossy(&child.stderr)
            );
            assert!(dir.join("app.db").exists(), "child wrote no fixture db");

            // Parent process: only durable state from the previous process exists.
            let pool = open_db(&dir).await;
            let summary = settle_merged_sessions(&pool).await.unwrap();
            assert_eq!(summary.settled, 2, "{summary:?}");
            assert_eq!(summary.asked_user, 0, "{summary:?}");

            // R1: workspace already gone → ended, no model round.
            let a = thin_state::load(&pool, "sess-a").await.unwrap().unwrap();
            assert_eq!(a.state, crate::agent::thin_state::SessionState::Ended);
            assert!(a.reason.unwrap().contains("已合并"));

            // R2: workspace still there → system closeout, then ended.
            assert!(!dir.join("ws-alive").exists(), "worktree not removed");
            assert!(
                git(
                    &dir.join("repo"),
                    &["rev-parse", "--verify", "codefactory/objective-m186b"]
                )
                .is_err(),
                "local branch not deleted"
            );
            let b = thin_state::load(&pool, "sess-b").await.unwrap().unwrap();
            assert_eq!(b.state, crate::agent::thin_state::SessionState::Ended);
            assert!(b.reason.unwrap().contains("已删除本地工作区"));

            // R3: no orphaned wait, no leftover pending wakeup, rows closed.
            assert!(waiting_wake_without_wake_source(&pool).await.is_empty());
            let pending: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE status='pending'")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(pending, 0);
            let open: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM execution_workspaces WHERE state<>'closed'")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(open, 0);
        }

        #[test]
        fn m187_unpushed_commit_prevents_workspace_deletion() {
            let dir = scratch_dir("m187-unpushed");
            let (repo, _, alive, branch) = build_fixture(&dir);
            std::fs::write(alive.join("local-only.txt"), "synthetic unpublished work").unwrap();
            git_ok(&alive, &["add", "local-only.txt"]);
            git_ok(&alive, &["commit", "-qm", "synthetic local-only commit"]);
            let result = closeout_workspace(&TerminalWorkspace {
                worktree_path: alive.clone(), repo_root: repo, branch_name: branch,
            });
            assert!(result.is_err(), "M187: unpublished commit must block closeout: {result:?}");
            assert!(alive.exists(), "M187: unpublished worktree was removed");
        }

        /// M275/R2：脏工作区不再提问，也不进 waiting_user；以 ended 写明未提交
        /// 项，保留现场并取消唤醒（旧行为「需要你决定」正是 M275 的误报中间态）。
        #[tokio::test]
        async fn r2_dirty_workspace_ends_with_a_clear_reason() {
            let dir = scratch_dir("dirty");
            let (repo, _branch_a, alive, branch_b) = build_fixture(&dir);
            std::fs::write(alive.join("scratch.txt"), "uncommitted").unwrap();
            let pool = seed_state(&dir).await;
            sqlx::query("INSERT INTO thin_session_state(session_id,state,waiting_for,updated_at) VALUES ('sess-b','waiting_wake','PR #186 合并',0)")
                .execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO thin_external_observations(session_id, completed_reason, observed_at) VALUES ('sess-b','PR #186 已合并',1)")
                .execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO wakeup_schedules(id, session_id, prompt, source, next_at, status, created_at) VALUES ('w-sess-b','sess-b','p','agent_decided',1,'pending',1)")
                .execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO objectives(id, status) VALUES ('obj-b','completed')")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO execution_workspaces
                 (id, objective_id, session_id, repo_identity, repo_root, git_common_dir,
                  worktree_path, branch_name, base_ref, base_sha, state, created_at, updated_at)
                 VALUES ('ws-b','obj-b','sess-b',?,?,?,?,?,'HEAD','deadbeef','active',1,1)",
            )
            .bind(repo.to_string_lossy().to_string())
            .bind(repo.to_string_lossy().to_string())
            .bind(repo.join(".git").to_string_lossy().to_string())
            .bind(alive.to_string_lossy().to_string())
            .bind(&branch_b)
            .execute(&pool)
            .await
            .unwrap();

            let summary = settle_merged_sessions(&pool).await.unwrap();
            assert_eq!(summary.asked_user, 0, "收尾不得提问：{summary:?}");
            assert_eq!(summary.unverified, 1, "脏工作区要记一笔未核验：{summary:?}");
            assert!(alive.exists(), "dirty worktree must be preserved");
            let state = thin_state::load(&pool, "sess-b").await.unwrap().unwrap();
            assert_eq!(state.state, crate::agent::thin_state::SessionState::Ended);
            assert!(state.question.is_none(), "不得写入问题");
            assert!(state.reason.unwrap().contains("未提交"));
            // 结束后不得留下会起模型回合的唤醒。
            let pending: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE status='pending'")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(pending, 0);
            assert!(waiting_wake_without_wake_source(&pool).await.is_empty());
        }

        /// R3: state write and wake cancellation are one transaction.
        #[tokio::test]
        async fn r3_settlement_cancels_wakes_atomically() {
            let dir = scratch_dir("atomic");
            let pool = seed_state(&dir).await;
            sqlx::query("INSERT INTO wakeup_schedules(id, session_id, prompt, source, next_at, status, created_at) VALUES ('w-c','sess-c','p','pr_event',1,'pending',1)")
                .execute(&pool).await.unwrap();
            thin_state::save(
                &pool,
                "sess-c",
                &thin_state::ThinState {
                    state: crate::agent::thin_state::SessionState::WaitingWake,
                    waiting_for: Some("PR #1".into()),
                    ..thin_state::ThinState::running()
                },
            )
            .await
            .unwrap();
            assert_eq!(
                waiting_wake_without_wake_source(&pool).await,
                Vec::<String>::new()
            );

            settle_ended_and_cancel(&pool, "sess-c", "PR 已合并，任务结束", "note")
                .await
                .unwrap();
            let state = thin_state::load(&pool, "sess-c").await.unwrap().unwrap();
            assert_eq!(state.state, crate::agent::thin_state::SessionState::Ended);
            let pending: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM wakeup_schedules WHERE session_id='sess-c' AND status='pending'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(pending, 0, "settlement must cancel its wake source");
            assert!(waiting_wake_without_wake_source(&pool).await.is_empty());
        }

        /// The probe really detects an orphaned wait (otherwise R4 proves nothing).
        #[tokio::test]
        async fn invariant_probe_reports_waiting_wake_without_source() {
            let dir = scratch_dir("probe");
            let pool = seed_state(&dir).await;
            // The probe must inspect legacy corruption, not create a newly admitted wait.
            thin_state::ensure(&pool).await.unwrap();
            sqlx::query("INSERT INTO thin_session_state(session_id,state,waiting_for,updated_at) VALUES ('sess-d','waiting_wake','PR #1',0) ON CONFLICT(session_id) DO UPDATE SET state='waiting_wake',waiting_for='PR #1'")
                .execute(&pool).await.unwrap();
            assert_eq!(
                waiting_wake_without_wake_source(&pool).await,
                vec!["sess-d".to_string()]
            );
        }

        /// M273：真实裸远端。交付分支已推送（已合并 PR 的现场），会话自己有
        /// 一个托管 worktree，分支在本仓库保留命名空间内。
        fn self_ended_fixture(dir: &Path) -> (PathBuf, PathBuf, String) {
            let remote = dir.join("origin.git");
            std::fs::create_dir_all(&remote).unwrap();
            git_ok(&remote, &["init", "--bare", "-q", "-b", "main"]);
            let repo = dir.join("repo");
            std::fs::create_dir_all(&repo).unwrap();
            git_ok(&repo, &["init", "-q", "-b", "main"]);
            git_ok(&repo, &["config", "user.name", "Synthetic"]);
            git_ok(
                &repo,
                &["config", "user.email", "synthetic@example.invalid"],
            );
            std::fs::write(repo.join("tracked.txt"), "base").unwrap();
            git_ok(&repo, &["add", "."]);
            git_ok(&repo, &["commit", "-qm", "synthetic base"]);
            git_ok(
                &repo,
                &["remote", "add", "origin", &remote.to_string_lossy()],
            );
            git_ok(&repo, &["push", "-q", "origin", "main"]);
            let branch = "codefactory/objective-m273".to_string();
            let worktree = dir.join("ws-m273");
            git_ok(
                &repo,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    &branch,
                    &worktree.to_string_lossy(),
                    "HEAD",
                ],
            );
            git_ok(&worktree, &["push", "-q", "-u", "origin", &branch]);
            (repo, worktree, branch)
        }

        /// M273：真实 DB + 真实合并事实，会话状态由它自己写成 ended。
        async fn seed_self_ended_session(
            dir: &Path,
            repo: &Path,
            worktree: &Path,
            branch: &str,
            reason: &str,
        ) -> SqlitePool {
            let pool = seed_state(dir).await;
            // seed_state 建的是历史库结构；M259/M264 需要真实观测列。
            for column in [
                "pr_number INTEGER NOT NULL DEFAULT 0",
                "ceiling TEXT NOT NULL DEFAULT 'ThroughMerge'",
                "closeout_queued INTEGER NOT NULL DEFAULT 1",
                "merged_at INTEGER",
            ] {
                sqlx::query(&format!(
                    "ALTER TABLE thin_external_observations ADD COLUMN {column}"
                ))
                .execute(&pool)
                .await
                .unwrap();
            }
            sqlx::query("INSERT INTO objectives(id,status) VALUES ('obj-m273','completed')")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO execution_workspaces
                 (id, objective_id, session_id, repo_identity, repo_root, git_common_dir,
                  worktree_path, branch_name, base_ref, base_sha, state, created_at, updated_at)
                 VALUES ('ws-m273','obj-m273','sess-m273',?,?,?,?,?,'HEAD','deadbeef','active',1,1)",
            )
            .bind(repo.to_string_lossy().to_string())
            .bind(repo.to_string_lossy().to_string())
            .bind(repo.join(".git").to_string_lossy().to_string())
            .bind(worktree.to_string_lossy().to_string())
            .bind(branch)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO thin_external_observations
                 (session_id,completed_reason,observed_at,pr_number,ceiling,closeout_queued,merged_at)
                 VALUES ('sess-m273','PR #1052 已合并',1,1052,'ThroughMerge',1,1)",
            )
            .execute(&pool)
            .await
            .unwrap();
            thin_state::save(
                &pool,
                "sess-m273",
                &thin_state::ThinState::ended(reason, "本会话记录"),
            )
            .await
            .unwrap();
            pool
        }

        /// M273/R2+R3：会话自己写完最终报告就 ended，也不能跳过 M264 清理与
        /// M259 逐项核对；再跑一轮不重复清理。
        #[tokio::test]
        async fn m273_self_ended_session_still_gets_system_closeout() {
            let dir = scratch_dir("m273-self-end");
            let (repo, worktree, branch) = self_ended_fixture(&dir);
            let pool = seed_self_ended_session(
                &dir,
                &repo,
                &worktree,
                &branch,
                "PR #1052 已合并",
            )
            .await;
            let before = thin_state::load(&pool, "sess-m273").await.unwrap().unwrap();
            assert_eq!(before.state, crate::agent::thin_state::SessionState::Ended);
            assert_eq!(before.reason.as_deref(), Some("PR #1052 已合并"));
            assert!(
                !git(&repo, &["ls-remote", "--heads", "origin", &branch])
                    .unwrap()
                    .is_empty(),
                "fixture must leave the merged branch on the remote"
            );

            let summary = settle_merged_sessions(&pool).await.unwrap();
            assert_eq!(summary.settled, 1, "{summary:?}");

            assert!(
                git(&repo, &["ls-remote", "--heads", "origin", &branch])
                    .unwrap()
                    .is_empty(),
                "自结束会话的远端分支也必须由系统删除"
            );
            assert!(!worktree.exists(), "本地工作区应由系统删除");
            assert!(
                git(&repo, &["rev-parse", "--verify", &branch]).is_err(),
                "本地分支应由系统删除"
            );

            let after = thin_state::load(&pool, "sess-m273").await.unwrap().unwrap();
            assert_eq!(after.state, crate::agent::thin_state::SessionState::Ended);
            let reason = after.reason.unwrap_or_default();
            assert!(reason.contains("系统已自动完成收尾"), "{reason}");
            assert!(reason.contains("已删除已合并远端分支"), "{reason}");
            assert!(
                reason.matches('；').count() >= 2,
                "结束原因必须逐项写明核对与清理结果：{reason}"
            );

            let again = settle_merged_sessions(&pool).await.unwrap();
            assert_eq!(again.settled, 0, "已收尾的会话不重复清理：{again:?}");
        }

        /// M273/R2 例外：用户主动停止的会话不清理、不改原因。
        #[tokio::test]
        async fn m273_user_stopped_session_is_not_cleaned_up() {
            let dir = scratch_dir("m273-stop");
            let (repo, worktree, branch) = self_ended_fixture(&dir);
            let pool = seed_self_ended_session(
                &dir,
                &repo,
                &worktree,
                &branch,
                "cancelled：用户已停止会话",
            )
            .await;
            let summary = settle_merged_sessions(&pool).await.unwrap();
            assert_eq!(summary.settled, 0, "{summary:?}");
            assert!(worktree.exists(), "停止的会话工作区不得删除");
            assert!(
                !git(&repo, &["ls-remote", "--heads", "origin", &branch])
                    .unwrap()
                    .is_empty(),
                "停止的会话远端分支不得删除"
            );
            let state = thin_state::load(&pool, "sess-m273").await.unwrap().unwrap();
            assert_eq!(state.state, crate::agent::thin_state::SessionState::Ended);
            assert_eq!(
                state.reason.as_deref(),
                Some("cancelled：用户已停止会话"),
                "停止原因不得被收尾改写"
            );
        }

        async fn seed_merged_workspace(
            pool: &SqlitePool,
            session: &str,
            objective: &str,
            repo: &Path,
            worktree: &Path,
            branch: &str,
        ) {
            sqlx::query("INSERT INTO objectives(id,status) VALUES (?, 'completed')")
                .bind(objective)
                .execute(pool)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO execution_workspaces
                 (id, objective_id, session_id, repo_identity, repo_root, git_common_dir,
                  worktree_path, branch_name, base_ref, base_sha, state, created_at, updated_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'HEAD', 'deadbeef', 'active', 1, 1)",
            )
            .bind(format!("ws-{session}"))
            .bind(objective)
            .bind(session)
            .bind(repo.to_string_lossy().to_string())
            .bind(repo.to_string_lossy().to_string())
            .bind(repo.join(".git").to_string_lossy().to_string())
            .bind(worktree.to_string_lossy().to_string())
            .bind(branch)
            .execute(pool)
            .await
            .unwrap();
        }

        /// M275/R1：压缩合并保留内容、丢弃提交号。远端分支已被删除、默认分支
        /// 又前移之后，本地原始提交仍必须判定为「已保存」。
        #[test]
        fn m275_squash_merged_branch_content_counts_as_saved() {
            let dir = scratch_dir("m275-squash");
            let remote = dir.join("origin.git");
            std::fs::create_dir_all(&remote).unwrap();
            git_ok(&remote, &["init", "--bare", "-q", "-b", "main"]);
            let repo = dir.join("repo");
            std::fs::create_dir_all(&repo).unwrap();
            git_ok(&repo, &["init", "-q", "-b", "main"]);
            git_ok(&repo, &["config", "user.name", "Synthetic"]);
            git_ok(
                &repo,
                &["config", "user.email", "synthetic@example.invalid"],
            );
            std::fs::write(repo.join("tracked.txt"), "base\n").unwrap();
            git_ok(&repo, &["add", "."]);
            git_ok(&repo, &["commit", "-qm", "synthetic base"]);
            git_ok(
                &repo,
                &["remote", "add", "origin", &remote.to_string_lossy()],
            );
            git_ok(&repo, &["push", "-q", "origin", "main"]);

            let branch = "codefactory/objective-m275".to_string();
            let worktree = dir.join("ws-m275");
            git_ok(
                &repo,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    &branch,
                    &worktree.to_string_lossy(),
                    "HEAD",
                ],
            );
            std::fs::write(worktree.join("feature.txt"), "feature one\n").unwrap();
            git_ok(&worktree, &["add", "feature.txt"]);
            git_ok(&worktree, &["commit", "-qm", "synthetic feature one"]);
            std::fs::write(worktree.join("feature.txt"), "feature one\nfeature two\n").unwrap();
            git_ok(&worktree, &["commit", "-qam", "synthetic feature two"]);
            git_ok(&worktree, &["push", "-q", "-u", "origin", &branch]);

            // 压缩合并：内容进 main，提交号不进；远端分支随后被删除。
            git_ok(&repo, &["merge", "--squash", "-q", &branch]);
            git_ok(&repo, &["commit", "-qm", "synthetic squash merge (#275)"]);
            // main 前移，制造非空树差异，确保判定走补丁内容而不是整树相等。
            std::fs::write(repo.join("unrelated.txt"), "later main work\n").unwrap();
            git_ok(&repo, &["add", "unrelated.txt"]);
            git_ok(&repo, &["commit", "-qm", "synthetic later main work"]);
            git_ok(&repo, &["push", "-q", "origin", "main"]);
            git_ok(&repo, &["push", "-q", "origin", "--delete", &branch]);

            let result = closeout_workspace(&TerminalWorkspace {
                worktree_path: worktree.clone(),
                repo_root: repo.clone(),
                branch_name: branch.clone(),
            });
            assert!(
                result.is_ok(),
                "压缩合并后的内容必须算已保存，而不是未推送提交：{result:?}"
            );
            assert!(!worktree.exists(), "压缩合并后工作区应被清理");
            assert!(
                git(&repo, &["rev-parse", "--verify", &branch]).is_err(),
                "压缩合并后本地分支应被清理"
            );
        }

        /// M275/R3：升级前就已经 ended 的历史会话不能被重新打开。
        #[tokio::test]
        async fn m275_historical_ended_session_is_not_reopened() {
            let dir = scratch_dir("m275-history");
            let (repo, _branch_a, alive, branch) = build_fixture(&dir);
            let pool = seed_state(&dir).await;
            sqlx::query(
                "INSERT INTO thin_session_state(session_id,state,waiting_for,reason,updated_at)
                 VALUES ('sess-old','ended',NULL,'PR #767 已合并',1)",
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO thin_external_observations(session_id, completed_reason, observed_at)
                 VALUES ('sess-old','PR #767 已合并',1)",
            )
            .execute(&pool)
            .await
            .unwrap();
            seed_merged_workspace(&pool, "sess-old", "obj-old", &repo, &alive, &branch).await;
            let wakes_before: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules")
                    .fetch_one(&pool)
                    .await
                    .unwrap();

            let summary = settle_merged_sessions(&pool).await.unwrap();
            assert_eq!(summary.settled, 0, "历史会话不得被收尾：{summary:?}");
            assert_eq!(summary.asked_user, 0, "历史会话不得被提问：{summary:?}");
            assert_eq!(summary.unverified, 0, "历史会话不得被改写：{summary:?}");
            let state = thin_state::load(&pool, "sess-old").await.unwrap().unwrap();
            assert_eq!(state.state, crate::agent::thin_state::SessionState::Ended);
            assert_eq!(state.reason.as_deref(), Some("PR #767 已合并"));
            assert!(state.question.is_none(), "历史会话不得被写入问题");
            assert!(alive.exists(), "历史工作区不得被自动删除");
            let open: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM execution_workspaces WHERE state<>'closed'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(open, 1, "历史工作区记录不得被改写");
            let wakes_after: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(wakes_before, wakes_after, "历史会话不得新增唤醒");
        }

        /// M275/R2+R4：确有内容没进默认分支时，以 ended 写明提交与分支，
        /// 不问用户、不进入 waiting_user。
        #[tokio::test]
        async fn m275_unsaved_content_ends_session_without_asking() {
            let dir = scratch_dir("m275-unsaved");
            let (repo, _branch_a, alive, branch) = build_fixture(&dir);
            std::fs::write(alive.join("local-only.txt"), "synthetic unpublished work").unwrap();
            git_ok(&alive, &["add", "local-only.txt"]);
            git_ok(&alive, &["commit", "-qm", "synthetic local-only commit"]);

            let pool = seed_state(&dir).await;
            sqlx::query(
                "INSERT INTO thin_session_state(session_id,state,waiting_for,updated_at)
                 VALUES ('sess-unsaved','waiting_wake','PR #276 合并',1)",
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO thin_external_observations(session_id, completed_reason, observed_at)
                 VALUES ('sess-unsaved','PR #276 已合并',1)",
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO wakeup_schedules(id, session_id, prompt, source, next_at, status, created_at)
                 VALUES ('w-unsaved','sess-unsaved','p','agent_decided',1,'pending',1)",
            )
            .execute(&pool)
            .await
            .unwrap();
            seed_merged_workspace(&pool, "sess-unsaved", "obj-unsaved", &repo, &alive, &branch).await;

            let summary = settle_merged_sessions(&pool).await.unwrap();
            assert_eq!(summary.asked_user, 0, "收尾不得提问：{summary:?}");
            assert_eq!(summary.settled, 0, "未核验的收尾不计入已收尾：{summary:?}");
            assert_eq!(summary.unverified, 1, "要记一笔未核验收尾：{summary:?}");
            let state = thin_state::load(&pool, "sess-unsaved")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                state.state,
                crate::agent::thin_state::SessionState::Ended,
                "未合并内容也必须以结束状态写明：{state:?}"
            );
            assert!(state.question.is_none(), "不得写入 waiting_user 问题");
            let reason = state.reason.unwrap_or_default();
            assert!(reason.contains(&branch), "原因要写明分支：{reason}");
            assert!(
                reason.contains("local-only"),
                "原因要写明哪些提交：{reason}"
            );
            assert!(!reason.contains("需要你决定"), "不得写中间态：{reason}");
            assert!(alive.exists(), "未合并内容的工作区必须保留");
            let pending: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM wakeup_schedules WHERE status='pending'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(pending, 0, "结束后不得留下会起模型回合的唤醒");
        }
    }
}
pub(crate) use merged_settlement::{
    ask_user_and_cancel, safety_tick, settle_ended_and_cancel, settle_merged_sessions,
    waiting_wake_without_wake_source,
};

/// M210：模型全不可用是「等模型可用」，不是「自动重试 2 次仍未推进」。
#[cfg(test)]
mod m210_tests {
    use super::*;
    use crate::agent::thin_state::{SessionState, ThinState};

    async fn fixture() -> SqlitePool {
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('m210','synthetic','/synthetic','model',1,1,'thin')")
            .execute(&db).await.unwrap();
        super::super::background_tasks::ensure_schema(&db).await.unwrap();
        db
    }

    async fn save_wait(db: &SqlitePool, what: &str) {
        // Legacy consumed-model-wake fixture: new writes must pass R4 instead.
        super::super::thin_state::ensure(db).await.unwrap();
        sqlx::query("INSERT INTO thin_session_state(session_id,state,waiting_for,wake_source,updated_at) VALUES ('m210','waiting_wake',?,'legacy consumed model wake',0)")
            .bind(what).execute(db).await.unwrap();
    }

    async fn seed_fired_model_wake(db: &SqlitePool) {
        let now = chrono::Utc::now().timestamp();
        sqlx::query("INSERT INTO wakeup_schedules(id,session_id,root_turn_id,prompt,source,next_at,status,fire_count,created_at,last_fired_at) VALUES ('model-availability-m210','m210','m210-root','等模型可用','agent_decided',?, 'fired',1,?,?)")
            .bind(now - 60).bind(now - 120).bind(now - 60).execute(db).await.unwrap();
    }

    async fn seed_repair_exhausted(db: &SqlitePool) {
        let now = chrono::Utc::now().timestamp();
        for (index, fired) in [(1, 1), (2, 1)] {
            sqlx::query("INSERT INTO wakeup_schedules(id,session_id,prompt,source,next_at,status,fire_count,created_at,last_fired_at) VALUES (?,?,?,'agent_decided',?, 'fired',?,?,?)")
                .bind(format!("thin-source-repair-m210-{index}"))
                .bind("m210")
                .bind("接续中断回合")
                .bind(now - 60).bind(fired).bind(now - 300).bind(now - 60)
                .execute(db).await.unwrap();
        }
    }

    /// A consumed legacy timer must not be rearmed while no actor can resume.
    #[tokio::test]
    async fn m210_fired_model_wake_is_not_rearmed() {
        let db = fixture().await;
        save_wait(&db, "系统自动重试/自愈：等模型可用后继续原任务").await;
        seed_fired_model_wake(&db).await;
        seed_repair_exhausted(&db).await;
        super::super::usage_windows::model_wait::record(
            &db, "m210",
            "当前没有可用模型：ChatGPT 已达订阅用量上限，14:05 重置；DeepSeek 调用失败：HTTP 500 upstream",
            Some(chrono::Utc::now().timestamp_millis() + 14 * 60 * 1000),
        ).await.unwrap();

        let before: (String, i64) = sqlx::query_as("SELECT status,fire_count FROM wakeup_schedules WHERE id='model-availability-m210'").fetch_one(&db).await.unwrap();
        reconcile_waiting_wake_sources(&db).await.unwrap();

        let state = super::super::thin_state::load(&db, "m210").await.unwrap().unwrap();
        assert_eq!(state.state, SessionState::WaitingUser, "{state:?}");
        assert!(state.question.as_deref().is_some_and(|question| question.contains("模型")));
        let receipt: (String, i64) = sqlx::query_as("SELECT status,fire_count FROM wakeup_schedules WHERE id='model-availability-m210'").fetch_one(&db).await.unwrap();
        assert_eq!(before, ("fired".into(), 1));
        assert_eq!(receipt, before, "reconciliation must preserve the historical receipt");
        let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE session_id='m210' AND status='pending'").fetch_one(&db).await.unwrap();
        assert_eq!(pending, 0);

        let repair: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM wakeup_schedules WHERE session_id='m210' AND id LIKE 'thin-source-repair-%' AND status='pending'",
        ).fetch_one(&db).await.unwrap();
        assert_eq!(repair, 0, "a model wait must not consume the bounded self-repair budget");
        db.close().await;
    }

    /// A model wait without a completion signal must surface a user action.
    #[tokio::test]
    async fn m210_model_wait_without_actor_surfaces_question() {
        let db = fixture().await;
        save_wait(&db, "系统自动重试/自愈：等模型可用后继续原任务").await;
        seed_repair_exhausted(&db).await;
        super::super::usage_windows::model_wait::record(&db, "m210", "当前没有可用模型：DeepSeek 调用失败：HTTP 500", None)
            .await.unwrap();

        let state = refresh(&db, "m210").await.unwrap();
        assert_eq!(state.state, SessionState::WaitingUser, "{state:?}");
        assert!(state.question.as_deref().is_some_and(|question| question.contains("模型")));
        assert!(state.wake_source.is_none());
        assert!(!super::super::background_tasks::wake_source_cover(&db, "m210").await.is_covered());
        db.close().await;
    }

    /// M210/R6：没有重启就不能把模型等待的回合写成孤儿。
    #[tokio::test]
    async fn m210_no_orphan_marker_without_restart() {
        let db = fixture().await;
        // 会话执行器已不在（等价于 12:00 那次唤醒投递后什么都没起来）。
        {
            let control = crate::ChatRunControl::pending();
            crate::register_session_executor("m210", &control);
        }
        sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,updated_at,started_at) VALUES ('m210-root','m210','working','active',1,1)")
            .execute(&db).await.unwrap();
        super::super::usage_windows::model_wait::record(&db, "m210", "当前没有可用模型：ChatGPT 已达订阅用量上限", Some(chrono::Utc::now().timestamp_millis() + 600_000))
            .await.unwrap();

        let retired = reconcile_orphan_turns(&db).await.unwrap();
        assert_eq!(retired, 0, "a session waiting on model availability is not a restart orphan");

        let reason: Option<String> = sqlx::query_scalar("SELECT terminal_reason FROM chat_turn_state WHERE root_turn_id='m210-root'")
            .fetch_one(&db).await.unwrap();
        assert!(reason.is_none(), "no restart happened, so no orphan marker: {reason:?}");
        let pending: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM wakeup_schedules WHERE session_id='m210' AND status='pending' AND id LIKE 'model-availability-%'",
        ).fetch_one(&db).await.unwrap();
        assert_eq!(pending, 0, "retaining the interrupted root must not create a timer");
        db.close().await;
    }

    /// M210/R6 反向：真正重启前遗留的回合仍然被清理（M200 语义不回退）。
    #[tokio::test]
    async fn m210_pre_birth_turn_still_orphaned() {
        let db = fixture().await;
        {
            let control = crate::ChatRunControl::pending();
            crate::register_session_executor("m210", &control);
        }
        let birth = crate::storage::db::current_process_started_at_ms().expect("process start");
        sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,updated_at,started_at) VALUES ('m210-root','m210','working','active',?,1)")
            .bind(birth - 3_600_000).execute(&db).await.unwrap();

        let retired = reconcile_orphan_turns(&db).await.unwrap();
        assert_eq!(retired, 1, "a turn last touched before this process started is a real restart orphan");
        let reason: Option<String> = sqlx::query_scalar("SELECT terminal_reason FROM chat_turn_state WHERE root_turn_id='m210-root'")
            .fetch_one(&db).await.unwrap();
        assert_eq!(reason.as_deref(), Some("orphaned_by_restart"));
        db.close().await;
    }

    // ---- M259：结束原因是当场核对的事实，不是固定清单 ----

    fn git_in(dir: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git").no_window()
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "m259")
            .env("GIT_AUTHOR_EMAIL", "m259@example.com")
            .env("GIT_COMMITTER_NAME", "m259")
            .env("GIT_COMMITTER_EMAIL", "m259@example.com")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// 真实仓库 + 真实远端：默认分支上已有 PR #42 的合并提交，特性分支在远端。
    /// `branch_kept = false` 表示远端分支已被正常清理。
    fn closeout_repo(branch_kept: bool) -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let remote = tmp.path().join("remote.git");
        std::fs::create_dir_all(&remote).unwrap();
        git_in(&remote, &["init", "--bare", "--initial-branch=main"]);
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        git_in(&work, &["init", "--initial-branch=main"]);
        std::fs::write(work.join("README.md"), "base\n").unwrap();
        git_in(&work, &["add", "-A"]);
        git_in(&work, &["commit", "-m", "base"]);
        git_in(&work, &["remote", "add", "origin", remote.to_str().unwrap()]);
        git_in(&work, &["push", "-u", "origin", "main"]);
        git_in(&work, &["checkout", "-b", "feat-m259"]);
        std::fs::write(work.join("feature.txt"), "feature\n").unwrap();
        git_in(&work, &["add", "-A"]);
        git_in(&work, &["commit", "-m", "feat: closeout probe"]);
        git_in(&work, &["push", "-u", "origin", "feat-m259"]);
        git_in(&work, &["checkout", "main"]);
        git_in(&work, &["merge", "--squash", "feat-m259"]);
        git_in(&work, &["commit", "-m", "feat: closeout probe (#42)"]);
        git_in(&work, &["push", "origin", "main"]);
        if !branch_kept {
            git_in(&work, &["push", "origin", "--delete", "feat-m259"]);
        }
        (tmp, work)
    }

    fn closeout_target_for(work: &std::path::Path) -> CloseoutTarget {
        CloseoutTarget {
            root: work.to_path_buf(),
            worktree: work.to_path_buf(),
            remote: "origin".into(),
            default_branch: "main".into(),
            branch: "feat-m259".into(),
            branch_recorded: true,
            pr_number: 42,
        }
    }

    #[test]
    fn m259_reports_verified_facts_when_closeout_is_done() {
        let (_tmp, work) = closeout_repo(false);
        let facts = verify_closeout(&closeout_target_for(&work)).join("；");
        assert!(facts.contains("合并提交已在 main 分支"), "{facts}");
        assert!(facts.contains("远端分支 feat-m259 已清理"), "{facts}");
        assert!(facts.contains("工作区没有未提交改动"), "{facts}");
        assert!(facts.contains("没有未推送的提交"), "{facts}");
        assert!(!facts.contains("未核验"), "已核验的项不应写成未核验：{facts}");
    }

    #[test]
    fn m259_deletes_the_sessions_own_remote_branch() {
        let (_tmp, work) = closeout_repo(true);
        assert!(!git_in(&work, &["ls-remote", "--heads", "origin", "feat-m259"]).is_empty());
        let facts = verify_closeout(&closeout_target_for(&work)).join("；");
        assert!(facts.contains("远端分支 feat-m259 还在，已由系统删除"), "{facts}");
        assert!(git_in(&work, &["ls-remote", "--heads", "origin", "feat-m259"]).is_empty());
        assert!(git_in(&work, &["ls-remote", "--heads", "origin", "main"]).contains("main"));
    }

    #[test]
    fn m259_reports_local_changes_instead_of_cleaning_them() {
        let (_tmp, work) = closeout_repo(false);
        std::fs::write(work.join("dirty.txt"), "keep me\n").unwrap();
        let facts = verify_closeout(&closeout_target_for(&work)).join("；");
        assert!(facts.contains("工作区还有 1 处未提交改动"), "{facts}");
        assert!(facts.contains("dirty.txt"), "{facts}");
        assert!(work.join("dirty.txt").exists(), "本地改动必须原样保留");
    }

    #[test]
    fn m259_names_unverified_items_with_a_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let target = CloseoutTarget {
            root: tmp.path().to_path_buf(),
            worktree: tmp.path().to_path_buf(),
            remote: "origin".into(),
            default_branch: "main".into(),
            branch: "feat-m259".into(),
            branch_recorded: true,
            pr_number: 42,
        };
        let facts = verify_closeout(&target).join("；");
        assert!(facts.contains("合并提交未核验："), "{facts}");
        assert!(facts.contains("远端分支 feat-m259 未核验："), "{facts}");
        assert!(facts.contains("工作区状态未核验："), "{facts}");
        assert!(!facts.contains("已清理") && !facts.contains("没有未提交改动"), "{facts}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn m315_merged_status_batch_never_executes_gh() {
        use std::os::unix::fs::PermissionsExt;
        let (tmp, work, sha) = m262_repo_without_pr_marker();
        let binary = tmp.path().join("gh");
        let calls = tmp.path().join("calls");
        std::fs::write(&binary, format!("#!/bin/sh\nprintf '%s\\n' \"$3\" >> '{}'; printf '%s\\n' '{}'\n", calls.display(), sha)).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        super::super::delivery::register_test_gh(&work.canonicalize().unwrap(), binary);
        let db = super::tests::m230_legacy_fixture().await;
        for number in 100..150 {
            let session = format!("m315-{number}");
            sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES (?,'synthetic',?,'model',1,1,'thin')").bind(&session).bind(work.to_str().unwrap()).execute(&db).await.unwrap();
            sqlx::query("INSERT INTO thin_delivery_refs VALUES (?,?,?,'ThroughMerge')").bind(&session).bind(&session).bind(number).execute(&db).await.unwrap();
            sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,merged_at) VALUES (?,?,'ThroughMerge',100)").bind(&session).bind(number).execute(&db).await.unwrap();
            sqlx::query("INSERT INTO objectives(id,kind,session_id,root_turn_id,status,decision_type,domain,requested_acceptance,created_at,updated_at) VALUES (?,'local_mutation',?,?,'legacy_orphan','continue','chat','validated_change',1,1)")
                .bind(&session).bind(&session).bind(&session).execute(&db).await.unwrap();
            sqlx::query("INSERT INTO execution_workspaces(id,objective_id,session_id,repo_identity,repo_root,git_common_dir,worktree_path,worktree_identity,branch_name,base_ref,base_sha,head_sha,state,created_at,updated_at) VALUES (?,?,?,'synthetic',?,?,?,?,?,'main','sha','sha','closed',1,1)")
                .bind(&session).bind(&session).bind(&session).bind(work.to_str().unwrap()).bind(work.join(".git").to_str().unwrap()).bind(tmp.path().join(&session).to_str().unwrap()).bind(&session).bind(&session).execute(&db).await.unwrap();
            sqlx::query("INSERT INTO wakeup_schedules(id,session_id,prompt,source,next_at,status,created_at,fire_count,last_fired_at) VALUES (?,?,'synthetic','agent_decided',1,'done',1,1,1)").bind(format!("thin-closeout-{session}")).bind(&session).execute(&db).await.unwrap();
        }
        for i in 0..100 {
            let state = derive_state(&db, &format!("m315-{}", 100 + i % 50)).await.unwrap();
            assert_eq!(state.state, SessionState::Ended, "{state:?}");
        }
        assert!(!calls.exists(), "state reads spawned gh: {:?}", std::fs::read_to_string(&calls));

        // Present a GitHub identity to the CLI, but send all Git transport to the
        // local fixture. Only the injected executable can answer the SHA query.
        let remote = git_in(&work, &["config", "--get", "remote.origin.url"]);
        let github_url = "https://github.com/synthetic/m315-fixture.git";
        git_in(&work, &["remote", "set-url", "origin", github_url]);
        git_in(&work, &["config", &format!("url.{remote}.insteadOf"), github_url]);
        for number in 100..150 {
            let session = format!("m315-{number}");
            let reason = format!("PR #{number} 已合并");
            if number == 100 {
                let deferred = settle_closeout_result_with(&db, &session, &reason, || Err("test quota exhausted".into())).await.unwrap_err();
                assert!(deferred.to_string().contains("test quota exhausted"));
                assert_eq!(stored_closeout_reason(&db, &session).await.unwrap(), None);
                assert!(!calls.exists());
            }
            let first = closeout_result(&db, &session, &reason).await;
            assert!(first.contains(&format!("合并提交已在 main 分支（{}）", &sha[..8])), "{first}");
            assert_eq!(closeout_result(&db, &session, &reason).await, first);
            assert_eq!(derive_state(&db, &session).await.unwrap().reason.as_deref(), Some(first.as_str()));
        }
        let actual = std::fs::read_to_string(&calls).unwrap();
        let expected = (100..150).map(|number| format!("{number}\n")).collect::<String>();
        assert_eq!(actual, expected, "one merge-SHA process per legacy PR");
    }

    #[tokio::test]
    async fn m259_end_reason_is_grounded_in_the_real_workspace() {
        let (_tmp, work) = closeout_repo(true);
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE IF NOT EXISTS thin_external_observations(session_id TEXT PRIMARY KEY,pr_number INTEGER NOT NULL,ceiling TEXT NOT NULL,merged_at INTEGER)").execute(&db).await.unwrap();
        sqlx::query("CREATE TABLE IF NOT EXISTS execution_workspaces(id TEXT PRIMARY KEY,session_id TEXT,repo_root TEXT,worktree_path TEXT,branch_name TEXT,state TEXT,updated_at INTEGER)").execute(&db).await.ok();
        sqlx::query("CREATE TABLE IF NOT EXISTS thin_delivery_refs(session_id TEXT PRIMARY KEY,branch TEXT NOT NULL,pr_number INTEGER NOT NULL,ceiling TEXT NOT NULL)").execute(&db).await.ok();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,merged_at) VALUES ('m259',42,'through_release',1000)").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO objectives(id,kind,session_id,root_turn_id,status,decision_type,domain,requested_acceptance,created_at,updated_at) VALUES ('m259-objective','local_mutation','m259','m259','active','continue','chat','validated_change',1,1)").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO execution_workspaces(id,objective_id,session_id,repo_identity,repo_root,git_common_dir,worktree_path,worktree_identity,branch_name,base_ref,base_sha,head_sha,state,created_at,updated_at) VALUES ('ws','m259-objective','m259',?,?,?,?,?,'feat-m259','main','sha','sha','active',1,1)")
            .bind(work.to_str().unwrap())
            .bind(work.to_str().unwrap())
            .bind(work.join(".git").to_str().unwrap())
            .bind(work.to_str().unwrap())
            .bind(work.to_str().unwrap())
            .execute(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('m259','feat-m259',42,'through_release')").execute(&db).await.unwrap();

        let reason = closeout_result(&db, "m259", "PR #42 已合并").await;
        assert!(reason.contains("PR #42 已合并"), "{reason}");
        assert!(reason.contains("合并提交已在 main 分支"), "{reason}");
        assert!(reason.contains("远端分支 feat-m259 还在，已由系统删除"), "{reason}");
        assert!(reason.contains("工作区没有未提交改动"), "{reason}");
        for internal in ["§8", "squash", "唤醒", "未核验项"] {
            assert!(!reason.contains(internal), "结束原因不能出现内部用语 {internal}：{reason}");
        }
        assert!(git_in(&work, &["ls-remote", "--heads", "origin", "feat-m259"]).is_empty());
        db.close().await;
    }

    /// M262：本仓库真实发生过的事故——PR #1031 的合并提交 139f4488a 的提交信息里
    /// 根本没有 "1031"，于是「提交标题里带 (#N)」这条判据把已合并说成没合并。
    fn m262_repo_without_pr_marker() -> (tempfile::TempDir, std::path::PathBuf, String) {
        let tmp = tempfile::tempdir().unwrap();
        let remote = tmp.path().join("remote.git");
        std::fs::create_dir_all(&remote).unwrap();
        git_in(&remote, &["init", "--bare", "--initial-branch=main"]);
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        git_in(&work, &["init", "--initial-branch=main"]);
        std::fs::write(work.join("README.md"), "base\n").unwrap();
        git_in(&work, &["add", "-A"]);
        git_in(&work, &["commit", "-m", "base"]);
        git_in(&work, &["remote", "add", "origin", remote.to_str().unwrap()]);
        git_in(&work, &["push", "-u", "origin", "main"]);
        git_in(&work, &["checkout", "-b", "feat-m262"]);
        std::fs::write(work.join("feature.txt"), "feature\n").unwrap();
        git_in(&work, &["add", "-A"]);
        git_in(&work, &["commit", "-m", "feat: closeout probe"]);
        git_in(&work, &["push", "-u", "origin", "feat-m262"]);
        git_in(&work, &["checkout", "main"]);
        git_in(&work, &["merge", "--squash", "feat-m262"]);
        git_in(&work, &["commit", "-m", "feat: closeout probe"]);
        let sha = git_in(&work, &["rev-parse", "HEAD"]);
        git_in(&work, &["push", "origin", "main"]);
        git_in(&work, &["push", "origin", "--delete", "feat-m262"]);
        (tmp, work, sha)
    }

    fn m262_target(work: &std::path::Path) -> CloseoutTarget {
        CloseoutTarget { branch: "feat-m262".into(), ..closeout_target_for(work) }
    }

    /// R1/R2：确认不了的事必须写「未核验」，不能写成「还没合并」。
    #[test]
    fn m262_unknown_merge_commit_is_unverified_not_absent() {
        let (_tmp, work, _sha) = m262_repo_without_pr_marker();
        let facts = verify_closeout(&m262_target(&work)).join("；");
        assert!(
            !facts.contains("还没有这个 PR 的合并提交"),
            "查不到合并提交时不能断言没合并：{facts}"
        );
        assert!(facts.contains("合并提交未核验"), "查不到就必须说未核验：{facts}");
    }

    /// R1：拿到真实合并提交编号后，标题里没有 PR 号也必须认定已在 main 上。
    #[test]
    fn m262_real_merge_commit_on_default_branch_is_reported_from_its_sha() {
        let (_tmp, work, sha) = m262_repo_without_pr_marker();
        let target = m262_target(&work);
        assert!(
            !git_in(&work, &["log", "--format=%B", "-1", &sha]).contains("(#42)"),
            "夹具必须复现事故形态：合并提交信息里没有 PR 号"
        );
        let facts = verify_closeout_with(&target, |_| Ok(sha.clone())).join("；");
        assert!(facts.contains("合并提交已在 main 分支"), "{facts}");
        assert!(!facts.contains("还没有这个 PR 的合并提交"), "{facts}");
    }

    // ---- M264：合并后的远端分支与构建目录由系统清理，会话不再为此审批 ----

    /// 本单构建目录 + 共享缓存 + 工作区内带 CACHEDIR.TAG 的目录，三种形态都放进真实工作区。
    fn m264_build_dirs(
        work: &std::path::Path,
    ) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let cache = work.join(".codefactory-cache");
        let task = cache.join("cargo-target-m264");
        std::fs::create_dir_all(task.join("debug")).unwrap();
        std::fs::write(task.join(".rustc_info.json"), "{}").unwrap();
        let shared = cache.join("cargo-target");
        std::fs::create_dir_all(shared.join("release")).unwrap();
        std::fs::write(shared.join("CACHEDIR.TAG"), "Signature: shared-cache\n").unwrap();
        let tagged = work.join("target");
        std::fs::create_dir_all(tagged.join("debug")).unwrap();
        std::fs::write(tagged.join("CACHEDIR.TAG"), "Signature: workspace-cargo-target\n").unwrap();
        std::fs::write(work.join(".gitignore"), ".codefactory-cache/\ntarget/\n").unwrap();
        git_in(work, &["add", ".gitignore"]);
        git_in(work, &["commit", "-m", "chore: ignore build dirs"]);
        git_in(work, &["push", "origin", "main"]);
        (task, shared, tagged)
    }

    /// R1/R2：合并确认、工作区干净时，系统删本会话远端分支和本单构建目录。
    #[test]
    fn m264_system_closeout_removes_branch_and_task_build_dirs() {
        let (_tmp, work) = closeout_repo(true);
        let (task, shared, tagged) = m264_build_dirs(&work);
        let facts = verify_closeout(&closeout_target_for(&work)).join("；");
        assert!(facts.contains("远端分支 feat-m259 还在，已由系统删除"), "{facts}");
        assert!(
            facts.contains(".codefactory-cache/cargo-target-m264") && facts.contains("已由系统删除"),
            "本单构建目录必须写进结束原因：{facts}"
        );
        assert!(facts.contains("target"), "工作区里带 CACHEDIR.TAG 的目录也要删：{facts}");
        assert!(!task.exists(), "本单构建目录必须由系统删除：{facts}");
        assert!(!tagged.exists(), "工作区里带 CACHEDIR.TAG 的构建目录也要删：{facts}");
        assert!(shared.exists(), "共享缓存由 CF-BUILD 预算管理，收尾不能删：{facts}");
        assert!(git_in(&work, &["ls-remote", "--heads", "origin", "feat-m259"]).is_empty());
    }

    /// R4：有未提交改动时分支和构建目录都不动，原因写清楚。
    #[test]
    fn m264_dirty_workspace_blocks_every_cleanup() {
        let (_tmp, work) = closeout_repo(true);
        let (task, _shared, tagged) = m264_build_dirs(&work);
        std::fs::write(work.join("dirty.txt"), "keep me\n").unwrap();
        let facts = verify_closeout(&closeout_target_for(&work)).join("；");
        assert!(
            facts.contains("远端分支 feat-m259 未清理：工作区还有未提交改动"),
            "{facts}"
        );
        assert!(facts.contains("未清理：工作区还有未提交改动"), "{facts}");
        assert!(task.exists(), "有未提交改动时不清理构建目录：{facts}");
        assert!(tagged.exists(), "有未提交改动时不清理构建目录：{facts}");
        assert!(!git_in(&work, &["ls-remote", "--heads", "origin", "feat-m259"]).is_empty());
    }

    /// R1：分支名不在本会话交付记录里就不删，授权边界不放宽。
    #[test]
    fn m264_branch_outside_delivery_record_is_kept() {
        let (_tmp, work) = closeout_repo(true);
        let target = CloseoutTarget { branch_recorded: false, ..closeout_target_for(&work) };
        let facts = verify_closeout(&target).join("；");
        assert!(
            facts.contains("远端分支 feat-m259 未清理：本会话交付记录里没有这个分支"),
            "{facts}"
        );
        assert!(!git_in(&work, &["ls-remote", "--heads", "origin", "feat-m259"]).is_empty());
    }

    /// R2：真实裸远端 + 真实 DB：结束原因重述系统已经做过的清理。
    #[tokio::test]
    async fn m264_end_reason_reports_system_cleanup() {
        let (_tmp, work) = closeout_repo(true);
        let (task, shared, tagged) = m264_build_dirs(&work);
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE IF NOT EXISTS thin_external_observations(session_id TEXT PRIMARY KEY,pr_number INTEGER NOT NULL,ceiling TEXT NOT NULL,merged_at INTEGER)").execute(&db).await.unwrap();
        sqlx::query("CREATE TABLE IF NOT EXISTS execution_workspaces(id TEXT PRIMARY KEY,session_id TEXT,repo_root TEXT,worktree_path TEXT,branch_name TEXT,state TEXT,updated_at INTEGER)").execute(&db).await.ok();
        sqlx::query("CREATE TABLE IF NOT EXISTS thin_delivery_refs(session_id TEXT PRIMARY KEY,branch TEXT NOT NULL,pr_number INTEGER NOT NULL,ceiling TEXT NOT NULL)").execute(&db).await.ok();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,merged_at) VALUES ('m264',42,'through_release',1000)").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO objectives(id,kind,session_id,root_turn_id,status,decision_type,domain,requested_acceptance,created_at,updated_at) VALUES ('m264-objective','local_mutation','m264','m264','active','continue','chat','validated_change',1,1)").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO execution_workspaces(id,objective_id,session_id,repo_identity,repo_root,git_common_dir,worktree_path,worktree_identity,branch_name,base_ref,base_sha,head_sha,state,created_at,updated_at) VALUES ('ws-m264','m264-objective','m264',?,?,?,?,?,'feat-m259','main','sha','sha','active',1,1)")
            .bind(work.to_str().unwrap())
            .bind(work.to_str().unwrap())
            .bind(work.join(".git").to_str().unwrap())
            .bind(work.to_str().unwrap())
            .bind(work.to_str().unwrap())
            .execute(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_delivery_refs VALUES ('m264','feat-m259',42,'through_release')").execute(&db).await.unwrap();

        let reason = closeout_result(&db, "m264", "PR #42 已合并").await;
        assert!(reason.contains("远端分支 feat-m259 还在，已由系统删除"), "{reason}");
        assert!(reason.contains("构建目录"), "{reason}");
        assert!(reason.contains(".codefactory-cache/cargo-target-m264"), "{reason}");
        assert!(!task.exists(), "结束原因说已删，就必须真的删掉了：{reason}");
        assert!(!tagged.exists(), "{reason}");
        assert!(shared.exists(), "共享缓存不能删：{reason}");
        assert!(git_in(&work, &["ls-remote", "--heads", "origin", "feat-m259"]).is_empty());
        db.close().await;
    }
}
