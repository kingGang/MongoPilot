use super::*;
use crate::{
    ai::providers::tests::{chat_text, chat_tools, Reply, TestApi},
    connection::manager::ConnectionManager,
    crypto::key_store,
    desktop::DesktopBridge,
    services::database::DatabaseService,
    storage::{database::init_test_db, settings_repo},
};

async fn registry(config: &AiConfig) -> Arc<ToolRegistry> {
    key_store::initialize_test();
    let pool = init_test_db().await;
    settings::save(&pool, config).await.unwrap();
    sqlx::query(
        "INSERT INTO connections (id, name) VALUES ('target', 'Target'), ('other', 'Other')",
    )
    .execute(&pool)
    .await
    .unwrap();
    ToolRegistry::new(
        DatabaseService::new(ConnectionManager::new(), pool),
        DesktopBridge::new(None),
    )
}
fn request() -> AgentRequest {
    AgentRequest {
        run_id: "run-1".into(),
        conversation_id: "conversation-1".into(),
        title: "Test".into(),
        text: "读取可用连接".into(),
        context: AgentContext {
            connection_id: Some("target".into()),
            database: Some("shop".into()),
            ..Default::default()
        },
        ui_tools: vec![],
    }
}
fn sink() -> (EventSink, Arc<Mutex<Vec<AgentEvent>>>) {
    let events = Arc::new(Mutex::new(vec![]));
    let captured = events.clone();
    (
        Arc::new(move |event| {
            captured.lock().unwrap().push(event);
            true
        }),
        events,
    )
}
async fn messages(registry: &ToolRegistry) -> Vec<AgentMessage> {
    ai_repo::get_messages(&registry.database.pool, "conversation-1")
        .await
        .unwrap()
        .iter()
        .map(|row| serde_json::from_str(&row.payload).unwrap())
        .collect()
}

#[tokio::test]
async fn runtime_persists_tool_pairing_and_continues_with_shared_database_tools() {
    let api = TestApi::start(
        ApiProtocol::ChatCompletions,
        vec![
            Reply::Json(chat_tools(vec![("c1", "list_connections", json!({}))])),
            Reply::Json(chat_text("已读取连接")),
        ],
    )
    .await;
    let registry = registry(&api.config).await;
    let runtime = AgentRuntime::default();
    let (sink, events) = sink();
    let outcome = runtime
        .run(registry.clone(), request(), sink)
        .await
        .unwrap();
    assert_eq!(outcome.status, "complete");
    let history = messages(&registry).await;
    assert_eq!(history.len(), 4);
    assert_eq!(history[2].tool_call_id.as_deref(), Some("c1"));
    assert_eq!(history[2].is_error, Some(false));
    let requests = api.requests.lock().unwrap();
    let second = &requests[1]["body"]["messages"];
    assert!(second
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["role"] == "tool" && m["content"].as_str().unwrap().contains("Target")));
    assert!(events
        .lock()
        .unwrap()
        .iter()
        .any(|e| matches!(e, AgentEvent::Usage { usage, .. } if usage.output_tokens == 3)));
    runtime.ensure_idle("conversation-1").unwrap();
}

#[tokio::test]
async fn schema_guard_and_repeated_errors_end_without_model_retry_loop() {
    let args =
        json!({"connectionId": "target", "database": "shop", "collection": "orders", "filter": {}});
    let api = TestApi::start(
        ApiProtocol::ChatCompletions,
        (0..4)
            .map(|i| {
                let id = format!("c{i}");
                Reply::Json(chat_tools(vec![(&id, "find_documents", args.clone())]))
            })
            .collect(),
    )
    .await;
    let registry = registry(&api.config).await;
    let outcome = AgentRuntime::default()
        .run(registry.clone(), request(), sink().0)
        .await
        .unwrap();
    assert_eq!(outcome.status, "error");
    assert_eq!(api.requests.lock().unwrap().len(), 3);
    let history = messages(&registry).await;
    assert_eq!(
        history
            .iter()
            .filter(
                |m| m.role == "tool" && m.content.as_deref().unwrap().contains("SCHEMA_REQUIRED")
            )
            .count(),
        3
    );
    assert!(history
        .last()
        .unwrap()
        .content
        .as_deref()
        .unwrap()
        .contains("AI_REPEATED_TOOL_ERROR"));
}

#[tokio::test]
async fn stop_waiting_for_user_fills_every_outstanding_tool_result() {
    let api = TestApi::start(
        ApiProtocol::ChatCompletions,
        vec![Reply::Json(chat_tools(vec![
            ("c1", "ask_user", json!({"question": "哪一个库？"})),
            ("c2", "list_connections", json!({})),
        ]))],
    )
    .await;
    let registry = registry(&api.config).await;
    let runtime = Arc::new(AgentRuntime::default());
    let mut request = request();
    request.ui_tools.push(ToolDef {
        name: "ask_user".into(),
        description: "ask".into(),
        input_schema: json!({"type": "object"}),
    });
    let cancelled = runtime.clone();
    let outcome = tokio::time::timeout(
        Duration::from_secs(3),
        runtime.run(
            registry.clone(),
            request,
            Arc::new(move |event| {
                if let AgentEvent::UiToolRequest { run_id, .. } = event {
                    cancelled.cancel(&run_id);
                }
                true
            }),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(outcome.status, "stopped");
    let history = messages(&registry).await;
    let tools: Vec<_> = history.iter().filter(|m| m.role == "tool").collect();
    assert_eq!(tools.len(), 2);
    assert!(tools.iter().all(|m| m.is_error == Some(true)));
    assert_eq!(tools[0].tool_call_id.as_deref(), Some("c1"));
    assert_eq!(tools[1].tool_call_id.as_deref(), Some("c2"));
    runtime.ensure_idle("conversation-1").unwrap();
}

#[tokio::test]
async fn ui_reply_changes_task_scope_and_blocks_cross_connection_memory() {
    let api = TestApi::start(
        ApiProtocol::ChatCompletions,
        vec![
            Reply::Json(chat_tools(vec![(
                "c1",
                "switch_query_tab",
                json!({"tabId": "new"}),
            )])),
            Reply::Json(chat_tools(vec![(
                "c2",
                "remember_fact",
                json!({"scope": "conn:target", "key": "x", "value": "y"}),
            )])),
            Reply::Json(chat_text("完成")),
        ],
    )
    .await;
    let registry = registry(&api.config).await;
    let runtime = Arc::new(AgentRuntime::default());
    let responder = runtime.clone();
    let mut request = request();
    for name in ["switch_query_tab", "remember_fact"] {
        request.ui_tools.push(ToolDef {
            name: name.into(),
            description: name.into(),
            input_schema: json!({"type": "object"}),
        });
    }
    let outcome = runtime
        .run(
            registry.clone(),
            request,
            Arc::new(move |event| {
                if let AgentEvent::UiToolRequest { run_id, call, .. } = event {
                    assert_eq!(call.name, "switch_query_tab");
                    responder
                        .submit(UiToolReply {
                            run_id,
                            call_id: call.id,
                            content: "switched".into(),
                            is_error: false,
                            context: Some(AgentContext {
                                connection_id: Some("other".into()),
                                ..Default::default()
                            }),
                        })
                        .unwrap();
                }
                true
            }),
        )
        .await
        .unwrap();
    assert_eq!(outcome.status, "complete");
    assert!(messages(&registry)
        .await
        .iter()
        .any(|m| m.tool_call_id.as_deref() == Some("c2") && m.is_error == Some(true)));
}

#[test]
fn only_one_task_per_conversation_and_cleanup_on_guard_drop() {
    let runtime = AgentRuntime::default();
    let mut request = request();
    let (guard, cancel) = runtime.begin(&request).unwrap();
    request.run_id = "different".into();
    assert!(runtime.begin(&request).is_err());
    assert!(runtime.ensure_idle(&request.conversation_id).is_err());
    drop(guard);
    assert!(cancel.is_cancelled());
    assert!(runtime.begin(&request).is_ok());
}

#[tokio::test]
async fn context_includes_only_target_rules_and_facts_and_encrypts_legacy_credentials() {
    let api = TestApi::start(ApiProtocol::ChatCompletions, vec![]).await;
    let registry = registry(&api.config).await;
    let pool = &registry.database.pool;
    settings_repo::set_setting(
        pool,
        "ai.config",
        &serde_json::to_string(&api.config).unwrap(),
    )
    .await
    .unwrap();
    let loaded = settings::load(pool).await.unwrap().unwrap();
    assert_eq!(loaded.api_key, "test-secret-key");
    let stored = settings_repo::get_setting(pool, "ai.config")
        .await
        .unwrap()
        .unwrap();
    assert!(!stored.contains("test-secret-key"));
    assert!(stored.contains("apiKeyEncrypted"));
    settings_repo::set_setting(pool, "ai.rules.global", "GLOBAL_RULE")
        .await
        .unwrap();
    settings_repo::set_setting(pool, "ai.rules.conn:target", "TARGET_RULE")
        .await
        .unwrap();
    settings_repo::set_setting(pool, "ai.rules.conn:other", "UNRELATED_SECRET_RULE")
        .await
        .unwrap();
    for scope in ["global", "conn:target", "conn:target:db:shop", "conn:other"] {
        ai_repo::upsert_fact(pool, scope, "key", scope, 1)
            .await
            .unwrap();
    }
    let built = context::build(
        &registry.database,
        &request().context,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    let text = serde_json::to_string(&built.messages).unwrap();
    assert!(text.contains("TARGET_RULE"));
    assert!(text.contains("GLOBAL_RULE"));
    assert!(!text.contains("UNRELATED_SECRET_RULE"));
    assert!(!text.contains("conn:other"));
    assert_eq!(built.summary["factCount"], 3);
}

#[test]
fn history_budget_preserves_tool_batches_repairs_interruption_and_limits_previews() {
    let call = ToolCall {
        id: "error".into(),
        name: "find_documents".into(),
        input: json!({}),
    };
    assert_eq!(
        failure_key(
            &call,
            r#"{"ok":false,"error":{"code":"TIMEOUT"},"executionTimeMs":100}"#
        ),
        failure_key(
            &call,
            r#"{"ok":false,"error":{"code":"TIMEOUT"},"executionTimeMs":300}"#
        )
    );
    let history = vec![
        AgentMessage {
            role: "user".into(),
            content: Some("old".repeat(1000)),
            ..Default::default()
        },
        AgentMessage {
            role: "user".into(),
            content: Some("latest".into()),
            ..Default::default()
        },
        AgentMessage {
            role: "assistant".into(),
            tool_calls: Some(vec![ToolCall {
                id: "c".into(),
                name: "find_documents".into(),
                input: json!({}),
            }]),
            ..Default::default()
        },
    ];
    let (compact, omitted) = context::compact_history(&history, 2000).unwrap();
    assert_eq!(omitted, 1);
    assert_eq!(compact.len(), 3);
    assert_eq!(compact[2].tool_call_id.as_deref(), Some("c"));
    assert_eq!(compact[2].is_error, Some(true));
    assert!(context::compact_history(&history, 10).is_err());
    let old_large_then_new = vec![history[0].clone(), history[1].clone()];
    let (trimmed, omitted) = context::compact_history(&old_large_then_new, 500).unwrap();
    assert_eq!(trimmed.len(), 1);
    assert_eq!(omitted, 1);
    let small: Value = serde_json::from_str(&context::bounded_result(
        json!({"data": {"documents": [{"n": 1}]}}),
    ))
    .unwrap();
    assert!(small.get("modelPreviewTruncated").is_none());
    let large: Value = serde_json::from_str(&context::bounded_result(
        json!({"data": {"documents": [{"n": "x".repeat(20000)}, {"n": "x".repeat(20000)}]}}),
    ))
    .unwrap();
    assert_eq!(large["modelPreviewTruncated"], true);
    assert_eq!(large["data"]["documents"].as_array().unwrap().len(), 1);
    assert!(context::clip("你好你好", 4).starts_with("你\n"));
}

#[tokio::test]
#[ignore = "requires an isolated disposable MongoDB"]
async fn ai_real_mongo_context_query_and_explain_roundtrip() {
    use crate::connection::config::ConnectionConfig;
    use mongodb::bson::{doc, oid::ObjectId, Document};
    let port: u16 = std::env::var("MONGOPILOT_TEST_MONGO_PORT")
        .expect("Set disposable MongoDB port")
        .parse()
        .unwrap();
    let db_name = format!("mongopilot_ai_test_{}", ObjectId::new().to_hex());
    let oid = ObjectId::new();
    let target = json!({"connectionId": "target", "database": db_name, "collection": "orders"});
    let mut find = target.clone();
    find["filter"] = json!({"_id": {"$oid": oid.to_hex()}, "status": 2});
    let mut aggregate = target.clone();
    aggregate["pipeline"] =
        json!([{"$match": {"status": 2}}, {"$group": {"_id": null, "total": {"$sum": "$cents"}}}]);
    let api = TestApi::start(
        ApiProtocol::ChatCompletions,
        vec![
            Reply::Json(chat_tools(vec![
                ("find", "find_documents", find),
                ("agg", "aggregate", aggregate),
                ("plan", "explain", target),
            ])),
            Reply::Json(chat_text("已按业务状态核对订单")),
        ],
    )
    .await;
    let registry = registry(&api.config).await;
    let mut config = ConnectionConfig::from_uri(&format!("mongodb://127.0.0.1:{port}")).unwrap();
    config.id = "target".into();
    registry.database.manager.connect(&config).await.unwrap();
    let client = registry
        .database
        .manager
        .get_client("target")
        .await
        .unwrap();
    let db = client.database(&db_name);
    db.collection::<Document>("orders")
        .insert_many([
            doc! {"_id": oid, "status": 2, "cents": 123456i64},
            doc! {"status": 1, "cents": 999i64},
        ])
        .await
        .unwrap();
    settings_repo::set_setting(
        &registry.database.pool,
        "ai.rules.conn:target",
        "status=2 表示已完成，cents 单位是分",
    )
    .await
    .unwrap();
    let mut request = request();
    request.context.database = Some(db_name);
    request.context.collection = Some("orders".into());
    let (sink, events) = sink();
    let result = AgentRuntime::default()
        .run(registry.clone(), request, sink)
        .await;
    db.drop().await.unwrap();
    registry.database.manager.disconnect("target").await;
    assert_eq!(result.unwrap().status, "complete");
    let history = messages(&registry).await;
    let results: Vec<Value> = history
        .iter()
        .filter(|m| m.role == "tool")
        .map(|m| {
            assert_eq!(m.is_error, Some(false), "{:?}", m.content);
            serde_json::from_str(m.content.as_deref().unwrap()).unwrap()
        })
        .collect();
    assert_eq!(results[0]["data"]["returnedCount"], 1);
    assert_eq!(
        results[0]["data"]["documents"][0]["_id"]["$oid"],
        oid.to_hex()
    );
    assert_eq!(
        results[1]["data"]["documents"][0]["total"]["$numberLong"],
        "123456"
    );
    assert!(events.lock().unwrap().iter().any(
        |e| matches!(e, AgentEvent::Context { summary, .. } if summary["schemaLoaded"] == true)
    ));
    let requests = api.requests.lock().unwrap();
    let system = requests[0]["body"]["messages"][0]["content"]
        .as_str()
        .unwrap();
    assert!(system.contains("status=2"));
    assert!(system.contains("cents"));
}
