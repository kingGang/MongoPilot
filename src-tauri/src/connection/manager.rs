use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::RwLock;

use mongodb::{
    options::{AuthMechanism, ClientOptions, Credential, Tls, TlsOptions},
    Client,
};

use crate::connection::config::ConnectionConfig;
use crate::connection::ssh_tunnel::{SshAuth, SshTunnel};
use crate::error::AppError;

/// RAII 临时 PEM 文件守卫：离开作用域自动删除（除非调用 `disarm` 交由连接生命周期托管）
struct TempFileGuard(Option<PathBuf>);

impl TempFileGuard {
    fn empty() -> Self {
        Self(None)
    }

    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) -> Option<PathBuf> {
        self.0.take()
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// 客户端证书 (cert+key 合一的 PEM) 的解析结果: `(path, is_temp)`.
/// MongoDB 驱动的 `tlsCertificateKeyFile` 要一个同时含证书和私钥的 PEM 文件;
/// UI 里 cert / key 是分开两栏, 因此:
///   - 只填了 cert (通常本身就是合并 PEM) -> 直接用;
///   - cert 和 key 分开两个文件 -> 读出来拼成一个带私有权限的临时 PEM 再用.
fn resolve_cert_key_file(config: &ConnectionConfig) -> Result<Option<(PathBuf, bool)>, AppError> {
    let cert = config.tls_cert_file.as_deref().filter(|s| !s.is_empty());
    let key = config.tls_key_file.as_deref().filter(|s| !s.is_empty());
    match (cert, key) {
        (Some(c), None) => Ok(Some((PathBuf::from(c), false))),
        (None, Some(k)) => Ok(Some((PathBuf::from(k), false))),
        (Some(c), Some(k)) if c == k => Ok(Some((PathBuf::from(c), false))),
        (Some(c), Some(k)) => combine_cert_key(c, k).map(|p| Some((p, true))),
        (None, None) => Ok(None),
    }
}

/// 把分开的 cert / key 文件拼成一个唯一临时 PEM (cert 在前, key 在后).
fn combine_cert_key(cert_path: &str, key_path: &str) -> Result<PathBuf, AppError> {
    use std::hash::{Hash, Hasher};
    let cert = std::fs::read(cert_path).map_err(|e| {
        AppError::Connection(format!("读取 TLS 证书文件失败（{cert_path}）：{e}"))
    })?;
    let key = std::fs::read(key_path).map_err(|e| {
        AppError::Connection(format!("读取 TLS 私钥文件失败（{key_path}）：{e}"))
    })?;
    let mut combined = cert;
    combined.push(b'\n');
    combined.extend_from_slice(&key);

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    cert_path.hash(&mut hasher);
    key_path.hash(&mut hasher);
    let nonce: u64 = rand::random();
    let path = std::env::temp_dir().join(format!(
        "mongopilot-tls-{:x}-{:x}.pem",
        hasher.finish(),
        nonce
    ));

    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| AppError::Connection(format!("创建临时 TLS PEM 文件失败: {e}")))?
    };
    #[cfg(not(unix))]
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| AppError::Connection(format!("创建临时 TLS PEM 文件失败: {e}")))?;

    if let Err(e) = file.write_all(&combined) {
        drop(file);
        let _ = std::fs::remove_file(&path);
        return Err(AppError::Connection(format!(
            "写入临时 TLS PEM 文件失败: {e}"
        )));
    }
    Ok(path)
}

/// 把 config 里的认证机制 / TLS 证书应用到已 parse 的 ClientOptions 上.
/// 返回临时 PEM 守卫，调用方需在连接建立期间保持其存活并在断开时清理.
fn apply_auth_and_tls(
    opts: &mut ClientOptions,
    config: &ConnectionConfig,
) -> Result<TempFileGuard, AppError> {
    let mut temp_guard = TempFileGuard::empty();

    // ---- TLS ----
    if config.tls {
        let mut tls = TlsOptions::builder().build();
        if let Some(ca) = config.tls_ca_file.as_deref().filter(|s| !s.is_empty()) {
            tls.ca_file_path = Some(PathBuf::from(ca));
        }
        if let Some((cert_key, is_temp)) = resolve_cert_key_file(config)? {
            if is_temp {
                temp_guard = TempFileGuard::new(cert_key.clone());
            }
            tls.cert_key_file_path = Some(cert_key);
        }
        if config.tls_allow_invalid {
            // 当前 TLS 后端只暴露 allow_invalid_certificates (它已放行自签/过期/主机名不匹配)
            tls.allow_invalid_certificates = Some(true);
        }
        opts.tls = Some(Tls::Enabled(tls));
    }

    // ---- 认证机制 ----
    // x509: 证书即身份, 无密码, authSource 必须是 $external, 用户名可省 (从证书 subject 取).
    // ldap: PLAIN 机制, 明文用户名/密码走 $external.
    match config.auth_type.as_str() {
        "x509" => {
            opts.credential = Some(
                Credential::builder()
                    .username(config.username.clone())
                    .source("$external".to_string())
                    .mechanism(AuthMechanism::MongoDbX509)
                    .build(),
            );
        }
        "ldap" => {
            opts.credential = Some(
                Credential::builder()
                    .username(config.username.clone())
                    .password(config.password.clone())
                    .source("$external".to_string())
                    .mechanism(AuthMechanism::Plain)
                    .build(),
            );
        }
        _ => {}
    }

    Ok(temp_guard)
}

/// 持有活跃的 MongoDB 客户端连接，以连接配置 ID 为键。
#[derive(Clone)]
pub struct ConnectionManager {
    clients: Arc<RwLock<HashMap<String, Client>>>,
    tunnels: Arc<RwLock<HashMap<String, SshTunnel>>>,
    temp_tls_files: Arc<RwLock<HashMap<String, PathBuf>>>,
    read_only: Arc<RwLock<HashMap<String, bool>>>,
}

impl Default for ConnectionManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ConnectionManager {
    pub fn new() -> Self {
        Self {
            clients: Arc::new(RwLock::new(HashMap::new())),
            tunnels: Arc::new(RwLock::new(HashMap::new())),
            temp_tls_files: Arc::new(RwLock::new(HashMap::new())),
            read_only: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// 将连接/测试阶段的 MongoDB 驱动错误转为可读说明；若经过 SSH 隧道，将 127.0.0.1:localPort 还原为真实目标地址
    fn format_connect_error(
        err: mongodb::error::Error,
        config: &ConnectionConfig,
        local_port: Option<u16>,
    ) -> AppError {
        let mut msg = crate::error::format_mongo_error(&err);
        if let Some(port) = local_port {
            let local_addr = format!("127.0.0.1:{port}");
            let real_target = format!("{}:{}（经 SSH 隧道）", config.host, config.port);
            msg = msg.replace(&local_addr, &real_target);
        }
        AppError::Connection(msg)
    }

    /// 检查连接是否为只读
    pub async fn is_read_only(&self, id: &str) -> bool {
        let map = self.read_only.read().await;
        *map.get(id).unwrap_or(&true)
    }

    /// 更新只读状态（保存配置后调用）
    pub async fn update_read_only(&self, id: &str, val: bool) {
        let mut map = self.read_only.write().await;
        map.insert(id.to_string(), val);
    }

    /// 如果启用了 SSH，建立独立隧道返回；否则返回 None（不提前写入管理器状态，避免失败或测试泄漏/误关活跃连接）
    async fn start_tunnel(config: &ConnectionConfig) -> Result<Option<SshTunnel>, AppError> {
        if !config.ssh_enabled {
            return Ok(None);
        }

        let ssh_host = config
            .ssh_host
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Connection("SSH 主机地址未设置".into()))?;
        let ssh_port = config.ssh_port.unwrap_or(22);
        let ssh_username = config
            .ssh_username
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Connection("SSH 用户名未设置".into()))?;

        let ssh_auth = match config.ssh_auth_type.as_deref().unwrap_or("password") {
            "privateKey" => {
                let key_path = config
                    .ssh_private_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| AppError::Connection("SSH 私钥路径未设置".into()))?;
                SshAuth::PrivateKey {
                    key_path: key_path.to_string(),
                    passphrase: config.ssh_passphrase.clone(),
                }
            }
            _ => {
                let password = config
                    .ssh_password
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| AppError::Connection("SSH 密码未设置".into()))?;
                SshAuth::Password(password.to_string())
            }
        };

        let tunnel = SshTunnel::start(
            ssh_host,
            ssh_port,
            ssh_username,
            ssh_auth,
            &config.host,
            config.port,
        )
        .await?;

        Ok(Some(tunnel))
    }

    /// 构建 MongoDB URI，如果有隧道则替换 host:port 为 localhost:localPort
    fn build_uri(config: &ConnectionConfig, local_port: Option<u16>) -> String {
        if let Some(port) = local_port {
            // SSH 隧道模式：连接到 localhost:localPort
            let mut tunneled = config.clone();
            tunneled.host = "127.0.0.1".to_string();
            tunneled.port = port;
            tunneled.srv = false; // SRV 不兼容隧道
            tunneled.to_driver_uri()
        } else {
            config.to_driver_uri()
        }
    }

    /// 打开连接并存储 Client 以复用。
    pub async fn connect(&self, config: &ConnectionConfig) -> Result<(), AppError> {
        let tunnel = Self::start_tunnel(config).await?;
        let local_port = tunnel.as_ref().map(|t| t.local_port);
        let uri = Self::build_uri(config, local_port);

        let mut opts = ClientOptions::parse(&uri)
            .await
            .map_err(|e| Self::format_connect_error(e, config, local_port))?;

        opts.app_name = Some("MongoPilot".to_string());
        opts.connect_timeout = Some(std::time::Duration::from_secs(10));
        opts.server_selection_timeout = Some(std::time::Duration::from_secs(10));
        // 连接池保活：防止空闲连接被服务器断开
        opts.heartbeat_freq = Some(std::time::Duration::from_secs(30));
        opts.max_idle_time = Some(std::time::Duration::from_secs(300));
        opts.min_pool_size = Some(1);
        opts.max_pool_size = Some(10);
        opts.retry_writes = Some(true);
        opts.retry_reads = Some(true);

        // 强制单节点模式: 除非用户在 URI 里显式配置了 replicaSet,
        // 否则一律走 directConnection=true, 避免 driver 拓扑探测/SDAM 把
        // 流量 fan-out 到多个 host, 也能规避某些服务端回包错位导致
        // CommandNotFound 之类 wire protocol 错位问题.
        if opts.repl_set_name.is_none() {
            opts.direct_connection = Some(true);
        }

        let mut temp_pem = apply_auth_and_tls(&mut opts, config)?;

        let client = Client::with_options(opts)
            .map_err(|e| Self::format_connect_error(e, config, local_port))?;

        // 通过 ping 验证连通性（若失败，tunnel 和 temp_pem 自动 Drop 清理）
        client
            .database("admin")
            .run_command(mongodb::bson::doc! { "ping": 1 })
            .await
            .map_err(|e| Self::format_connect_error(e, config, local_port))?;

        {
            let mut clients = self.clients.write().await;
            clients.insert(config.id.clone(), client);
        }
        {
            let mut tunnels = self.tunnels.write().await;
            let old = match tunnel {
                Some(t) => tunnels.insert(config.id.clone(), t),
                None => tunnels.remove(&config.id),
            };
            if let Some(old_tunnel) = old {
                old_tunnel.close();
            }
        }
        {
            let mut files = self.temp_tls_files.write().await;
            let old = match temp_pem.disarm() {
                Some(p) => files.insert(config.id.clone(), p),
                None => files.remove(&config.id),
            };
            if let Some(old_path) = old {
                let _ = std::fs::remove_file(old_path);
            }
        }
        {
            let mut ro = self.read_only.write().await;
            ro.insert(config.id.clone(), config.read_only);
        }

        Ok(())
    }

    /// 测试连接但不存储（本地持有隧道与临时 PEM，不干扰活跃连接并在退出时自动清理）。
    pub async fn test_connection(
        &self,
        config: &ConnectionConfig,
    ) -> Result<ServerInfo, AppError> {
        let _tunnel = Self::start_tunnel(config).await?;
        let local_port = _tunnel.as_ref().map(|t| t.local_port);
        let uri = Self::build_uri(config, local_port);

        let mut opts = ClientOptions::parse(&uri)
            .await
            .map_err(|e| Self::format_connect_error(e, config, local_port))?;

        opts.app_name = Some("MongoPilot".to_string());
        opts.connect_timeout = Some(std::time::Duration::from_secs(10));
        opts.server_selection_timeout = Some(std::time::Duration::from_secs(10));
        opts.retry_writes = Some(true);
        opts.retry_reads = Some(true);

        if opts.repl_set_name.is_none() {
            opts.direct_connection = Some(true);
        }

        let _temp_pem = apply_auth_and_tls(&mut opts, config)?;

        let client = Client::with_options(opts)
            .map_err(|e| Self::format_connect_error(e, config, local_port))?;

        let result = client
            .database("admin")
            .run_command(mongodb::bson::doc! { "buildInfo": 1 })
            .await
            .map_err(|e| Self::format_connect_error(e, config, local_port))?;

        let version = result
            .get_str("version")
            .unwrap_or("unknown")
            .to_string();

        // `hello` 是 MongoDB 4.4.1 才加的; 4.2.x 及更老只有 `isMaster`.
        // 先试 hello, 服务器返回 CommandNotFound 时退回 isMaster.
        let admin = client.database("admin");
        let info_doc: mongodb::bson::Document = match admin
            .run_command(mongodb::bson::doc! { "hello": 1 })
            .await
        {
            Ok(d) => d,
            Err(e) => {
                let s = e.to_string();
                if s.contains("CommandNotFound") || s.contains("no such command") {
                    admin
                        .run_command(mongodb::bson::doc! { "isMaster": 1 })
                        .await
                        .map_err(|e2| Self::format_connect_error(e2, config, local_port))?
                } else {
                    return Err(Self::format_connect_error(e, config, local_port));
                }
            }
        };

        // hello 返回 isWritablePrimary, isMaster 返回 ismaster —— 两边都兼容
        let is_primary = info_doc
            .get_bool("isWritablePrimary")
            .or_else(|_| info_doc.get_bool("ismaster"))
            .unwrap_or(false);
        let set_name = info_doc
            .get_str("setName")
            .ok()
            .map(|s: &str| s.to_string());

        let topology = if set_name.is_some() {
            if is_primary { "Primary" } else { "Secondary" }
        } else {
            "Standalone"
        };

        Ok(ServerInfo {
            version,
            topology: topology.to_string(),
            replica_set: set_name,
        })
    }

    /// 断开并移除客户端、隧道和临时 TLS 文件。
    pub async fn disconnect(&self, id: &str) {
        let mut clients = self.clients.write().await;
        clients.remove(id);

        let mut tunnels = self.tunnels.write().await;
        if let Some(tunnel) = tunnels.remove(id) {
            tunnel.close();
        }

        let mut files = self.temp_tls_files.write().await;
        if let Some(path) = files.remove(id) {
            let _ = std::fs::remove_file(path);
        }

        let mut ro = self.read_only.write().await;
        ro.remove(id);
    }

    /// 获取活跃客户端的引用。
    pub async fn get_client(&self, id: &str) -> Result<Client, AppError> {
        let clients = self.clients.read().await;
        clients
            .get(id)
            .cloned()
            .ok_or_else(|| AppError::Connection(format!("{id} 没有活跃连接")))
    }

    /// 列出所有活跃连接的 ID。
    pub async fn active_ids(&self) -> Vec<String> {
        let clients = self.clients.read().await;
        clients.keys().cloned().collect()
    }
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerInfo {
    pub version: String,
    pub topology: String,
    pub replica_set: Option<String>,
}
