use mongodb::bson::{doc, Bson, Document};
use mongodb::options::{
    AggregateOptions, CountOptions, CreateCollectionOptions, DeleteOptions, DistinctOptions,
    EstimatedDocumentCountOptions, FindOneOptions, InsertManyOptions, InsertOneOptions,
    ReplaceOptions, ReturnDocument, UpdateModifications, UpdateOptions,
};
use mongodb::Client;
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::error::AppError;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryResult {
    pub documents: Vec<Document>,
    /// 本次返回的文档数
    pub count: i64,
    /// 匹配条件的总文档数（不受 limit 限制）。值为 -1 表示后端正在异步计数，
    /// 前端应等待 `query:count-ready` 事件到达后再显示精确总数。
    pub total_count: i64,
    pub execution_time_ms: i64,
    /// 非 None 时表示调用方需要在后台补算 total_count（过滤非空时的延迟 count）。
    /// 不序列化到前端。
    #[serde(skip)]
    pub pending_count: Option<PendingCount>,
}

/// 延迟计数任务的上下文：`run_query` 拿到后会 spawn 一个 tokio task
/// 调用 `count_documents` 并通过 Tauri 事件推回前端。
#[derive(Debug, Clone)]
pub struct PendingCount {
    pub database_name: String,
    pub collection_name: String,
    pub filter: Document,
    /// 用户原始 `.limit(N)`，用于 UI 侧 `min(count, limit)` 的效果计算。
    pub user_limit: Option<i64>,
}

/// 分页参数
#[derive(Debug, Clone, Copy)]
pub struct Pagination {
    pub skip: u64,
    pub page_size: i64,
}

/// Classify with the same parsers used for execution. Unknown operations require
/// approval, so new executor methods cannot silently inherit write permission.
pub fn write_target(database: &str, query_text: &str) -> Result<Option<String>, AppError> {
    let cleaned = strip_comments(query_text);
    let query = cleaned.trim();
    if query.starts_with("show ") { return Ok(None); }
    let query = query.strip_prefix("db.").ok_or_else(|| AppError::InvalidInput("查询必须以 db. 开头".into()))?;
    let (target, query) = if query.starts_with("getSiblingDB(") {
        (string_arg(&extract_parens(query, "getSiblingDB")?)?, method_suffix(query, "getSiblingDB")?.trim_start_matches('.'))
    } else { (database.to_string(), query) };
    if ["getUser(", "getUsers(", "getRole(", "getRoles(", "getCollectionNames(", "getCollectionInfos("].iter().any(|m| query.starts_with(m)) {
        return Ok(None);
    }
    // A dot inside a database-command string argument is not a collection separator.
    if !query.starts_with("getCollection(") && query.find('(').is_some_and(|open|
        query.find('.').is_none_or(|dot| open < dot)) {
        return Ok(Some(target));
    }
    let rest = if query.starts_with("getCollection(") {
        method_suffix(query, "getCollection")?.trim_start_matches('.')
    } else { query.split_once('.').map(|(_, rest)| rest).unwrap_or(query) };
    if rest.starts_with("aggregate(") {
        let args = method_args(rest, "aggregate", 1, 2)?;
        let pipeline = aggregate_pipeline_from_arg(&args[0])?;
        fn writes(value: &Bson) -> bool {
            match value {
                Bson::Document(doc) => doc.contains_key("$out") || doc.contains_key("$merge") || doc.values().any(writes),
                Bson::Array(items) => items.iter().any(writes),
                _ => false,
            }
        }
        return Ok(pipeline.into_iter().any(|doc| writes(&Bson::Document(doc))).then_some(target));
    }
    if ["find(", "findOne(", "count(", "countDocuments(", "estimatedDocumentCount(", "distinct(", "getIndexes(", "listIndexes("].iter().any(|m| rest.starts_with(m)) {
        Ok(None)
    } else { Ok(Some(target)) }
}

/// 执行简易 Shell 风格查询（支持分页）。
pub async fn execute_shell_query(
    client: &Client,
    database: &str,
    query_text: &str,
    pagination: Option<Pagination>,
) -> Result<QueryResult, AppError> {
    // 剥掉前导/中间的 //... 与 /* ... */ 注释 (允许脚本里写说明),
    // 否则 db. 前缀检查会被首行注释卡住.
    let cleaned = strip_comments(query_text);
    let query = cleaned.trim();
    let start = std::time::Instant::now();

    // ---- show 元命令 (show dbs / collections / users / roles / profile) ----
    if let Some(rest) = query.strip_prefix("show ") {
        let what = rest.trim();
        let documents: Vec<Document> = match what {
            "dbs" | "databases" => {
                let dbs = client.list_databases().await.map_err(AppError::Mongo)?;
                dbs.into_iter()
                    .map(|d| {
                        doc! {
                            "name": d.name,
                            "sizeOnDisk": d.size_on_disk as i64,
                            "empty": d.size_on_disk == 0,
                        }
                    })
                    .collect()
            }
            "collections" | "tables" => {
                let names = client
                    .database(database)
                    .list_collection_names()
                    .await
                    .map_err(AppError::Mongo)?;
                names.into_iter().map(|n| doc! { "name": n }).collect()
            }
            "users" => {
                let result = client
                    .database(database)
                    .run_command(doc! { "usersInfo": 1 })
                    .await
                    .map_err(AppError::Mongo)?;
                result
                    .get_array("users")
                    .ok()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|b| b.as_document().cloned())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            }
            "roles" => {
                let result = client
                    .database(database)
                    .run_command(doc! { "rolesInfo": 1, "showBuiltinRoles": true })
                    .await
                    .map_err(AppError::Mongo)?;
                result
                    .get_array("roles")
                    .ok()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|b| b.as_document().cloned())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            }
            "profile" => {
                let coll = client
                    .database(database)
                    .collection::<Document>("system.profile");
                let mut cursor = coll
                    .find(doc! {})
                    .sort(doc! { "ts": -1 })
                    .limit(20)
                    .await
                    .map_err(AppError::Mongo)?;
                let mut docs = Vec::new();
                use futures::StreamExt;
                while let Some(d) = cursor.next().await {
                    docs.push(d.map_err(AppError::Mongo)?);
                }
                docs
            }
            other => {
                return Err(AppError::InvalidInput(format!(
                    "不支持的 show 命令: \"{}\" (支持 dbs / collections / users / roles / profile)",
                    other
                )));
            }
        };
        let count = documents.len() as i64;
        let elapsed = start.elapsed().as_millis() as i64;
        return Ok(QueryResult {
            documents,
            count,
            total_count: count,
            execution_time_ms: elapsed,
            pending_count: None,
        });
    }

    let query = if let Some(stripped) = query.strip_prefix("db.") {
        stripped
    } else {
        return Err(AppError::InvalidInput(
            "查询必须以 db. 开头，例如 db.collection.find({})".into(),
        ));
    };

    // ---- db.getSiblingDB("otherDb").xxx() → 切换目标数据库 ----
    let (effective_db_name, query) = if query.starts_with("getSiblingDB(") {
        let sibling = string_arg(&extract_parens(query, "getSiblingDB")?)?;
        let after = method_suffix(query, "getSiblingDB")?;
        let after = after.strip_prefix('.').unwrap_or(after);
        (sibling, after)
    } else {
        (database.to_string(), query)
    };

    let db = client.database(&effective_db_name);

    // ---- 数据库级命令（不需要集合名）----
    if query.starts_with("getUser(") {
        let arg_str = extract_parens(query, "getUser")?;
        let username = arg_str.trim().trim_matches(|c: char| c == '"' || c == '\'');
        let result_doc = db
            .run_command(doc! { "usersInfo": { "user": username, "db": &effective_db_name } })
            .await
            .map_err(AppError::Mongo)?;
        let users = result_doc
            .get_array("users")
            .ok()
            .map(|arr| {
                arr.iter()
                    .filter_map(|b| b.as_document().cloned())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let count = users.len() as i64;
        let elapsed = start.elapsed().as_millis() as i64;
        return Ok(QueryResult {
            documents: users,
            count,
            total_count: count,
            execution_time_ms: elapsed,
            pending_count: None,
        });
    }

    if query.starts_with("getRole(") {
        let arg_str = extract_parens(query, "getRole")?;
        // getRole("roleName", {showPrivileges:true, showBuiltinRoles: true})
        let parts: Vec<&str> = arg_str.splitn(2, ',').collect();
        let role_name = parts[0]
            .trim()
            .trim_matches(|c: char| c == '"' || c == '\'');
        let mut cmd = doc! { "rolesInfo": { "role": role_name, "db": &effective_db_name } };
        if parts.len() > 1 {
            let opts_str = parts[1].trim();
            if let Ok(opts) = parse_json_arg(opts_str) {
                if opts.get_bool("showPrivileges").unwrap_or(false) {
                    cmd.insert("showPrivileges", true);
                }
                if opts.get_bool("showBuiltinRoles").unwrap_or(false) {
                    cmd.insert("showBuiltinRoles", true);
                }
            }
        }
        let result_doc = db.run_command(cmd).await.map_err(AppError::Mongo)?;
        let roles = result_doc
            .get_array("roles")
            .ok()
            .map(|arr| {
                arr.iter()
                    .filter_map(|b| b.as_document().cloned())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let count = roles.len() as i64;
        let elapsed = start.elapsed().as_millis() as i64;
        return Ok(QueryResult {
            documents: roles,
            count,
            total_count: count,
            execution_time_ms: elapsed,
            pending_count: None,
        });
    }

    if query.starts_with("getUsers(") {
        let result_doc = db
            .run_command(doc! { "usersInfo": 1 })
            .await
            .map_err(AppError::Mongo)?;
        let users = result_doc
            .get_array("users")
            .ok()
            .map(|arr| {
                arr.iter()
                    .filter_map(|b| b.as_document().cloned())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let count = users.len() as i64;
        let elapsed = start.elapsed().as_millis() as i64;
        return Ok(QueryResult {
            documents: users,
            count,
            total_count: count,
            execution_time_ms: elapsed,
            pending_count: None,
        });
    }

    if query.starts_with("getRoles(") {
        let arg_str = extract_parens(query, "getRoles")?;
        let mut cmd = doc! { "rolesInfo": 1 };
        if !arg_str.trim().is_empty() {
            if let Ok(opts) = parse_json_arg(&arg_str) {
                if opts.get_bool("showBuiltinRoles").unwrap_or(false) {
                    cmd.insert("showBuiltinRoles", true);
                }
                if opts.get_bool("showPrivileges").unwrap_or(false) {
                    cmd.insert("showPrivileges", true);
                }
            }
        }
        let result_doc = db.run_command(cmd).await.map_err(AppError::Mongo)?;
        let roles = result_doc
            .get_array("roles")
            .ok()
            .map(|arr| {
                arr.iter()
                    .filter_map(|b| b.as_document().cloned())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let count = roles.len() as i64;
        let elapsed = start.elapsed().as_millis() as i64;
        return Ok(QueryResult {
            documents: roles,
            count,
            total_count: count,
            execution_time_ms: elapsed,
            pending_count: None,
        });
    }

    if query.starts_with("dropUser(") {
        let arg_str = extract_parens(query, "dropUser")?;
        let username = arg_str.trim().trim_matches(|c: char| c == '"' || c == '\'');
        db.run_command(doc! { "dropUser": username })
            .await
            .map_err(AppError::Mongo)?;
        let result_doc = doc! { "ok": 1, "dropped": username };
        let elapsed = start.elapsed().as_millis() as i64;
        return Ok(QueryResult {
            documents: vec![result_doc],
            count: 1,
            total_count: 1,
            execution_time_ms: elapsed,
            pending_count: None,
        });
    }

    if query.starts_with("createUser(") {
        let arg_str = extract_parens(query, "createUser")?;
        let no_comments = strip_comments(&arg_str);
        let converted = convert_shell_types(&no_comments);
        let relaxed = relax_json(&converted);
        let cleaned = strip_trailing_commas(&relaxed);
        let user_doc: Document = serde_json::from_str(&cleaned)
            .map_err(|e| AppError::InvalidInput(format!("无法解析用户文档: {e}")))?;
        let mut cmd = doc! { "createUser": user_doc.get_str("user").unwrap_or("") };
        if let Ok(pwd) = user_doc.get_str("pwd") {
            cmd.insert("pwd", pwd);
        }
        if let Ok(roles) = user_doc.get_array("roles") {
            cmd.insert("roles", roles.clone());
        }
        db.run_command(cmd).await.map_err(AppError::Mongo)?;
        let result_doc = doc! { "ok": 1, "user": user_doc.get_str("user").unwrap_or("") };
        let elapsed = start.elapsed().as_millis() as i64;
        return Ok(QueryResult {
            documents: vec![result_doc],
            count: 1,
            total_count: 1,
            execution_time_ms: elapsed,
            pending_count: None,
        });
    }

    // db.createCollection("name") / db.dropCollection("name") —— 迁移脚本常用
    if query.starts_with("createCollection(") || query.starts_with("dropCollection(") {
        let dropping = query.starts_with("dropCollection(");
        let method = if dropping {
            "dropCollection"
        } else {
            "createCollection"
        };
        let args = method_args(query, method, 1, if dropping { 1 } else { 2 })?;
        let name = string_arg(&args[0])?;
        if name.is_empty() {
            return Err(AppError::InvalidInput(format!("{method}() 缺少集合名")));
        }
        if dropping {
            db.collection::<Document>(&name)
                .drop()
                .await
                .map_err(AppError::Mongo)?;
        } else {
            let options: CreateCollectionOptions = method_options(&args, 1, method)?;
            db.create_collection(&name)
                .with_options(options)
                .await
                .map_err(AppError::Mongo)?;
        }
        let elapsed = start.elapsed().as_millis() as i64;
        return Ok(QueryResult {
            documents: vec![doc! { "ok": 1, "collection": name }],
            count: 1,
            total_count: 1,
            execution_time_ms: elapsed,
            pending_count: None,
        });
    }

    // db.getCollectionNames() / db.getCollectionInfos() —— 巡检脚本常用
    if query.starts_with("getCollectionNames(") || query.starts_with("getCollectionInfos(") {
        let infos = query.starts_with("getCollectionInfos(");
        let method = if infos {
            "getCollectionInfos"
        } else {
            "getCollectionNames"
        };
        let args = method_args(query, method, 0, if infos { 1 } else { 0 })?;
        let documents = if infos {
            use futures::StreamExt;
            let mut cursor = db
                .list_collections()
                .filter(optional_filter(args.first())?)
                .await
                .map_err(AppError::Mongo)?;
            let mut documents = Vec::new();
            while let Some(info) = cursor.next().await {
                let info = info.map_err(AppError::Mongo)?;
                documents.push(
                    mongodb::bson::to_document(&info)
                        .map_err(|e| AppError::InvalidInput(e.to_string()))?,
                );
            }
            documents
        } else {
            db.list_collection_names()
                .await
                .map_err(AppError::Mongo)?
                .into_iter()
                .map(|name| doc! { "name": name })
                .collect()
        };
        let count = documents.len() as i64;
        let elapsed = start.elapsed().as_millis() as i64;
        return Ok(QueryResult {
            documents,
            count,
            total_count: count,
            execution_time_ms: elapsed,
            pending_count: None,
        });
    }

    // 支持 db.getCollection("name.with.dots").method() 和 db.collName.method()
    let (collection_name, rest) = if query.starts_with("getCollection(") {
        let name = string_arg(&extract_parens(query, "getCollection")?)?;
        let after = method_suffix(query, "getCollection")?;
        let after = after.strip_prefix('.').unwrap_or(after);
        (name, after)
    } else {
        let dot_pos = query.find('.').ok_or_else(|| {
            AppError::InvalidInput("格式错误，需要 db.collection.method(...)".into())
        })?;
        (query[..dot_pos].to_string(), &query[dot_pos + 1..])
    };

    let collection = db.collection::<Document>(&collection_name);

    let result = if rest.starts_with("find(") {
        execute_find(&collection, rest, pagination).await?
    } else if rest.starts_with("countDocuments(") {
        execute_count(&collection, rest).await?
    } else if rest.starts_with("count(") {
        execute_count(&collection, &rest.replacen("count(", "countDocuments(", 1)).await?
    } else if rest.starts_with("estimatedDocumentCount(") {
        let args = method_args(rest, "estimatedDocumentCount", 0, 1)?;
        let options: EstimatedDocumentCountOptions =
            method_options(&args, 0, "estimatedDocumentCount")?;
        let count = collection
            .estimated_document_count()
            .with_options(options)
            .await
            .map_err(AppError::Mongo)? as i64;
        QueryResult {
            documents: vec![doc! { "count": count }],
            count,
            total_count: count,
            execution_time_ms: 0,
            pending_count: None,
        }
    } else if rest.starts_with("aggregate(") {
        execute_aggregate(&collection, rest, pagination).await?
    } else if rest.starts_with("findOne(") {
        execute_find_one(&collection, rest).await?
    } else if rest.starts_with("distinct(") {
        execute_distinct(&collection, rest).await?
    } else if rest.starts_with("insertOne(") {
        execute_insert_one(&collection, rest).await?
    } else if rest.starts_with("insertMany(") {
        execute_insert_many(&collection, rest).await?
    } else if rest.starts_with("updateOne(") {
        execute_update(&collection, rest, "updateOne", false).await?
    } else if rest.starts_with("updateMany(") {
        execute_update(&collection, rest, "updateMany", true).await?
    } else if rest.starts_with("deleteOne(") {
        execute_delete(&collection, rest, "deleteOne", false).await?
    } else if rest.starts_with("deleteMany(") {
        execute_delete(&collection, rest, "deleteMany", true).await?
    } else if rest.starts_with("replaceOne(") {
        execute_replace_one(&collection, rest).await?
    } else if rest.starts_with("findOneAndUpdate(") {
        execute_find_one_and_modify(&collection, rest, "findOneAndUpdate", false).await?
    } else if rest.starts_with("findOneAndReplace(") {
        execute_find_one_and_modify(&collection, rest, "findOneAndReplace", true).await?
    } else if rest.starts_with("findOneAndDelete(") {
        execute_find_one_and_delete(&collection, rest).await?
    } else if rest.starts_with("bulkWrite(") {
        execute_bulk_write(&collection, rest).await?
    } else if rest.starts_with("createIndex(") {
        execute_create_index(&collection, rest).await?
    } else if rest.starts_with("dropIndex(") {
        execute_drop_index(&collection, rest).await?
    } else if rest.starts_with("getIndexes(") || rest.starts_with("listIndexes(") {
        execute_get_indexes(&db, &collection_name).await?
    } else {
        return Err(AppError::InvalidInput(format!("不支持的操作: {rest}")));
    };

    let elapsed = start.elapsed().as_millis() as i64;
    Ok(QueryResult {
        execution_time_ms: elapsed,
        ..result
    })
}

async fn execute_find(
    collection: &mongodb::Collection<Document>,
    rest: &str,
    pagination: Option<Pagination>,
) -> Result<QueryResult, AppError> {
    let args = method_args(rest, "find", 0, 2)?;
    let filter = optional_filter(args.first())?;
    let inline_proj_str = args.get(1).filter(|arg| !is_absent_arg(arg)).cloned();

    // 解析链式调用：.projection({}) .sort({}) .limit(N) .skip(N)
    let after_find = method_suffix(rest, "find")?;
    let chained_projection = parse_chained_arg(after_find, ".projection(");
    let sort = parse_chained_arg(after_find, ".sort(");
    let user_limit = normalized_limit(chain_integer(after_find, ".limit(")?)?;
    let user_skip = chain_integer(after_find, ".skip(")?;
    if user_skip.is_some_and(|skip| skip < 0) {
        return Err(AppError::InvalidInput("skip 必须大于等于 0".into()));
    }

    // projection 优先级: 链式 .projection() > 内联第 2 参 (mongosh 行为)
    let proj_to_use = chained_projection.or(inline_proj_str);
    let mut proj_doc: Option<Document> = None;
    if let Some(proj_str) = proj_to_use {
        let d: Document = parse_json_arg(&proj_str)?;
        if !d.is_empty() {
            proj_doc = Some(d);
        }
    }
    let mut sort_doc: Option<Document> = None;
    if let Some(sort_str) = sort {
        let d: Document = parse_json_arg(&sort_str)?;
        if !d.is_empty() {
            sort_doc = Some(d);
        }
    }

    // 计数策略：
    //  · 空 filter → 走 O(1) 的 estimated_document_count (读集合元数据)
    //  · 非空 filter → 设 -1 哨兵, 让 run_query 在后台异步 count_documents
    // 这样大集合 find 不再被前置的精确 count 卡几秒.
    let (total_count, pending_count) = if filter.is_empty() {
        let c = collection
            .estimated_document_count()
            .await
            .map_err(AppError::Mongo)? as i64;
        (c, None)
    } else {
        (
            -1_i64,
            Some(PendingCount {
                database_name: collection.namespace().db,
                collection_name: collection.name().to_string(),
                filter: filter.clone(),
                user_limit,
            }),
        )
    };

    // 计算有效总数（考虑用户 limit）。pending 时保留 -1.
    let effective_total = if total_count < 0 {
        -1
    } else {
        match user_limit {
            Some(ul) => std::cmp::min(total_count, ul),
            None => total_count,
        }
    };

    let mut find = collection.find(filter);
    if let Some(p) = proj_doc {
        find = find.projection(p);
    }
    if let Some(s) = sort_doc {
        find = find.sort(s);
    }

    // 分页逻辑
    if let Some(pg) = pagination {
        // 后端分页：在用户 skip 基础上叠加分页 skip
        let base_skip = user_skip.unwrap_or(0) as u64;
        find = find.skip(base_skip + pg.skip);

        // limit = 每页大小，但不超过用户 limit 剩余量
        let page_limit = find_page_limit(user_limit, pg)?;
        // MongoDB 的 limit(0) 表示无限制, 不能用它表示已经翻过最后一页。
        if page_limit == 0 {
            return Ok(QueryResult {
                documents: vec![],
                count: 0,
                total_count: effective_total,
                execution_time_ms: 0,
                pending_count,
            });
        }
        find = find.limit(page_limit);
    } else {
        // 无分页参数：兼容旧行为，用用户原始 skip/limit
        if let Some(sk) = user_skip {
            find = find.skip(sk as u64);
        }
        if let Some(lv) = user_limit {
            find = find.limit(lv);
        }
    }

    let mut cursor = find.await.map_err(AppError::Mongo)?;

    let mut docs = Vec::new();
    use futures::StreamExt;
    while let Some(doc) = cursor.next().await {
        let doc = doc.map_err(AppError::Mongo)?;
        docs.push(doc);
    }

    let count = docs.len() as i64;
    Ok(QueryResult {
        documents: docs,
        count,
        total_count: effective_total,
        execution_time_ms: 0,
        pending_count,
    })
}

async fn execute_find_one(
    collection: &mongodb::Collection<Document>,
    rest: &str,
) -> Result<QueryResult, AppError> {
    let args = method_args(rest, "findOne", 0, 3)?;
    let filter = optional_filter(args.first())?;
    let mut options: FindOneOptions = method_options(&args, 2, "findOne")?;
    if let Some(projection) = args.get(1).filter(|arg| !is_absent_arg(arg)) {
        options.projection = Some(parse_json_arg(projection)?);
    }
    let result = collection
        .find_one(filter)
        .with_options(options)
        .await
        .map_err(AppError::Mongo)?;

    match result {
        Some(doc) => Ok(QueryResult {
            documents: vec![doc],
            count: 1,
            total_count: 1,
            execution_time_ms: 0,
            pending_count: None,
        }),
        None => Ok(QueryResult {
            documents: vec![],
            count: 0,
            total_count: 0,
            execution_time_ms: 0,
            pending_count: None,
        }),
    }
}

async fn execute_count(
    collection: &mongodb::Collection<Document>,
    rest: &str,
) -> Result<QueryResult, AppError> {
    let args = method_args(rest, "countDocuments", 0, 2)?;
    let filter = optional_filter(args.first())?;
    let options: CountOptions = method_options(&args, 1, "countDocuments")?;

    let count = collection
        .count_documents(filter)
        .with_options(options)
        .await
        .map_err(AppError::Mongo)? as i64;

    let result_doc = doc! { "count": count };
    Ok(QueryResult {
        documents: vec![result_doc],
        count,
        total_count: count,
        execution_time_ms: 0,
        pending_count: None,
    })
}

async fn execute_aggregate(
    collection: &mongodb::Collection<Document>,
    rest: &str,
    pagination: Option<Pagination>,
) -> Result<QueryResult, AppError> {
    let args = method_args(rest, "aggregate", 1, 2)?;
    let pipeline = aggregate_pipeline_from_arg(&args[0])?;
    let options: AggregateOptions = method_options(&args, 1, "aggregate")?;
    let (pipeline, count_pipeline) = aggregate_pipelines(pipeline, pagination)?;
    use futures::StreamExt;
    let total_count = if let Some(count_pipeline) = count_pipeline {
        let mut cursor = collection
            .aggregate(count_pipeline)
            .with_options(options.clone())
            .await
            .map_err(AppError::Mongo)?;
        match cursor.next().await.transpose().map_err(AppError::Mongo)? {
            Some(doc) => Some(bson_as_i64(doc.get("total").unwrap_or(&Bson::Null)).unwrap_or(0)),
            None => Some(0),
        }
    } else {
        None
    };

    let mut cursor = collection
        .aggregate(pipeline)
        .with_options(options)
        .await
        .map_err(AppError::Mongo)?;

    let mut docs = Vec::new();
    while let Some(doc) = cursor.next().await {
        let doc = doc.map_err(AppError::Mongo)?;
        docs.push(doc);
    }

    let count = docs.len() as i64;
    Ok(QueryResult {
        documents: docs,
        count,
        total_count: total_count.unwrap_or(count),
        execution_time_ms: 0,
        pending_count: None,
    })
}

// ---- distinct ----

/// `db.coll.getIndexes()` —— 走 listIndexes 命令, 返回和 mongosh 一样的索引文档
/// (`{v, key, name, unique, ...}`), 巡检脚本靠它比对声明与实际索引。
async fn execute_get_indexes(
    db: &mongodb::Database,
    collection_name: &str,
) -> Result<QueryResult, AppError> {
    let result = db
        .run_command(doc! { "listIndexes": collection_name })
        .await
        .map_err(AppError::Mongo)?;
    // { cursor: { firstBatch: [ {...}, ... ] } }; 索引上限 64 个, 一批就够, 不翻页
    let documents: Vec<Document> = result
        .get_document("cursor")
        .ok()
        .and_then(|c| c.get_array("firstBatch").ok())
        .map(|arr| {
            arr.iter()
                .filter_map(|b| b.as_document().cloned())
                .collect()
        })
        .unwrap_or_default();
    let count = documents.len() as i64;
    Ok(QueryResult {
        documents,
        count,
        total_count: count,
        execution_time_ms: 0,
        pending_count: None,
    })
}

async fn execute_distinct(
    collection: &mongodb::Collection<Document>,
    rest: &str,
) -> Result<QueryResult, AppError> {
    let args = method_args(rest, "distinct", 1, 3)?;
    let field = string_arg(&args[0])?;
    let filter = optional_filter(args.get(1))?;
    let options: DistinctOptions = method_options(&args, 2, "distinct")?;

    let values = collection
        .distinct(field, filter)
        .with_options(options)
        .await
        .map_err(AppError::Mongo)?;
    let docs: Vec<Document> = values
        .iter()
        .enumerate()
        .map(|(i, v)| {
            doc! { "_index": i as i64, "value": v.clone() }
        })
        .collect();
    let count = docs.len() as i64;
    Ok(QueryResult {
        documents: docs,
        count,
        total_count: count,
        execution_time_ms: 0,
        pending_count: None,
    })
}

// ---- insertOne / insertMany ----

async fn execute_insert_one(
    collection: &mongodb::Collection<Document>,
    rest: &str,
) -> Result<QueryResult, AppError> {
    let args = method_args(rest, "insertOne", 1, 2)?;
    let doc_to_insert = parse_json_arg(&args[0])?;
    let options: InsertOneOptions = method_options(&args, 1, "insertOne")?;
    let result = collection
        .insert_one(doc_to_insert)
        .with_options(options)
        .await
        .map_err(AppError::Mongo)?;
    let id = result.inserted_id;
    let result_doc = doc! { "acknowledged": true, "insertedId": id };
    Ok(QueryResult {
        documents: vec![result_doc],
        count: 1,
        total_count: 1,
        execution_time_ms: 0,
        pending_count: None,
    })
}

async fn execute_insert_many(
    collection: &mongodb::Collection<Document>,
    rest: &str,
) -> Result<QueryResult, AppError> {
    let args = method_args(rest, "insertMany", 1, 2)?;
    let docs = aggregate_pipeline_from_arg(&args[0])?;
    let options: InsertManyOptions = method_options(&args, 1, "insertMany")?;
    let count = docs.len() as i64;
    let result = collection
        .insert_many(docs)
        .with_options(options)
        .await
        .map_err(AppError::Mongo)?;
    let ids: Vec<mongodb::bson::Bson> = result.inserted_ids.values().cloned().collect();
    let result_doc = doc! { "acknowledged": true, "insertedCount": count, "insertedIds": ids };
    Ok(QueryResult {
        documents: vec![result_doc],
        count: 1,
        total_count: 1,
        execution_time_ms: 0,
        pending_count: None,
    })
}

// ---- updateOne / updateMany ----

fn parse_update_args(
    rest: &str,
    method: &str,
) -> Result<(Document, UpdateModifications, UpdateOptions), AppError> {
    let args = method_args(rest, method, 2, 3)?;
    let filter = parse_json_arg(&args[0])?;
    let update = update_modifications(&args[1])?;
    let options = method_options(&args, 2, method)?;
    Ok((filter, update, options))
}

fn update_modifications(arg: &str) -> Result<UpdateModifications, AppError> {
    if arg.trim_start().starts_with('[') {
        Ok(UpdateModifications::Pipeline(aggregate_pipeline_from_arg(
            arg,
        )?))
    } else {
        Ok(UpdateModifications::Document(parse_json_arg(arg)?))
    }
}

async fn execute_update(
    collection: &mongodb::Collection<Document>,
    rest: &str,
    method: &str,
    many: bool,
) -> Result<QueryResult, AppError> {
    let (filter, update, options) = parse_update_args(rest, method)?;

    let r = if many {
        collection
            .update_many(filter, update)
            .with_options(options)
            .await
            .map_err(AppError::Mongo)?
    } else {
        collection
            .update_one(filter, update)
            .with_options(options)
            .await
            .map_err(AppError::Mongo)?
    };
    let result_doc = doc! {
        "acknowledged": true,
        "matchedCount": r.matched_count as i64,
        "modifiedCount": r.modified_count as i64,
        "upsertedCount": i64::from(r.upserted_id.is_some()),
        "upsertedId": r.upserted_id.unwrap_or(Bson::Null),
    };
    Ok(QueryResult {
        documents: vec![result_doc],
        count: 1,
        total_count: 1,
        execution_time_ms: 0,
        pending_count: None,
    })
}

// ---- deleteOne / deleteMany ----

async fn execute_delete(
    collection: &mongodb::Collection<Document>,
    rest: &str,
    method: &str,
    many: bool,
) -> Result<QueryResult, AppError> {
    let args = method_args(rest, method, 1, 2)?;
    let filter = parse_json_arg(&args[0])?;
    let options: DeleteOptions = method_options(&args, 1, method)?;

    let deleted = if many {
        collection
            .delete_many(filter)
            .with_options(options)
            .await
            .map_err(AppError::Mongo)?
            .deleted_count
    } else {
        collection
            .delete_one(filter)
            .with_options(options)
            .await
            .map_err(AppError::Mongo)?
            .deleted_count
    };
    let result_doc = doc! { "acknowledged": true, "deletedCount": deleted as i64 };
    Ok(QueryResult {
        documents: vec![result_doc],
        count: 1,
        total_count: 1,
        execution_time_ms: 0,
        pending_count: None,
    })
}

// ---- replaceOne ----

async fn execute_replace_one(
    collection: &mongodb::Collection<Document>,
    rest: &str,
) -> Result<QueryResult, AppError> {
    let args = method_args(rest, "replaceOne", 2, 3)?;
    let filter = parse_json_arg(&args[0])?;
    let replacement = parse_json_arg(&args[1])?;
    let options: ReplaceOptions = method_options(&args, 2, "replaceOne")?;
    let r = collection
        .replace_one(filter, replacement)
        .with_options(options)
        .await
        .map_err(AppError::Mongo)?;
    let result_doc = doc! {
        "acknowledged": true,
        "matchedCount": r.matched_count as i64,
        "modifiedCount": r.modified_count as i64,
        "upsertedCount": i64::from(r.upserted_id.is_some()),
        "upsertedId": r.upserted_id.unwrap_or(Bson::Null),
    };
    Ok(QueryResult {
        documents: vec![result_doc],
        count: 1,
        total_count: 1,
        execution_time_ms: 0,
        pending_count: None,
    })
}

// ---- findOneAndUpdate / findOneAndReplace / findOneAndDelete ----

/// 把 findOneAnd* 返回的 Option<Document> 包成 QueryResult (有文档=1 条, 无=0 条).
fn find_one_and_result(result: Option<Document>) -> QueryResult {
    match result {
        Some(doc) => QueryResult {
            documents: vec![doc],
            count: 1,
            total_count: 1,
            execution_time_ms: 0,
            pending_count: None,
        },
        None => QueryResult {
            documents: vec![],
            count: 0,
            total_count: 0,
            execution_time_ms: 0,
            pending_count: None,
        },
    }
}

/// 解析 options 里的"返回哪份文档": 兼容 mongosh 两种写法.
/// `returnNewDocument: true/false` (旧) 或 `returnDocument: "after"/"before"` (新).
/// 返回 Some(true)=改后, Some(false)=改前, None=未指定 (驱动默认改前).
fn parse_return_after(opts: &Document) -> Option<bool> {
    if let Ok(b) = opts.get_bool("returnNewDocument") {
        return Some(b);
    }
    if let Ok(s) = opts.get_str("returnDocument") {
        return Some(s.eq_ignore_ascii_case("after"));
    }
    None
}

/// findOneAndUpdate(filter, update, options?) / findOneAndReplace(filter, replacement, options?).
/// 支持 options: returnDocument/returnNewDocument, upsert, sort, projection.
async fn execute_find_one_and_modify(
    collection: &mongodb::Collection<Document>,
    rest: &str,
    method: &str,
    replace: bool,
) -> Result<QueryResult, AppError> {
    let arg_str = extract_parens(rest, method)?;
    let args = split_top_level_args(&arg_str);
    if args.len() < 2 {
        return Err(AppError::InvalidInput(format!(
            "{method} 需要 (filter, {}, options?)",
            if replace { "replacement" } else { "update" }
        )));
    }
    let filter: Document = parse_json_arg(&args[0])?;
    let doc2 = &args[1];
    let opts: Document = match args.get(2) {
        Some(s) if !s.is_empty() => parse_json_arg(s)?,
        _ => doc! {},
    };

    let return_after = parse_return_after(&opts);
    let upsert = opts.get_bool("upsert").ok();
    let sort = opts.get_document("sort").ok().cloned();
    let projection = opts.get_document("projection").ok().cloned();

    let result: Option<Document> = if replace {
        let mut a = collection.find_one_and_replace(filter, parse_json_arg(doc2)?);
        if let Some(u) = upsert {
            a = a.upsert(u);
        }
        if let Some(s) = sort {
            a = a.sort(s);
        }
        if let Some(p) = projection {
            a = a.projection(p);
        }
        if let Some(after) = return_after {
            a = a.return_document(if after {
                ReturnDocument::After
            } else {
                ReturnDocument::Before
            });
        }
        a.await.map_err(AppError::Mongo)?
    } else {
        let mut a = collection.find_one_and_update(filter, update_modifications(doc2)?);
        if let Some(u) = upsert {
            a = a.upsert(u);
        }
        if let Some(s) = sort {
            a = a.sort(s);
        }
        if let Some(p) = projection {
            a = a.projection(p);
        }
        if let Some(after) = return_after {
            a = a.return_document(if after {
                ReturnDocument::After
            } else {
                ReturnDocument::Before
            });
        }
        a.await.map_err(AppError::Mongo)?
    };

    Ok(find_one_and_result(result))
}

/// findOneAndDelete(filter, options?). 支持 options: sort, projection.
async fn execute_find_one_and_delete(
    collection: &mongodb::Collection<Document>,
    rest: &str,
) -> Result<QueryResult, AppError> {
    let arg_str = extract_parens(rest, "findOneAndDelete")?;
    let args = split_top_level_args(&arg_str);
    let filter: Document = match args.first() {
        Some(s) if !s.is_empty() => parse_json_arg(s)?,
        _ => doc! {},
    };
    let opts: Document = match args.get(1) {
        Some(s) if !s.is_empty() => parse_json_arg(s)?,
        _ => doc! {},
    };
    let mut a = collection.find_one_and_delete(filter);
    if let Ok(s) = opts.get_document("sort") {
        a = a.sort(s.clone());
    }
    if let Ok(p) = opts.get_document("projection") {
        a = a.projection(p.clone());
    }
    let result = a.await.map_err(AppError::Mongo)?;
    Ok(find_one_and_result(result))
}

// ---- bulkWrite ----

/// bulkWrite([ops], options?). 把操作数组逐条分发到 insert/update/delete
/// (顺序执行, 不依赖驱动 8.0 的原生 bulkWrite). 支持的操作类型:
/// insertOne / updateOne / updateMany / replaceOne / deleteOne / deleteMany.
/// update/replacement 仅支持文档形式 (与 updateOne 一致, 不支持聚合管道 update).
async fn execute_bulk_write(
    collection: &mongodb::Collection<Document>,
    rest: &str,
) -> Result<QueryResult, AppError> {
    let arg_str = extract_parens(rest, "bulkWrite")?;
    // 首参是操作数组; 第二参 options 目前忽略 (ordered 语义: 顺序执行, 出错即停)
    let ops_str = split_top_level_args(&arg_str)
        .into_iter()
        .next()
        .unwrap_or_default();

    // 复用 insertMany 那套 shell -> JSON 清洗, 把 [ {...}, {...} ] 解析成 Vec<Document>
    let cleaned =
        strip_trailing_commas(&relax_json(&convert_shell_types(&strip_comments(&ops_str))));
    let ops: Vec<Document> = serde_json::from_str(&cleaned)
        .map_err(|e| AppError::InvalidInput(format!("bulkWrite 操作数组解析失败: {e}")))?;
    if ops.is_empty() {
        return Err(AppError::InvalidInput("bulkWrite 需要至少一个操作".into()));
    }

    let mut inserted = 0i64;
    let mut matched = 0i64;
    let mut modified = 0i64;
    let mut deleted = 0i64;
    let mut upserted = 0i64;

    let need_doc = |spec: &Document, key: &str, idx: usize| -> Result<Document, AppError> {
        spec.get_document(key)
            .cloned()
            .map_err(|_| AppError::InvalidInput(format!("bulkWrite[{idx}] 缺少或非法的 {key}")))
    };

    for (idx, op) in ops.iter().enumerate() {
        if let Ok(spec) = op.get_document("insertOne") {
            let d = need_doc(spec, "document", idx)?;
            collection.insert_one(d).await.map_err(AppError::Mongo)?;
            inserted += 1;
        } else if let Ok(spec) = op
            .get_document("updateOne")
            .or_else(|_| op.get_document("updateMany"))
        {
            let many = op.get_document("updateMany").is_ok();
            let filter = need_doc(spec, "filter", idx)?;
            let update = need_doc(spec, "update", idx)?;
            let upsert = spec.get_bool("upsert").unwrap_or(false);
            let r = if many {
                collection
                    .update_many(filter, update)
                    .upsert(upsert)
                    .await
                    .map_err(AppError::Mongo)?
            } else {
                collection
                    .update_one(filter, update)
                    .upsert(upsert)
                    .await
                    .map_err(AppError::Mongo)?
            };
            matched += r.matched_count as i64;
            modified += r.modified_count as i64;
            if r.upserted_id.is_some() {
                upserted += 1;
            }
        } else if let Ok(spec) = op.get_document("replaceOne") {
            let filter = need_doc(spec, "filter", idx)?;
            let replacement = need_doc(spec, "replacement", idx)?;
            let upsert = spec.get_bool("upsert").unwrap_or(false);
            let r = collection
                .replace_one(filter, replacement)
                .upsert(upsert)
                .await
                .map_err(AppError::Mongo)?;
            matched += r.matched_count as i64;
            modified += r.modified_count as i64;
            if r.upserted_id.is_some() {
                upserted += 1;
            }
        } else if let Ok(spec) = op
            .get_document("deleteOne")
            .or_else(|_| op.get_document("deleteMany"))
        {
            let many = op.get_document("deleteMany").is_ok();
            let filter = need_doc(spec, "filter", idx)?;
            let r = if many {
                collection
                    .delete_many(filter)
                    .await
                    .map_err(AppError::Mongo)?
            } else {
                collection
                    .delete_one(filter)
                    .await
                    .map_err(AppError::Mongo)?
            };
            deleted += r.deleted_count as i64;
        } else {
            return Err(AppError::InvalidInput(format!(
                "bulkWrite[{idx}] 不支持的操作类型 (仅支持 insertOne/updateOne/updateMany/replaceOne/deleteOne/deleteMany)"
            )));
        }
    }

    let result_doc = doc! {
        "acknowledged": true,
        "insertedCount": inserted,
        "matchedCount": matched,
        "modifiedCount": modified,
        "deletedCount": deleted,
        "upsertedCount": upserted,
    };
    Ok(QueryResult {
        documents: vec![result_doc],
        count: 1,
        total_count: 1,
        execution_time_ms: 0,
        pending_count: None,
    })
}

// ---- createIndex ----

/// `db.coll.createIndex(keys)` 或 `db.coll.createIndex(keys, options)`.
/// 支持的 options: name / unique / sparse / background / expireAfterSeconds /
/// partialFilterExpression. 其它 mongosh option 暂忽略 (不报错), 覆盖迁移脚本常见写法.
async fn execute_create_index(
    collection: &mongodb::Collection<Document>,
    rest: &str,
) -> Result<QueryResult, AppError> {
    let arg_str = extract_parens(rest, "createIndex")?;
    // 拆成 (keys, options?); 只有 keys 时 split_two_args 返回 Err, 退化成单参.
    let (keys_str, opts_str) = match split_two_args(&arg_str) {
        Ok((k, o)) => (k, Some(o)),
        Err(_) => (arg_str.clone(), None),
    };
    let keys = parse_json_arg(&keys_str)?;
    if keys.is_empty() {
        return Err(AppError::InvalidInput(
            "createIndex 需要至少一个索引键, 例如 createIndex({ field: 1 })".into(),
        ));
    }

    let opts_doc = match opts_str {
        Some(ref s) if !s.trim().is_empty() => parse_json_arg(s)?,
        _ => doc! {},
    };
    let mut idx_opts = mongodb::options::IndexOptions::default();
    if let Ok(name) = opts_doc.get_str("name") {
        idx_opts.name = Some(name.to_string());
    }
    if let Ok(v) = opts_doc.get_bool("unique") {
        idx_opts.unique = Some(v);
    }
    if let Ok(v) = opts_doc.get_bool("sparse") {
        idx_opts.sparse = Some(v);
    }
    if let Ok(v) = opts_doc.get_bool("background") {
        idx_opts.background = Some(v);
    }
    // expireAfterSeconds: 兼容 int32 / int64 / double
    if let Some(secs) = opts_doc.get("expireAfterSeconds").and_then(bson_as_i64) {
        idx_opts.expire_after = Some(std::time::Duration::from_secs(secs.max(0) as u64));
    }
    // 部分索引: partialFilterExpression
    if let Ok(pfe) = opts_doc.get_document("partialFilterExpression") {
        idx_opts.partial_filter_expression = Some(pfe.clone());
    }

    let model = mongodb::IndexModel::builder()
        .keys(keys.clone())
        .options(Some(idx_opts))
        .build();
    let created = collection
        .create_index(model)
        .await
        .map_err(AppError::Mongo)?;
    let result_doc = doc! {
        "ok": 1,
        "createdIndex": created.index_name,
        "keys": keys,
    };
    Ok(QueryResult {
        documents: vec![result_doc],
        count: 1,
        total_count: 1,
        execution_time_ms: 0,
        pending_count: None,
    })
}

// ---- dropIndex ----

/// `db.coll.dropIndex("indexName")`. 仅支持按索引名删除 (driver 能力所限);
/// 传键对象 (dropIndex({a:1})) 时给出明确提示.
async fn execute_drop_index(
    collection: &mongodb::Collection<Document>,
    rest: &str,
) -> Result<QueryResult, AppError> {
    let arg_str = extract_parens(rest, "dropIndex")?;
    let trimmed = arg_str.trim();
    if trimmed.starts_with('{') {
        return Err(AppError::InvalidInput(
            "dropIndex 目前仅支持按索引名删除, 例如 dropIndex(\"idx_name\")".into(),
        ));
    }
    let name = trimmed.trim_matches(|c| c == '"' || c == '\'').to_string();
    if name.is_empty() {
        return Err(AppError::InvalidInput("dropIndex 需要索引名".into()));
    }
    collection
        .drop_index(name.clone())
        .await
        .map_err(AppError::Mongo)?;
    let result_doc = doc! { "ok": 1, "droppedIndex": name };
    Ok(QueryResult {
        documents: vec![result_doc],
        count: 1,
        total_count: 1,
        execution_time_ms: 0,
        pending_count: None,
    })
}

/// 把 BSON 数值 (Int32 / Int64 / Double) 取成 i64; 非数值返回 None.
fn bson_as_i64(b: &Bson) -> Option<i64> {
    match b {
        Bson::Int32(v) => Some(*v as i64),
        Bson::Int64(v) => Some(*v),
        Bson::Double(v) => Some(*v as i64),
        _ => None,
    }
}

/// 从 chars[start] (须是 " ' ` 之一) 跳过整个字符串字面量, 返回闭合引号后的下标.
/// 未闭合时返回 chars.len(). 转义对 (\x) 整体跳过, "C:\\" 不会误判.
fn skip_string_literal(chars: &[char], start: usize) -> usize {
    let quote = chars[start];
    let len = chars.len();
    let mut i = start + 1;
    while i < len {
        let c = chars[i];
        if c == '\\' {
            i += 2;
            continue;
        }
        if c == quote {
            return i + 1;
        }
        i += 1;
    }
    len
}

/// 拆分函数参数中的两个顶层对象参数 (filter, update/replacement)
fn split_two_args(s: &str) -> Result<(String, String), AppError> {
    let chars: Vec<char> = s.chars().collect();
    let mut depth = 0;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '"' || c == '\'' || c == '`' {
            i = skip_string_literal(&chars, i);
            continue;
        }
        match c {
            '{' | '[' | '(' => depth += 1,
            '}' | ']' | ')' => depth -= 1,
            ',' if depth == 0 => {
                let first: String = chars[..i].iter().collect();
                let second: String = chars[i + 1..].iter().collect();
                return Ok((first.trim().to_string(), second.trim().to_string()));
            }
            _ => {}
        }
        i += 1;
    }
    Err(AppError::InvalidInput(
        "需要两个参数: (filter, update/replacement)".into(),
    ))
}

/// 按顶层逗号拆分参数列表 (跳过字符串与嵌套 括号/花括号/方括号), 各段去首尾空白.
/// 空输入返回空 Vec; 用于 findOneAnd* / bulkWrite 这类可选第 2/3 参的方法.
fn split_top_level_args(s: &str) -> Vec<String> {
    if s.trim().is_empty() {
        return Vec::new();
    }
    let chars: Vec<char> = s.chars().collect();
    let mut args = Vec::new();
    let mut depth = 0;
    let mut start = 0;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '"' || c == '\'' || c == '`' {
            i = skip_string_literal(&chars, i);
            continue;
        }
        match c {
            '{' | '[' | '(' => depth += 1,
            '}' | ']' | ')' => depth -= 1,
            ',' if depth == 0 => {
                args.push(
                    chars[start..i]
                        .iter()
                        .collect::<String>()
                        .trim()
                        .to_string(),
                );
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    args.push(chars[start..].iter().collect::<String>().trim().to_string());
    args
}

fn is_absent_arg(s: &str) -> bool {
    matches!(s.trim(), "" | "null" | "undefined")
}

fn method_args(rest: &str, method: &str, min: usize, max: usize) -> Result<Vec<String>, AppError> {
    let mut args = split_top_level_args(&strip_comments(&extract_parens(rest, method)?));
    if args.last().is_some_and(|arg| arg.is_empty()) {
        args.pop();
    }
    if args.len() < min || args.len() > max || args.iter().any(|arg| arg.is_empty()) {
        return Err(AppError::InvalidInput(format!(
            "{method} 参数个数无效 (需要 {min}..={max} 个参数)"
        )));
    }
    Ok(args)
}

fn method_options<T: DeserializeOwned + Default>(
    args: &[String],
    index: usize,
    method: &str,
) -> Result<T, AppError> {
    match args.get(index).filter(|arg| !is_absent_arg(arg)) {
        Some(arg) => {
            let mut options = parse_json_arg(arg)?;
            // FindOneOptions 的 serde 字段是 maxTime, shell 使用 maxTimeMS。
            if method == "findOne" {
                if let Some(max_time) = options.remove("maxTimeMS") {
                    options.insert("maxTime", max_time);
                }
            }
            mongodb::bson::from_document(options)
                .map_err(|e| AppError::InvalidInput(format!("{method} options 无效: {e}")))
        }
        None => Ok(T::default()),
    }
}

fn optional_filter(arg: Option<&String>) -> Result<Document, AppError> {
    match arg.filter(|arg| !is_absent_arg(arg)) {
        Some(arg) => parse_json_arg(arg),
        None => Ok(doc! {}),
    }
}

fn string_arg(arg: &str) -> Result<String, AppError> {
    parse_json_arg(&format!("{{value:{arg}}}"))?
        .get_str("value")
        .map(str::to_string)
        .map_err(|_| AppError::InvalidInput("参数必须是字符串".into()))
}

/// 从链式调用中提取指定方法的参数
pub fn parse_chained_arg(chain: &str, method: &str) -> Option<String> {
    let chars: Vec<char> = chain.chars().collect();
    let needle: Vec<char> = method.chars().collect();
    let mut start = 0;
    while start < chars.len() {
        if matches!(chars[start], '"' | '\'' | '`') {
            start = skip_string_literal(&chars, start);
        } else if chars[start..].starts_with(&needle) {
            break;
        } else {
            start += 1;
        }
    }
    if start == chars.len() {
        return None;
    }
    let after = &chars[start + needle.len()..];
    let mut depth = 1;
    let mut i = 0;
    while i < after.len() {
        let c = after[i];
        if c == '"' || c == '\'' || c == '`' {
            i = skip_string_literal(after, i);
            continue;
        }
        match c {
            '(' | '{' | '[' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    let arg: String = after[..i].iter().collect();
                    return Some(arg.trim().to_string());
                }
            }
            '}' | ']' => depth -= 1,
            _ => {}
        }
        i += 1;
    }
    None
}

/// 从链式调用中提取 .limit(N)
#[cfg(test)]
fn parse_chained_limit(chain: &str) -> Option<i64> {
    let arg = parse_chained_arg(chain, ".limit(")?;
    arg.trim().parse::<i64>().ok()
}

pub fn extract_parens(rest: &str, method: &str) -> Result<String, AppError> {
    let prefix = format!("{method}(");
    let inner = rest
        .strip_prefix(&prefix)
        .ok_or_else(|| AppError::InvalidInput(format!("预期 {method}(...)")))?;

    let chars: Vec<char> = inner.chars().collect();
    let mut depth = 1;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '"' || c == '\'' || c == '`' {
            i = skip_string_literal(&chars, i);
            continue;
        }
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    let result: String = chars[..i].iter().collect();
                    return Ok(result.trim().to_string());
                }
            }
            _ => {}
        }
        i += 1;
    }

    Err(AppError::InvalidInput("括号不匹配".into()))
}

/// 返回方法右括号后的链式调用, 字符串内的括号不参与计数。
pub fn method_suffix<'a>(rest: &'a str, method: &str) -> Result<&'a str, AppError> {
    let prefix = format!("{method}(");
    let inner = rest
        .strip_prefix(&prefix)
        .ok_or_else(|| AppError::InvalidInput(format!("预期 {method}(...)")))?;
    let mut depth = 1;
    let mut quote = None;
    let mut escaped = false;
    for (index, ch) in inner.char_indices() {
        if let Some(current) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == current {
                quote = None;
            }
        } else {
            match ch {
                '\'' | '"' | '`' => quote = Some(ch),
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(&inner[index + 1..]);
                    }
                }
                _ => {}
            }
        }
    }
    Err(AppError::InvalidInput("括号不匹配".into()))
}

fn pipeline_writes(pipeline: &[Document]) -> bool {
    pipeline
        .iter()
        .any(|stage| stage.contains_key("$out") || stage.contains_key("$merge"))
}

fn aggregate_pipelines(
    mut pipeline: Vec<Document>,
    pagination: Option<Pagination>,
) -> Result<(Vec<Document>, Option<Vec<Document>>), AppError> {
    // $out/$merge 必须位于末尾, 并且只能执行一次。
    if pipeline_writes(&pipeline) || pagination.is_none() {
        return Ok((pipeline, None));
    }
    let pg = pagination.unwrap();
    if pg.page_size <= 0 {
        return Err(AppError::InvalidInput("每页条数必须大于 0".into()));
    }
    let mut count_pipeline = pipeline.clone();
    count_pipeline.push(doc! { "$count": "total" });
    if pg.skip > 0 {
        pipeline.push(doc! { "$skip": pg.skip as i64 });
    }
    pipeline.push(doc! { "$limit": pg.page_size });
    Ok((pipeline, Some(count_pipeline)))
}

fn chain_integer(chain: &str, method: &str) -> Result<Option<i64>, AppError> {
    parse_chained_arg(chain, method)
        .map(|arg| {
            arg.parse::<i64>()
                .map_err(|_| AppError::InvalidInput(format!("{method} 参数必须是整数")))
        })
        .transpose()
}

fn normalized_limit(limit: Option<i64>) -> Result<Option<i64>, AppError> {
    limit
        .filter(|limit| *limit != 0)
        .map(|limit| {
            limit
                .checked_abs()
                .ok_or_else(|| AppError::InvalidInput("limit 超出有效范围".into()))
        })
        .transpose()
}

fn find_page_limit(limit: Option<i64>, pg: Pagination) -> Result<i64, AppError> {
    if pg.page_size <= 0 {
        return Err(AppError::InvalidInput("每页条数必须大于 0".into()));
    }
    let skip = i64::try_from(pg.skip)
        .map_err(|_| AppError::InvalidInput("分页偏移量超出有效范围".into()))?;
    Ok(limit.map_or(pg.page_size, |limit| {
        (limit - skip).max(0).min(pg.page_size)
    }))
}

/// 把 `aggregate(...)` 括号内的原始字符串解析成 pipeline 文档数组.
/// 与 `execute_aggregate` 共用一致的宽松处理: 注释 + shell 类型 + 无引号 key + 尾随逗号.
pub fn aggregate_pipeline_from_arg(arg_str: &str) -> Result<Vec<Document>, AppError> {
    let no_comments = strip_comments(arg_str);
    let converted = convert_shell_types(&no_comments);
    let relaxed = relax_json(&converted);
    let cleaned = strip_trailing_commas(&relaxed);
    serde_json::from_str(&cleaned)
        .map_err(|e| AppError::InvalidInput(format!("无法解析聚合管道: {e}")))
}

pub fn parse_json_arg(s: &str) -> Result<Document, AppError> {
    if s.is_empty() {
        return Ok(doc! {});
    }
    // 先尝试标准 JSON
    if let Ok(doc) = serde_json::from_str(s) {
        return Ok(doc);
    }
    // 宽松模式: 注释 + shell 类型 + 无引号 key + 尾随逗号
    let no_comments = strip_comments(s);
    let shell_converted = convert_shell_types(&no_comments);
    let relaxed = relax_json(&shell_converted);
    let cleaned = strip_trailing_commas(&relaxed);
    serde_json::from_str(&cleaned)
        .map_err(|e| AppError::InvalidInput(format!("JSON 解析失败: {e}")))
}

/// 剥掉 JS 风格注释 (`//...` 行注释 与 `/* ... */` 块注释).
/// 字符串内的同样写法会被保留.
fn strip_comments(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let len = chars.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;
    while i < len {
        let c = chars[i];
        // 字符串: 复制到结束引号 (含反引号模板串, 内容可跨行)
        if c == '"' || c == '\'' || c == '`' {
            let quote = c;
            out.push(c);
            i += 1;
            while i < len {
                let sc = chars[i];
                out.push(sc);
                i += 1;
                if sc == '\\' && i < len {
                    out.push(chars[i]);
                    i += 1;
                } else if sc == quote {
                    break;
                }
            }
            continue;
        }
        // 行注释 //... 到行尾
        if c == '/' && i + 1 < len && chars[i + 1] == '/' {
            i += 2;
            while i < len && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        // 块注释 /* ... */
        if c == '/' && i + 1 < len && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < len && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

/// 将 MongoDB Shell 类型构造器转为 Extended JSON 格式
/// ObjectId("abc") → {"$oid": "abc"}
/// ISODate("...") / new Date("...") → {"$date": "..."}
/// NumberLong("123") / NumberLong(123) → {"$numberLong": "123"}
/// NumberInt(42) → 42
/// NumberDecimal("1.5") → {"$numberDecimal": "1.5"}
fn convert_shell_types(s: &str) -> String {
    let mut result = String::with_capacity(s.len() + 64);
    let chars: Vec<char> = s.chars().collect();
    let len = chars.len();
    let mut i = 0;

    while i < len {
        let c = chars[i];

        // 字符串: 重新输出为合法 JSON 双引号字符串 (含反引号模板串; ${} 不求值, 按字面输出)
        if c == '"' || c == '\'' || c == '`' {
            let quote = c;
            result.push('"'); // 统一用双引号
            i += 1;
            while i < len {
                let sc = chars[i];
                if sc == '\\' && i + 1 < len {
                    let next = chars[i + 1];
                    if next == '\'' || next == '`' || next == '$' {
                        // JSON 不认 \' \` \$ 转义, 还原字符本身
                        result.push(next);
                    } else {
                        result.push(sc);
                        result.push(next);
                    }
                    i += 2;
                } else if sc == quote {
                    result.push('"');
                    i += 1;
                    break;
                } else if sc == '"' {
                    // 单引号字符串里的裸双引号要转义
                    result.push_str("\\\"");
                    i += 1;
                } else if (sc as u32) < 0x20 {
                    // 粘贴的多行文本会把真实换行/制表符带进字符串, JSON 不容裸控制字符
                    match sc {
                        '\n' => result.push_str("\\n"),
                        '\r' => result.push_str("\\r"),
                        '\t' => result.push_str("\\t"),
                        _ => result.push_str(&format!("\\u{:04x}", sc as u32)),
                    }
                    i += 1;
                } else {
                    result.push(sc);
                    i += 1;
                }
            }
            continue;
        }

        // 尝试匹配 Shell 类型构造器
        if let Some((replacement, consumed)) = try_match_shell_type(&chars, i, len) {
            result.push_str(&replacement);
            i += consumed;
            continue;
        }

        result.push(c);
        i += 1;
    }

    result
}

/// 尝试从 chars[pos..] 匹配 MongoDB Shell 类型，返回 (替换文本, 消耗的字符数)
/// 标识符字符 —— 判断构造器名前面是不是粘着别的标识符 (`myDate(` 不该当成 `Date(`)
fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$' || c == '.'
}

/// 当前时刻的 RFC3339 (UTC, 毫秒) —— 无参的 `new Date()` / `ISODate()` 用
fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn try_match_shell_type(chars: &[char], pos: usize, len: usize) -> Option<(String, usize)> {
    // 构造器名前面粘着标识符时不算匹配 (`myObjectId(` / `updateDate(` 不能被改写)
    if pos > 0 && is_ident_char(chars[pos - 1]) {
        return None;
    }

    let remaining: String = chars[pos..std::cmp::min(pos + 24, len)].iter().collect();

    // `new Xxx(...)`: mongosh 里 new 可有可无 (new Date() / new ISODate() / new ObjectId()),
    // 跳过 `new` + 空白后按同一套构造器规则处理 —— 以前只认 `new Date(`,
    // `new ISODate()` 会把裸 `new` 留在 JSON 里, 报 "expected ident".
    if remaining.starts_with("new") && !matches!(chars.get(pos + 3), Some(c) if is_ident_char(*c)) {
        let mut j = pos + 3;
        while j < len && chars[j].is_whitespace() {
            j += 1;
        }
        if j > pos + 3 {
            if let Some((replacement, consumed)) = try_match_shell_type(chars, j, len) {
                return Some((replacement, (j - pos) + consumed));
            }
        }
    }

    // 输出成 Extended JSON 的构造器
    let type_names: &[(&str, &str)] = &[
        ("ObjectId(", "$oid"),
        ("ISODate(", "$date"),
        ("Date(", "$date"),
        ("NumberLong(", "$numberLong"),
        ("NumberDecimal(", "$numberDecimal"),
    ];
    // 输出成裸数字的构造器
    let numeric_names: &[&str] = &["NumberInt(", "Double("];

    for prefix in numeric_names {
        if remaining.starts_with(prefix) {
            let paren_start = pos + prefix.len();
            if let Some((arg, end)) = extract_paren_arg(chars, paren_start, len) {
                let val = arg.trim().trim_matches(|c| c == '"' || c == '\'');
                let val = if val.is_empty() { "0" } else { val };
                return Some((val.to_string(), end - pos));
            }
        }
    }

    for (prefix, ejson_key) in type_names {
        if remaining.starts_with(prefix) {
            let paren_start = pos + prefix.len();
            if let Some((arg, end)) = extract_paren_arg(chars, paren_start, len) {
                let val = arg.trim().trim_matches(|c| c == '"' || c == '\'');
                // 无参构造: ISODate()/Date() = 此刻, ObjectId() = 新生成 (跟 mongosh 一致)
                let val = if val.is_empty() {
                    match *ejson_key {
                        "$date" => now_rfc3339(),
                        "$oid" => mongodb::bson::oid::ObjectId::new().to_hex(),
                        _ => "0".to_string(),
                    }
                } else {
                    val.to_string()
                };
                return Some((format!("{{\"{ejson_key}\": \"{val}\"}}"), end - pos));
            }
        }
    }

    None
}

/// 从 chars[start..] 提取括号内的参数，返回 (参数文本, 结束位置含')')
fn extract_paren_arg(chars: &[char], start: usize, len: usize) -> Option<(String, usize)> {
    let mut depth = 1;
    let mut i = start;
    let mut arg = String::new();
    while i < len {
        let c = chars[i];
        if c == '(' {
            depth += 1;
        } else if c == ')' {
            depth -= 1;
            if depth == 0 {
                return Some((arg, i + 1));
            }
        }
        arg.push(c);
        i += 1;
    }
    None
}

/// 将 MongoDB Shell 风格的宽松 JSON 转为标准 JSON
/// 处理: {name: "test", _id: 1, $gt: 5} → {"name": "test", "_id": 1, "$gt": 5}
fn relax_json(s: &str) -> String {
    let mut result = String::with_capacity(s.len() + 32);
    let chars: Vec<char> = s.chars().collect();
    let len = chars.len();
    let mut i = 0;

    while i < len {
        let c = chars[i];

        // 跳过字符串内容
        if c == '"' {
            result.push(c);
            i += 1;
            while i < len {
                let sc = chars[i];
                result.push(sc);
                i += 1;
                if sc == '\\' && i < len {
                    result.push(chars[i]);
                    i += 1;
                } else if sc == '"' {
                    break;
                }
            }
            continue;
        }

        // 在 { 或 , 之后遇到无引号的标识符，后面跟 : → 加引号
        if (c.is_alphabetic() || c == '_' || c == '$') && is_key_position(&result) {
            let start = i;
            while i < len
                && (chars[i].is_alphanumeric()
                    || chars[i] == '_'
                    || chars[i] == '$'
                    || chars[i] == '.')
            {
                i += 1;
            }
            // 跳过空白
            let mut j = i;
            while j < len && chars[j].is_whitespace() {
                j += 1;
            }
            // 如果后面是冒号，说明是 key
            if j < len && chars[j] == ':' {
                let key: String = chars[start..i].iter().collect();
                result.push('"');
                result.push_str(&key);
                result.push('"');
            } else {
                // 不是 key，可能是 true/false/null 或其他
                let word: String = chars[start..i].iter().collect();
                result.push_str(&word);
            }
            continue;
        }

        result.push(c);
        i += 1;
    }

    result
}

/// 检查当前位置是否是 JSON key 的合法起始位置
fn is_key_position(preceding: &str) -> bool {
    let trimmed = preceding.trim_end();
    if trimmed.is_empty() {
        return false;
    }
    let last = trimmed.chars().last().unwrap_or(' ');
    last == '{' || last == ','
}

/// 去除尾随逗号: `{a:1, b:2,}` → `{a:1, b:2}`, `[1, 2,]` → `[1, 2]`
/// 字符串内的逗号不动.
fn strip_trailing_commas(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let len = chars.len();
    let mut result = String::with_capacity(len);
    let mut i = 0;
    while i < len {
        let c = chars[i];
        // 跳过字符串内容
        if c == '"' {
            result.push(c);
            i += 1;
            while i < len {
                let sc = chars[i];
                result.push(sc);
                i += 1;
                if sc == '\\' && i < len {
                    result.push(chars[i]);
                    i += 1;
                } else if sc == '"' {
                    break;
                }
            }
            continue;
        }
        if c == ',' {
            // 看后面是否只跟空白后跟 } 或 ]
            let mut j = i + 1;
            while j < len && chars[j].is_whitespace() {
                j += 1;
            }
            if j < len && (chars[j] == '}' || chars[j] == ']') {
                // 丢弃这个逗号
                i += 1;
                continue;
            }
        }
        result.push(c);
        i += 1;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_method_arguments_preserve_nested_values_and_trailing_comma() {
        let args = method_args(
            r#"replaceOne({_id:1}, {text:"a,b)", nested:{x:1}}, {upsert:true},)"#,
            "replaceOne",
            2,
            3,
        )
        .unwrap();
        assert_eq!(
            parse_json_arg(&args[1]).unwrap().get_str("text").unwrap(),
            "a,b)"
        );
        let opts: ReplaceOptions = method_options(&args, 2, "replaceOne").unwrap();
        assert_eq!(opts.upsert, Some(true));
        let args = method_args(
            "deleteMany({}, {hint:{kind:1}, collation:{locale:'en'}})",
            "deleteMany",
            1,
            2,
        )
        .unwrap();
        let opts: DeleteOptions = method_options(&args, 1, "deleteMany").unwrap();
        assert!(opts.hint.is_some());
        assert!(opts.collation.is_some());
        assert!(method_args("deleteMany({}, {}, {})", "deleteMany", 1, 2).is_err());
    }

    #[test]
    fn find_one_projection_and_options_are_separate() {
        let args = method_args(
            "findOne({name:'a,b'}, {name:1}, {sort:{_id:-1}, maxTimeMS:500})",
            "findOne",
            0,
            3,
        )
        .unwrap();
        assert_eq!(
            optional_filter(args.first()).unwrap(),
            doc! { "name": "a,b" }
        );
        assert_eq!(parse_json_arg(&args[1]).unwrap(), doc! { "name": 1 });
        let opts: FindOneOptions = method_options(&args, 2, "findOne").unwrap();
        assert_eq!(opts.sort, Some(doc! { "_id": -1_i64 }));
        assert_eq!(opts.max_time, Some(std::time::Duration::from_millis(500)));
        assert!(method_args("findOne({}, {a:1}, {})", "findOne", 0, 3).is_ok());
    }

    #[test]
    fn count_aggregate_insert_and_create_options_are_not_part_of_payload() {
        let args = method_args(
            "countDocuments({}, {limit:2, skip:1})",
            "countDocuments",
            0,
            2,
        )
        .unwrap();
        let opts: CountOptions = method_options(&args, 1, "countDocuments").unwrap();
        assert_eq!(opts.limit, Some(2));
        assert_eq!(opts.skip, Some(1));
        let args = method_args(
            "aggregate([{$match:{x:1}}], {allowDiskUse:true})",
            "aggregate",
            1,
            2,
        )
        .unwrap();
        assert_eq!(
            aggregate_pipeline_from_arg(&args[0]).unwrap(),
            vec![doc! { "$match": { "x": 1 } }]
        );
        let opts: AggregateOptions = method_options(&args, 1, "aggregate").unwrap();
        assert_eq!(opts.allow_disk_use, Some(true));
        let args = method_args("insertMany([{x:1}], {ordered:false})", "insertMany", 1, 2).unwrap();
        let opts: InsertManyOptions = method_options(&args, 1, "insertMany").unwrap();
        assert_eq!(opts.ordered, Some(false));
        let args = method_args(
            "createCollection('a,b)', {capped:true, size:1024})",
            "createCollection",
            1,
            2,
        )
        .unwrap();
        assert_eq!(string_arg(&args[0]).unwrap(), "a,b)");
        let opts: CreateCollectionOptions = method_options(&args, 1, "createCollection").unwrap();
        assert_eq!(opts.capped, Some(true));
        assert_eq!(opts.size, Some(1024));
    }

    #[test]
    fn write_aggregations_have_one_unmodified_execution_pipeline() {
        for stage in [
            doc! { "$out": "archive" },
            doc! { "$merge": { "into": "archive" } },
        ] {
            let input = vec![doc! { "$match": { "active": true } }, stage];
            let (execution, count) = aggregate_pipelines(
                input.clone(),
                Some(Pagination {
                    skip: 50,
                    page_size: 50,
                }),
            )
            .unwrap();
            assert_eq!(execution, input);
            assert!(count.is_none());
        }
        let input = vec![doc! { "$project": { "v": { "$mergeObjects": ["$a", "$b"] } } }];
        let (execution, count) = aggregate_pipelines(
            input.clone(),
            Some(Pagination {
                skip: 5,
                page_size: 10,
            }),
        )
        .unwrap();
        assert_eq!(execution.last().unwrap(), &doc! { "$limit": 10_i64 });
        assert_eq!(count.unwrap().last().unwrap(), &doc! { "$count": "total" });
        assert!(aggregate_pipelines(input, None).unwrap().1.is_none());
    }

    #[test]
    fn find_limit_zero_and_exhausted_pages_do_not_become_unbounded_queries() {
        assert_eq!(normalized_limit(Some(0)).unwrap(), None);
        assert_eq!(normalized_limit(Some(-5)).unwrap(), Some(5));
        assert_eq!(
            find_page_limit(
                Some(5),
                Pagination {
                    skip: 5,
                    page_size: 50
                }
            )
            .unwrap(),
            0
        );
        assert_eq!(
            find_page_limit(
                Some(5),
                Pagination {
                    skip: 3,
                    page_size: 50
                }
            )
            .unwrap(),
            2
        );
        assert!(find_page_limit(
            None,
            Pagination {
                skip: 0,
                page_size: 0
            }
        )
        .is_err());
        assert!(chain_integer(".limit('bad')", ".limit(").is_err());
    }

    #[test]
    fn collection_and_chain_parsing_ignore_parentheses_inside_strings() {
        assert_eq!(
            method_suffix(r#"getCollection("a)b").find({})"#, "getCollection").unwrap(),
            ".find({})"
        );
        let suffix = method_suffix(r#"find({name:"a)b"}).limit(3)"#, "find").unwrap();
        assert_eq!(chain_integer(suffix, ".limit(").unwrap(), Some(3));
        assert_eq!(
            chain_integer(r#".sort({note:".limit(500)"}).limit(3)"#, ".limit(").unwrap(),
            Some(3)
        );
    }

    #[test]
    fn update_pipeline_preserves_expressions_and_options() {
        let (_, update, opts) = parse_update_args(
            r#"updateMany({}, [{$set:{n:{$add:["$n",1]}}}], {upsert:false})"#,
            "updateMany",
        )
        .unwrap();
        assert!(
            matches!(update, UpdateModifications::Pipeline(pipeline) if pipeline == vec![doc! { "$set": { "n": { "$add": ["$n", 1] } } }])
        );
        assert_eq!(opts.upsert, Some(false));
    }

    #[test]
    fn update_upsert_preserves_filter_update_and_options() {
        let (filter, update, opts) = parse_update_args(
            r#"updateOne({_id:"section_capacity"}, {$setOnInsert:{count:3}}, {upsert:true})"#,
            "updateOne",
        )
        .unwrap();
        assert_eq!(filter, doc! { "_id": "section_capacity" });
        assert!(
            matches!(update, UpdateModifications::Document(doc) if doc == doc! { "$setOnInsert": { "count": 3 } })
        );
        assert_eq!(opts.upsert, Some(true));
    }

    #[test]
    fn update_options_support_two_args_and_driver_options() {
        let (_, _, opts) =
            parse_update_args("updateOne({}, {$set:{active:true}})", "updateOne").unwrap();
        assert_eq!(opts.upsert, None);
        let (_, _, opts) = parse_update_args(
            r#"updateMany({}, {$set:{"items.$[item].active":true}}, /* options */ {upsert:false, arrayFilters:[{"item.kind":"a,b"}], hint:{kind:1}})"#,
            "updateMany",
        ).unwrap();
        assert_eq!(opts.upsert, Some(false));
        assert_eq!(opts.array_filters, Some(vec![doc! { "item.kind": "a,b" }]));
        assert!(opts.hint.is_some());
    }

    #[test]
    fn update_rejects_invalid_options_and_argument_count() {
        for input in [
            "updateOne({})",
            "updateOne({}, {}, {}, {})",
            "updateOne({}, {}, {upsert:'yes'})",
        ] {
            assert!(parse_update_args(input, "updateOne").is_err(), "{input}");
        }
    }

    #[test]
    fn extract_parens_simple() {
        let result = extract_parens("find({})", "find").unwrap();
        assert_eq!(result, "{}");
    }

    #[test]
    fn extract_parens_nested() {
        let result = extract_parens(r#"find({"a": {"$gt": 1}})"#, "find").unwrap();
        assert_eq!(result, r#"{"a": {"$gt": 1}}"#);
    }

    #[test]
    fn parse_chained_limit_none() {
        let result = parse_chained_limit(".sort({_id:1})");
        assert_eq!(result, None);
    }

    #[test]
    fn parse_chained_limit_value() {
        let result = parse_chained_limit(".sort({_id:1}).limit(100)");
        assert_eq!(result, Some(100));
    }

    #[test]
    fn parse_chained_sort() {
        let result = parse_chained_arg(".projection({}).sort({_id:1}).limit(100)", ".sort(");
        assert_eq!(result.as_deref(), Some("{_id:1}"));
    }

    #[test]
    fn parse_chained_projection() {
        let result = parse_chained_arg(".projection({name:1}).sort({_id:1})", ".projection(");
        assert_eq!(result.as_deref(), Some("{name:1}"));
    }

    #[test]
    fn parse_json_empty() {
        let doc = parse_json_arg("").unwrap();
        assert_eq!(doc, doc! {});
    }

    #[test]
    fn parse_json_filter() {
        let doc = parse_json_arg(r#"{"name": "test"}"#).unwrap();
        assert_eq!(doc.get_str("name").unwrap(), "test");
    }

    #[test]
    fn parse_relaxed_json() {
        let doc = parse_json_arg(r#"{_id: 1, name: "test"}"#).unwrap();
        assert_eq!(
            doc.get_i64("_id")
                .or(doc.get_i32("_id").map(|v| v as i64))
                .unwrap(),
            1
        );
        assert_eq!(doc.get_str("name").unwrap(), "test");
    }

    #[test]
    fn parse_relaxed_dollar_key() {
        let doc = parse_json_arg(r#"{$gt: 5}"#).unwrap();
        assert!(doc.get("$gt").is_some());
    }

    #[test]
    fn parse_objectid() {
        let doc = parse_json_arg(r#"{_id: ObjectId("692fb5a01252331990f2914e")}"#).unwrap();
        assert!(doc.get("_id").is_some());
    }

    #[test]
    fn parse_multiline_string_value() {
        // 粘贴的多行文本: 字符串里带真实换行/制表符 (JSON 不容裸控制字符)
        let doc = parse_json_arg("{desc: \"line1\nline2\tend\"}").unwrap();
        assert_eq!(doc.get_str("desc").unwrap(), "line1\nline2\tend");
    }

    #[test]
    fn parse_single_quoted_with_double_quote() {
        // 单引号字符串里的裸双引号与 \' 转义都要转成合法 JSON
        let doc = parse_json_arg(r#"{note: 'say "hi" don\'t stop'}"#).unwrap();
        assert_eq!(doc.get_str("note").unwrap(), r#"say "hi" don't stop"#);
    }

    #[test]
    fn parse_backtick_template_string() {
        // 反引号模板串: 跨行 + 裸双引号 + 单引号
        let doc = parse_json_arg("{desc: `<p>line1</p>\n<p>say \"hi\" it's</p>`}").unwrap();
        assert_eq!(
            doc.get_str("desc").unwrap(),
            "<p>line1</p>\n<p>say \"hi\" it's</p>"
        );
    }

    #[test]
    fn split_two_args_ignores_string_content() {
        // 模板串里的逗号/花括号不参与参数拆分
        let (f, u) = split_two_args("{a:1}, {$set:{d:`x, y {z}`}}").unwrap();
        assert_eq!(f, "{a:1}");
        assert_eq!(u, "{$set:{d:`x, y {z}`}}");
    }

    #[test]
    fn extract_parens_ignores_paren_in_string() {
        let result = extract_parens(r#"find({name: "a(b"})"#, "find").unwrap();
        assert_eq!(result, r#"{name: "a(b"}"#);
    }

    #[test]
    fn split_top_level_args_basic_and_nested() {
        // 三参: filter, update, options —— 嵌套花括号/字符串里的逗号不拆
        let args = split_top_level_args(
            r#"{a:1}, {$set:{b:2, c:3}}, {upsert:true, returnDocument:"after"}"#,
        );
        assert_eq!(args.len(), 3);
        assert_eq!(args[0], "{a:1}");
        assert_eq!(args[1], "{$set:{b:2, c:3}}");
        assert_eq!(args[2], r#"{upsert:true, returnDocument:"after"}"#);
    }

    #[test]
    fn split_top_level_args_single_and_empty() {
        assert_eq!(split_top_level_args("{a:1}"), vec!["{a:1}".to_string()]);
        assert!(split_top_level_args("   ").is_empty());
        // 操作数组作为单个参数不被内部逗号拆开
        let args =
            split_top_level_args(r#"[{insertOne:{document:{x:1}}}, {deleteOne:{filter:{y:2}}}]"#);
        assert_eq!(args.len(), 1);
    }

    #[test]
    fn parse_return_after_both_forms() {
        use mongodb::bson::doc;
        assert_eq!(
            parse_return_after(&doc! { "returnNewDocument": true }),
            Some(true)
        );
        assert_eq!(
            parse_return_after(&doc! { "returnDocument": "after" }),
            Some(true)
        );
        assert_eq!(
            parse_return_after(&doc! { "returnDocument": "before" }),
            Some(false)
        );
        assert_eq!(parse_return_after(&doc! { "upsert": true }), None);
    }

    #[test]
    fn extjson_oid_array_deserializes_as_objectid() {
        // 模拟前端发来的 delete 过滤: $in 数组里是 {$oid: "..."}
        let json = r#"{"_id":{"$in":[{"$oid":"695dbe26a0777a90234d4f29"},{"$oid":"69adfb78a0777a90234d7d73"}]}}"#;
        let val: serde_json::Value = serde_json::from_str(json).unwrap();
        let doc: mongodb::bson::Document = serde_json::from_value(val).unwrap();
        let id = doc
            .get("_id")
            .unwrap()
            .as_document()
            .expect("_id 应是嵌套文档");
        let arr = id.get_array("$in").expect("$in 应是数组");
        for v in arr {
            // 这里就是问题点: 若 $oid 没被识别成 ObjectId, 这个 assert 会挂掉
            assert!(
                v.as_object_id().is_some(),
                "$in 元素必须是 ObjectId, 实际是 {:?}",
                v.element_type()
            );
        }
    }

    #[test]
    fn convert_objectid() {
        let result = convert_shell_types(r#"{_id: ObjectId("abc123")}"#);
        assert!(result.contains(r#"{"$oid": "abc123"}"#));
    }

    #[test]
    fn convert_isodate() {
        let result = convert_shell_types(r#"{date: ISODate("2024-01-01")}"#);
        assert!(result.contains(r#"{"$date": "2024-01-01"}"#));
    }

    #[test]
    fn convert_new_date() {
        let result = convert_shell_types(r#"{date: new Date("2024-01-01")}"#);
        assert!(result.contains(r#"{"$date": "2024-01-01"}"#));
    }

    /// `new ISODate()` 以前只认 `new Date(`, 裸 `new` 会被留在 JSON 里 → "expected ident"
    #[test]
    fn convert_new_prefix_for_all_ctors() {
        for (src, expect) in [
            (
                r#"{d: new ISODate("2024-01-01")}"#,
                r#"{"$date": "2024-01-01"}"#,
            ),
            (r#"{_id: new ObjectId("abc123")}"#, r#"{"$oid": "abc123"}"#),
            (r#"{n: new NumberLong("123")}"#, r#"{"$numberLong": "123"}"#),
        ] {
            let result = convert_shell_types(src);
            assert!(result.contains(expect), "{src} -> {result}");
            assert!(!result.contains("new"), "残留 new: {result}");
        }
    }

    /// 无参构造: ISODate()/new Date() = 此刻, ObjectId() = 新生成
    #[test]
    fn convert_empty_ctor_args() {
        for src in [
            r#"{t: ISODate()}"#,
            r#"{t: new ISODate()}"#,
            r#"{t: new Date()}"#,
            r#"{t: Date()}"#,
        ] {
            let result = convert_shell_types(src);
            assert!(result.contains(r#""$date""#), "{src} -> {result}");
            // 不能留下空日期, 否则 BSON 解析报错
            assert!(!result.contains(r#""$date": """#), "{src} -> {result}");
            assert!(
                result.contains("T") && result.contains("Z"),
                "{src} -> {result}"
            );
        }

        let oid = convert_shell_types(r#"{_id: ObjectId()}"#);
        assert!(oid.contains(r#""$oid""#), "{oid}");
        assert!(!oid.contains(r#""$oid": """#), "{oid}");

        assert!(convert_shell_types(r#"{n: NumberInt()}"#).contains('0'));
    }

    /// 构造器名粘在别的标识符后面时不能改写 (字段名叫 updateDate / myObjectId 之类)
    #[test]
    fn ctor_needs_identifier_boundary() {
        for src in [
            r#"{v: updateDate("2024-01-01")}"#,
            r#"{v: myObjectId("abc")}"#,
            r#"{v: a.ISODate("x")}"#,
        ] {
            let result = convert_shell_types(src);
            assert!(!result.contains("$date"), "{src} -> {result}");
            assert!(!result.contains("$oid"), "{src} -> {result}");
        }
    }

    /// 完整复现用户那条语句: 点号字段名 + new ISODate() 一起用
    #[test]
    fn update_with_dotted_keys_and_new_isodate_parses() {
        let src = r#"{
    $set: {
      playerId: "65c3312c97f568b92c11d6f2",
      "tokenInfo.owner": "cfx:aamzekx",
      updateAt: new ISODate()
    }
  }"#;
        let cleaned =
            strip_trailing_commas(&relax_json(&convert_shell_types(&strip_comments(src))));
        let doc: Document =
            serde_json::from_str(&cleaned).unwrap_or_else(|e| panic!("应能解析: {e}\n{cleaned}"));
        let set = doc.get_document("$set").unwrap();
        assert_eq!(set.get_str("tokenInfo.owner").unwrap(), "cfx:aamzekx");
        assert!(set.get("updateAt").is_some());
    }

    #[test]
    fn convert_number_long() {
        let result = convert_shell_types(r#"{n: NumberLong("123")}"#);
        assert!(result.contains(r#"{"$numberLong": "123"}"#));
    }

    #[test]
    fn convert_number_int() {
        let result = convert_shell_types(r#"{n: NumberInt(42)}"#);
        assert!(result.contains("42"));
        assert!(!result.contains("NumberInt"));
    }

    #[test]
    fn convert_double_quoted() {
        let result = convert_shell_types(r#"{n: Double("3.4")}"#);
        assert!(result.contains("3.4"));
        assert!(!result.contains("Double"));
    }

    #[test]
    fn convert_double_unquoted() {
        let result = convert_shell_types(r#"{n: Double(3.4)}"#);
        assert!(result.contains("3.4"));
        assert!(!result.contains("Double"));
    }

    #[test]
    fn parse_double_in_set() {
        let doc = parse_json_arg(r#"{count: Double("3.4")}"#).unwrap();
        let v = doc.get("count").unwrap();
        // 解析后应是 f64
        assert!(v.as_f64().is_some());
    }

    #[test]
    fn strip_trailing_comma_object() {
        let result = strip_trailing_commas(r#"{"a": 1, "b": 2,}"#);
        assert_eq!(result, r#"{"a": 1, "b": 2}"#);
    }

    #[test]
    fn strip_trailing_comma_array() {
        let result = strip_trailing_commas(r#"[1, 2, 3,]"#);
        assert_eq!(result, r#"[1, 2, 3]"#);
    }

    #[test]
    fn strip_trailing_comma_nested() {
        let result = strip_trailing_commas(r#"[{"a": 1,}, {"b": 2,},]"#);
        assert_eq!(result, r#"[{"a": 1}, {"b": 2}]"#);
    }

    #[test]
    fn strip_trailing_comma_preserves_string_comma() {
        // 字符串里的 ", ]" 不应被剥掉
        let result = strip_trailing_commas(r#"{"k": "v,]"}"#);
        assert_eq!(result, r#"{"k": "v,]"}"#);
    }

    #[test]
    fn parse_json_arg_trailing_comma() {
        // 用户报错的 case 简化版
        let doc = parse_json_arg(r#"{"$unwind": "$attachment",}"#).unwrap();
        assert_eq!(doc.get_str("$unwind").unwrap(), "$attachment");
    }

    #[test]
    fn strip_line_comment() {
        let result = strip_comments("{a:1, // hello\nb:2}");
        assert!(!result.contains("hello"));
        assert!(result.contains("a:1"));
        assert!(result.contains("b:2"));
    }

    #[test]
    fn strip_block_comment() {
        let result = strip_comments("{a:1, /* hello */ b:2}");
        assert!(!result.contains("hello"));
        assert!(result.contains("a:1"));
        assert!(result.contains("b:2"));
    }

    #[test]
    fn strip_comment_inside_string_preserved() {
        // 字符串里的 // 不应被剥
        let result = strip_comments(r#"{url: "http://example.com"}"#);
        assert!(result.contains("http://example.com"));
    }

    #[test]
    fn parse_json_arg_with_line_comment() {
        let doc = parse_json_arg("{ a: 1, // tail\n b: 2 }").unwrap();
        assert_eq!(doc.get_i32("a").unwrap_or(0), 1);
        assert_eq!(doc.get_i32("b").unwrap_or(0), 2);
    }
}
