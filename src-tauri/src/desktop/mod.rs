//! Request/reply bridge. Database tools never execute JavaScript in the webview.
use crate::services::ToolError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tauri::{AppHandle, Emitter};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

type ReplySender = oneshot::Sender<Result<Value, ToolError>>;

#[derive(Clone)]
pub struct DesktopBridge {
    app: Option<AppHandle>,
    pending: Arc<Mutex<HashMap<String, ReplySender>>>,
    sequence: Arc<AtomicU64>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DesktopRequest {
    request_id: String,
    action: String,
    arguments: Value,
    expires_at: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DesktopReply {
    pub request_id: String,
    pub result: Option<Value>,
    pub error: Option<String>,
    pub error_code: Option<String>,
}

/// Removes abandoned requests even when an enclosing timeout drops the future.
struct PendingGuard {
    id: String,
    pending: Arc<Mutex<HashMap<String, ReplySender>>>,
}
impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.pending.lock().unwrap().remove(&self.id);
    }
}

impl DesktopBridge {
    pub fn new(app: Option<AppHandle>) -> Self {
        Self {
            app,
            pending: Arc::new(Mutex::new(HashMap::new())),
            sequence: Arc::new(AtomicU64::new(0)),
        }
    }

    pub async fn request(
        &self,
        action: &str,
        arguments: Value,
        cancellation: &CancellationToken,
    ) -> Result<Value, ToolError> {
        let app = self
            .app
            .as_ref()
            .ok_or_else(|| ToolError::new("UI_UNAVAILABLE", "MongoPilot desktop is unavailable"))?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let timeout_secs = if action == "authorize_write" { 120 } else { 4 };
        let id = format!("{now}-{}", self.sequence.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id.clone(), tx);
        let _guard = PendingGuard {
            id: id.clone(),
            pending: self.pending.clone(),
        };
        app.emit_to(
            "main",
            "mcp:desktop-request",
            DesktopRequest {
                request_id: id,
                action: action.into(),
                arguments,
                expires_at: now + timeout_secs * 1000,
            },
        )
        .map_err(|_| ToolError::new("UI_UNAVAILABLE", "Unable to reach MongoPilot desktop"))?;
        let result = tokio::select! {
            _ = cancellation.cancelled() => Err(ToolError::new("CANCELLED", "Request cancelled")),
            reply = tokio::time::timeout(Duration::from_secs(timeout_secs), rx) => match reply {
                Ok(Ok(result)) => result,
                _ => Err(ToolError::new("UI_UNAVAILABLE", "Desktop request expired without acknowledgement")),
            }
        };
        let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
        if elapsed >= now + timeout_secs * 1000 {
            return Err(ToolError::new("UI_UNAVAILABLE", "Desktop request expired"));
        }
        result
    }

    pub fn reply(&self, reply: DesktopReply) {
        if let Some(sender) = self.pending.lock().unwrap().remove(&reply.request_id) {
            let result = if let Some(error) = reply.error {
                let code = match reply.error_code.as_deref() {
                    Some("REVISION_CONFLICT") => "REVISION_CONFLICT",
                    Some("TAB_NOT_FOUND") => "TAB_NOT_FOUND",
                    _ => "UI_ERROR",
                };
                Err(ToolError::new(code, error))
            } else {
                Ok(reply.result.unwrap_or(Value::Null))
            };
            let _ = sender.send(result);
        }
    }

    pub fn emit_result(&self, result: Value) {
        if let Some(app) = &self.app {
            let _ = app.emit_to("main", "mcp:query-result", result);
        }
    }
}
