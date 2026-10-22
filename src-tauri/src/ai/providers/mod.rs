//! Streaming protocol adapters. No silent removal of tool capabilities.
mod stream;
#[cfg(test)]
pub(crate) mod tests;
use crate::{ai::client::*, error::AppError};
use futures::StreamExt;
use serde::Serialize;
use serde_json::{json, Value};
use std::{sync::OnceLock, time::Duration};
use stream::{Accumulator, SseDecoder};
use tokio_util::sync::CancellationToken;

fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("AI HTTP client")
    })
}
pub fn endpoint(config: &AiConfig, path: &str) -> String {
    let base = config.base();
    for suffix in ["/chat/completions", "/responses", "/messages", "/models"] {
        if let Some(root) = base.strip_suffix(suffix) {
            return format!("{root}/{path}");
        }
    }
    format!("{base}/{path}")
}
fn auth(request: reqwest::RequestBuilder, config: &AiConfig) -> reqwest::RequestBuilder {
    let request = request.header("content-type", "application/json");
    if config.protocol() == ApiProtocol::Anthropic {
        let request = request.header("anthropic-version", "2023-06-01");
        if config.api_key.is_empty() {
            request
        } else {
            request.header("x-api-key", &config.api_key)
        }
    } else if config.api_key.is_empty() {
        request
    } else {
        request.bearer_auth(&config.api_key)
    }
}
fn system_text(messages: &[AgentMessage]) -> String {
    messages
        .iter()
        .filter(|m| m.role == "system")
        .filter_map(|m| m.content.as_deref())
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub(crate) fn request_body(
    config: &AiConfig,
    messages: &[AgentMessage],
    tools: &[ToolDef],
    force_tool: Option<&str>,
) -> Value {
    let protocol = config.protocol();
    let mut body = json!({"model": config.model, "stream": true});
    if let Some(temperature) = config.temperature {
        body["temperature"] = json!(temperature);
    }
    match protocol {
        ApiProtocol::Responses => {
            let mut input = vec![];
            for m in messages.iter().filter(|m| m.role != "system") {
                if m.role == "tool" {
                    input.push(json!({"type": "function_call_output", "call_id": m.tool_call_id, "output": m.content.as_deref().unwrap_or("")}));
                } else if let Some(items) =
                    m.provider_items.as_ref().filter(|p| p.protocol == protocol)
                {
                    input.extend(items.items.clone());
                } else {
                    if let Some(content) = m.content.as_ref().filter(|s| !s.is_empty()) {
                        input.push(json!({"role": m.role, "content": content}));
                    }
                    for c in m.tool_calls.iter().flatten() {
                        input.push(json!({"type": "function_call", "call_id": c.id, "name": c.name, "arguments": c.input.to_string()}));
                    }
                }
            }
            body["input"] = json!(input);
            body["instructions"] = json!(system_text(messages));
            body["store"] = json!(false);
            body["include"] = json!(["reasoning.encrypted_content"]);
            body["max_output_tokens"] = json!(config.max_output_tokens);
            if !tools.is_empty() {
                body["tools"] = json!(tools.iter().map(|t| json!({"type": "function", "name": t.name, "description": t.description, "parameters": t.input_schema, "strict": false})).collect::<Vec<_>>());
            }
            if let Some(name) = force_tool {
                body["tool_choice"] = json!({"type": "function", "name": name});
            }
        }
        ApiProtocol::ChatCompletions => {
            let mut history = vec![json!({"role": "system", "content": system_text(messages)})];
            for m in messages.iter().filter(|m| m.role != "system") {
                if let Some(items) = m.provider_items.as_ref().filter(|p| p.protocol == protocol) {
                    history.extend(items.items.clone());
                    continue;
                }
                let mut item = json!({"role": m.role, "content": m.content});
                if m.role == "tool" {
                    item["tool_call_id"] = json!(m.tool_call_id);
                }
                if let Some(calls) = &m.tool_calls {
                    item["tool_calls"] = json!(calls.iter().map(|c| json!({"id": c.id, "type": "function", "function": {"name": c.name, "arguments": c.input.to_string()}})).collect::<Vec<_>>());
                }
                history.push(item);
            }
            body["messages"] = json!(history);
            body["max_tokens"] = json!(config.max_output_tokens);
            if !tools.is_empty() {
                body["tools"] = json!(tools.iter().map(|t| json!({"type": "function", "function": {"name": t.name, "description": t.description, "parameters": t.input_schema}})).collect::<Vec<_>>());
            }
            if let Some(name) = force_tool {
                body["tool_choice"] = json!({"type": "function", "function": {"name": name}});
            }
        }
        ApiProtocol::Anthropic => {
            let system: Vec<_> = messages
                .iter()
                .filter(|m| m.role == "system")
                .filter_map(|m| {
                    let text = m.content.as_ref()?;
                    let mut block = json!({"type": "text", "text": text});
                    if m.cacheable.unwrap_or(false) {
                        block["cache_control"] = json!({"type": "ephemeral"});
                    }
                    Some(block)
                })
                .collect();
            let mut history: Vec<Value> = vec![];
            for m in messages.iter().filter(|m| m.role != "system") {
                let (role, content) = if m.role == "tool" {
                    (
                        "user",
                        vec![
                            json!({"type": "tool_result", "tool_use_id": m.tool_call_id, "content": m.content.as_deref().unwrap_or(""), "is_error": m.is_error.unwrap_or(false)}),
                        ],
                    )
                } else if let Some(items) =
                    m.provider_items.as_ref().filter(|p| p.protocol == protocol)
                {
                    (m.role.as_str(), items.items.clone())
                } else {
                    let mut blocks = vec![];
                    if let Some(text) = m.content.as_ref().filter(|s| !s.is_empty()) {
                        blocks.push(json!({"type": "text", "text": text}));
                    }
                    for c in m.tool_calls.iter().flatten() {
                        blocks.push(json!({"type": "tool_use", "id": c.id, "name": c.name, "input": c.input}));
                    }
                    (m.role.as_str(), blocks)
                };
                if content.is_empty() {
                    continue;
                }
                if let Some(last) = history.last_mut().filter(|m| m["role"] == role) {
                    last["content"].as_array_mut().unwrap().extend(content);
                } else {
                    history.push(json!({"role": role, "content": content}));
                }
            }
            body["system"] = json!(system);
            body["messages"] = json!(history);
            body["max_tokens"] = json!(config.max_output_tokens);
            if !tools.is_empty() {
                body["tools"] = json!(tools.iter().map(|t| json!({"name": t.name, "description": t.description, "input_schema": t.input_schema})).collect::<Vec<_>>());
            }
            if let Some(name) = force_tool {
                body["tool_choice"] = json!({"type": "tool", "name": name});
            }
        }
    }
    body
}

pub async fn stream_turn(
    config: &AiConfig,
    messages: &[AgentMessage],
    tools: &[ToolDef],
    force_tool: Option<&str>,
    cancel: &CancellationToken,
    on_delta: &(dyn Fn(String) + Send + Sync),
) -> Result<AiTurn, AppError> {
    config.validate(true)?;
    let operation = async {
        let path = match config.protocol() {
            ApiProtocol::Responses => "responses",
            ApiProtocol::Anthropic => "messages",
            ApiProtocol::ChatCompletions => "chat/completions",
        };
        let response = auth(http_client().post(endpoint(config, path)), config)
            .json(&request_body(config, messages, tools, force_tool))
            .send()
            .await
            .map_err(|_| {
                AppError::Connection("AI_NETWORK_ERROR: 无法连接模型服务，请检查地址和网络".into())
            })?;
        let status = response.status();
        let streaming = response
            .headers()
            .get("content-type")
            .and_then(|h| h.to_str().ok())
            .is_some_and(|s| s.starts_with("text/event-stream"));
        if !status.is_success() {
            let bytes = read_bounded(response, 8192).await.unwrap_or_default();
            let detail = String::from_utf8_lossy(&bytes);
            let detail = if config.api_key.is_empty() {
                detail.to_string()
            } else {
                detail.replace(&config.api_key, "[redacted]")
            };
            return Err(AppError::Connection(format!(
                "AI_HTTP_{}: {}",
                status.as_u16(),
                detail.chars().take(600).collect::<String>()
            )));
        }
        let mut acc = Accumulator::new(config.protocol());
        if streaming {
            let mut decoder = SseDecoder::default();
            let mut chunks = response.bytes_stream();
            let mut total = 0;
            'stream: while let Some(chunk) =
                tokio::time::timeout(Duration::from_secs(30), chunks.next())
                    .await
                    .map_err(|_| {
                        AppError::Connection("AI_IDLE_TIMEOUT: 模型服务 30 秒没有返回数据".into())
                    })?
            {
                let chunk = chunk.map_err(|_| {
                    AppError::Connection("AI_STREAM_INTERRUPTED: 模型响应中断，请重试".into())
                })?;
                total += chunk.len();
                if total > 4 * 1024 * 1024 {
                    return Err(AppError::Connection(
                        "AI_RESPONSE_TOO_LARGE: 模型响应超过 4 MiB".into(),
                    ));
                }
                for data in decoder.push(&chunk)? {
                    if data.trim() == "[DONE]" {
                        break 'stream;
                    }
                    acc.event(
                        serde_json::from_str(&data).map_err(|_| {
                            AppError::Connection("AI_INVALID_STREAM: 无法解析 SSE 数据".into())
                        })?,
                        on_delta,
                    )?;
                    if config.protocol() != ApiProtocol::ChatCompletions && acc.is_done() {
                        break 'stream;
                    }
                }
            }
            for data in decoder.finish()? {
                if data.trim() != "[DONE]" && !acc.is_done() {
                    acc.event(
                        serde_json::from_str(&data).map_err(|_| {
                            AppError::Connection("AI_INVALID_STREAM: 最后一个事件无效".into())
                        })?,
                        on_delta,
                    )?;
                }
            }
        } else {
            let bytes = read_bounded(response, 4 * 1024 * 1024).await?;
            acc.complete(
                serde_json::from_slice(&bytes).map_err(|_| {
                    AppError::Connection("AI_INVALID_RESPONSE: 模型未返回有效 JSON".into())
                })?,
                on_delta,
            )?;
        }
        acc.finish(streaming)
    };
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(AppError::Connection("AI_CANCELLED: 已停止".into())),
        result = tokio::time::timeout(Duration::from_secs(config.request_timeout_secs), operation) =>
            result.unwrap_or_else(|_| Err(AppError::Connection("AI_REQUEST_TIMEOUT: 模型请求超时，请调整设置或重试".into()))),
    };
    result.map_err(|error| match error {
        AppError::Connection(message) if !config.api_key.is_empty() => {
            AppError::Connection(message.replace(&config.api_key, "[redacted]"))
        }
        other => other,
    })
}
async fn read_bounded(response: reqwest::Response, limit: usize) -> Result<Vec<u8>, AppError> {
    let mut stream = response.bytes_stream();
    let mut bytes = vec![];
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|_| AppError::Connection("AI_STREAM_INTERRUPTED: 响应中断".into()))?;
        if bytes.len() + chunk.len() > limit {
            return Err(AppError::Connection(
                "AI_RESPONSE_TOO_LARGE: 响应超过大小上限".into(),
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
}
pub async fn list_models(config: &AiConfig) -> Result<Vec<ModelInfo>, AppError> {
    config.validate(false)?;
    tokio::time::timeout(Duration::from_secs(20), async {
        let response = auth(http_client().get(endpoint(config, "models")), config)
            .send()
            .await
            .map_err(|_| AppError::Connection("模型列表请求失败，可手动填写 ID".into()))?;
        if !response.status().is_success() {
            return Err(AppError::Connection(format!(
                "模型列表接口返回 HTTP {}，可手动填写 ID",
                response.status().as_u16()
            )));
        }
        let value: Value = serde_json::from_slice(&read_bounded(response, 1024 * 1024).await?)
            .map_err(|_| AppError::Connection("模型列表不是有效 JSON".into()))?;
        Ok(value["data"]
            .as_array()
            .ok_or_else(|| AppError::Connection("服务未返回模型列表，可手动填写 ID".into()))?
            .iter()
            .filter_map(|item| {
                let id = item["id"].as_str()?.to_string();
                Some(ModelInfo {
                    name: item["display_name"].as_str().unwrap_or(&id).to_string(),
                    id,
                })
            })
            .take(500)
            .collect())
    })
    .await
    .unwrap_or_else(|_| {
        Err(AppError::Connection(
            "模型列表请求超时，可手动填写 ID".into(),
        ))
    })
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityReport {
    pub protocol: ApiProtocol,
    pub streaming: bool,
    pub tool_calling: bool,
    pub message: String,
    pub usage: TokenUsage,
}
pub async fn probe(config: &AiConfig) -> Result<CapabilityReport, AppError> {
    let tool = ToolDef {
        name: "mongopilot_probe".into(),
        description: "Connection test only; call with ok=true. No database action.".into(),
        input_schema: json!({"type": "object", "properties": {"ok": {"type": "boolean"}}, "required": ["ok"], "additionalProperties": false}),
    };
    let messages = vec![AgentMessage {
        role: "user".into(),
        content: Some("Call mongopilot_probe with ok=true to test tool calling.".into()),
        ..Default::default()
    }];
    let mut config = config.clone();
    config.request_timeout_secs = config.request_timeout_secs.min(30);
    let result = stream_turn(
        &config,
        &messages,
        &[tool],
        Some("mongopilot_probe"),
        &CancellationToken::new(),
        &|_| {},
    )
    .await?;
    let tool_calling = result
        .tool_calls
        .iter()
        .any(|c| c.name == "mongopilot_probe" && c.input["ok"] == true);
    Ok(CapabilityReport {
        protocol: config.protocol(),
        streaming: result.streaming,
        tool_calling,
        usage: result.usage,
        message: if tool_calling {
            if result.streaming {
                "连接、流式响应和工具调用均通过"
            } else {
                "工具调用通过；该服务返回完整响应，未检测到流式输出"
            }
        } else {
            "服务已响应，但未通过工具调用测试，请更换模型或检查协议设置"
        }
        .into(),
    })
}
