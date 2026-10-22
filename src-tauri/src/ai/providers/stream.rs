use crate::{ai::client::*, error::AppError};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};

fn invalid(message: &str) -> AppError {
    AppError::Connection(format!("AI_INVALID_RESPONSE: {message}"))
}

#[derive(Default)]
pub(super) struct SseDecoder {
    bytes: Vec<u8>,
    data: Vec<String>,
    frame_bytes: usize,
}
impl SseDecoder {
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<String>, AppError> {
        self.bytes.extend_from_slice(bytes);
        let mut events = vec![];
        let mut consumed = 0;
        while let Some(offset) = self.bytes[consumed..].iter().position(|b| *b == b'\n') {
            let end = consumed + offset;
            if offset + self.frame_bytes > 512 * 1024 {
                return Err(invalid("SSE 事件超过 512 KiB"));
            }
            let line = std::str::from_utf8(&self.bytes[consumed..end])
                .map_err(|_| invalid("SSE 不是有效 UTF-8"))?
                .trim_end_matches('\r')
                .to_owned();
            self.line(&line, &mut events)?;
            consumed = end + 1;
        }
        self.bytes.drain(..consumed);
        if self.bytes.len() + self.frame_bytes > 512 * 1024 {
            return Err(invalid("SSE 事件超过 512 KiB"));
        }
        Ok(events)
    }
    fn line(&mut self, line: &str, events: &mut Vec<String>) -> Result<(), AppError> {
        if line.is_empty() {
            if !self.data.is_empty() {
                events.push(self.data.join("\n"));
                self.data.clear();
            }
            self.frame_bytes = 0;
        } else if let Some(value) = line.strip_prefix("data:") {
            let value = value.strip_prefix(' ').unwrap_or(value);
            self.frame_bytes += value.len();
            if self.frame_bytes > 512 * 1024 {
                return Err(invalid("SSE 事件超过 512 KiB"));
            }
            self.data.push(value.into());
        }
        Ok(())
    }
    pub fn finish(&mut self) -> Result<Vec<String>, AppError> {
        let bytes = std::mem::take(&mut self.bytes);
        let line = std::str::from_utf8(&bytes)
            .map_err(|_| invalid("SSE 末尾 UTF-8 不完整"))?
            .trim_end_matches('\r');
        let mut events = vec![];
        if !line.is_empty() {
            self.line(line, &mut events)?;
        }
        self.line("", &mut events)?;
        Ok(events)
    }
}

#[derive(Default)]
struct DraftCall {
    id: String,
    name: String,
    arguments: String,
    input: Option<Value>,
}
pub(super) struct Accumulator {
    protocol: ApiProtocol,
    text: String,
    calls: BTreeMap<u64, DraftCall>,
    blocks: BTreeMap<u64, Value>,
    done: bool,
    usage: TokenUsage,
    items: Option<Vec<Value>>,
    reasoning: String,
}
impl Accumulator {
    pub fn new(protocol: ApiProtocol) -> Self {
        Self {
            protocol,
            text: String::new(),
            calls: BTreeMap::new(),
            blocks: BTreeMap::new(),
            done: false,
            usage: TokenUsage::default(),
            items: None,
            reasoning: String::new(),
        }
    }
    pub fn is_done(&self) -> bool {
        self.done
    }
    fn delta(&mut self, text: &str, emit: &(dyn Fn(String) + Send + Sync)) {
        self.text.push_str(text);
        if !text.is_empty() {
            emit(text.into());
        }
    }
    fn final_text(&mut self, text: String, emit: &(dyn Fn(String) + Send + Sync)) {
        if text.starts_with(&self.text) && text.len() > self.text.len() {
            emit(text[self.text.len()..].into());
        }
        self.text = text;
    }
    fn stop_reason(reason: &str) -> Result<(), AppError> {
        if matches!(reason, "length" | "max_tokens" | "incomplete") {
            return Err(AppError::Connection(
                "AI_OUTPUT_LIMIT: 模型输出被截断，工具未执行；请提高输出上限或缩小任务".into(),
            ));
        }
        if reason == "content_filter" {
            return Err(AppError::Connection(
                "AI_CONTENT_FILTER: 模型服务拒绝生成该内容".into(),
            ));
        }
        Ok(())
    }
    pub fn event(
        &mut self,
        event: Value,
        emit: &(dyn Fn(String) + Send + Sync),
    ) -> Result<(), AppError> {
        if event["type"] == "error" || event.get("error").is_some() {
            return Err(AppError::Connection(format!(
                "AI_SERVICE_ERROR: {}",
                event["error"]["message"]
                    .as_str()
                    .unwrap_or("模型返回流式错误")
            )));
        }
        match self.protocol {
            ApiProtocol::Responses => match event["type"].as_str().unwrap_or("") {
                "response.output_text.delta" | "response.refusal.delta" => {
                    self.delta(event["delta"].as_str().unwrap_or(""), emit)
                }
                "response.output_item.added" => {
                    if event["item"]["type"] == "function_call" {
                        let index = event["output_index"]
                            .as_u64()
                            .ok_or_else(|| invalid("缺少 output_index"))?;
                        self.calls.insert(
                            index,
                            DraftCall {
                                id: event["item"]["call_id"].as_str().unwrap_or("").into(),
                                name: event["item"]["name"].as_str().unwrap_or("").into(),
                                ..Default::default()
                            },
                        );
                    }
                }
                "response.function_call_arguments.delta" => {
                    let index = event["output_index"]
                        .as_u64()
                        .ok_or_else(|| invalid("缺少工具索引"))?;
                    self.calls
                        .entry(index)
                        .or_default()
                        .arguments
                        .push_str(event["delta"].as_str().unwrap_or(""));
                }
                "response.completed" => self.complete(event["response"].clone(), emit)?,
                "response.failed" | "response.incomplete" => {
                    return Err(AppError::Connection(format!(
                        "AI_INCOMPLETE: {}",
                        event["response"]["error"]["message"]
                            .as_str()
                            .unwrap_or("模型未完成响应，工具未执行")
                    )))
                }
                _ => {}
            },
            ApiProtocol::Anthropic => {
                let index = event["index"].as_u64().unwrap_or(0);
                match event["type"].as_str().unwrap_or("") {
                    "message_start" => {
                        self.usage.input_tokens = event["message"]["usage"]["input_tokens"]
                            .as_u64()
                            .unwrap_or(0)
                            + event["message"]["usage"]["cache_read_input_tokens"]
                                .as_u64()
                                .unwrap_or(0)
                            + event["message"]["usage"]["cache_creation_input_tokens"]
                                .as_u64()
                                .unwrap_or(0);
                    }
                    "content_block_start" => {
                        let block = event["content_block"].clone();
                        if block["type"] == "tool_use" {
                            self.calls.insert(
                                index,
                                DraftCall {
                                    id: block["id"].as_str().unwrap_or("").into(),
                                    name: block["name"].as_str().unwrap_or("").into(),
                                    input: Some(block["input"].clone()),
                                    ..Default::default()
                                },
                            );
                        }
                        if block["type"] == "text" {
                            self.delta(block["text"].as_str().unwrap_or(""), emit);
                        }
                        self.blocks.insert(index, block);
                    }
                    "content_block_delta" => match event["delta"]["type"].as_str().unwrap_or("") {
                        "text_delta" => {
                            let delta = event["delta"]["text"].as_str().unwrap_or("");
                            self.delta(delta, emit);
                            let block = self
                                .blocks
                                .get_mut(&index)
                                .ok_or_else(|| invalid("未知文本块"))?;
                            block["text"] =
                                json!(format!("{}{delta}", block["text"].as_str().unwrap_or("")));
                        }
                        "input_json_delta" => self
                            .calls
                            .get_mut(&index)
                            .ok_or_else(|| invalid("未知工具块"))?
                            .arguments
                            .push_str(event["delta"]["partial_json"].as_str().unwrap_or("")),
                        "thinking_delta" | "signature_delta" => {
                            let field = if event["delta"]["type"] == "thinking_delta" {
                                "thinking"
                            } else {
                                "signature"
                            };
                            let block = self
                                .blocks
                                .get_mut(&index)
                                .ok_or_else(|| invalid("未知推理块"))?;
                            block[field] = json!(format!(
                                "{}{}",
                                block[field].as_str().unwrap_or(""),
                                event["delta"][field].as_str().unwrap_or("")
                            ));
                        }
                        _ => {}
                    },
                    "content_block_stop" => {
                        if let Some(call) = self.calls.get_mut(&index) {
                            if !call.arguments.is_empty() {
                                call.input = Some(
                                    serde_json::from_str(&call.arguments)
                                        .map_err(|_| invalid("工具参数不是有效 JSON"))?,
                                );
                            }
                            if let Some(block) = self.blocks.get_mut(&index) {
                                block["input"] = call.input.clone().unwrap_or(json!({}));
                            }
                        }
                    }
                    "message_delta" => {
                        Self::stop_reason(event["delta"]["stop_reason"].as_str().unwrap_or(""))?;
                        self.usage.output_tokens =
                            event["usage"]["output_tokens"].as_u64().unwrap_or(0);
                    }
                    "message_stop" => {
                        self.done = true;
                        self.items = Some(self.blocks.values().cloned().collect());
                    }
                    _ => {}
                }
            }
            ApiProtocol::ChatCompletions => {
                let choice = &event["choices"][0];
                let delta = &choice["delta"];
                self.delta(delta["content"].as_str().unwrap_or(""), emit);
                self.reasoning
                    .push_str(delta["reasoning_content"].as_str().unwrap_or(""));
                for tool in delta["tool_calls"].as_array().into_iter().flatten() {
                    let call = self
                        .calls
                        .entry(
                            tool["index"]
                                .as_u64()
                                .ok_or_else(|| invalid("缺少工具索引"))?,
                        )
                        .or_default();
                    if let Some(id) = tool["id"].as_str() {
                        call.id.push_str(id);
                    }
                    if let Some(name) = tool["function"]["name"].as_str() {
                        call.name.push_str(name);
                    }
                    if let Some(arguments) = tool["function"]["arguments"].as_str() {
                        call.arguments.push_str(arguments);
                    }
                }
                if let Some(reason) = choice["finish_reason"].as_str() {
                    Self::stop_reason(reason)?;
                    self.done = true;
                }
                if let Some(usage) = event.get("usage") {
                    self.usage.input_tokens = usage["prompt_tokens"].as_u64().unwrap_or(0);
                    self.usage.output_tokens = usage["completion_tokens"].as_u64().unwrap_or(0);
                }
            }
        }
        Ok(())
    }
    pub fn complete(
        &mut self,
        event: Value,
        emit: &(dyn Fn(String) + Send + Sync),
    ) -> Result<(), AppError> {
        self.calls.clear();
        match self.protocol {
            ApiProtocol::Responses => {
                if event["status"] != "completed" {
                    return Err(AppError::Connection(
                        "AI_INCOMPLETE: 模型未完成响应，工具未执行".into(),
                    ));
                }
                let output = event["output"]
                    .as_array()
                    .ok_or_else(|| invalid("缺少 output"))?;
                let mut text = String::new();
                for (index, item) in output.iter().enumerate() {
                    if item["type"] == "message" {
                        for content in item["content"].as_array().into_iter().flatten() {
                            text.push_str(
                                content["text"]
                                    .as_str()
                                    .or_else(|| content["refusal"].as_str())
                                    .unwrap_or(""),
                            );
                        }
                    }
                    if item["type"] == "function_call" {
                        self.calls.insert(
                            index as u64,
                            DraftCall {
                                id: item["call_id"].as_str().unwrap_or("").into(),
                                name: item["name"].as_str().unwrap_or("").into(),
                                arguments: item["arguments"].as_str().unwrap_or("").into(),
                                ..Default::default()
                            },
                        );
                    }
                }
                self.final_text(text, emit);
                self.items = Some(output.clone());
                self.usage.input_tokens = event["usage"]["input_tokens"].as_u64().unwrap_or(0);
                self.usage.output_tokens = event["usage"]["output_tokens"].as_u64().unwrap_or(0);
            }
            ApiProtocol::Anthropic => {
                Self::stop_reason(event["stop_reason"].as_str().unwrap_or(""))?;
                let blocks = event["content"]
                    .as_array()
                    .ok_or_else(|| invalid("缺少 content"))?;
                let mut text = String::new();
                for (index, block) in blocks.iter().enumerate() {
                    if block["type"] == "text" {
                        text.push_str(block["text"].as_str().unwrap_or(""));
                    }
                    if block["type"] == "tool_use" {
                        self.calls.insert(
                            index as u64,
                            DraftCall {
                                id: block["id"].as_str().unwrap_or("").into(),
                                name: block["name"].as_str().unwrap_or("").into(),
                                input: Some(block["input"].clone()),
                                ..Default::default()
                            },
                        );
                    }
                }
                self.final_text(text, emit);
                self.items = Some(blocks.clone());
                self.usage.input_tokens = event["usage"]["input_tokens"].as_u64().unwrap_or(0);
                self.usage.output_tokens = event["usage"]["output_tokens"].as_u64().unwrap_or(0);
            }
            ApiProtocol::ChatCompletions => {
                Self::stop_reason(event["choices"][0]["finish_reason"].as_str().unwrap_or(""))?;
                let message = &event["choices"][0]["message"];
                if !message.is_object() {
                    return Err(invalid("缺少 message"));
                }
                self.final_text(message["content"].as_str().unwrap_or("").into(), emit);
                for (index, tool) in message["tool_calls"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                {
                    self.calls.insert(
                        index as u64,
                        DraftCall {
                            id: tool["id"].as_str().unwrap_or("").into(),
                            name: tool["function"]["name"].as_str().unwrap_or("").into(),
                            arguments: tool["function"]["arguments"].as_str().unwrap_or("").into(),
                            ..Default::default()
                        },
                    );
                }
                self.items = Some(vec![message.clone()]);
                self.usage.input_tokens = event["usage"]["prompt_tokens"].as_u64().unwrap_or(0);
                self.usage.output_tokens =
                    event["usage"]["completion_tokens"].as_u64().unwrap_or(0);
            }
        }
        self.done = true;
        Ok(())
    }
    pub fn finish(self, streaming: bool) -> Result<AiTurn, AppError> {
        if !self.done {
            return Err(AppError::Connection(
                "AI_STREAM_INTERRUPTED: 响应结束前未收到完成事件，工具未执行".into(),
            ));
        }
        if self.calls.len() > 16 {
            return Err(invalid("一轮工具调用超过 16 个"));
        }
        let mut calls = vec![];
        let mut ids = HashSet::new();
        for call in self.calls.into_values() {
            let input = if call.arguments.is_empty() {
                call.input.unwrap_or(json!({}))
            } else {
                serde_json::from_str(&call.arguments)
                    .map_err(|_| invalid("工具参数不是有效 JSON，工具未执行"))?
            };
            if call.id.is_empty()
                || call.name.is_empty()
                || !input.is_object()
                || !ids.insert(call.id.clone())
            {
                return Err(invalid("工具调用 ID、名称或参数无效，工具未执行"));
            }
            calls.push(ToolCall {
                id: call.id,
                name: call.name,
                input,
            });
        }
        if self.text.is_empty() && calls.is_empty() {
            return Err(invalid("模型未返回文本或工具调用"));
        }
        let items = self.items.or_else(|| {
            if self.protocol != ApiProtocol::ChatCompletions { return None; }
            let mut message = json!({"role": "assistant", "content": self.text});
            if !calls.is_empty() { message["tool_calls"] = json!(calls.iter().map(|c| json!({"id": c.id, "type": "function", "function": {"name": c.name, "arguments": c.input.to_string()}})).collect::<Vec<_>>()); }
            if !self.reasoning.is_empty() { message["reasoning_content"] = json!(self.reasoning); }
            Some(vec![message])
        });
        Ok(AiTurn {
            text: (!self.text.is_empty()).then_some(self.text),
            tool_calls: calls,
            usage: self.usage,
            streaming,
            provider_items: items.map(|items| ProviderItems {
                protocol: self.protocol,
                items,
            }),
        })
    }
}
