use mongodb::bson::{doc, oid::ObjectId, Document};
use tauri::State;

use crate::connection::manager::ConnectionManager;
use crate::error::AppError;

#[tauri::command]
pub async fn insert_document(
    app: tauri::AppHandle,
    mgr: State<'_, ConnectionManager>,
    connection_id: String,
    database: String,
    collection: String,
    document: serde_json::Value,
) -> Result<String, AppError> {
    if mgr.is_read_only(&connection_id).await {
        return Err(AppError::InvalidInput("只读连接: 不允许插入文档".into()));
    }
    crate::write_guard::authorize(&app, &mgr, &connection_id, &database, "插入文档",
        serde_json::json!({"collection": collection, "document": document})).await?;
    let client = mgr.get_client(&connection_id).await?;
    let coll = client.database(&database).collection::<Document>(&collection);

    let doc: Document = serde_json::from_value(document)
        .map_err(|e| AppError::InvalidInput(format!("无效的文档 JSON: {e}")))?;

    let result = coll.insert_one(doc).await.map_err(AppError::Mongo)?;

    Ok(format!("{}", result.inserted_id))
}

#[tauri::command]
pub async fn update_document(
    app: tauri::AppHandle,
    mgr: State<'_, ConnectionManager>,
    connection_id: String,
    database: String,
    collection: String,
    id: String,
    document: serde_json::Value,
) -> Result<(), AppError> {
    if mgr.is_read_only(&connection_id).await {
        return Err(AppError::InvalidInput("只读连接: 不允许更新文档".into()));
    }
    crate::write_guard::authorize(&app, &mgr, &connection_id, &database, "替换文档",
        serde_json::json!({"collection": collection, "id": id, "document": document})).await?;
    let client = mgr.get_client(&connection_id).await?;
    let coll = client.database(&database).collection::<Document>(&collection);

    let mut doc: Document = serde_json::from_value(document)
        .map_err(|e| AppError::InvalidInput(format!("无效的文档 JSON: {e}")))?;

    // 移除 _id 字段（不能更新 _id）
    doc.remove("_id");

    let filter = if let Ok(oid) = ObjectId::parse_str(&id) {
        doc! { "_id": oid }
    } else {
        doc! { "_id": &id }
    };

    let result = coll
        .replace_one(filter, doc)
        .await
        .map_err(AppError::Mongo)?;

    if result.matched_count == 0 {
        return Err(AppError::NotFound(format!("文档 {id} 不存在")));
    }

    Ok(())
}

/// 只更新指定字段: `updateOne({_id}, {$set: fields})`.
/// 表格内联编辑用它, 只动被改的字段, 不重写整条文档 (避免其它字段 BSON 类型漂移).
#[tauri::command]
pub async fn set_document_fields(
    app: tauri::AppHandle,
    mgr: State<'_, ConnectionManager>,
    connection_id: String,
    database: String,
    collection: String,
    id: String,
    fields: serde_json::Value,
) -> Result<(), AppError> {
    if mgr.is_read_only(&connection_id).await {
        return Err(AppError::InvalidInput("只读连接: 不允许更新文档".into()));
    }
    crate::write_guard::authorize(&app, &mgr, &connection_id, &database, "更新文档字段",
        serde_json::json!({"collection": collection, "id": id, "fields": fields})).await?;
    let client = mgr.get_client(&connection_id).await?;
    let coll = client.database(&database).collection::<Document>(&collection);

    let mut set_doc: Document = serde_json::from_value(fields)
        .map_err(|e| AppError::InvalidInput(format!("无效的更新字段 JSON: {e}")))?;

    // 不允许通过 $set 改 _id
    set_doc.remove("_id");
    if set_doc.is_empty() {
        return Ok(());
    }

    let filter = if let Ok(oid) = ObjectId::parse_str(&id) {
        doc! { "_id": oid }
    } else {
        doc! { "_id": &id }
    };

    let result = coll
        .update_one(filter, doc! { "$set": set_doc })
        .await
        .map_err(AppError::Mongo)?;

    if result.matched_count == 0 {
        return Err(AppError::NotFound(format!("文档 {id} 不存在")));
    }

    Ok(())
}

#[tauri::command]
pub async fn delete_document(
    app: tauri::AppHandle,
    mgr: State<'_, ConnectionManager>,
    connection_id: String,
    database: String,
    collection: String,
    id: String,
) -> Result<(), AppError> {
    if mgr.is_read_only(&connection_id).await {
        return Err(AppError::InvalidInput("只读连接: 不允许删除文档".into()));
    }
    crate::write_guard::authorize(&app, &mgr, &connection_id, &database, "删除文档",
        serde_json::json!({"collection": collection, "id": id})).await?;
    let client = mgr.get_client(&connection_id).await?;
    let coll = client.database(&database).collection::<Document>(&collection);

    let filter = if let Ok(oid) = ObjectId::parse_str(&id) {
        doc! { "_id": oid }
    } else {
        doc! { "_id": &id }
    };

    let result = coll.delete_one(filter).await.map_err(AppError::Mongo)?;

    if result.deleted_count == 0 {
        return Err(AppError::NotFound(format!("文档 {id} 不存在")));
    }

    Ok(())
}

#[tauri::command]
pub async fn delete_documents(
    app: tauri::AppHandle,
    mgr: State<'_, ConnectionManager>,
    connection_id: String,
    database: String,
    collection: String,
    filter: serde_json::Value,
) -> Result<i64, AppError> {
    if mgr.is_read_only(&connection_id).await {
        return Err(AppError::InvalidInput("只读连接: 不允许批量删除".into()));
    }
    crate::write_guard::authorize(&app, &mgr, &connection_id, &database, "批量删除文档",
        serde_json::json!({"collection": collection, "filter": filter})).await?;
    let client = mgr.get_client(&connection_id).await?;
    let coll = client.database(&database).collection::<Document>(&collection);

    let filter_doc: Document = serde_json::from_value(filter)
        .map_err(|e| AppError::InvalidInput(format!("无效的过滤条件: {e}")))?;

    let result = coll
        .delete_many(filter_doc)
        .await
        .map_err(AppError::Mongo)?;

    Ok(result.deleted_count as i64)
}
