//! Rust owns the task lifecycle, persistence, model calls and database tools.
use super::{
    client::*,
    context::{self, AgentContext},
    providers, settings,
};
use crate::{
    error::AppError,
    storage::{ai_repo, connection_repo, database::DbPool},
    tools::{self, ToolAccess, ToolRegistry},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod tests;
pub const MAX_STEPS: usize = 16;
pub const UI_TOOLS: &[&str] = &[
    "ask_user",
    "get_editor_content",
    "get_editor_selection",
    "propose_editor_edit",
    "list_query_tabs",
    "open_query_tab",
    "switch_query_tab",
    "set_active_context",
    "write_query",
    "remember_fact",
    "forget_fact",
    "propose_rule",
    "list_scripts",
    "get_script",
];

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentRequest {
    pub run_id: String,
    pub conversation_id: String,
    pub title: String,
    pub text: String,
    pub context: AgentContext,
    pub ui_tools: Vec<ToolDef>,
}
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UiToolReply {
    pub run_id: String,
    pub call_id: String,
    pub content: String,
    pub is_error: bool,
    pub context: Option<AgentContext>,
}

#[derive(Clone, Serialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum AgentEvent {
    State {
        run_id: String,
        phase: String,
        step: usize,
        tool: Option<String>,
    },
    TextDelta {
        run_id: String,
        text: String,
    },
    Message {
        run_id: String,
        position: i64,
        message: AgentMessage,
    },
    UiToolRequest {
        run_id: String,
        call: ToolCall,
        context: AgentContext,
    },
    Context {
        run_id: String,
        summary: Value,
    },
    Request {
        run_id: String,
        system_msgs: Vec<AgentMessage>,
        conv_msgs: Vec<AgentMessage>,
        omitted_batches: usize,
    },
    Usage {
        run_id: String,
        usage: TokenUsage,
    },
    ConnectionsChanged {
        run_id: String,
    },
    Complete {
        run_id: String,
        status: String,
    },
}
pub type EventSink = Arc<dyn Fn(AgentEvent) -> bool + Send + Sync>;
#[derive(Serialize)]
pub struct AgentOutcome {
    pub status: String,
}
struct RunState {
    conversation_id: String,
    cancel: CancellationToken,
    waiting: HashMap<String, oneshot::Sender<UiToolReply>>,
}
#[derive(Default)]
pub struct AgentRuntime {
    runs: Arc<Mutex<HashMap<String, RunState>>>,
}
struct RunGuard {
    id: String,
    runs: Arc<Mutex<HashMap<String, RunState>>>,
}
impl Drop for RunGuard {
    fn drop(&mut self) {
        if let Some(run) = self.runs.lock().unwrap().remove(&self.id) {
            run.cancel.cancel();
        }
    }
}

impl AgentRuntime {
    pub fn ensure_idle(&self, conversation_id: &str) -> Result<(), AppError> {
        if self
            .runs
            .lock()
            .unwrap()
            .values()
            .any(|run| run.conversation_id == conversation_id)
        {
            return Err(AppError::InvalidInput(
                "AI_TASK_BUSY: 请先停止该会话任务，再清空或删除".into(),
            ));
        }
        Ok(())
    }
    fn begin(&self, request: &AgentRequest) -> Result<(RunGuard, CancellationToken), AppError> {
        request.context.validate()?;
        if request.run_id.is_empty()
            || request.run_id.len() > 128
            || request.conversation_id.is_empty()
            || request.conversation_id.len() > 128
            || request.text.trim().is_empty()
            || request.text.len() > 32000
            || request.title.len() > 256
        {
            return Err(AppError::InvalidInput(
                "AI 任务标识、标题或消息无效（消息最多 32 KiB）".into(),
            ));
        }
        if request.ui_tools.len() > 20
            || serde_json::to_vec(&request.ui_tools).unwrap().len() > 64000
        {
            return Err(AppError::InvalidInput("UI 工具定义过大".into()));
        }
        let mut names = HashSet::new();
        for tool in &request.ui_tools {
            if !UI_TOOLS.contains(&tool.name.as_str())
                || !names.insert(&tool.name)
                || tool.input_schema["type"] != "object"
            {
                return Err(AppError::InvalidInput("UI 工具定义无效".into()));
            }
        }
        let mut runs = self.runs.lock().unwrap();
        if runs.len() >= 4
            || runs.contains_key(&request.run_id)
            || runs
                .values()
                .any(|run| run.conversation_id == request.conversation_id)
        {
            return Err(AppError::InvalidInput(
                "AI_TASK_BUSY: 该会话已有任务运行，或已到达并发上限".into(),
            ));
        }
        let cancel = CancellationToken::new();
        runs.insert(
            request.run_id.clone(),
            RunState {
                conversation_id: request.conversation_id.clone(),
                cancel: cancel.clone(),
                waiting: HashMap::new(),
            },
        );
        Ok((
            RunGuard {
                id: request.run_id.clone(),
                runs: self.runs.clone(),
            },
            cancel,
        ))
    }
    pub fn cancel(&self, run_id: &str) {
        if let Some(run) = self.runs.lock().unwrap().get(run_id) {
            run.cancel.cancel();
        }
    }
    pub fn submit(&self, reply: UiToolReply) -> Result<(), AppError> {
        if reply.content.len() > 100_000 {
            return Err(AppError::InvalidInput("UI 工具返回超过 100 KiB".into()));
        }
        if let Some(context) = &reply.context {
            context.validate()?;
        }
        let sender = self
            .runs
            .lock()
            .unwrap()
            .get_mut(&reply.run_id)
            .and_then(|run| run.waiting.remove(&reply.call_id));
        if let Some(sender) = sender {
            let _ = sender.send(reply);
        }
        Ok(())
    }
    async fn ui_tool(
        &self,
        id: &str,
        call: &ToolCall,
        context: &AgentContext,
        cancel: &CancellationToken,
        emit: &EventSink,
    ) -> Result<UiToolReply, AppError> {
        let (tx, rx) = oneshot::channel();
        self.runs
            .lock()
            .unwrap()
            .get_mut(id)
            .ok_or_else(|| AppError::Connection("AI_CANCELLED: 任务已结束".into()))?
            .waiting
            .insert(call.id.clone(), tx);
        if !emit(AgentEvent::UiToolRequest {
            run_id: id.into(),
            call: call.clone(),
            context: context.clone(),
        }) {
            cancel.cancel();
        }
        let interactive = matches!(call.name.as_str(), "ask_user" | "propose_rule");
        let wait = async {
            rx.await
                .map_err(|_| AppError::Connection("AI_UI_DISCONNECTED: 界面交互已断开".into()))
        };
        let result = tokio::select! { biased; _ = cancel.cancelled() => Err(AppError::Connection("AI_CANCELLED: 已停止".into())),
        reply = async { if interactive { wait.await } else { tokio::time::timeout(Duration::from_secs(30), wait).await.unwrap_or_else(|_| Err(AppError::Connection("AI_UI_TIMEOUT: 界面工具 30 秒未返回".into()))) } } => reply };
        if let Some(run) = self.runs.lock().unwrap().get_mut(id) {
            run.waiting.remove(&call.id);
        }
        result
    }

    pub async fn run(
        &self,
        registry: Arc<ToolRegistry>,
        request: AgentRequest,
        sink: EventSink,
    ) -> Result<AgentOutcome, AppError> {
        let (_guard, cancel) = self.begin(&request)?;
        let emit: EventSink = {
            let cancel = cancel.clone();
            Arc::new(move |event| {
                let sent = sink(event);
                if !sent {
                    cancel.cancel();
                }
                sent
            })
        };
        let id = request.run_id.clone();
        emit(AgentEvent::State {
            run_id: id.clone(),
            phase: "context".into(),
            step: 0,
            tool: None,
        });
        let pool = &registry.database.pool;
        ai_repo::upsert_conversation(
            pool,
            &request.conversation_id,
            &request.title,
            request.context.connection_id.as_deref(),
            request.context.database.as_deref(),
            request.context.collection.as_deref(),
            now(),
        )
        .await?;
        let rows = ai_repo::get_messages(pool, &request.conversation_id).await?;
        let mut position = rows.iter().map(|row| row.position).max().unwrap_or(-1) + 1;
        let mut history: Vec<AgentMessage> = rows
            .into_iter()
            .filter_map(|row| serde_json::from_str(&row.payload).ok())
            .collect();
        append(
            pool,
            &request.conversation_id,
            &id,
            &mut position,
            &mut history,
            AgentMessage {
                role: "user".into(),
                content: Some(request.text.clone()),
                context_scope: Some(request.context.scope_key()),
                ..Default::default()
            },
            &emit,
        )
        .await?;
        let result = self
            .run_loop(
                &registry,
                &request,
                &mut position,
                &mut history,
                &cancel,
                &emit,
            )
            .await;
        let status = match result {
            Ok(status) => status,
            Err(error) => {
                let stopped = cancel.is_cancelled();
                let text = if stopped {
                    "已停止任务。".into()
                } else {
                    format!("任务失败：{error}")
                };
                let error_scope = history.last().and_then(|m| m.context_scope.clone());
                append(
                    pool,
                    &request.conversation_id,
                    &id,
                    &mut position,
                    &mut history,
                    AgentMessage {
                        role: "assistant".into(),
                        content: Some(text),
                        is_error: Some(!stopped),
                        context_scope: error_scope,
                        ..Default::default()
                    },
                    &emit,
                )
                .await?;
                if stopped {
                    "stopped".into()
                } else {
                    "error".into()
                }
            }
        };
        let _ = ai_repo::touch_conversation(pool, &request.conversation_id, now()).await;
        emit(AgentEvent::Complete {
            run_id: id,
            status: status.clone(),
        });
        Ok(AgentOutcome { status })
    }

    async fn run_loop(
        &self,
        registry: &ToolRegistry,
        request: &AgentRequest,
        position: &mut i64,
        history: &mut Vec<AgentMessage>,
        cancel: &CancellationToken,
        emit: &EventSink,
    ) -> Result<String, AppError> {
        let config = settings::load(&registry.database.pool)
            .await?
            .ok_or_else(|| AppError::InvalidInput("请先配置 AI 设置".into()))?;
        config.validate(true)?;
        let mut context = request.context.clone();
        let mut described = HashSet::new();
        let mut usage = TokenUsage::default();
        let mut previous_failure = String::new();
        let mut repeats = 0;
        let mut catalog: Vec<ToolDef> = tools::definitions(false)
            .into_iter()
            .map(|tool| ToolDef {
                name: tool.name.into(),
                description: tool.description.into(),
                input_schema: Value::Object(tool.input_schema),
            })
            .collect();
        catalog.extend(request.ui_tools.clone());
        catalog.push(ToolDef { name: "open_connection".into(), description: "Open an explicitly selected saved connection by id or exact name. No arbitrary URI or new credentials.".into(), input_schema: json!({"type": "object", "properties": {"connection": {"type": "string"}}, "required": ["connection"], "additionalProperties": false}) });
        for step in 0..MAX_STEPS {
            if cancel.is_cancelled() {
                return Err(AppError::Connection("AI_CANCELLED: 已停止".into()));
            }
            emit(AgentEvent::State {
                run_id: request.run_id.clone(),
                phase: "context".into(),
                step: step + 1,
                tool: None,
            });
            let built = context::build(&registry.database, &context, cancel).await?;
            if built.summary["schemaLoaded"] == true {
                if let Some(target) = context.target() {
                    described.insert(target_key(
                        &target.connection_id,
                        &target.database,
                        &target.collection,
                    ));
                }
            }
            let prepared = context::prepare_request(
                &config,
                &context,
                built.messages,
                history,
                &catalog,
                &request.text,
            )?;
            let mut summary = built.summary;
            summary["estimatedInputTokens"] = json!(prepared.estimated_input_tokens);
            summary["inputBudget"] = json!(prepared.input_budget);
            summary["contextWindowTokens"] = json!(config.context_window_tokens);
            summary["reservedOutputTokens"] = json!(config.max_output_tokens);
            summary["omittedBatches"] = json!(prepared.omitted_batches);
            summary["isolatedMessages"] = json!(prepared.isolated_messages);
            summary["taskSummary"] = json!(prepared.task_summary);
            summary["tokenEstimate"] = json!("conservative_utf8_bytes");
            emit(AgentEvent::Context {
                run_id: request.run_id.clone(),
                summary,
            });
            let conv_msgs = prepared.history;
            let omitted_batches = prepared.omitted_batches;
            let mut system_msgs = prepared.system;
            emit(AgentEvent::Request {
                run_id: request.run_id.clone(),
                system_msgs: system_msgs.clone(),
                conv_msgs: conv_msgs.clone(),
                omitted_batches,
            });
            system_msgs.extend(conv_msgs);
            emit(AgentEvent::State {
                run_id: request.run_id.clone(),
                phase: "model".into(),
                step: step + 1,
                tool: None,
            });
            let start = Instant::now();
            let stream_id = request.run_id.clone();
            let stream_emit = emit.clone();
            let turn = providers::stream_turn(
                &config,
                &system_msgs,
                &catalog,
                None,
                cancel,
                &move |text| {
                    stream_emit(AgentEvent::TextDelta {
                        run_id: stream_id.clone(),
                        text,
                    });
                },
            )
            .await?;
            usage.input_tokens += turn.usage.input_tokens;
            usage.output_tokens += turn.usage.output_tokens;
            emit(AgentEvent::Usage {
                run_id: request.run_id.clone(),
                usage: usage.clone(),
            });
            let calls = turn.tool_calls;
            append(
                &registry.database.pool,
                &request.conversation_id,
                &request.run_id,
                position,
                history,
                AgentMessage {
                    role: "assistant".into(),
                    content: turn.text,
                    tool_calls: (!calls.is_empty()).then_some(calls.clone()),
                    duration_ms: Some(start.elapsed().as_millis() as u64),
                    provider_items: turn.provider_items,
                    context_scope: Some(context.scope_key()),
                    ..Default::default()
                },
                emit,
            )
            .await?;
            if calls.is_empty() {
                return Ok("complete".into());
            }
            let rows = connection_repo::list_connections(&registry.database.pool).await?;
            let access = ToolAccess {
                connections: rows.iter().map(|r| r.id.clone()).collect(),
                editor: true,
                source: "ai",
            };
            for call in &calls {
                let start = Instant::now();
                let interactive = matches!(call.name.as_str(), "ask_user" | "propose_rule");
                emit(AgentEvent::State {
                    run_id: request.run_id.clone(),
                    phase: if interactive { "waiting_user" } else { "tool" }.into(),
                    step: step + 1,
                    tool: Some(call.name.clone()),
                });
                let operation = self.execute(
                    registry,
                    request,
                    call,
                    &mut context,
                    &mut described,
                    &access,
                    cancel,
                    emit,
                );
                let result = tokio::select! { biased; _ = cancel.cancelled() => Err(AppError::Connection("AI_CANCELLED: 已停止；工具结果未知".into())), result = operation => result };
                let (content, is_error) = match result {
                    Ok(result) => result,
                    Err(error) => (error.to_string(), true),
                };
                if is_error {
                    let fingerprint = failure_key(call, &content);
                    if previous_failure == fingerprint {
                        repeats += 1;
                    } else {
                        repeats = 1;
                        previous_failure = fingerprint;
                    }
                } else {
                    repeats = 0;
                    previous_failure.clear();
                }
                append(
                    &registry.database.pool,
                    &request.conversation_id,
                    &request.run_id,
                    position,
                    history,
                    AgentMessage {
                        role: "tool".into(),
                        content: Some(context::clip(&content, 48000)),
                        tool_call_id: Some(call.id.clone()),
                        tool_name: Some(call.name.clone()),
                        duration_ms: Some(start.elapsed().as_millis() as u64),
                        is_error: Some(is_error),
                        context_scope: Some(context.scope_key()),
                        ..Default::default()
                    },
                    emit,
                )
                .await?;
            }
            if cancel.is_cancelled() {
                return Err(AppError::Connection("AI_CANCELLED: 已停止".into()));
            }
            if repeats >= 3 {
                return Err(AppError::Connection("AI_REPEATED_TOOL_ERROR: 连续三次相同工具错误，已结束任务，请补充信息或调整查询".into()));
            }
        }
        append(
            &registry.database.pool,
            &request.conversation_id,
            &request.run_id,
            position,
            history,
            AgentMessage {
                role: "assistant".into(),
                content: Some(format!(
                    "已到达 {MAX_STEPS} 步上限，任务尚未完成。可以补充要求后继续。"
                )),
                context_scope: Some(context.scope_key()),
                ..Default::default()
            },
            emit,
        )
        .await?;
        Ok("step_limit".into())
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute(
        &self,
        registry: &ToolRegistry,
        request: &AgentRequest,
        call: &ToolCall,
        context: &mut AgentContext,
        described: &mut HashSet<String>,
        access: &ToolAccess,
        cancel: &CancellationToken,
        emit: &EventSink,
    ) -> Result<(String, bool), AppError> {
        if call.name == "open_connection" {
            let key = call.input["connection"]
                .as_str()
                .ok_or_else(|| AppError::InvalidInput("需要 connection ID 或名称".into()))?;
            let rows = connection_repo::list_connections(&registry.database.pool).await?;
            let matched: Vec<_> = rows
                .iter()
                .filter(|r| r.id == key || r.name == key)
                .collect();
            if matched.len() != 1 {
                return Ok((
                    "失败：连接不存在或名称重复，请用 list_connections 查找明确 ID".into(),
                    true,
                ));
            }
            let config = crate::commands::connection::row_to_config(matched[0])?;
            tokio::time::timeout(
                Duration::from_secs(15),
                registry.database.manager.connect(&config),
            )
            .await
            .map_err(|_| AppError::Connection("AI_TOOL_TIMEOUT: 连接超时".into()))??;
            emit(AgentEvent::ConnectionsChanged {
                run_id: request.run_id.clone(),
            });
            return Ok((
                format!("已打开连接 {} (id={})", config.name, config.id),
                false,
            ));
        }
        if tools::definitions(false)
            .iter()
            .any(|t| t.name == call.name)
        {
            let id = call.input["connectionId"].as_str().unwrap_or("");
            let db = call.input["database"].as_str().unwrap_or("");
            let coll = call.input["collection"].as_str().unwrap_or("");
            let key = target_key(id, db, coll);
            if matches!(
                call.name.as_str(),
                "find_documents" | "aggregate" | "explain"
            ) && !described.contains(&key)
            {
                return Ok((json!({"ok": false, "error": {"code": "SCHEMA_REQUIRED", "message": "先调用 describe_collection 读取该目标的字段和业务约定，再修正查询"}}).to_string(), true));
            }
            let result = registry
                .call(&call.name, call.input.clone(), access, cancel)
                .await;
            let failed = result["ok"] != true;
            if call.name == "describe_collection" && !failed {
                described.insert(key);
            }
            // Every explicit successful collection read changes the task target,
            // including returning to a previously described collection.
            if matches!(
                call.name.as_str(),
                "describe_collection" | "find_documents" | "aggregate" | "explain"
            ) && !failed
            {
                if context.connection_id.as_deref() != Some(id)
                    || context.database.as_deref() != Some(db)
                    || context.collection.as_deref() != Some(coll)
                {
                    *context = AgentContext {
                        connection_id: Some(id.into()),
                        database: Some(db.into()),
                        collection: Some(coll.into()),
                        ..Default::default()
                    };
                }
            }
            return Ok((context::bounded_result(result), failed));
        }
        if !request.ui_tools.iter().any(|tool| tool.name == call.name) {
            return Ok(("失败：未知或未启用的工具".into(), true));
        }
        if matches!(call.name.as_str(), "remember_fact" | "forget_fact") {
            let scope = call.input["scope"].as_str().unwrap_or("");
            if !context.scopes().iter().any(|s| s == scope) {
                return Ok(("失败：事实作用域必须属于当前任务目标".into(), true));
            }
        }
        let reply = self
            .ui_tool(&request.run_id, call, context, cancel, emit)
            .await?;
        if !reply.is_error {
            if let Some(updated) = reply.context {
                *context = updated;
            }
        }
        Ok((reply.content, reply.is_error))
    }
}

fn target_key(id: &str, db: &str, collection: &str) -> String {
    json!([id, db, collection]).to_string()
}
fn failure_key(call: &ToolCall, content: &str) -> String {
    let error = serde_json::from_str::<Value>(content)
        .ok()
        .and_then(|value| {
            value
                .pointer("/error/code")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| content.into());
    format!("{}:{}:{}", call.name, call.input, error)
}
fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
async fn append(
    pool: &DbPool,
    conversation: &str,
    run: &str,
    position: &mut i64,
    history: &mut Vec<AgentMessage>,
    message: AgentMessage,
    emit: &EventSink,
) -> Result<(), AppError> {
    let payload =
        serde_json::to_string(&message).map_err(|e| AppError::InvalidInput(e.to_string()))?;
    tokio::time::timeout(
        Duration::from_secs(5),
        ai_repo::append_message(pool, conversation, *position, &payload, now()),
    )
    .await
    .map_err(|_| AppError::Connection("AI_STORAGE_TIMEOUT: 会话保存超时".into()))??;
    emit(AgentEvent::Message {
        run_id: run.into(),
        position: *position,
        message: message.clone(),
    });
    history.push(message);
    *position += 1;
    Ok(())
}
