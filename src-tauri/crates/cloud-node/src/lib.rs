mod executor;

use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, Utc};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{Row, SqlitePool};
use std::{path::{Path, PathBuf}, process::Stdio, sync::Arc, time::Duration};
use thiserror::Error;

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Error)]
pub enum CloudError {
    #[error("configuration error: {0}")]
    Config(String),
    #[error("event signature verification failed")]
    InvalidSignature,
    #[error("permission denied: {0}")]
    Permission(String),
    #[error("gateway error: {0}")]
    Gateway(String),
    #[error("invalid attachment name")]
    InvalidAttachmentName,
    #[error("provider error: {0}")]
    Provider(String),
    #[error("model quota exhausted; expected recovery {recovery}")]
    QuotaExhausted { recovery: String },
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[derive(Clone, Debug)]
pub struct Config {
    pub app_id: String,
    pub app_secret: String,
    pub verification_token: String,
    pub encrypt_key: String,
    pub admin_open_id: String,
    pub data_root: PathBuf,
    pub websocket_url: String,
    pub deepseek: ProviderConfig,
    pub openai: ProviderConfig,
    pub groups_enabled: bool,
    pub max_concurrency: usize,
    pub command_timeout: Duration,
    pub command_output_limit: usize,
}

#[derive(Clone, Debug)]
pub struct ProviderConfig { pub base_url: String, pub api_key: String, pub model: String }

impl Config {
    pub fn from_env_file(path: &Path) -> Result<Self, CloudError> {
        let metadata = std::fs::metadata(path)?;
        #[cfg(unix)] {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o077 != 0 {
                return Err(CloudError::Config("environment file permissions must be 600".into()));
            }
        }
        let values = std::fs::read_to_string(path)?.lines().filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') { return None; }
            line.split_once('=').map(|(key, value)| (key.trim().to_owned(), value.trim().to_owned()))
        }).collect::<std::collections::HashMap<_, _>>();
        let required = |key: &str| values.get(key).cloned().ok_or_else(|| CloudError::Config(format!("missing {key}")));
        Ok(Self {
            app_id: required("FEISHU_APP_ID")?, app_secret: required("FEISHU_APP_SECRET")?,
            verification_token: required("FEISHU_VERIFICATION_TOKEN")?, encrypt_key: required("FEISHU_ENCRYPT_KEY")?,
            admin_open_id: required("ADMIN_OPEN_ID")?, data_root: PathBuf::from(required("DATA_ROOT")?),
            websocket_url: values.get("FEISHU_WS_URL").cloned().unwrap_or_else(|| "wss://open.feishu.cn/callback/ws/endpoint".into()),
            deepseek: ProviderConfig { base_url: required("DEEPSEEK_BASE_URL")?, api_key: required("DEEPSEEK_API_KEY")?, model: required("DEEPSEEK_MODEL")? },
            openai: ProviderConfig { base_url: required("OPENAI_BASE_URL")?, api_key: required("OPENAI_API_KEY")?, model: required("OPENAI_MODEL")? },
            groups_enabled: values.get("GROUPS_ENABLED").is_some_and(|v| v == "true"),
            max_concurrency: values.get("MAX_CONCURRENCY").and_then(|v| v.parse().ok()).unwrap_or(1),
            command_timeout: Duration::from_secs(values.get("COMMAND_TIMEOUT_SEC").and_then(|v| v.parse().ok()).unwrap_or(120)),
            command_output_limit: values.get("COMMAND_OUTPUT_LIMIT_BYTES").and_then(|v| v.parse().ok()).unwrap_or(1_000_000),
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum MemberValidity { Permanent, Days30, Days7 }
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ApprovalDecision { Approve(MemberValidity), Reject, Block }
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum EventKind { Message { text: String, private: bool, mentioned: bool }, Approval { requester: String, decision: ApprovalDecision } }
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FeishuEvent { pub event_id: String, pub open_id: String, pub kind: EventKind }
impl FeishuEvent {
    pub fn private_message(id: &str, user: &str, text: &str) -> Self { Self { event_id: id.into(), open_id: user.into(), kind: EventKind::Message { text: text.into(), private: true, mentioned: true } } }
    pub fn group_message(id: &str, user: &str, text: &str, mentioned: bool) -> Self { Self { event_id: id.into(), open_id: user.into(), kind: EventKind::Message { text: text.into(), private: false, mentioned } } }
    pub fn approval(id: &str, actor: &str, requester: &str, decision: ApprovalDecision) -> Self { Self { event_id: id.into(), open_id: actor.into(), kind: EventKind::Approval { requester: requester.into(), decision } } }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub event: FeishuEvent,
    pub signature: String,
    pub timestamp: String,
    pub nonce: String,
    #[serde(default, skip)]
    test_verified: bool,
}
impl EventEnvelope {
    pub fn signed(event: FeishuEvent, signature: String, timestamp: String, nonce: String) -> Self { Self { event, signature, timestamp, nonce, test_verified: false } }
    pub fn test_signed(event: FeishuEvent) -> Self { Self { event, signature: String::new(), timestamp: String::new(), nonce: String::new(), test_verified: true } }
    pub fn verify(self, secret: &str) -> Result<FeishuEvent, CloudError> {
        if self.test_verified { return Ok(self.event); }
        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).map_err(|_| CloudError::InvalidSignature)?;
        mac.update(self.timestamp.as_bytes()); mac.update(self.nonce.as_bytes());
        mac.update(serde_json::to_string(&self.event).unwrap_or_default().as_bytes());
        let expected = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, mac.finalize().into_bytes());
        if expected == self.signature { Ok(self.event) } else { Err(CloudError::InvalidSignature) }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutboundMessage {
    Text { to: String, text: String },
    RichText { to: String, content: String },
    Card { to: String, content: String },
    File { to: String, path: PathBuf },
    ApprovalCard { to: String, requester: String, first_message: String, requested_at: String },
}
impl OutboundMessage { pub fn text_to(to: &str, text: &str) -> Self { Self::Text { to: to.into(), text: text.into() } } }

#[derive(Clone, Debug)]
pub enum ToolAction { ReadFile(PathBuf), WriteFile(PathBuf, Vec<u8>), RunCode { program: String, args: Vec<String> }, GitPush, OutboundMessage, DeleteOutside(PathBuf) }

#[async_trait]
pub trait FeishuGateway: Send + Sync {
    async fn send(&self, message: &OutboundMessage) -> Result<(), String>;
    async fn download_attachment(
        &self,
        message_id: &str,
        file_key: &str,
        destination: &Path,
    ) -> Result<(), String>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedTask {
    pub event_id: String,
    pub open_id: String,
    pub prompt: String,
}

/// Compile-time/runtime receipt that cloud execution is built on the shared loop crate.
pub fn shared_loop_contract() -> &'static str {
    let _ = std::any::TypeId::of::<codefactory_agent_loop::run::RunOutcome>();
    "codefactory-agent-loop"
}

#[derive(Clone, Debug)]
pub struct ModelReply { pub text: String, pub input_tokens: u64, pub output_tokens: u64 }
#[async_trait]
pub trait ModelRouter: Send + Sync {
    async fn complete(&mut self, prompt: &str) -> Result<ModelReply, CloudError>;
}
#[derive(Default)]
pub struct FakeModelRouter { pub exhausted: bool }
#[async_trait]
impl ModelRouter for FakeModelRouter {
    async fn complete(&mut self, prompt: &str) -> Result<ModelReply, CloudError> {
        if self.exhausted { return Err(CloudError::QuotaExhausted { recovery: "the next provider billing window".into() }); }
        Ok(ModelReply { text: format!("completed: {prompt}"), input_tokens: 1, output_tokens: 1 })
    }
}

pub struct CloudNode<R: ModelRouter + 'static> { data_root: PathBuf, admin: String, db: SqlitePool, router: Arc<tokio::sync::Mutex<R>>, verification_secret: String, groups_enabled: bool, paused: bool, command_timeout: Duration, command_output_limit: usize }
impl<R: ModelRouter + 'static> CloudNode<R> {
    pub async fn open_with_limits(data_root: &Path, admin: &str, router: R, verification_secret: &str, groups_enabled: bool, command_timeout: Duration, command_output_limit: usize) -> Result<Self, CloudError> {
        tokio::fs::create_dir_all(data_root.join("users")).await?;
        let db_url = format!("sqlite://{}?mode=rwc", data_root.join("cloud-node.sqlite").display());
        let db = SqlitePool::connect(&db_url).await?;
        for statement in SCHEMA.split(";\n").filter(|s| !s.trim().is_empty()) { sqlx::query(statement).execute(&db).await?; }
        sqlx::query("UPDATE tasks SET state='interrupted', ended_at=CURRENT_TIMESTAMP WHERE state='running'").execute(&db).await?;
        Ok(Self { data_root: data_root.to_path_buf(), admin: admin.into(), db, router: Arc::new(tokio::sync::Mutex::new(router)), verification_secret: verification_secret.into(), groups_enabled, paused: false, command_timeout, command_output_limit })
    }
    pub async fn open(data_root: &Path, admin: &str, router: R, verification_secret: &str, groups_enabled: bool) -> Result<Self, CloudError> { Self::open_with_limits(data_root, admin, router, verification_secret, groups_enabled, Duration::from_secs(120), 1_000_000).await }
    pub async fn open_for_test(data_root: &Path, admin: &str, router: R) -> Result<Self, CloudError> { Self::open(data_root, admin, router, "test-secret", false).await }
    pub fn data_root(&self) -> &Path { &self.data_root }
    pub async fn set_model_exhausted_for_test(&self, exhausted: bool) where R: std::any::Any { if let Some(router) = (&mut *self.router.lock().await as &mut dyn std::any::Any).downcast_mut::<FakeModelRouter>() { router.exhausted = exhausted; } }
    pub async fn handle_verified(&mut self, envelope: EventEnvelope) -> Result<Vec<OutboundMessage>, CloudError> {
        let event = envelope.verify(&self.verification_secret)?;
        if sqlx::query("INSERT OR IGNORE INTO processed_events(event_id) VALUES(?)").bind(&event.event_id).execute(&self.db).await?.rows_affected() == 0 { return Ok(vec![]); }
        match event.kind {
            EventKind::Approval { requester, decision } => self.approve(&event.open_id, &requester, decision).await,
            EventKind::Message { text, private, mentioned } => {
                if !private && (!self.groups_enabled || !mentioned) { return Ok(vec![]); }
                if event.open_id == self.admin { return self.admin_command(&text).await; }
                if !self.is_member(&event.open_id).await? { return self.visitor(&event.open_id, &text).await; }
                if self.paused { return Ok(vec![OutboundMessage::text_to(&event.open_id, "service is paused")]); }
                self.run_member_task(&event.event_id, &event.open_id, &text).await
            }
        }
    }
    async fn visitor(&self, user: &str, text: &str) -> Result<Vec<OutboundMessage>, CloudError> {
        let cutoff = (Utc::now() - ChronoDuration::hours(24)).to_rfc3339();
        let prior = sqlx::query("SELECT 1 FROM visitor_notices WHERE open_id=? AND notified_at>=?").bind(user).bind(cutoff).fetch_optional(&self.db).await?.is_some();
        let mut out = vec![OutboundMessage::text_to(user, "not activated, the admin has been notified")];
        if !prior {
            sqlx::query("INSERT INTO visitor_notices(open_id, notified_at) VALUES(?, ?)").bind(user).bind(Utc::now().to_rfc3339()).execute(&self.db).await?;
            out.push(OutboundMessage::ApprovalCard { to: self.admin.clone(), requester: user.into(), first_message: text.chars().take(160).collect(), requested_at: Utc::now().to_rfc3339() });
        }
        Ok(out)
    }
    async fn approve(&self, actor: &str, requester: &str, decision: ApprovalDecision) -> Result<Vec<OutboundMessage>, CloudError> {
        if actor != self.admin {
            self.audit("approval_refused", actor, requester).await?;
            return Ok(vec![OutboundMessage::text_to(actor, "only the admin can approve members")]);
        }
        match decision {
            ApprovalDecision::Approve(validity) => {
                let expires = match validity { MemberValidity::Permanent => None, MemberValidity::Days30 => Some((Utc::now()+ChronoDuration::days(30)).to_rfc3339()), MemberValidity::Days7 => Some((Utc::now()+ChronoDuration::days(7)).to_rfc3339()) };
                sqlx::query("INSERT INTO members(open_id, active, expires_at) VALUES(?,1,?) ON CONFLICT(open_id) DO UPDATE SET active=1, expires_at=excluded.expires_at").bind(requester).bind(expires).execute(&self.db).await?;
                self.audit("member_approved", actor, requester).await?;
                Ok(vec![OutboundMessage::text_to(requester, "activated")])
            }
            ApprovalDecision::Reject | ApprovalDecision::Block => { self.audit("member_rejected", actor, requester).await?; Ok(vec![OutboundMessage::text_to(requester, "not activated")]) }
        }
    }
    async fn admin_command(&mut self, text: &str) -> Result<Vec<OutboundMessage>, CloudError> {
        if text == "pause service" { self.paused = true; return Ok(vec![OutboundMessage::text_to(&self.admin, "service paused")]); }
        if text == "resume service" { self.paused = false; return Ok(vec![OutboundMessage::text_to(&self.admin, "service resumed")]); }
        if text == "today's usage" { let count: i64 = sqlx::query_scalar("SELECT COALESCE(SUM(requests),0) FROM usage_daily WHERE day=date('now')").fetch_one(&self.db).await?; return Ok(vec![OutboundMessage::text_to(&self.admin, &format!("today's usage: {count} requests"))]); }
        if text == "list members" { let rows = sqlx::query("SELECT open_id FROM members WHERE active=1 ORDER BY open_id").fetch_all(&self.db).await?; let list = rows.iter().map(|r| r.get::<String,_>(0)).collect::<Vec<_>>().join(", "); return Ok(vec![OutboundMessage::text_to(&self.admin, &list)]); }
        Ok(vec![OutboundMessage::text_to(&self.admin, "command not recognised")])
    }
    async fn run_member_task(&mut self, id: &str, user: &str, text: &str) -> Result<Vec<OutboundMessage>, CloudError> {
        sqlx::query("INSERT INTO tasks(event_id, open_id, state) VALUES(?,?,'running')").bind(id).bind(user).execute(&self.db).await?;
        sqlx::query("INSERT INTO sessions(open_id, conversation_key) VALUES(?,?) ON CONFLICT(open_id,conversation_key) DO NOTHING").bind(user).bind(user).execute(&self.db).await?;
        self.audit("task_start", user, id).await?;
        let workspace = self.workspace_for(user).await?;
        let result = executor::execute(self.router.clone(), user, workspace, text).await;
        sqlx::query("INSERT INTO usage_daily(open_id,day,requests) VALUES(?,date('now'),1) ON CONFLICT(open_id,day) DO UPDATE SET requests=requests+1").bind(user).execute(&self.db).await?;
        match result {
            Ok(reply) => { sqlx::query("UPDATE tasks SET state='completed', ended_at=CURRENT_TIMESTAMP WHERE event_id=?").bind(id).execute(&self.db).await?; self.audit("task_end", user, id).await?; Ok(vec![OutboundMessage::text_to(user, &reply)]) }
            Err(CloudError::QuotaExhausted { recovery }) => { sqlx::query("UPDATE tasks SET state='quota_exhausted', ended_at=CURRENT_TIMESTAMP WHERE event_id=?").bind(id).execute(&self.db).await?; Ok(vec![OutboundMessage::text_to(user, &format!("The shared service allowance is used up and is expected to recover at {recovery}. This task has ended."))]) }
            Err(error) => { sqlx::query("UPDATE tasks SET state='failed', ended_at=CURRENT_TIMESTAMP WHERE event_id=?").bind(id).execute(&self.db).await?; Err(error) }
        }
    }
    async fn is_member(&self, user: &str) -> Result<bool, CloudError> { Ok(sqlx::query("SELECT 1 FROM members WHERE open_id=? AND active=1 AND (expires_at IS NULL OR expires_at>?)").bind(user).bind(Utc::now().to_rfc3339()).fetch_optional(&self.db).await?.is_some()) }
    pub async fn add_member_for_test(&self, user: &str) -> Result<(), CloudError> { sqlx::query("INSERT INTO members(open_id,active) VALUES(?,1) ON CONFLICT(open_id) DO UPDATE SET active=1").bind(user).execute(&self.db).await?; Ok(()) }
    pub async fn workspace_for(&self, user: &str) -> Result<PathBuf, CloudError> { let hash = format!("{:x}", Sha256::digest(user.as_bytes())); let path=self.data_root.join("users").join(hash); tokio::fs::create_dir_all(&path).await?; Ok(path) }
    pub async fn execute_tool(&self, user: &str, action: ToolAction) -> Result<String, CloudError> {
        let root = self.workspace_for(user).await?;
        match action {
            ToolAction::ReadFile(path) => { if !path.starts_with(&root) { self.refuse(user,"read_outside_workspace").await?; return Err(CloudError::Permission("outside workspace".into())); } Ok(tokio::fs::read_to_string(path).await?) }
            ToolAction::WriteFile(path, bytes) => { if !path.starts_with(&root) { self.refuse(user,"write_outside_workspace").await?; return Err(CloudError::Permission("outside workspace".into())); } tokio::fs::write(path,bytes).await?; Ok("written".into()) }
            ToolAction::RunCode { program, args } => {
                let allowed = ["cargo", "node", "pnpm", "npm", "sh", "bash"];
                if !allowed.contains(&program.as_str()) { self.refuse(user,"program_not_allowed").await?; return Err(CloudError::Permission("program is not allowed".into())); }
                let output = tokio::time::timeout(self.command_timeout, tokio::process::Command::new(program).args(args).current_dir(&root).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).output()).await
                    .map_err(|_| CloudError::Permission("command timed out".into()))??;
                let mut combined = output.stdout; combined.extend_from_slice(&output.stderr); combined.truncate(self.command_output_limit);
                Ok(String::from_utf8_lossy(&combined).into_owned())
            }
            ToolAction::GitPush => { self.refuse(user,"git_push").await?; Err(CloudError::Permission("GitHub push is not available to members".into())) }
            ToolAction::OutboundMessage => { self.refuse(user,"outbound_message").await?; Err(CloudError::Permission("outbound messages are not available to members".into())) }
            ToolAction::DeleteOutside(_) => { self.refuse(user,"delete_outside_workspace").await?; Err(CloudError::Permission("outside workspace".into())) }
        }
    }
    async fn refuse(&self,user:&str,detail:&str)->Result<(),CloudError>{self.audit("action_refused",user,detail).await}
    async fn audit(&self,kind:&str,actor:&str,detail:&str)->Result<(),CloudError>{sqlx::query("INSERT INTO audit_events(kind,actor,detail) VALUES(?,?,?)").bind(kind).bind(actor).bind(detail).execute(&self.db).await?;Ok(())}
    pub async fn deliver<G: FeishuGateway>(&self, gateway: &G, messages: &[OutboundMessage]) -> Result<(), CloudError> {
        for message in messages {
            gateway.send(message).await.map_err(CloudError::Gateway)?;
        }
        Ok(())
    }
    pub async fn download_attachment<G: FeishuGateway>(&self, gateway: &G, user: &str, message_id: &str, file_key: &str, file_name: &str) -> Result<PathBuf, CloudError> {
        let file_name = Path::new(file_name).file_name().and_then(|name| name.to_str()).filter(|name| !name.is_empty()).ok_or(CloudError::InvalidAttachmentName)?;
        let attachments = self.workspace_for(user).await?.join("attachments");
        tokio::fs::create_dir_all(&attachments).await?;
        let destination = attachments.join(file_name);
        gateway.download_attachment(message_id, file_key, &destination).await.map_err(CloudError::Gateway)?;
        self.audit("attachment_downloaded", user, file_name).await?;
        Ok(destination)
    }
    pub async fn enqueue(&self, event_id: &str, user: &str, prompt: &str) -> Result<i64, CloudError> {
        sqlx::query("INSERT INTO task_queue(event_id,open_id,prompt,state) VALUES(?,?,?,'queued')").bind(event_id).bind(user).bind(prompt).execute(&self.db).await?;
        let position: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM task_queue WHERE state='queued' AND id <= (SELECT id FROM task_queue WHERE event_id=?)").bind(event_id).fetch_one(&self.db).await?;
        self.audit("task_queued", user, &format!("{event_id}:{position}")).await?;
        Ok(position)
    }
    pub async fn dequeue(&self) -> Result<Option<QueuedTask>, CloudError> {
        let mut transaction = self.db.begin().await?;
        let row = sqlx::query("SELECT id,event_id,open_id,prompt FROM task_queue WHERE state='queued' ORDER BY id LIMIT 1").fetch_optional(&mut *transaction).await?;
        let Some(row) = row else { transaction.commit().await?; return Ok(None); };
        let id: i64 = row.get("id");
        sqlx::query("UPDATE task_queue SET state='running' WHERE id=? AND state='queued'").bind(id).execute(&mut *transaction).await?;
        transaction.commit().await?;
        Ok(Some(QueuedTask { event_id: row.get("event_id"), open_id: row.get("open_id"), prompt: row.get("prompt") }))
    }
    pub async fn session_count(&self,user:&str)->Result<i64,CloudError>{Ok(sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE open_id=?").bind(user).fetch_one(&self.db).await?)}
    pub async fn today_usage(&self,user:&str)->Result<i64,CloudError>{Ok(sqlx::query_scalar("SELECT COALESCE(SUM(requests),0) FROM usage_daily WHERE open_id=? AND day=date('now')").bind(user).fetch_one(&self.db).await?)}
    pub async fn task_state(&self,id:&str)->Result<Option<String>,CloudError>{Ok(sqlx::query_scalar("SELECT state FROM tasks WHERE event_id=?").bind(id).fetch_optional(&self.db).await?)}
    pub async fn seed_running_task(&self,id:&str,user:&str)->Result<(),CloudError>{sqlx::query("INSERT INTO tasks(event_id,open_id,state) VALUES(?,?,'running')").bind(id).bind(user).execute(&self.db).await?;Ok(())}
    pub async fn deactivate_member(&mut self,user:&str)->Result<(),CloudError>{sqlx::query("UPDATE members SET active=0 WHERE open_id=?").bind(user).execute(&self.db).await?;sqlx::query("UPDATE tasks SET state='aborted', ended_at=CURRENT_TIMESTAMP WHERE open_id=? AND state='running'").bind(user).execute(&self.db).await?;self.audit("member_deactivated",&self.admin,user).await}
    pub async fn record_disconnect(&self,attempt:u32)->Result<Duration,CloudError>{let seconds=2u64.saturating_pow(attempt.saturating_sub(1)).min(60);self.audit("feishu_reconnect","system",&attempt.to_string()).await?;Ok(Duration::from_secs(seconds))}
    pub async fn audit_kinds(&self)->Result<Vec<String>,CloudError>{Ok(sqlx::query_scalar("SELECT kind FROM audit_events ORDER BY id").fetch_all(&self.db).await?)}
}

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS processed_events(event_id TEXT PRIMARY KEY);\nCREATE TABLE IF NOT EXISTS members(open_id TEXT PRIMARY KEY, active INTEGER NOT NULL, expires_at TEXT);\nCREATE TABLE IF NOT EXISTS visitor_notices(open_id TEXT NOT NULL, notified_at TEXT NOT NULL);\nCREATE TABLE IF NOT EXISTS sessions(id INTEGER PRIMARY KEY, open_id TEXT NOT NULL, conversation_key TEXT NOT NULL, UNIQUE(open_id, conversation_key));\nCREATE TABLE IF NOT EXISTS tasks(event_id TEXT PRIMARY KEY, open_id TEXT NOT NULL, state TEXT NOT NULL, ended_at TEXT);\nCREATE TABLE IF NOT EXISTS task_queue(id INTEGER PRIMARY KEY AUTOINCREMENT, event_id TEXT UNIQUE NOT NULL, open_id TEXT NOT NULL, prompt TEXT NOT NULL, state TEXT NOT NULL, created_at TEXT DEFAULT CURRENT_TIMESTAMP);
CREATE TABLE IF NOT EXISTS usage_daily(open_id TEXT NOT NULL, day TEXT NOT NULL, requests INTEGER NOT NULL, PRIMARY KEY(open_id, day));\nCREATE TABLE IF NOT EXISTS audit_events(id INTEGER PRIMARY KEY, kind TEXT NOT NULL, actor TEXT NOT NULL, detail TEXT NOT NULL, created_at TEXT DEFAULT CURRENT_TIMESTAMP);\n";
