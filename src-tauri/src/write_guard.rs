//! Every database mutation crosses this boundary. Approval is tied to this one
//! immutable backend request; neither model messages nor connection settings grant it.
use crate::{
    connection::manager::ConnectionManager,
    desktop::DesktopBridge,
    error::AppError,
    storage::{connection_repo, database::DbPool},
};
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

pub async fn authorize(
    app: &AppHandle,
    manager: &ConnectionManager,
    connection_id: &str,
    database: &str,
    operation: &str,
    details: Value,
) -> Result<(), AppError> {
    ensure_writable(manager.is_read_only(connection_id).await)?;
    // Reject disconnected targets before requesting a decision.
    manager.get_client(connection_id).await?;
    let name = if let Some(pool) = app.try_state::<DbPool>() {
        connection_repo::get_connection(&pool, connection_id)
            .await
            .ok()
            .map(|r| r.name)
    } else {
        None
    };
    let bridge = app.try_state::<DesktopBridge>().ok_or_else(|| {
        AppError::InvalidInput("WRITE_NOT_AUTHORIZED: 授权界面不可用，未执行写入".into())
    })?;
    let deadline = Instant::now() + Duration::from_secs(120);
    let connection_name = name.unwrap_or_else(|| connection_id.into());
    let reply = bridge
        .request(
            "authorize_write",
            json!({
                "connectionId": connection_id, "connectionName": connection_name,
                "database": database, "operation": operation, "details": details,
            }),
            &CancellationToken::new(),
        )
        .await
        .map_err(|e| {
            AppError::InvalidInput(format!("WRITE_NOT_AUTHORIZED: {}，未执行写入", e.message))
        })?;
    ensure_writable(manager.is_read_only(connection_id).await)?;
    if reply.get("reviewed").and_then(Value::as_bool) != Some(true) {
        return Err(AppError::InvalidInput(
            "WRITE_NOT_AUTHORIZED: 用户未确认操作明细".into(),
        ));
    }
    // The editor currently evaluates JavaScript in the webview. Its IPC replies
    // must never be sufficient to grant writes. This callback stays entirely in
    // Rust/native UI, outside script globals and the MCP transport.
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(|| AppError::InvalidInput("WRITE_NOT_AUTHORIZED: 授权已超时".into()))?;
    let raw = serde_json::to_string_pretty(&details).unwrap_or_default();
    let mut preview: String = raw.chars().take(1600).collect();
    if preview.len() < raw.len() {
        preview.push_str("\n[原生窗口为摘要；完整参数见应用内审阅窗口]");
    }
    let (sender, receiver) = oneshot::channel();
    let mut dialog = app.dialog().message(format!(
        "连接：{connection_name} ({connection_id})\n数据库：{database}\n操作：{operation}\n\n{preview}\n\n仅授权本次操作；拒绝或超时不执行。"
    )).title("MongoPilot · 最终写入授权").kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom("授权本次写入".into(), "拒绝".into()));
    if let Some(window) = app.get_webview_window("main") {
        dialog = dialog.parent(&window);
    }
    dialog.show(move |approved| {
        let _ = sender.send(approved);
    });
    let approved = tokio::time::timeout(remaining, receiver)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(false)
        && Instant::now() < deadline;
    validate_decision(
        &json!({"approved": approved}),
        manager.is_read_only(connection_id).await,
    )?;
    tracing::info!(
        connection_id,
        database,
        operation,
        "User authorized this database operation"
    );
    Ok(())
}

fn ensure_writable(read_only: bool) -> Result<(), AppError> {
    if read_only {
        Err(AppError::InvalidInput(
            "只读连接：用户授权和 AI 均不能执行数据库写操作".into(),
        ))
    } else {
        Ok(())
    }
}

fn validate_decision(reply: &Value, read_only: bool) -> Result<(), AppError> {
    ensure_writable(read_only)?;
    if reply.get("approved").and_then(Value::as_bool) != Some(true) {
        return Err(AppError::InvalidInput(
            "WRITE_NOT_AUTHORIZED: 用户未授权本次写操作".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn read_only_cannot_be_overridden_and_approval_must_be_explicit() {
        assert!(validate_decision(&json!({"approved": true}), true).is_err());
        for reply in [
            json!(null),
            json!({}),
            json!({"approved": false}),
            json!({"approved": "true"}),
        ] {
            assert!(validate_decision(&reply, false).is_err());
        }
        assert!(validate_decision(&json!({"approved": true}), false).is_ok());
    }

    #[tokio::test]
    async fn unknown_and_read_only_connections_fail_closed_including_after_user_approval() {
        let manager = ConnectionManager::new();
        assert!(ensure_writable(manager.is_read_only("missing").await).is_err());
        manager.update_read_only("target", false).await;
        assert!(validate_decision(
            &json!({"approved": true}),
            manager.is_read_only("target").await
        )
        .is_ok());
        manager.update_read_only("target", true).await;
        assert!(validate_decision(
            &json!({"approved": true}),
            manager.is_read_only("target").await
        )
        .is_err());
    }
}
