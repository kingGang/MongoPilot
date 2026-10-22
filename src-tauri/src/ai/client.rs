//! Provider-neutral contracts. Protocol adapters live in `providers`.
use crate::error::AppError;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ApiProtocol {
    Anthropic,
    Responses,
    ChatCompletions,
}
fn default_tokens() -> u32 {
    4096
}
fn default_timeout() -> u64 {
    90
}
fn default_context_window() -> u32 {
    65536
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AiConfig {
    pub provider: String,
    pub api_key: String,
    pub model: String,
    pub base_url: Option<String>,
    pub temperature: Option<f64>,
    #[serde(default)]
    pub protocol: Option<ApiProtocol>,
    #[serde(default = "default_tokens")]
    pub max_output_tokens: u32,
    #[serde(default = "default_timeout")]
    pub request_timeout_secs: u64,
    /// User-configured model window; unknown/custom models must not inherit a guessed catalog value.
    #[serde(default = "default_context_window")]
    pub context_window_tokens: u32,
}
impl AiConfig {
    pub fn protocol(&self) -> ApiProtocol {
        self.protocol.unwrap_or(match self.provider.as_str() {
            "claude" => ApiProtocol::Anthropic,
            "openai" => ApiProtocol::Responses,
            _ => ApiProtocol::ChatCompletions,
        })
    }
    pub fn validate(&self, require_model: bool) -> Result<(), AppError> {
        if !matches!(self.provider.as_str(), "claude" | "openai" | "custom") {
            return Err(AppError::InvalidInput("不支持的 AI 提供商".into()));
        }
        if require_model && self.model.trim().is_empty() {
            return Err(AppError::InvalidInput("请填写模型 ID".into()));
        }
        if self.provider != "custom" && self.api_key.trim().is_empty() {
            return Err(AppError::InvalidInput("请填写 API Key".into()));
        }
        if !(128..=32768).contains(&self.max_output_tokens)
            || !(10..=300).contains(&self.request_timeout_secs)
        {
            return Err(AppError::InvalidInput(
                "输出上限需为 128–32768 tokens，请求超时需为 10–300 秒".into(),
            ));
        }
        if !(8192..=2_000_000).contains(&self.context_window_tokens)
            || self.max_output_tokens + 2048 >= self.context_window_tokens
        {
            return Err(AppError::InvalidInput(
                "上下文窗口需为 8192–2000000 tokens，且须大于输出上限加 2048".into(),
            ));
        }
        if self
            .temperature
            .is_some_and(|t| !t.is_finite() || !(0.0..=2.0).contains(&t))
        {
            return Err(AppError::InvalidInput(
                "Temperature 需为 0–2，或留空使用模型默认值".into(),
            ));
        }
        if self.provider == "custom"
            && self
                .base_url
                .as_deref()
                .is_none_or(|url| url.trim().is_empty())
        {
            return Err(AppError::InvalidInput("请填写自定义 Base URL".into()));
        }
        let url = reqwest::Url::parse(self.base())
            .map_err(|_| AppError::InvalidInput("Base URL 无效".into()))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || url.query().is_some()
        {
            return Err(AppError::InvalidInput(
                "Base URL 仅支持 HTTP/HTTPS，请通过 API Key 字段配置凭证".into(),
            ));
        }
        Ok(())
    }
    pub fn base(&self) -> &str {
        self.base_url
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(if self.provider == "claude" {
                "https://api.anthropic.com/v1"
            } else {
                "https://api.openai.com/v1"
            })
            .trim()
            .trim_end_matches('/')
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub input: Value,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderItems {
    pub protocol: ApiProtocol,
    pub items: Vec<Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentMessage {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cacheable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Opaque provider continuation items, including encrypted reasoning state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_items: Option<ProviderItems>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    /// Local routing metadata, never forwarded as a provider message field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_scope: Option<String>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AiTurn {
    pub text: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub usage: TokenUsage,
    pub streaming: bool,
    pub provider_items: Option<ProviderItems>,
}
pub async fn chat_turn(
    config: &AiConfig,
    messages: &[AgentMessage],
    tools: &[ToolDef],
) -> Result<AiTurn, AppError> {
    super::providers::stream_turn(
        config,
        messages,
        tools,
        None,
        &tokio_util::sync::CancellationToken::new(),
        &|_| {},
    )
    .await
}
pub async fn chat_completion(
    config: &AiConfig,
    messages: &[ChatMessage],
) -> Result<String, AppError> {
    let messages: Vec<_> = messages
        .iter()
        .map(|m| AgentMessage {
            role: m.role.clone(),
            content: Some(m.content.clone()),
            ..Default::default()
        })
        .collect();
    Ok(chat_turn(config, &messages, &[])
        .await?
        .text
        .unwrap_or_default())
}
