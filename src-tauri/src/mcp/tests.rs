use super::*;
use crate::{
    connection::{config::ConnectionConfig, manager::ConnectionManager},
    desktop::DesktopBridge,
    services::database::DatabaseService,
    storage::{database::init_test_db, history_repo},
};
use mongodb::bson::{doc, oid::ObjectId, DateTime, Decimal128, Document};

struct TestServer {
    url: String,
    client: reqwest::Client,
    session: Option<String>,
    stop: CancellationToken,
    task: JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.cancel();
        self.task.abort();
    }
}

impl TestServer {
    async fn start(registry: Arc<ToolRegistry>, editor: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = CancellationToken::new();
        let app = router(
            registry,
            ToolAccess {
                source: "mcp",
                connections: vec!["shared".into()],
                editor,
            },
            "test-token",
            port,
            stop.clone(),
        );
        let shutdown = stop.clone();
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await
                .unwrap();
        });
        Self {
            url: format!("http://127.0.0.1:{port}/mcp"),
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .build()
                .unwrap(),
            session: None,
            stop,
            task,
        }
    }

    fn post(&self) -> reqwest::RequestBuilder {
        let request = self
            .client
            .post(&self.url)
            .bearer_auth("test-token")
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2025-11-25");
        if let Some(session) = &self.session {
            request.header("MCP-Session-Id", session)
        } else {
            request
        }
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Value {
        let response = self
            .post()
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
            .send()
            .await
            .unwrap();
        let status = response.status();
        if let Some(session) = response.headers().get("mcp-session-id") {
            self.session = Some(session.to_str().unwrap().into());
        }
        let body = response.text().await.unwrap();
        assert!(status.is_success(), "HTTP {status}: {body}");
        if let Ok(value) = serde_json::from_str::<Value>(&body) {
            return value;
        }
        body.lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
            .find(|value| value.get("id").is_some())
            .unwrap_or_else(|| panic!("No JSON-RPC response: {body}"))
    }

    async fn initialize(&mut self) {
        let response = self
            .rpc(
                "initialize",
                json!({"protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "mongopilot-tests", "version": "1"}}),
            )
            .await;
        assert!(
            response["result"]["capabilities"]["tools"].is_object(),
            "{response}"
        );
        self.post()
            .json(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }

    async fn call(&mut self, name: &str, arguments: Value) -> Value {
        let response = self
            .rpc("tools/call", json!({"name": name, "arguments": arguments}))
            .await;
        assert!(response.get("error").is_none(), "{response}");
        response["result"].clone()
    }
}

async fn registry() -> Arc<ToolRegistry> {
    let pool = init_test_db().await;
    sqlx::query("INSERT INTO connections (id, name, password_encrypted, ssh_password_encrypted) VALUES ('shared', 'Shared connection', 'SECRET_PASSWORD', 'SECRET_SSH'), ('private', 'Private connection', 'PRIVATE_SECRET', NULL)")
        .execute(&pool).await.unwrap();
    ToolRegistry::new(
        DatabaseService::new(ConnectionManager::new(), pool),
        DesktopBridge::new(None),
    )
}

#[tokio::test]
async fn mcp_http_auth_origin_limits_and_tool_errors() {
    let registry = registry().await;
    let mut server = TestServer::start(registry, false).await;
    assert_eq!(
        server
            .client
            .post(&server.url)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        server
            .post()
            .header("Origin", "https://evil.example")
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        server
            .post()
            .header("Host", "evil.example")
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    server.initialize().await;
    let tools = server.rpc("tools/list", json!({})).await;
    assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 7);
    let connections = server.call("list_connections", json!({})).await;
    let serialized = connections.to_string();
    assert!(!serialized.contains("SECRET"));
    assert!(!serialized.contains("private"));
    assert_eq!(
        connections["structuredContent"]["data"]["connections"][0]["id"],
        "shared"
    );
    let denied = server
        .call(
            "find_documents",
            json!({"connectionId": "private", "database": "db", "collection": "items"}),
        )
        .await;
    assert_eq!(denied["isError"], true);
    assert_eq!(
        denied["structuredContent"]["error"]["code"],
        "ACCESS_DENIED"
    );
    let invalid = server.call("find_documents", json!({"connectionId": "shared", "database": "db", "collection": "items", "unexpected": true})).await;
    assert_eq!(
        invalid["structuredContent"]["error"]["code"],
        "INVALID_ARGUMENT"
    );
    let unavailable = server
        .call(
            "find_documents",
            json!({"connectionId": "shared", "database": "db", "collection": "items"}),
        )
        .await;
    assert_eq!(
        unavailable["structuredContent"]["error"]["code"],
        "CONNECTION_NOT_OPEN"
    );
    let write = server.call("aggregate", json!({"connectionId": "shared", "database": "db", "collection": "items", "pipeline": [{"$facet": {"x": [{"$out": "copy"}]}}]})).await;
    assert_eq!(
        write["structuredContent"]["error"]["code"],
        "OPERATION_NOT_ALLOWED"
    );
    let ui = server.call("get_app_context", json!({})).await;
    assert_eq!(
        ui["structuredContent"]["error"]["code"],
        "TOOL_NOT_AVAILABLE"
    );
    let oversized = server
        .post()
        .header("Content-Type", "application/json")
        .body(" ".repeat(300 * 1024))
        .send()
        .await
        .unwrap();
    assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn mcp_editor_tools_are_explicit_and_acknowledged() {
    let mut server = TestServer::start(registry().await, true).await;
    server.initialize().await;
    let tools = server.rpc("tools/list", json!({})).await;
    assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 10);
    let ui = server.call("get_app_context", json!({})).await;
    assert_eq!(ui["structuredContent"]["error"]["code"], "UI_UNAVAILABLE");
}

#[tokio::test]
async fn mcp_settings_start_stop_token_rotation_and_bind_failure() {
    let registry = registry().await;
    key_store::initialize_test();
    let controller = McpController::new(registry.clone(), registry.database.pool.clone());
    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let mut settings = McpSettings {
        enabled: true,
        port,
        allowed_connection_ids: vec!["shared".into()],
        editor_enabled: false,
    };
    controller.configure(settings.clone(), false).await.unwrap();
    assert!(controller.status().await.running);
    let old_configs = controller.client_configs().await;
    let claude: Value = serde_json::from_str(old_configs["claude"].as_str().unwrap()).unwrap();
    let old_header = claude["mcpServers"]["mongopilot"]["headers"]["Authorization"]
        .as_str()
        .unwrap();
    let encrypted = settings_repo::get_setting(&registry.database.pool, "mcp.token.encrypted")
        .await
        .unwrap()
        .unwrap();
    assert!(!encrypted.contains(old_header.trim_start_matches("Bearer ")));
    assert_eq!(
        format!(
            "Bearer {}",
            aes::decrypt(&encrypted, key_store::key()).unwrap()
        ),
        old_header
    );
    controller.configure(settings.clone(), true).await.unwrap();
    assert_ne!(controller.client_configs().await, old_configs);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    let url = controller.status().await.url.unwrap();
    assert_eq!(
        client
            .post(&url)
            .header("Authorization", old_header)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    settings.enabled = false;
    controller.configure(settings.clone(), false).await.unwrap();
    assert!(!controller.status().await.running);
    assert!(client.post(url).send().await.is_err());
    let busy = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    settings.enabled = true;
    assert!(controller.configure(settings, false).await.is_err());
    let state = controller.status().await;
    assert!(!state.running);
    assert!(!state.settings.enabled);
    assert!(state.error.is_some());
    drop(busy);
    // Remove only the files created by this test, never application data.
}

/// Run only against an isolated disposable MongoDB: MONGOPILOT_TEST_MONGO_PORT=<port>.
#[tokio::test]
#[ignore = "requires an isolated disposable MongoDB"]
async fn mcp_real_mongo_roundtrip() {
    let port = std::env::var("MONGOPILOT_TEST_MONGO_PORT")
        .expect("Set the disposable MongoDB port")
        .parse::<u16>()
        .unwrap();
    let registry = registry().await;
    let mut config = ConnectionConfig::from_uri(&format!("mongodb://127.0.0.1:{port}")).unwrap();
    config.id = "shared".into();
    registry.database.manager.connect(&config).await.unwrap();
    let client = registry
        .database
        .manager
        .get_client("shared")
        .await
        .unwrap();
    let db_name = format!("mongopilot_test_{}", new_token().replace('-', "_"));
    let db = client.database(&db_name);
    let items = db.collection::<Document>("items");
    let oid = ObjectId::new();
    items
        .insert_many([
            doc! {"_id": oid, "n": 1, "large": 9007199254740993i64, "time": DateTime::now(),
            "price": "12.30".parse::<Decimal128>().unwrap(), "nested": [{"x": 1}, {"x": 2}]},
            doc! {"n": 2},
            doc! {"n": 3},
        ])
        .await
        .unwrap();
    let mut server = TestServer::start(registry.clone(), false).await;
    server.initialize().await;
    let base = json!({"connectionId": "shared", "database": db_name, "collection": "items"});
    let mut args = base.clone();
    args["limit"] = json!(2);
    args["sort"] = json!({"n": 1});
    let page = server.call("find_documents", args.clone()).await;
    assert_eq!(page["isError"], false, "{page}");
    let data = &page["structuredContent"]["data"];
    assert_eq!(data["returnedCount"], 2);
    assert_eq!(data["hasMore"], true);
    assert_eq!(data["nextOffset"], 2);
    assert_eq!(
        data["documents"][0]["large"]["$numberLong"],
        "9007199254740993"
    );
    assert_eq!(data["documents"][0]["price"]["$numberDecimal"], "12.30");
    args["skip"] = json!(2);
    let last = server.call("find_documents", args).await;
    assert_eq!(last["structuredContent"]["data"]["returnedCount"], 1);
    assert_eq!(last["structuredContent"]["data"]["hasMore"], false);
    let mut typed = base.clone();
    typed["filter"] = json!({"_id": {"$oid": oid.to_hex()}});
    assert_eq!(
        server.call("find_documents", typed).await["structuredContent"]["data"]["returnedCount"],
        1
    );
    let description = server.call("describe_collection", base.clone()).await;
    assert_eq!(description["isError"], false, "{description}");
    for field in description["structuredContent"]["data"]["schema"]["fields"]
        .as_array()
        .unwrap()
    {
        assert!(field["sampleValues"].as_array().unwrap().is_empty());
        assert!(field["occurrencePercent"].as_f64().unwrap() <= 100.0);
    }
    let mut aggregate = base.clone();
    aggregate["pipeline"] = json!([{"$group": {"_id": null, "sum": {"$sum": "$n"}}}]);
    let result = server.call("aggregate", aggregate).await;
    assert_eq!(
        result["structuredContent"]["data"]["documents"][0]["sum"]["$numberInt"], "6",
        "{result}"
    );
    let explain = server.call("explain", base.clone()).await;
    assert_eq!(explain["isError"], false, "{explain}");
    let mut denied = base;
    denied["pipeline"] = json!([{"$merge": "copy"}]);
    assert_eq!(
        server.call("aggregate", denied).await["structuredContent"]["error"]["code"],
        "OPERATION_NOT_ALLOWED"
    );
    assert_eq!(items.count_documents(doc! {}).await.unwrap(), 3);
    assert!(!db
        .list_collection_names()
        .await
        .unwrap()
        .contains(&"copy".to_string()));
    assert_eq!(
        history_repo::list_history(&registry.database.pool, "shared", 20, 0)
            .await
            .unwrap()
            .len(),
        6
    );
    db.drop().await.unwrap();
}
