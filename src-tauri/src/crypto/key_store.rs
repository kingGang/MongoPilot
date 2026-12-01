use std::path::Path;
use std::sync::OnceLock;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use rand::RngCore;

use crate::error::AppError;

static KEY: OnceLock<String> = OnceLock::new();

const KEY_FILE_NAME: &str = ".encryption.key";
const KEY_BYTES: usize = 32;

pub fn initialize(app_data_dir: &Path) -> Result<(), AppError> {
    if KEY.get().is_some() {
        return Ok(());
    }

    std::fs::create_dir_all(app_data_dir)
        .map_err(|e| AppError::Crypto(format!("无法创建数据目录: {e}")))?;

    let key_path = app_data_dir.join(KEY_FILE_NAME);
    let key = if key_path.exists() {
        let contents = std::fs::read_to_string(&key_path)
            .map_err(|e| AppError::Crypto(format!("无法读取密钥文件: {e}")))?;
        let trimmed = contents.trim().to_string();
        if trimmed.is_empty() {
            return Err(AppError::Crypto(
                "密钥文件 .encryption.key 为空或已损坏".into(),
            ));
        }
        trimmed
    } else {
        let mut buf = [0u8; KEY_BYTES];
        rand::rngs::OsRng.fill_bytes(&mut buf);
        let encoded = BASE64.encode(buf);
        write_key_file(&key_path, &encoded)?;
        encoded
    };

    KEY.set(key)
        .map_err(|_| AppError::Crypto("encryption key already initialized".into()))?;
    Ok(())
}

pub fn key() -> &'static str {
    KEY.get()
        .expect("encryption key not initialized — call key_store::initialize() at startup")
        .as_str()
}

#[cfg(test)]
pub(crate) fn initialize_test() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-key");
        initialize(&directory).unwrap();
    });
}

#[cfg(unix)]
fn write_key_file(path: &Path, encoded: &str) -> Result<(), AppError> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| AppError::Crypto(format!("无法写入密钥文件: {e}")))?;
    file.write_all(encoded.as_bytes())
        .map_err(|e| AppError::Crypto(format!("无法写入密钥文件: {e}")))?;
    Ok(())
}

#[cfg(not(unix))]
fn write_key_file(path: &Path, encoded: &str) -> Result<(), AppError> {
    std::fs::write(path, encoded)
        .map_err(|e| AppError::Crypto(format!("无法写入密钥文件: {e}")))
}
