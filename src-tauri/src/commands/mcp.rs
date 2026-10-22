use crate::{
    desktop::{DesktopBridge, DesktopReply},
    error::AppError,
    mcp::{McpController, McpSettings, McpStatus},
};
use serde_json::Value;
use tauri::State;

#[tauri::command]
pub async fn get_mcp_status(controller: State<'_, McpController>) -> Result<McpStatus, AppError> {
    Ok(controller.status().await)
}

#[tauri::command]
pub async fn save_mcp_settings(
    controller: State<'_, McpController>,
    settings: McpSettings,
    rotate_token: Option<bool>,
) -> Result<McpStatus, AppError> {
    controller
        .configure(settings, rotate_token.unwrap_or(false))
        .await?;
    Ok(controller.status().await)
}

#[tauri::command]
pub async fn get_mcp_client_configs(
    controller: State<'_, McpController>,
) -> Result<Value, AppError> {
    Ok(controller.client_configs().await)
}

#[tauri::command]
pub fn reply_mcp_desktop(bridge: State<'_, DesktopBridge>, reply: DesktopReply) {
    bridge.reply(reply);
}
