use super::{
    compare_and_set_title, normalize_generated_title, redact_metadata_text, MAX_INPUT_CHARS,
    TITLE_SOURCE_GENERATED,
};
use crate::agent::dispatch_subscription_policy::{is_pinned, SESSION_PREFIX};
use sqlx::SqlitePool;

// All output tokens are constants. Prefer a specific object over procedural context.
fn pick<'a>(sentence: &str, terms: &'a str) -> Option<&'a str> {
    terms
        .split_whitespace()
        .filter(|w| sentence.contains(w))
        .max_by_key(|w| (w.chars().count(), std::cmp::Reverse(sentence.find(w))))
}

fn candidate(s: &str) -> Option<(usize, String)> {
    if s.contains("禁止") || s.contains("不要") || s.contains("不得") || s.contains("不改")
    {
        return None;
    }
    let lower = s.to_ascii_lowercase();
    let words: Vec<_> = lower.split(|c: char| !c.is_ascii_alphanumeric()).collect();
    let has = |term: &str| words.contains(&term);
    if let Some(object) = [
        "session", "download", "upload", "database", "login", "network", "payment", "build",
        "search", "cache", "routing",
    ]
    .into_iter()
    .find(|w| has(w))
    {
        let issue = [
            "timeout",
            "failure",
            "crash",
            "latency",
            "interruption",
            "regression",
        ]
        .into_iter()
        .find(|w| has(w));
        let action = if has("fix") {
            "fix"
        } else if has("review") {
            "review"
        } else if has("investigate") || issue.is_some() {
            "investigation"
        } else {
            ""
        };
        if !action.is_empty() {
            let mut name = object.to_string();
            name[..1].make_ascii_uppercase();
            return Some((
                6,
                format!("{name} {action} for {}", issue.unwrap_or("behavior")),
            ));
        }
    }
    let action = pick(s,"修复 核验 核查 验证 排查 分析 优化 改进 调查 查明 整理 扩展 清理 新增 实现 检查 适配 重构 加固 对齐 修正 回归 审计 设计 审查 诊断 测试 解决 定位");
    let symptom = pick(s,"中断 超时 断开 失败 失效 卡顿 崩溃 泄露 丢失 冲突 重复 错误 异常 故障 阻塞 闪退 延迟 不一致 误派 归零 回退 卡死 错位 误判 重置 同名 无响应 不刷新 不生效");
    let subject = pick(s,"数字人闲聊 数字人 闲聊 订阅派单 会话命名 自动命名 会话标题 授权回执 支付回执 上传进度 下载进度 进度条 模型选择 模型切换 历史会话 会话恢复 自动更新 版本发布 发布门禁 权限审批 工作区清理 任务调度 交付流程 工具调用 网络连接 消息发送 请求重试 并发写入 数据迁移 内存占用 访问权限 会话 订阅 派单 授权 回执 登录 支付 搜索 缓存 上传 下载 权限 数据库 通知 路由 构建 部署 同步 命名 标题 侧栏 消息 对话 模型 请求 代理 凭据 配额 计费 用量 令牌 重试 恢复 重启 验收 审核 审批 独审 交付 发布 版本 工作区 分支 提交 合并 队列 门禁 工作流 日志 监控 启动 安装 更新 窗口 界面 布局 输入 显示 滚动 按钮 文件 附件 图片 文档 表格 导出 导入 存储 索引 迁移 备份 网络 连接 接口 服务 进程 终端 工具 命令 并发 性能 内存 磁盘 安全 隐私 脱敏 历史 进度 调度 配置 设置 沙箱 兼容性 缩放");
    let object = if s.contains("假转圈") || s.contains("虚假加载") {
        "虚假加载状态"
    } else if has("webview2") && s.contains("缩放") {
        if has("windows") {
            "Windows 内嵌浏览器缩放"
        } else {
            "内嵌浏览器缩放"
        }
    } else if s.contains("会话") && s.contains("命名") {
        "会话命名"
    } else {
        subject?
    };
    let issue = match symptom {
        Some("误派") if s.contains("开发") => "误派开发任务",
        Some("归零") if s.contains("百分百") || s.contains("100%") => "提前完成后归零",
        other => other.unwrap_or(""),
    };
    let outcome = match action {
        Some("新增" | "实现") => "功能开发",
        Some("核验" | "验证") => "结果核对",
        Some("查明" | "调查" | "定位") => "排查",
        Some("解决" | "修正") => "修复",
        Some(word) => word,
        None if symptom.is_some() => "排查",
        None => return None,
    };
    let score = 4 * usize::from(action.is_some())
        + 2 * usize::from(symptom.is_some())
        + usize::from(object.chars().count() > 2);
    Some((score, format!("{object}{issue}{outcome}")))
}

pub(crate) fn dispatch_title(id: &str, prompt: &str) -> Option<String> {
    if !is_pinned(id) {
        return None;
    }
    let head: String = prompt.chars().take(MAX_INPUT_CHARS).collect();
    let clean = redact_metadata_text(&head.replace('\n', "。"), MAX_INPUT_CHARS);
    // Segment only the redacted analysis text; the verifier always sees the original.
    let clauses = clean
        .replace("同步主线", "")
        .replace("核对原分支", "")
        .replace("检查原分支", "")
        .replace("但要", "；")
        .replace("但是", "；")
        .replace("不要", "；不要");
    clauses
        .split(['。', '；', '！', ';', '!', '？', '、'])
        .flat_map(|sentence| {
            let parts = sentence.split(['，', ',']);
            // A bare subject may be followed by a separate symptom clause.
            let joined = (!sentence.contains("不要")
                && !parts.clone().any(|part| candidate(part).is_some()))
            .then_some(sentence);
            parts.chain(joined)
        })
        .enumerate()
        .filter_map(|(i, s)| {
            let (score, name) = candidate(s)?;
            let title = normalize_generated_title(&name, &head)?;
            Some((score, std::cmp::Reverse(i), title))
        })
        .max()
        .map(|(_, _, t)| t)
}

// One versioned cursor per store. Only advance after all CAS writes succeeded;
// a crash can replay a batch, but cannot replace terminal titles.
async fn batch(db: &SqlitePool) -> sqlx::Result<bool> {
    let after: String =
        sqlx::query_scalar("SELECT cursor FROM dispatch_title_repair WHERE version=1")
            .fetch_one(db)
            .await?;
    if after.is_empty() {
        return Ok(false);
    }
    let rows = sqlx::query_as::<_, (String, Option<String>)>(
        "SELECT s.id, CASE WHEN s.title_source IN ('placeholder','fallback') THEN
         (SELECT substr(m.content,1,2000) FROM messages m INDEXED BY messages_session_seq
          WHERE m.session_id=s.id AND m.role='user' ORDER BY m.seq LIMIT 1) END
         FROM sessions s WHERE s.id > ? AND s.id GLOB ? ORDER BY s.id LIMIT 16",
    )
    .bind(&after)
    .bind(format!("{SESSION_PREFIX}*"))
    .fetch_all(db)
    .await?;
    let more = rows.len() == 16;
    let mut next = String::new();
    for (id, prompt) in rows {
        if let Some(title) = prompt.and_then(|text| dispatch_title(&id, &text)) {
            compare_and_set_title(db, &id, &title, TITLE_SOURCE_GENERATED).await?;
        }
        if more {
            next = id;
        }
    }
    sqlx::query("UPDATE dispatch_title_repair SET cursor=? WHERE version=1 AND cursor=?")
        .bind(next)
        .bind(after)
        .execute(db)
        .await?;
    Ok(more)
}

#[test]
fn dot043_parallel_clauses_and_constraints() {
    let id = format!("{SESSION_PREFIX}synthetic");
    for (input, topic) in [
        ("原单续接，先同步主线、核对原分支、修复会话中断", "会话中断"),
        ("不要改权限但要修复登录超时", "登录超时"),
        ("排查上传进度回退不要改界面", "上传进度回退"),
        (
            "同步主线，核对原分支。下载进度，先到百分百再归零",
            "下载进度",
        ),
        (
            "先检查原分支并同步主线，授权回执核验 /tmp/hidden",
            "授权回执",
        ),
    ] {
        let title = dispatch_title(&id, input).expect("missing task");
        assert!(title.contains(topic), "{title}");
        assert!(!title.contains("hidden") && !title.contains("分支"));
        assert_eq!(
            normalize_generated_title(&title, input).as_ref(),
            Some(&title)
        );
    }
    assert!(dispatch_title(&id, "不要修复登录超时").is_none());
}

#[tokio::test]
async fn dot043_cursor_and_terminal_cas() {
    let db = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::raw_sql(
        "CREATE TABLE sessions(id TEXT PRIMARY KEY,title TEXT,title_source TEXT);
      CREATE TABLE messages(session_id TEXT,role TEXT,content TEXT,seq INTEGER);
      CREATE INDEX messages_session_seq ON messages(session_id,seq);
      CREATE TABLE dispatch_title_repair(version INTEGER PRIMARY KEY,cursor TEXT NOT NULL);
      INSERT INTO sessions VALUES('ordinary','kept','fallback');",
    )
    .execute(&db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO dispatch_title_repair VALUES(1,?)")
        .bind(SESSION_PREFIX)
        .execute(&db)
        .await
        .unwrap();
    for i in 0..19 {
        let id = format!("{SESSION_PREFIX}{i:02}");
        sqlx::query("INSERT INTO sessions VALUES(?,'old','fallback')")
            .bind(&id)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO messages VALUES(?,'user',?,1)")
            .bind(&id)
            .bind(if i == 0 {
                "继续"
            } else {
                "修复登录中断"
            })
            .execute(&db)
            .await
            .unwrap();
    }
    assert!(batch(&db).await.unwrap());
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM sessions WHERE title_source='generated'"
        )
        .fetch_one(&db)
        .await
        .unwrap(),
        15
    );
    let id = format!("{SESSION_PREFIX}18");
    let (repair, rename) = tokio::join!(
        batch(&db),
        sqlx::query("UPDATE sessions SET title='mine',title_source='manual' WHERE id=?")
            .bind(&id)
            .execute(&db)
    );
    rename.unwrap();
    assert!(!repair.unwrap());
    assert!(
        !compare_and_set_title(&db, &id, "late", TITLE_SOURCE_GENERATED)
            .await
            .unwrap()
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT title FROM sessions WHERE id=?")
            .bind(&id)
            .fetch_one(&db)
            .await
            .unwrap(),
        "mine"
    );
    sqlx::query("DROP TABLE messages")
        .execute(&db)
        .await
        .unwrap();
    repair_dispatch_titles(&db).await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM sessions WHERE title_source='fallback'")
            .fetch_one(&db)
            .await
            .unwrap(),
        2
    );
}

pub(crate) async fn repair_dispatch_titles(db: &SqlitePool) -> sqlx::Result<()> {
    sqlx::query("CREATE TABLE IF NOT EXISTS dispatch_title_repair(version INTEGER PRIMARY KEY,cursor TEXT NOT NULL)").execute(db).await?;
    if sqlx::query_scalar::<_, bool>("SELECT cursor='' FROM dispatch_title_repair WHERE version=1")
        .fetch_optional(db)
        .await?
        == Some(true)
    {
        return Ok(());
    }
    sqlx::query("INSERT OR IGNORE INTO dispatch_title_repair VALUES(1,?)")
        .bind(SESSION_PREFIX)
        .execute(db)
        .await?;
    batch(db).await?;
    Ok(())
}

// Complete just the visible pending rows before returning the first list.
// No event can race the UI listener installation. Continue the rest separately.
pub(crate) async fn repair_visible(db: &SqlitePool, ids: &[&str]) -> sqlx::Result<bool> {
    let cursor: Option<String> = sqlx::query_scalar(
        "SELECT cursor FROM dispatch_title_repair WHERE version=1 AND cursor<>''",
    )
    .fetch_optional(db)
    .await?;
    let Some(after) = cursor else {
        return Ok(false);
    };
    for &id in ids {
        if !is_pinned(id) || id <= after.as_str() {
            continue;
        }
        let prompt: Option<String> = sqlx::query_scalar("SELECT substr(content,1,2000) FROM messages INDEXED BY messages_session_seq WHERE session_id=? AND role='user' ORDER BY seq LIMIT 1").bind(id).fetch_optional(db).await?;
        if let Some(title) = prompt.and_then(|text| dispatch_title(id, &text)) {
            compare_and_set_title(db, id, &title, TITLE_SOURCE_GENERATED).await?;
        }
    }
    // No worker per query. Advance one indexed batch, resuming on the next
    // list refresh or startup. Visible rows have already been handled above.
    batch(db).await?;
    Ok(true)
}
