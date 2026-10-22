//! One tool catalog and dispatcher, independent of the MCP transport.
use crate::{
    desktop::DesktopBridge,
    services::{database::*, ToolError},
    storage::{connection_repo, history_repo},
};
use schemars::{schema_for, JsonSchema};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct ToolAccess {
    pub connections: Vec<String>,
    pub editor: bool,
    pub source: &'static str,
}

pub struct ToolRegistry {
    pub database: DatabaseService,
    pub desktop: DesktopBridge,
    slots: Semaphore,
    calls: Mutex<VecDeque<CallRecord>>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CallRecord {
    pub tool: String,
    pub connection_id: Option<String>,
    pub execution_time_ms: u64,
    pub timestamp: i64,
    pub error_code: Option<String>,
}

pub struct ToolDefinition {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: serde_json::Map<String, Value>,
    pub read_only: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OpenQueryTab {
    connection_id: String,
    database: String,
    collection: Option<String>,
    content: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProposeEditorEdit {
    connection_id: String,
    tab_id: String,
    expected_revision: String,
    content: String,
}

fn definition<T: JsonSchema>(
    name: &'static str,
    description: &'static str,
    read_only: bool,
) -> ToolDefinition {
    let value = serde_json::to_value(schema_for!(T)).expect("valid tool schema");
    ToolDefinition {
        name,
        description,
        input_schema: value.as_object().unwrap().clone(),
        read_only,
    }
}

pub fn definitions(editor: bool) -> Vec<ToolDefinition> {
    let mut tools = vec![
        definition::<Empty>("list_connections", "List explicitly shared saved connections without credentials. Open connections in MongoPilot before querying.", true),
        definition::<ConnectionTarget>("list_databases", "List databases on an explicitly selected connection.", true),
        definition::<DatabaseTarget>("list_collections", "List collection names in a database.", true),
        definition::<CollectionTarget>("describe_collection", "Read sampled BSON field types, indexes, scoped user rules and facts before composing a query. Samples are not exhaustive. Example values are omitted.", true),
        definition::<FindRequest>("find_documents", "Run a read-only find using Extended JSON, not JavaScript. limit 1–200 (default 50), skip <=1000000. ObjectId: {\"$oid\":\"...\"}; date: {\"$date\":\"...\"}. Use sort for repeatable pagination and projection for large documents. 5s database / 10s total deadline, 1 MiB result cap.", true),
        definition::<AggregateRequest>("aggregate", "Run a bounded read-only aggregation. $out, $merge, server-side JavaScript and unknown stages are rejected, including in nested pipelines. Cross-collection reads must stay in the same database. limit 1–200; use deterministic sorting when paging.", true),
        definition::<ExplainRequest>("explain", "Explain a find filter or read-only pipeline with queryPlanner. Does not run executionStats or an arbitrary database command.", true),
    ];
    if editor {
        tools.extend([
            definition::<Empty>("get_app_context", "Read shared editor tabs, active tab, selection and revision tokens. Database calls must still use explicit connectionId/database/collection. Never infer Node.js support from shell syntax.", true),
            definition::<OpenQueryTab>("open_query_tab", "Open a new MongoPilot editor tab containing a query. Does not run it. Requires a shared, already open connection. Desktop must acknowledge success.", false),
            definition::<ProposeEditorEdit>("propose_editor_edit", "Propose complete replacement content as a Diff for user review, without applying or executing it. Requires tabId and expectedRevision from get_app_context. Refuses stale tabs and existing proposals.", false),
        ]);
    }
    tools
}

fn parse<T: DeserializeOwned>(value: Value) -> Result<T, ToolError> {
    serde_json::from_value(value).map_err(|e| ToolError::invalid(e.to_string()))
}

fn editor_content(content: &str) -> Result<(), ToolError> {
    if content.len() > 100_000 {
        return Err(ToolError::invalid("Editor content exceeds 100000 bytes"));
    }
    Ok(())
}

impl ToolRegistry {
    pub fn new(database: DatabaseService, desktop: DesktopBridge) -> Arc<Self> {
        Arc::new(Self {
            database,
            desktop,
            slots: Semaphore::new(8),
            calls: Mutex::new(VecDeque::new()),
        })
    }

    pub fn recent_calls(&self) -> Vec<CallRecord> {
        self.calls.lock().unwrap().iter().rev().cloned().collect()
    }

    pub async fn call(
        &self,
        name: &str,
        args: Value,
        access: &ToolAccess,
        cancellation: &CancellationToken,
    ) -> Value {
        let start = Instant::now();
        let connection_id = args
            .get("connectionId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let operation = async {
            let _permit = self
                .slots
                .acquire()
                .await
                .map_err(|_| ToolError::new("UNAVAILABLE", "Tool service unavailable"))?;
            if serde_json::to_vec(&args).map_or(true, |v| v.len() > 256 * 1024) {
                return Err(ToolError::invalid("Tool arguments exceed 256 KiB"));
            }
            if !definitions(access.editor)
                .iter()
                .any(|tool| tool.name == name)
            {
                return Err(ToolError::new(
                    "TOOL_NOT_AVAILABLE",
                    "Unknown or disabled tool",
                ));
            }
            if let Some(id) = &connection_id {
                if !access.connections.contains(id) {
                    return Err(ToolError::new(
                        "ACCESS_DENIED",
                        "Connection is not shared with MCP",
                    ));
                }
            }
            self.dispatch(name, args.clone(), access, cancellation)
                .await
        };
        let result = tokio::select! {
            _ = cancellation.cancelled() => Err(ToolError::new("CANCELLED", "Request cancelled")),
            result = tokio::time::timeout(Duration::from_secs(10), operation) =>
                result.unwrap_or_else(|_| Err(ToolError::new("TIMEOUT", "Tool exceeded its 10 second deadline"))),
        }.and_then(|value| {
            if serde_json::to_vec(&value).map_or(true, |v| v.len() > MAX_RESULT_BYTES + 32 * 1024) {
                Err(ToolError::new("RESULT_TOO_LARGE", "Result exceeds 1 MiB; narrow the request"))
            } else { Ok(value) }
        });
        let elapsed = start.elapsed().as_millis() as u64;
        {
            let mut calls = self.calls.lock().unwrap();
            calls.push_back(CallRecord {
                tool: name.into(),
                connection_id: connection_id.clone(),
                execution_time_ms: elapsed,
                timestamp: chrono::Utc::now().timestamp_millis(),
                error_code: result.as_ref().err().map(|e| e.code.to_string()),
            });
            if calls.len() > 100 {
                calls.pop_front();
            }
        }

        if matches!(name, "find_documents" | "aggregate" | "explain") {
            if let (Some(id), Some(db)) =
                (&connection_id, args.get("database").and_then(Value::as_str))
            {
                let error = result
                    .as_ref()
                    .err()
                    .map(|e| format!("{}: {}", e.code, e.message));
                // History is best effort and bounded; it must never stall a tool response.
                let _ = tokio::time::timeout(
                    Duration::from_secs(1),
                    history_repo::insert_history(
                        &self.database.pool,
                        id,
                        db,
                        args.get("collection").and_then(Value::as_str),
                        &json!({"tool": name, "arguments": args}).to_string(),
                        access.source,
                        Some(elapsed as i64),
                        result
                            .as_ref()
                            .ok()
                            .and_then(|v| v.get("returnedCount"))
                            .and_then(Value::as_i64),
                        error.as_deref(),
                    ),
                )
                .await;
            }
            if access.editor {
                if let Ok(data) = &result {
                    self.desktop.emit_result(json!({"source": access.source, "tool": name, "arguments": args, "data": data, "executionTimeMs": elapsed}));
                }
            }
        }
        match result {
            Ok(data) => json!({"ok": true, "data": data, "executionTimeMs": elapsed}),
            Err(error) => json!({"ok": false, "error": error, "executionTimeMs": elapsed}),
        }
    }

    async fn dispatch(
        &self,
        name: &str,
        args: Value,
        access: &ToolAccess,
        cancellation: &CancellationToken,
    ) -> Result<Value, ToolError> {
        match name {
            "list_connections" => {
                let _: Empty = parse(args)?;
                let rows = connection_repo::list_connections(&self.database.pool).await?;
                let active = self.database.manager.active_ids().await;
                Ok(
                    json!({"connections": rows.iter().filter(|r| access.connections.contains(&r.id)).map(|r|
                    json!({"id": r.id, "name": r.name, "connected": active.contains(&r.id), "readOnly": true,
                        "connectionReadOnly": r.read_only.unwrap_or(0) != 0})).collect::<Vec<_>>()}),
                )
            }
            "list_databases" => {
                self.database
                    .list_databases(&parse::<ConnectionTarget>(args)?.connection_id)
                    .await
            }
            "list_collections" => self.database.list_collections(&parse(args)?).await,
            "describe_collection" => self.database.describe(&parse(args)?).await,
            "find_documents" => {
                Ok(serde_json::to_value(self.database.find(&parse(args)?).await?).unwrap())
            }
            "aggregate" => {
                Ok(serde_json::to_value(self.database.aggregate(&parse(args)?).await?).unwrap())
            }
            "explain" => self.database.explain(&parse(args)?).await,
            "get_app_context" => {
                let _: Empty = parse(args)?;
                let mut context = self
                    .desktop
                    .request(
                        "get_context",
                        json!({"allowedConnectionIds": access.connections}),
                        cancellation,
                    )
                    .await?;
                if let Some(tabs) = context.get_mut("tabs").and_then(Value::as_array_mut) {
                    tabs.retain(|tab| {
                        tab.get("connectionId")
                            .and_then(Value::as_str)
                            .is_some_and(|id| {
                                access.connections.iter().any(|allowed| allowed == id)
                            })
                    });
                }
                let active_allowed =
                    context
                        .get("tabs")
                        .and_then(Value::as_array)
                        .is_some_and(|tabs| {
                            tabs.iter()
                                .any(|tab| tab.get("id") == context.get("activeTabId"))
                        });
                if !active_allowed {
                    context["activeTabId"] = Value::Null;
                }
                Ok(context)
            }
            "open_query_tab" => {
                let request: OpenQueryTab = parse(args.clone())?;
                validate_name(&request.database)?;
                if let Some(collection) = &request.collection {
                    validate_name(collection)?;
                }
                editor_content(&request.content)?;
                self.database.client(&request.connection_id).await?;
                self.desktop
                    .request("open_query_tab", args, cancellation)
                    .await
            }
            "propose_editor_edit" => {
                let request: ProposeEditorEdit = parse(args.clone())?;
                editor_content(&request.content)?;
                if request.tab_id.is_empty() || request.expected_revision.is_empty() {
                    return Err(ToolError::invalid(
                        "tabId and expectedRevision are required",
                    ));
                }
                self.database.client(&request.connection_id).await?;
                self.desktop
                    .request("propose_editor_edit", args, cancellation)
                    .await
            }
            _ => Err(ToolError::new("TOOL_NOT_AVAILABLE", "Unknown tool")),
        }
    }
}
