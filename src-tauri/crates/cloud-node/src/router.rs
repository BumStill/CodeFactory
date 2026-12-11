use async_trait::async_trait;
use codefactory_cloud_node::{CloudError, ModelReply, ModelRouter, ProviderConfig};
use reqwest::Client;
use serde_json::{json, Value};
use std::time::Duration;

pub struct FixedModelRouter {
    client: Client,
    deepseek: ProviderConfig,
    openai: ProviderConfig,
}

impl FixedModelRouter {
    pub fn new(deepseek: ProviderConfig, openai: ProviderConfig) -> Result<Self, CloudError> {
        let client = Client::builder().timeout(Duration::from_secs(120)).build()
            .map_err(|error| CloudError::Config(error.to_string()))?;
        Ok(Self { client, deepseek, openai })
    }

    async fn request(&self, provider: &ProviderConfig, prompt: &str) -> Result<ModelReply, CloudError> {
        let endpoint = format!("{}/chat/completions", provider.base_url.trim_end_matches('/'));
        let response = self.client.post(endpoint)
            .bearer_auth(&provider.api_key)
            .json(&json!({"model": provider.model, "messages": [{"role": "user", "content": prompt}]}))
            .send().await.map_err(|error| CloudError::Provider(error.to_string()))?;
        let status = response.status();
        let body: Value = response.json().await.map_err(|error| CloudError::Provider(error.to_string()))?;
        if status.as_u16() == 402 || status.as_u16() == 429 || body.to_string().to_ascii_lowercase().contains("insufficient") {
            return Err(CloudError::QuotaExhausted { recovery: "the provider's next billing window".into() });
        }
        if !status.is_success() { return Err(CloudError::Provider(format!("provider returned {status}"))); }
        let text = body.pointer("/choices/0/message/content").and_then(Value::as_str)
            .ok_or_else(|| CloudError::Provider("provider response did not contain assistant text".into()))?;
        Ok(ModelReply {
            text: text.into(),
            input_tokens: body.pointer("/usage/prompt_tokens").and_then(Value::as_u64).unwrap_or(0),
            output_tokens: body.pointer("/usage/completion_tokens").and_then(Value::as_u64).unwrap_or(0),
        })
    }
}

#[async_trait]
impl ModelRouter for FixedModelRouter {
    async fn complete(&mut self, prompt: &str) -> Result<ModelReply, CloudError> {
        match self.request(&self.deepseek, prompt).await {
            Ok(reply) => Ok(reply),
            Err(first) => self.request(&self.openai, prompt).await.map_err(|second| match (&first, &second) {
                (CloudError::QuotaExhausted { .. }, CloudError::QuotaExhausted { .. }) => CloudError::QuotaExhausted { recovery: "the next shared provider billing window".into() },
                _ => CloudError::Provider(format!("both configured providers failed: {first}; {second}")),
            }),
        }
    }
}
