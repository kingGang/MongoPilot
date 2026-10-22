use super::client::AiConfig;
use crate::{
    crypto::{aes, key_store},
    error::AppError,
    storage::{database::DbPool, settings_repo},
};
use serde_json::{json, Value};

pub async fn save(pool: &DbPool, config: &AiConfig) -> Result<(), AppError> {
    config.validate(true)?;
    let mut stored =
        serde_json::to_value(config).map_err(|e| AppError::InvalidInput(e.to_string()))?;
    stored["apiKey"] = json!("");
    stored["apiKeyEncrypted"] = json!(aes::encrypt(&config.api_key, key_store::key())?);
    settings_repo::set_setting(pool, "ai.config", &stored.to_string()).await
}

pub async fn load(pool: &DbPool) -> Result<Option<AiConfig>, AppError> {
    let Some(stored) = settings_repo::get_setting(pool, "ai.config").await? else {
        return Ok(None);
    };
    let mut value: Value = serde_json::from_str(&stored)
        .map_err(|_| AppError::InvalidInput("AI 配置损坏，请重新保存".into()))?;
    let encrypted = value["apiKeyEncrypted"].as_str().map(str::to_string);
    if let Some(encrypted) = encrypted.as_ref() {
        value["apiKey"] = json!(aes::decrypt(encrypted, key_store::key())?);
    }
    let mut config: AiConfig = serde_json::from_value(value)
        .map_err(|_| AppError::InvalidInput("AI 配置字段无效，请重新保存".into()))?;
    config.protocol = Some(config.protocol());
    // Upgrade legacy plaintext credentials without changing provider/model settings.
    if encrypted.is_none() && config.validate(true).is_ok() {
        save(pool, &config).await?;
    }
    Ok(Some(config))
}
