use async_trait::async_trait;
use codefactory_cloud_node::{FeishuGateway, OutboundMessage};
use reqwest::{multipart, Client};
use serde_json::{json, Value};
use std::{path::Path, time::{Duration, Instant}};
use tokio::sync::Mutex;

struct Token { value: String, expires_at: Instant }

pub struct FeishuHttpGateway {
    client: Client,
    app_id: String,
    credential: String,
    token: Mutex<Option<Token>>,
}

impl FeishuHttpGateway {
    pub fn new(app_id: String, credential: String) -> Result<Self, String> {
        Ok(Self { client: Client::builder().timeout(Duration::from_secs(60)).build().map_err(|e| e.to_string())?, app_id, credential, token: Mutex::new(None) })
    }

    async fn token(&self) -> Result<String, String> {
        let mut token = self.token.lock().await;
        if let Some(current) = token.as_ref().filter(|current| current.expires_at > Instant::now() + Duration::from_secs(60)) { return Ok(current.value.clone()); }
        let response: Value = self.client.post("https://open.feishu.cn/open-apis/auth/v3/tenant_access_token/internal")
            .json(&json!({"app_id": self.app_id, "app_secret": self.credential})).send().await.map_err(|e| e.to_string())?.json().await.map_err(|e| e.to_string())?;
        let value = response.get("tenant_access_token").and_then(Value::as_str).ok_or_else(|| format!("token response rejected: {}", response.get("msg").and_then(Value::as_str).unwrap_or("unknown")))?.to_owned();
        let expires = response.get("expire").and_then(Value::as_u64).unwrap_or(7200);
        *token = Some(Token { value: value.clone(), expires_at: Instant::now() + Duration::from_secs(expires) });
        Ok(value)
    }

    async fn send_json(&self, to: &str, msg_type: &str, content: Value) -> Result<(), String> {
        let token = self.token().await?;
        let response: Value = self.client.post("https://open.feishu.cn/open-apis/im/v1/messages?receive_id_type=open_id")
            .bearer_auth(token).json(&json!({"receive_id": to, "msg_type": msg_type, "content": content.to_string()})).send().await.map_err(|e| e.to_string())?.json().await.map_err(|e| e.to_string())?;
        if response.get("code").and_then(Value::as_i64).unwrap_or(-1) == 0 { Ok(()) } else { Err(format!("message rejected: {}", response.get("msg").and_then(Value::as_str).unwrap_or("unknown"))) }
    }

    async fn upload_file(&self, path: &Path) -> Result<String, String> {
        let token = self.token().await?;
        let bytes = tokio::fs::read(path).await.map_err(|e| e.to_string())?;
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("result.bin").to_owned();
        let form = multipart::Form::new().text("file_type", "stream").text("file_name", name.clone()).part("file", multipart::Part::bytes(bytes).file_name(name));
        let response: Value = self.client.post("https://open.feishu.cn/open-apis/im/v1/files").bearer_auth(token).multipart(form).send().await.map_err(|e| e.to_string())?.json().await.map_err(|e| e.to_string())?;
        response.pointer("/data/file_key").and_then(Value::as_str).map(str::to_owned).ok_or_else(|| format!("file upload rejected: {}", response.get("msg").and_then(Value::as_str).unwrap_or("unknown")))
    }
}

#[async_trait]
impl FeishuGateway for FeishuHttpGateway {
    async fn send(&self, message: &OutboundMessage) -> Result<(), String> {
        match message {
            OutboundMessage::Text { to, text } => self.send_json(to, "text", json!({"text": text})).await,
            OutboundMessage::RichText { to, content } => self.send_json(to, "post", serde_json::from_str(content).unwrap_or_else(|_| json!({"zh_cn":{"title":"CodeFactory","content":[[{"tag":"text","text":content}]]}}))).await,
            OutboundMessage::Card { to, content } => self.send_json(to, "interactive", serde_json::from_str(content).map_err(|e| e.to_string())?).await,
            OutboundMessage::File { to, path } => { let file_key = self.upload_file(path).await?; self.send_json(to, "file", json!({"file_key": file_key})).await }
            OutboundMessage::ApprovalCard { to, requester, first_message, requested_at } => self.send_json(to, "interactive", json!({"config":{"wide_screen_mode":true},"header":{"title":{"tag":"plain_text","content":"CodeFactory access request"}},"elements":[{"tag":"markdown","content":format!("Requester: {requester}\nMessage: {first_message}\nTime: {requested_at}")},{"tag":"action","actions":[{"tag":"button","text":{"tag":"plain_text","content":"Approve"},"type":"primary","value":{"action":"approve","requester":requester,"validity":"permanent"}},{"tag":"button","text":{"tag":"plain_text","content":"Reject"},"value":{"action":"reject","requester":requester}},{"tag":"button","text":{"tag":"plain_text","content":"Block"},"type":"danger","value":{"action":"block","requester":requester}}]}]})).await,
        }
    }

    async fn download_attachment(&self, message_id: &str, file_key: &str, destination: &Path) -> Result<(), String> {
        let token = self.token().await?;
        let url = format!("https://open.feishu.cn/open-apis/im/v1/messages/{message_id}/resources/{file_key}?type=file");
        let response = self.client.get(url).bearer_auth(token).send().await.map_err(|e| e.to_string())?.error_for_status().map_err(|e| e.to_string())?;
        tokio::fs::write(destination, response.bytes().await.map_err(|e| e.to_string())?).await.map_err(|e| e.to_string())
    }
}
