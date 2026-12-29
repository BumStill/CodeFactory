// SPDX-License-Identifier: Apache-2.0
//! Supplement to the executable-only history-session smoke, never an input-driven tool.
use crate::agent::{
    failover::{ActiveRouteState, EndpointHealthRegistry, RouteCandidate, RouteCandidatePlan},
    permission_gateway::DesktopPermissionGateway,
    persistence::{self, SqlitePersistence},
    tool_backend::DesktopToolBackend,
};
use crate::commands::chat::restart_smoke as chat;
use crate::storage::db::{close_and_release_files, connect};
use anyhow::{ensure, Context, Result};
use codefactory_agent_loop::{
    journal::{Persistence, TurnActivityUpdate},
    services::{PermissionGateway, PermissionOutcome},
    tool::{ToolBackend, ToolCtx, ToolExecutionStatus},
};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use uuid::Uuid;

pub(crate) const S: &str = "m1-synthetic";
pub(crate) const R: &str = "m1-root";
pub(crate) const ANSWER: &str = "Updated note.txt once. Verified the resulting bytes.";

fn directory(root: &Path) -> Result<PathBuf> {
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        ensure!(
            std::env::var_os(key).is_none(),
            "history fixture requires a clean Git environment ({key})"
        );
    }
    let id = root
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_prefix("codefactory-history-session-smoke-"))
        .context("not the history smoke")?;
    ensure!(Uuid::parse_str(id)?.to_string() == id);
    ensure!(root.parent() == Some(std::env::temp_dir().as_path()));
    ensure!(fs::symlink_metadata(root)?.is_dir());
    Ok(root.join("m1-restart"))
}

fn url(dir: &Path, name: &str) -> Result<String> {
    let path = dir.join(name);
    let p = path.to_str().context("non-Unicode synthetic path")?;
    ensure!(!p.contains('?') && !p.contains('#') && !p.contains('%'));
    Ok(format!("sqlite:{p}"))
}

// The existing seed-liveness worker creates fresh fixture state only.
pub(super) async fn seed(root: &Path) -> Result<()> {
    let dir = directory(root)?;
    fs::create_dir(&dir)?;
    let work = dir.join("work");
    fs::create_dir(&work)?;
    let db = connect(&url(&dir, "original.sqlite")?).await?;
    let result = Box::pin(chat::seed(&db, &work)).await;
    close_and_release_files(db).await;
    result
}

// Only run_parent, never a worker receiving a path, executes the fixed edit.
pub(super) async fn verify(root: &Path, seed_pid: u32) -> Result<Value> {
    let dir = directory(root)?;
    let work = dir.join("work");
    ensure!(fs::symlink_metadata(&dir)?.is_dir() && fs::symlink_metadata(&work)?.is_dir());
    let original = dir.join("original.sqlite");
    ensure!(fs::symlink_metadata(&original)?.is_file());
    fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(work.join("note.txt"))?
        .write_all(b"base")?;
    let source = url(&dir, "original.sqlite")?;
    let historical = url(&dir, "historical.sqlite")?;
    let db = connect(&source).await?;
    let first = Box::pin(chat::interrupt(&db, &work, seed_pid)).await;
    close_and_release_files(db).await;
    let first = first?;

    // The snapshot predates the boundary probe's synthetic response owner.
    // Require a complete, closed SQLite file; do not copy a live/WAL database.
    ensure!(!dir.join("original.sqlite-wal").try_exists()?);
    let copy = dir.join("historical.sqlite");
    {
        let mut dest = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&copy)?;
        let n = std::io::copy(&mut fs::File::open(&original)?, &mut dest)?;
        ensure!(n > 0 && n == fs::metadata(&original)?.len());
    }
    let db = connect(&source).await?;
    let probe = Box::pin(chat::boundary(&db, &first)).await;
    close_and_release_files(db).await;
    let probe = probe?;

    let db = connect(&historical).await?;
    let shifted = Box::pin(chat::historical_wait(&db, &first)).await;
    close_and_release_files(db).await;
    let due = shifted?;
    let db = connect(&historical).await?;
    let result = Box::pin(chat::wake(&db, &work, &first, due)).await;
    close_and_release_files(db).await;
    let wake = result?;
    let db = connect(&historical).await?;
    let result = Box::pin(chat::receipt(&db, &work, &first, probe, wake)).await;
    close_and_release_files(db).await;
    result
}

// A port that is bound but not listening may time out instead of refusing a
// connection. Own both ends and interrupt one identified, local HTTP response.
pub(crate) async fn offline_error() -> Result<String> {
    use std::error::Error;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let socket = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let base = format!("http://{}", socket.local_addr()?);
    let path = format!("/{}", Uuid::new_v4());
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .http1_only()
        .timeout(Duration::from_secs(10))
        .build()?;
    let interrupt = async {
        let (mut stream, peer) = socket.accept().await?;
        ensure!(peer.ip().is_loopback());
        let mut request = [0u8; 2048];
        let mut n = 0;
        while !request[..n].ends_with(b"\r\n\r\n") {
            let count = stream.read(&mut request[n..]).await?;
            ensure!(count > 0, "incomplete local request");
            n += count;
        }
        ensure!(request[..n].starts_with(format!("GET {path} HTTP/1.1\r\n").as_bytes()));
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Len").await?;
        stream.shutdown().await?;
        Ok::<_, anyhow::Error>(())
    };
    let request = client.get(format!("{base}{path}")).send();
    let (sent, response) = tokio::time::timeout(Duration::from_secs(12), async {
        tokio::join!(interrupt, request)
    })
    .await?;
    sent?;
    let err = response.err().context("incomplete headers accepted")?;
    ensure!(err.status().is_none() && !err.is_timeout() && !err.is_connect());
    let mut cause = err.source();
    let mut incomplete = false;
    while let Some(c) = cause {
        incomplete |= c
            .downcast_ref::<hyper::Error>()
            .is_some_and(|e| e.is_incomplete_message());
        cause = c.source();
    }
    ensure!(incomplete, "expected a typed incomplete HTTP response");
    let failure = crate::agent::model_transport::classify_adapter_error(err.into());
    let reason = failure.message();
    ensure!(reason.starts_with(crate::agent::failover::TRANSIENT_IO));
    let route = ActiveRouteState::from_plan_with_health(
        RouteCandidatePlan::new(RouteCandidate {
            endpoint_name: "m1-loopback".into(),
            model_id: "synthetic-model".into(),
            base_url: base,
            credential_ref: None,
            legacy_inline_api_key: Some("synthetic".into()),
            supports_vision: false,
            api_style: crate::config::settings::ApiStyle::Openai,
        }),
        EndpointHealthRegistry::new(Duration::from_secs(60)),
    );
    ensure!(!route
        .model_wait_error("unexpected EOF")
        .contains("transient_endpoints"));
    let error = route.model_wait_error(reason);
    ensure!(error.contains("transient_endpoints"));
    Ok(error)
}

fn journal(db: &SqlitePool) -> SqlitePersistence {
    SqlitePersistence {
        db: db.clone(),
        session_id: S.into(),
        anonymous: false,
    }
}

// The real loop projects activity before sending its next request. Binding
// alone does not move a waiting chat_turn_state to active.
pub(crate) async fn active(db: &SqlitePool) -> Result<()> {
    let revision = journal(db)
        .update_turn_activity(&TurnActivityUpdate {
            root_turn_id: R.into(),
            phase: "working".into(),
            status: "active".into(),
            recent_activity_kind: "model".into(),
            recent_activity_label: "M1 synthetic request".into(),
            waiting_reason: None,
            terminal_reason: None,
        })
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    ensure!(revision > 0);
    Ok(())
}

pub(crate) async fn edit(
    db: &SqlitePool,
    work: &Path,
    ctl: &crate::ChatRunControl,
    replay: bool,
) -> Result<()> {
    ensure!(crate::session_executor_run(S).as_deref() == Some(ctl.run_instance_id.as_str()));
    ensure!(
        fs::symlink_metadata(work)?.is_dir()
            && fs::symlink_metadata(work.join("note.txt"))?.is_file()
    );
    let settings = Arc::new(tokio::sync::RwLock::new(
        crate::config::settings::Settings::default(),
    ));
    let tools = DesktopToolBackend {
        app: None,
        db: db.clone(),
        mcp_manager: Arc::new(crate::mcp::McpManager::new()),
        settings: settings.clone(),
        mcp_tool_names: Default::default(),
    };
    let gateway = DesktopPermissionGateway {
        settings,
        db: db.clone(),
        session_id: S.into(),
        root_turn_id: Some(R.into()),
        task_id: None,
        mutation_permit: None,
        anonymous: false,
        events: Arc::new(codefactory_agent_loop::events::CollectingEventSink::new()),
        pending_permissions: Default::default(),
        cancel: Some(ctl.cancel.clone()),
        browser_read_granted: false,
        browser_act_granted: Default::default(),
    };
    let mut args = json!({"path":"note.txt","old_string":"base","new_string":"base+ok"});
    if replay {
        args["replace_all"] = false.into();
    }
    let call = codefactory_agent_loop::types::ToolCall {
        id: (if replay { "repeat" } else { "once" }).into(),
        r#type: "function".into(),
        function: crate::openrouter::types::FunctionCall {
            name: "edit_file".into(),
            arguments: args.to_string(),
        },
    };
    let ctx = ToolCtx {
        working_directory: work.to_owned(),
        session_id: Some(S.into()),
        root_turn_id: Some(R.into()),
        trajectory_session_id: Some(S.into()),
        ..Default::default()
    };
    let log = journal(db);
    persistence::with_write_owner(Some(&ctl.cancel), async {
        let msg = log
            .persist_message(
                "assistant",
                "",
                None,
                None,
                Some(std::slice::from_ref(&call)),
                None,
                None,
                None,
                None,
            )
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?
            .context("missing tool declaration")?;
        log.record_tool_call_started(&msg, &call)
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        ensure!(tools.admission_denial(&call, &args, &ctx).await.is_none());
        let decision = tokio::time::timeout(
            Duration::from_secs(5),
            gateway.authorize(&call, &args, None),
        )
        .await?;
        ensure!(
            matches!(decision, PermissionOutcome::Allow),
            "edit not authorized"
        );
        log.tool_execution_started_at_ms(&call, chrono::Utc::now().timestamp_millis() as u64)
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let out = tools
            .dispatch_classified(&call, &args, &ctx)
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        ensure!(out.status == ToolExecutionStatus::Done);
        let meta = out.metadata.as_ref().context("missing write receipt")?;
        ensure!((meta["receipt_replayed"] == true) == replay);
        log.record_tool_call_receipt(&call, "done", Some(&out.content), None, 1, Some(meta))
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        ensure!(fs::read(work.join("note.txt"))? == b"base+ok");
        Ok(())
    })
    .await
}

pub(crate) async fn answer(db: &SqlitePool) -> Result<String> {
    journal(db)
        .persist_message(
            "assistant",
            ANSWER,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?
        .context("missing synthetic response")
}
