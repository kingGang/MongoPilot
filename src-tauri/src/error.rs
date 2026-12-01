use std::io::ErrorKind as IoErrorKind;

use mongodb::error::{
    BulkWriteError, ErrorKind as MongoErrorKind, InsertManyError, WriteConcernError, WriteError,
    WriteFailure,
};
use serde::Serialize;

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("数据库错误: {0}")]
    Database(#[from] sqlx::Error),

    #[error("{}", format_mongo_error(.0))]
    Mongo(#[from] mongodb::error::Error),

    #[error("加密错误: {0}")]
    Crypto(String),

    #[error("{0}")]
    Connection(String),

    #[error("未找到: {0}")]
    NotFound(String),

    #[error("输入无效: {0}")]
    InvalidInput(String),
}

impl Serialize for AppError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

/// 将 MongoDB Rust 驱动原始错误格式化为清晰、定位准确的中文说明
pub fn format_mongo_error(err: &mongodb::error::Error) -> String {
    match err.kind.as_ref() {
        MongoErrorKind::Authentication { message, .. } => classify_auth_message(message),
        MongoErrorKind::ServerSelection { message, .. } => classify_server_selection(message),
        MongoErrorKind::IncompatibleServer { message, .. } => parse_wire_version_error(message)
            .unwrap_or_else(|| format!("服务端版本不支持此操作：{}", strip_driver_noise(message))),
        MongoErrorKind::DnsResolve { message, .. } => format!(
            "DNS 解析失败：无法解析主机地址（若开启了 SRV，请确认当前网络 DNS 支持 SRV 记录）。详情：{}",
            strip_driver_noise(message)
        ),
        MongoErrorKind::InvalidTlsConfig { message, .. } => format!(
            "TLS 配置无效：{}（请检查 CA / 证书 / 私钥文件路径是否存在且为有效 PEM 格式）",
            strip_driver_noise(message)
        ),
        MongoErrorKind::InvalidArgument { message, .. } => {
            format!("连接配置或参数无效：{}", strip_driver_noise(message))
        }
        MongoErrorKind::Io(io_err) => classify_io_error(io_err),
        MongoErrorKind::Command(cmd_err) => {
            classify_command_error(cmd_err.code, &cmd_err.code_name, &cmd_err.message)
        }
        MongoErrorKind::Write(failure) => format_write_failure(failure),
        MongoErrorKind::InsertMany(im_err) => format_insert_many_error(im_err),
        MongoErrorKind::BulkWrite(bw_err) => format_bulk_write_error(bw_err),
        MongoErrorKind::ConnectionPoolCleared { message, .. } => {
            if contains_any(
                message,
                &[
                    "wire version",
                    "Authentication",
                    "SCRAM",
                    "Connection refused",
                    "connection refused",
                    "timed out",
                    "TimedOut",
                    "UnknownIssuer",
                    "InvalidCertificate",
                    "NotValidForName",
                    "certificate",
                    "corrupt message",
                    "10061",
                    "10054",
                    "11001",
                ],
            ) {
                classify_server_selection(message)
            } else {
                format!(
                    "连接池已重置（网络或服务端异常）：{}",
                    strip_driver_noise(message)
                )
            }
        }
        MongoErrorKind::BsonDeserialization(e) => format!("BSON 数据解析失败：{e}"),
        MongoErrorKind::BsonSerialization(e) => format!("BSON 数据序列化失败：{e}"),
        MongoErrorKind::InvalidResponse { message, .. } => {
            format!("服务端返回了无法解析的响应：{}", strip_driver_noise(message))
        }
        MongoErrorKind::Transaction { message, .. } => {
            format!("事务执行失败：{}", strip_driver_noise(message))
        }
        MongoErrorKind::SessionsNotSupported => {
            "当前 MongoDB 服务端不支持会话（Session）功能。".to_string()
        }
        MongoErrorKind::Shutdown => "连接已关闭，请重新连接。".to_string(),
        _ => format!(
            "MongoDB 操作失败：{}",
            strip_driver_noise(&err.kind.to_string())
        ),
    }
}

fn wire_version_to_mongo_version(v: i32) -> Option<&'static str> {
    match v {
        6 => Some("3.6"),
        7 => Some("4.0"),
        8 => Some("4.2"),
        9 => Some("4.4"),
        13 => Some("5.0"),
        17 => Some("6.0"),
        21 => Some("7.0"),
        25 => Some("8.0"),
        _ => None,
    }
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

fn format_addr_paren(addr: Option<&str>) -> String {
    match addr.filter(|s| !s.is_empty()) {
        Some(a) => format!("（{a}）"),
        None => String::new(),
    }
}

/// 解析类似 `"Server at 192.168.80.28:27017 reports wire version 8, but this version of the MongoDB Rust driver requires at least 9 (MongoDB 4.4)."`
/// 或 `"Server at ... requires wire version X, but this version of the MongoDB Rust driver only supports up to Y"` 的错误。
fn parse_wire_version_error(msg: &str) -> Option<String> {
    if let Some(idx) = msg.find("Server at ") {
        let rest = &msg[idx + "Server at ".len()..];
        if let Some((addr, after_addr)) = rest.split_once(" reports wire version ") {
            let addr = addr.trim();
            if let Some((srv_str, after_srv)) =
                after_addr.split_once(", but this version of the MongoDB Rust")
            {
                let srv_ver = srv_str.trim().parse::<i32>().ok()?;
                if let Some((_, after_least)) = after_srv.split_once("requires at least ") {
                    let req_num_str: String = after_least
                        .chars()
                        .take_while(|c| c.is_ascii_digit())
                        .collect();
                    let req_ver = req_num_str.parse::<i32>().ok()?;
                    let req_mongo = after_least
                        .split("(MongoDB ")
                        .nth(1)
                        .and_then(|s| s.split(')').next())
                        .unwrap_or("4.4");
                    let srv_mongo_part = wire_version_to_mongo_version(srv_ver)
                        .map(|m| format!("MongoDB {m} (wire version {srv_ver})"))
                        .unwrap_or_else(|| format!("wire version {srv_ver}"));
                    return Some(format!(
                        "服务端版本过低：目标服务器 {addr} 为 {srv_mongo_part}，当前驱动最低要求 MongoDB {req_mongo} (wire version {req_ver})。请升级服务端或使用兼容旧版本的客户端。"
                    ));
                }
            }
        }

        if let Some((addr, after_addr)) = rest.split_once(" requires wire version ") {
            let addr = addr.trim();
            if let Some((min_str, after_min)) =
                after_addr.split_once(", but this version of the MongoDB Rust")
            {
                let min_ver = min_str.trim().parse::<i32>().ok()?;
                if let Some((_, after_up_to)) = after_min.split_once("only supports up to ") {
                    let max_num_str: String = after_up_to
                        .chars()
                        .take_while(|c| c.is_ascii_digit())
                        .collect();
                    let max_ver = max_num_str.parse::<i32>().ok()?;
                    return Some(format!(
                        "服务端版本过高：目标服务器 {addr} 要求 wire version {min_ver}，当前客户端驱动最高仅支持 {max_ver}，请升级 MongoPilot。"
                    ));
                }
            }
        }
    }
    None
}

fn classify_tls_message(msg: &str, addr: Option<&str>) -> Option<String> {
    let addr_part = format_addr_paren(addr);
    let lower = msg.to_ascii_lowercase();

    if contains_any(
        msg,
        &[
            "UnknownIssuer",
            "InvalidCertificate",
            "NotValidForName",
            "Expired",
            "self signed",
            "certificate verify failed",
            "invalid peer certificate",
        ],
    ) || lower.contains("self-signed")
        || lower.contains("unknown issuer")
    {
        return Some(format!(
            "TLS 证书校验失败{addr_part}：服务端证书不受信任或域名不匹配。请在「TLS/SSL」中配置正确的 CA 证书，或勾选「允许无效证书」。"
        ));
    }

    let is_tls_eof = (lower.contains("unexpected eof") || lower.contains("unexpectedeof"))
        && (lower.contains("tls") || lower.contains("ssl") || lower.contains("handshake"));

    if contains_any(
        msg,
        &[
            "corrupt message",
            "InvalidMessage",
            "wrong version number",
            "close_notify",
            "handshake failure",
        ],
    ) || lower.contains("tls handshake")
        || lower.contains("ssl handshake")
        || is_tls_eof
    {
        return Some(format!(
            "TLS 握手失败{addr_part}：服务端与客户端的 TLS/SSL 开关可能不一致，请检查「TLS/SSL」配置。"
        ));
    }

    None
}

fn classify_auth_message(msg: &str) -> String {
    let cleaned = strip_driver_noise(msg);
    if cleaned.is_empty() || cleaned == "Authentication failed" || cleaned == "Authentication failed."
    {
        return "认证失败：请检查用户名、密码及认证数据库（大多数账号挂在 admin 库；X.509/LDAP 请核对认证方式）。"
            .to_string();
    }
    format!(
        "认证失败：请检查用户名、密码及认证数据库（大多数账号挂在 admin 库；X.509/LDAP 请核对认证方式）。详情：{cleaned}"
    )
}

/// 从 `ServerSelection` 文本中提取最后一个 `Address: <addr>`（剔除尾部标点/逗号/括号）
fn extract_topology_field<'a>(msg: &'a str, key: &str) -> Option<&'a str> {
    let idx = msg.rfind(key)?;
    let rest = &msg[idx + key.len()..];
    let val = rest
        .split([',', '}', ']', '\n', '\r'])
        .next()?
        .trim();
    if val.is_empty() {
        None
    } else {
        Some(val)
    }
}

fn classify_server_selection(msg: &str) -> String {
    if let Some(wire_msg) = parse_wire_version_error(msg) {
        return wire_msg;
    }

    let addr = extract_topology_field(msg, "Address: ");
    let set_name = extract_topology_field(msg, "Set Name: ");
    let addr_part = format_addr_paren(addr);

    if contains_any(
        msg,
        &[
            "Authentication failed",
            "AuthenticationFailed",
            "SCRAM failure",
            "code: 18",
        ],
    ) {
        return classify_auth_message(msg);
    }

    if let Some(tls_msg) = classify_tls_message(msg, addr) {
        return tls_msg;
    }

    if contains_any(
        msg,
        &[
            "Connection refused",
            "connection refused",
            "os error 10061",
            "os error 61",
            "os error 111",
        ],
    ) {
        return format!(
            "目标端口拒绝连接{addr_part}：请确认 MongoDB 服务已启动、端口正确且允许当前网段访问。"
        );
    }

    if contains_any(
        msg,
        &[
            "failed to lookup address",
            "No such host",
            "nodename nor servname",
            "Name or service not known",
            "os error 11001",
        ],
    ) {
        return format!(
            "域名解析失败{addr_part}：找不到该主机，请检查主机名拼写、DNS 或网络配置。"
        );
    }

    if contains_any(
        msg,
        &[
            "Connection reset",
            "10054",
            "forcibly closed",
            "Network is unreachable",
            "No route to host",
            "UnexpectedEof",
        ],
    ) {
        return format!(
            "网络连接中断{addr_part}：服务端关闭了连接或网络不可达（若服务端开启了 TLS 而客户端未开启，也会出现此现象）。"
        );
    }

    if msg.contains("ReplicaSetNoPrimary") {
        let target = set_name.or(addr);
        let target_part = format_addr_paren(target);
        return format!(
            "连接副本集超时{target_part}：未找到可用主节点。请检查副本集名称是否正确、节点状态是否正常，或改用单节点直连。"
        );
    }

    if contains_any(msg, &["timed out", "TimedOut", "Server selection timeout"]) {
        return format!(
            "连接超时{addr_part}：在规定时间内未连上 MongoDB。请检查主机地址、端口、防火墙/安全组规则，或确认是否需要开启 SSH 隧道。"
        );
    }

    format!("连接 MongoDB 服务器失败：{}", strip_driver_noise(msg))
}

fn classify_io_error(io_err: &std::io::Error) -> String {
    let raw = io_err.to_string();
    if let Some(tls_msg) = classify_tls_message(&raw, None) {
        return tls_msg;
    }

    match io_err.kind() {
        IoErrorKind::ConnectionRefused => {
            "目标端口拒绝连接：请确认 MongoDB 服务已启动、端口正确且允许当前网段访问。"
                .to_string()
        }
        IoErrorKind::TimedOut => {
            "网络通信超时：请检查主机地址、端口、防火墙或网络连接状态。".to_string()
        }
        IoErrorKind::ConnectionReset
        | IoErrorKind::ConnectionAborted
        | IoErrorKind::BrokenPipe
        | IoErrorKind::UnexpectedEof => {
            "网络连接已断开：服务端关闭了连接或网络中断（若服务端开启了 TLS 而客户端未开启，也会出现此现象）。"
                .to_string()
        }
        _ => match io_err.raw_os_error() {
            Some(10061) => {
                "目标端口拒绝连接：请确认 MongoDB 服务已启动、端口正确且允许当前网段访问。"
                    .to_string()
            }
            Some(10054) => {
                "网络连接已断开：远程主机强迫关闭了现有连接，请检查网络或 TLS 配置。"
                    .to_string()
            }
            Some(10060) => {
                "网络通信超时：请检查主机地址、端口、防火墙或网络连接状态。".to_string()
            }
            Some(11001) => {
                "域名解析失败：找不到该主机，请检查主机名拼写或 DNS 配置。".to_string()
            }
            _ => format!("网络 I/O 错误：{raw}"),
        },
    }
}

fn classify_command_error(code: i32, code_name: &str, msg: &str) -> String {
    let clean_msg = msg.trim();
    match code {
        18 | 334 | 391 => classify_auth_message(clean_msg),
        13 => format!("权限不足：当前账号没有执行该操作的权限（{clean_msg}）"),
        26 => format!("目标集合或数据库不存在（{clean_msg}）"),
        48 => format!("目标集合或视图已存在（{clean_msg}）"),
        50 => "查询执行超时：超过了最大执行时间限制，建议优化查询条件或添加索引。".to_string(),
        59 => format!("服务端不支持该命令（可能 MongoDB 版本较低）：{clean_msg}"),
        66 => format!("更新失败：不可修改只读字段（如 _id）（{clean_msg}）"),
        67 | 85 | 86 => format!("索引操作失败：{clean_msg}"),
        11000 => format!("写入失败：唯一键冲突（{clean_msg}）"),
        121 => format!("写入失败：文档未通过集合校验规则（{clean_msg}）"),
        10107 | 13435 | 13436 | 189 => {
            "当前节点不是可写主节点（可能处于副本集切换或连到了从节点），请检查连接配置或稍后重试。"
                .to_string()
        }
        2 | 9 | 14 | 15955 | 16410 => format!("语法或参数错误：{clean_msg}"),
        292 | 16819 => "查询超出内存限制：建议添加索引或开启 allowDiskUse。".to_string(),
        13297 => format!("数据库名大小写冲突：{clean_msg}"),
        _ => {
            if code_name.is_empty() {
                format!("命令执行失败 (错误码 {code})：{clean_msg}")
            } else {
                format!("命令执行失败 (错误码 {code} {code_name})：{clean_msg}")
            }
        }
    }
}

fn format_write_error_fields(code: i32, code_name: Option<&str>, message: &str) -> String {
    let clean_msg = message.trim();
    match code {
        11000 => format!("写入失败：唯一键冲突（{clean_msg}）"),
        121 => format!("写入失败：文档未通过集合校验规则（{clean_msg}）"),
        66 => format!("更新失败：不可修改只读字段（如 _id）（{clean_msg}）"),
        code => match code_name.filter(|s| !s.is_empty()) {
            Some(name) => format!("写入失败 (错误码 {code} {name})：{clean_msg}"),
            None => format!("写入失败 (错误码 {code})：{clean_msg}"),
        },
    }
}

fn format_write_error(we: &WriteError) -> String {
    format_write_error_fields(we.code, we.code_name.as_deref(), &we.message)
}

fn format_write_concern_error(wce: &WriteConcernError) -> String {
    let clean_msg = wce.message.trim();
    if wce.code_name.is_empty() {
        format!("写入确认失败 (错误码 {})：{clean_msg}", wce.code)
    } else {
        format!(
            "写入确认失败 (错误码 {} {})：{clean_msg}",
            wce.code, wce.code_name
        )
    }
}

fn format_write_failure(failure: &WriteFailure) -> String {
    match failure {
        WriteFailure::WriteError(we) => format_write_error(we),
        WriteFailure::WriteConcernError(wce) => format_write_concern_error(wce),
        _ => format!("写入失败：{failure:?}"),
    }
}

fn format_insert_many_error(err: &InsertManyError) -> String {
    if let Some(wes) = err.write_errors.as_ref().filter(|v| !v.is_empty()) {
        let first = &wes[0];
        let detail =
            format_write_error_fields(first.code, first.code_name.as_deref(), &first.message);
        if wes.len() == 1 {
            return detail;
        }
        return format!("批量插入失败（共 {} 条错误，首条位于第 {} 条）：{detail}", wes.len(), first.index + 1);
    }
    if let Some(wce) = &err.write_concern_error {
        return format_write_concern_error(wce);
    }
    "批量插入失败：服务端未返回具体写入错误详情".to_string()
}

fn format_bulk_write_error(err: &BulkWriteError) -> String {
    if !err.write_errors.is_empty() {
        let mut entries: Vec<(&usize, &WriteError)> = err.write_errors.iter().collect();
        entries.sort_by_key(|(idx, _)| *idx);
        let (first_idx, first_we) = entries[0];
        let detail = format_write_error(first_we);
        if entries.len() == 1 {
            return detail;
        }
        return format!(
            "批量写入失败（共 {} 条错误，首条位于第 {} 条）：{detail}",
            entries.len(),
            first_idx + 1
        );
    }
    if let Some(wce) = err.write_concern_errors.first() {
        return format_write_concern_error(wce);
    }
    "批量写入失败：服务端未返回具体写入错误详情".to_string()
}

/// 在 `skip` 模式下处理 `insert_many(...).ordered(false)` 的错误：
/// 仅当全部错误均为重复键 (code 11000) 且无 write_concern_error 时跳过并返回本批实际插入条数；
/// 其他错误（鉴权/网络/校验失败等）原样上抛，避免静默丢数据。
pub fn count_inserted_on_skip(err: mongodb::error::Error, batch_len: usize) -> Result<u64, AppError> {
    match err.kind.as_ref() {
        MongoErrorKind::InsertMany(im_err) => {
            if let Some(inserted) = count_insert_many_on_skip(im_err, batch_len) {
                return Ok(inserted);
            }
            Err(AppError::Mongo(err))
        }
        MongoErrorKind::Write(WriteFailure::WriteError(we)) if we.code == 11000 => {
            Ok(batch_len.saturating_sub(1) as u64)
        }
        _ => Err(AppError::Mongo(err)),
    }
}

fn count_insert_many_on_skip(im_err: &InsertManyError, batch_len: usize) -> Option<u64> {
    if im_err.write_concern_error.is_some() {
        return None;
    }
    let wes = im_err.write_errors.as_ref().filter(|v| !v.is_empty())?;
    if wes.iter().all(|we| we.code == 11000) {
        Some(batch_len.saturating_sub(wes.len()) as u64)
    } else {
        None
    }
}

/// 剥离 MongoDB Rust 驱动展示串里冗余的 `Kind: ...`, `, labels: {}`, `, source: None`, `, server response: None`
fn strip_driver_noise(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    if let Some(rest) = s.strip_prefix("Kind: ") {
        s = rest.to_string();
    }
    for marker in [
        ", labels: {}",
        ", source: None",
        ", server response: None",
    ] {
        s = s.replace(marker, "");
    }
    s.trim().trim_end_matches('.').trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_version_too_old_matches_screenshot_error() {
        let raw = "Server selection timeout: No available servers. Topology: { Type: Single, Servers: [ { Address: 192.168.80.28:27017, Type: Unknown, Compatiblity Error: Server at 192.168.80.28:27017 reports wire version 8, but this version of the MongoDB Rust driver requires at least 9 (MongoDB 4.4). } ] }";
        let formatted = classify_server_selection(raw);
        assert!(formatted.contains("服务端版本过低"), "got: {formatted}");
        assert!(formatted.contains("192.168.80.28:27017"), "got: {formatted}");
        assert!(formatted.contains("MongoDB 4.2"), "got: {formatted}");
        assert!(formatted.contains("wire version 8"), "got: {formatted}");
        assert!(formatted.contains("MongoDB 4.4"), "got: {formatted}");
        assert!(formatted.contains("wire version 9"), "got: {formatted}");
        assert!(!formatted.contains("labels: {}"), "got: {formatted}");
    }

    #[test]
    fn wire_version_too_new_formatted() {
        let raw = "Server at 10.0.0.5:27017 requires wire version 30, but this version of the MongoDB Rust driver only supports up to 25.";
        let formatted = parse_wire_version_error(raw).expect("should parse");
        assert!(formatted.contains("服务端版本过高"), "got: {formatted}");
        assert!(formatted.contains("10.0.0.5:27017"), "got: {formatted}");
        assert!(formatted.contains("30"), "got: {formatted}");
        assert!(formatted.contains("25"), "got: {formatted}");
    }

    #[test]
    fn server_selection_variants_formatted() {
        let refused = "Server selection timeout: No available servers. Topology: { Type: Single, Servers: [ { Address: 127.0.0.1:27017, Type: Unknown, Error: Kind: I/O error: Connection refused (os error 10061) } ] }";
        let msg = classify_server_selection(refused);
        assert!(msg.contains("目标端口拒绝连接"), "got: {msg}");
        assert!(msg.contains("127.0.0.1:27017"), "got: {msg}");

        let dns = "Server selection timeout: No available servers. Topology: { Type: Single, Servers: [ { Address: bad.host.local:27017, Type: Unknown, Error: Kind: I/O error: failed to lookup address information: No such host is known. (os error 11001) } ] }";
        let msg = classify_server_selection(dns);
        assert!(msg.contains("域名解析失败"), "got: {msg}");
        assert!(msg.contains("bad.host.local:27017"), "got: {msg}");

        let tls_cert = "Server selection timeout: No available servers. Topology: { Type: Single, Servers: [ { Address: db.example.com:27017, Type: Unknown, Error: Kind: I/O error: invalid peer certificate: UnknownIssuer } ] }";
        let msg = classify_server_selection(tls_cert);
        assert!(msg.contains("TLS 证书校验失败"), "got: {msg}");
        assert!(msg.contains("db.example.com:27017"), "got: {msg}");

        let tls_mismatch = "Server selection timeout: No available servers. Topology: { Type: Single, Servers: [ { Address: db.example.com:27017, Type: Unknown, Error: Kind: I/O error: received corrupt message } ] }";
        let msg = classify_server_selection(tls_mismatch);
        assert!(msg.contains("TLS 握手失败"), "got: {msg}");
        assert!(msg.contains("db.example.com:27017"), "got: {msg}");

        let rs_no_primary = "Server selection timeout: No available servers. Topology: { Type: ReplicaSetNoPrimary, Set Name: rs0, Servers: [ { Address: 10.0.0.2:27017, Type: RSSecondary } ] }";
        let msg = classify_server_selection(rs_no_primary);
        assert!(msg.contains("连接副本集超时"), "got: {msg}");
        assert!(msg.contains("rs0"), "got: {msg}");

        let timeout = "Server selection timeout: No available servers. Topology: { Type: Single, Servers: [ { Address: 10.0.0.3:27017, Type: Unknown, Error: Kind: I/O error: timed out } ] }";
        let msg = classify_server_selection(timeout);
        assert!(msg.contains("连接超时"), "got: {msg}");
        assert!(msg.contains("10.0.0.3:27017"), "got: {msg}");

        let auth = "Server selection timeout: Error: Authentication failed.";
        let msg = classify_server_selection(auth);
        assert!(msg.contains("认证失败"), "got: {msg}");
    }

    #[test]
    fn command_errors_formatted() {
        assert!(classify_command_error(13, "Unauthorized", "requires authentication").contains("权限不足"));
        assert!(classify_command_error(18, "AuthenticationFailed", "Authentication failed.").contains("认证失败"));
        assert!(classify_command_error(26, "NamespaceNotFound", "ns not found").contains("目标集合或数据库不存在"));
        assert!(classify_command_error(50, "MaxTimeMSExpired", "operation exceeded time limit").contains("查询执行超时"));
        assert!(classify_command_error(11000, "DuplicateKey", "E11000 duplicate key").contains("唯一键冲突"));
        assert!(classify_command_error(121, "DocumentValidationFailure", "Document failed validation").contains("校验规则"));
        assert!(classify_command_error(10107, "NotWritablePrimary", "not master").contains("不是可写主节点"));

        let other = classify_command_error(999, "CustomCode", "something went wrong");
        assert!(other.contains("错误码 999 CustomCode"));
        assert!(other.contains("something went wrong"));
    }

    #[test]
    fn io_errors_formatted_via_app_error() {
        let refused: mongodb::error::Error =
            std::io::Error::new(IoErrorKind::ConnectionRefused, "connection refused").into();
        let msg = format_mongo_error(&refused);
        assert!(msg.contains("目标端口拒绝连接"), "got: {msg}");
        assert!(!msg.contains("labels: {}"), "got: {msg}");

        let timeout: mongodb::error::Error =
            std::io::Error::new(IoErrorKind::TimedOut, "timed out").into();
        assert!(format_mongo_error(&timeout).contains("网络通信超时"));

        let reset: mongodb::error::Error =
            std::io::Error::new(IoErrorKind::ConnectionReset, "connection reset").into();
        assert!(format_mongo_error(&reset).contains("网络连接已断开"));

        let tls_wrapped: mongodb::error::Error =
            std::io::Error::other("invalid peer certificate: UnknownIssuer").into();
        assert!(format_mongo_error(&tls_wrapped).contains("TLS 证书校验失败"));
    }

    #[test]
    fn strip_driver_noise_cleans_boilerplate() {
        let raw = "Kind: Server at 1.2.3.4:27017 failed., labels: {}, source: None, server response: None";
        let cleaned = strip_driver_noise(raw);
        assert_eq!(cleaned, "Server at 1.2.3.4:27017 failed");
    }

    #[test]
    fn skip_mode_only_tolerates_duplicate_key_errors() {
        let net_err: mongodb::error::Error =
            std::io::Error::new(IoErrorKind::ConnectionReset, "reset").into();
        assert!(count_inserted_on_skip(net_err, 10).is_err());

        let all_dups: InsertManyError = serde_json::from_str(
            r#"{"writeErrors":[{"index":0,"code":11000,"errmsg":"dup"},{"index":2,"code":11000,"errmsg":"dup"}]}"#,
        )
        .unwrap();
        assert_eq!(count_insert_many_on_skip(&all_dups, 5), Some(3));

        let mixed: InsertManyError = serde_json::from_str(
            r#"{"writeErrors":[{"index":0,"code":11000,"errmsg":"dup"},{"index":1,"code":121,"errmsg":"validation"}]}"#,
        )
        .unwrap();
        assert_eq!(count_insert_many_on_skip(&mixed, 5), None);

        let with_wc: InsertManyError = serde_json::from_str(
            r#"{"writeErrors":[{"index":0,"code":11000,"errmsg":"dup"}],"writeConcernError":{"code":64,"codeName":"WriteConcernFailed","errmsg":"wc"}}"#,
        )
        .unwrap();
        assert_eq!(count_insert_many_on_skip(&with_wc, 5), None);
    }
}
