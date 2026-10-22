pub mod database;

use serde::Serialize;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolError {
    pub code: &'static str,
    pub message: String,
}

impl ToolError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new("INVALID_ARGUMENT", message)
    }
}

impl From<crate::error::AppError> for ToolError {
    fn from(error: crate::error::AppError) -> Self {
        Self::new("DATABASE_ERROR", error.to_string())
    }
}

impl From<mongodb::error::Error> for ToolError {
    fn from(error: mongodb::error::Error) -> Self {
        Self::new("DATABASE_ERROR", error.to_string())
    }
}
