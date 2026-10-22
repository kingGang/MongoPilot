//! Typed, bounded database operations shared by desktop commands and AI tools.
use futures::TryStreamExt;
use mongodb::{
    bson::{doc, Bson, Document},
    Client, Cursor,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

use super::ToolError;
use crate::{
    ai::schema::{self, SchemaInfo},
    connection::manager::ConnectionManager,
    storage::{ai_repo, database::DbPool, settings_repo},
};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseInfo {
    pub name: String,
    pub size_on_disk: i64,
    pub empty: bool,
    pub collection_count: i64,
}

pub const MAX_RESULT_BYTES: usize = 1024 * 1024;
pub const DATABASE_TIMEOUT: Duration = Duration::from_secs(5);
type SchemaCache = HashMap<(String, String, String), (Instant, SchemaInfo)>;

#[derive(Clone)]
pub struct DatabaseService {
    pub manager: ConnectionManager,
    pub pool: DbPool,
    schemas: Arc<Mutex<SchemaCache>>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConnectionTarget {
    pub connection_id: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DatabaseTarget {
    pub connection_id: String,
    pub database: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CollectionTarget {
    pub connection_id: String,
    pub database: String,
    pub collection: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FindRequest {
    pub connection_id: String,
    pub database: String,
    pub collection: String,
    #[serde(default = "empty_object")]
    pub filter: Value,
    pub projection: Option<Value>,
    pub sort: Option<Value>,
    #[serde(default = "default_limit")]
    pub limit: u32,
    #[serde(default)]
    pub skip: u64,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AggregateRequest {
    pub connection_id: String,
    pub database: String,
    pub collection: String,
    pub pipeline: Vec<Value>,
    #[serde(default = "default_limit")]
    pub limit: u32,
    #[serde(default)]
    pub skip: u64,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExplainRequest {
    pub connection_id: String,
    pub database: String,
    pub collection: String,
    #[serde(default = "empty_object")]
    pub filter: Value,
    pub pipeline: Option<Vec<Value>>,
}

fn empty_object() -> Value {
    json!({})
}
fn default_limit() -> u32 {
    50
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadResult {
    pub documents: Vec<Value>,
    pub returned_count: usize,
    pub has_more: bool,
    pub next_offset: Option<u64>,
    pub truncated: bool,
}

pub fn document(value: Value) -> Result<Document, ToolError> {
    if !value.is_object() {
        return Err(ToolError::invalid("Expected an Extended JSON object"));
    }
    serde_json::from_value(value)
        .map_err(|e| ToolError::invalid(format!("Invalid Extended JSON: {e}")))
}

pub fn validate_expression(value: &Value) -> Result<(), ToolError> {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if matches!(key.as_str(), "$where" | "$function" | "$accumulator") {
                    return Err(ToolError::new(
                        "OPERATION_NOT_ALLOWED",
                        format!("Server-side JavaScript {key} is disabled"),
                    ));
                }
                validate_expression(child)?;
            }
        }
        Value::Array(values) => {
            for child in values {
                validate_expression(child)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Fail closed on unknown stages; nested pipelines receive the same validation.
pub fn validate_pipeline(pipeline: &[Value]) -> Result<(), ToolError> {
    if pipeline.len() > 50 {
        return Err(ToolError::invalid("At most 50 pipeline stages are allowed"));
    }
    for stage in pipeline {
        let object = stage.as_object().filter(|m| m.len() == 1).ok_or_else(|| {
            ToolError::invalid("Each pipeline stage must contain exactly one operator")
        })?;
        let (name, value) = object.iter().next().unwrap();
        if !matches!(
            name.as_str(),
            "$match"
                | "$project"
                | "$addFields"
                | "$set"
                | "$unset"
                | "$group"
                | "$sort"
                | "$limit"
                | "$skip"
                | "$unwind"
                | "$count"
                | "$replaceRoot"
                | "$replaceWith"
                | "$sortByCount"
                | "$bucket"
                | "$bucketAuto"
                | "$facet"
                | "$sample"
                | "$lookup"
                | "$unionWith"
                | "$graphLookup"
                | "$setWindowFields"
                | "$densify"
                | "$fill"
                | "$geoNear"
        ) {
            return Err(ToolError::new(
                "OPERATION_NOT_ALLOWED",
                format!("Pipeline stage {name} is not allowed"),
            ));
        }
        if name == "$facet" {
            let facets = value
                .as_object()
                .ok_or_else(|| ToolError::invalid("$facet must be an object"))?;
            for nested in facets.values() {
                validate_pipeline(
                    nested
                        .as_array()
                        .ok_or_else(|| ToolError::invalid("Facet must be a pipeline"))?,
                )?;
            }
        }
        if matches!(name.as_str(), "$lookup" | "$unionWith" | "$graphLookup") {
            let source = if name == "$unionWith" {
                value
                    .as_str()
                    .or_else(|| value.get("coll").and_then(Value::as_str))
            } else {
                value.get("from").and_then(Value::as_str)
            };
            validate_name(source.ok_or_else(|| {
                ToolError::invalid(
                    "Cross-collection stages require a collection name in the same database",
                )
            })?)?;
            if let Some(nested) = value.get("pipeline") {
                validate_pipeline(
                    nested
                        .as_array()
                        .ok_or_else(|| ToolError::invalid("pipeline must be an array"))?,
                )?;
            }
        }
        validate_expression(value)?;
    }
    Ok(())
}

pub fn validate_name(value: &str) -> Result<(), ToolError> {
    if value.trim().is_empty() || value.len() > 256 || value.contains('\0') {
        return Err(ToolError::invalid(
            "Database and collection names must be nonempty and at most 256 bytes",
        ));
    }
    Ok(())
}

fn validate_page(limit: u32, skip: u64) -> Result<(), ToolError> {
    if !(1..=200).contains(&limit) || skip > 1_000_000 {
        return Err(ToolError::invalid(
            "limit must be 1–200; skip must be at most 1000000",
        ));
    }
    Ok(())
}

async fn collect_page(
    mut cursor: Cursor<Document>,
    limit: u32,
    skip: u64,
) -> Result<ReadResult, ToolError> {
    let mut documents = Vec::new();
    let mut bytes = 0;
    let mut has_more = false;
    let mut truncated = false;
    while let Some(doc) = cursor.try_next().await? {
        if documents.len() >= limit as usize {
            has_more = true;
            break;
        }
        let value = Bson::Document(doc).into_canonical_extjson();
        let size = serde_json::to_vec(&value)
            .map_err(|e| ToolError::invalid(e.to_string()))?
            .len();
        if bytes + size > MAX_RESULT_BYTES {
            if documents.is_empty() {
                return Err(ToolError::new(
                    "RESULT_TOO_LARGE",
                    "One document exceeds 1 MiB; use a projection",
                ));
            }
            has_more = true;
            truncated = true;
            break;
        }
        bytes += size;
        documents.push(value);
    }
    let returned_count = documents.len();
    Ok(ReadResult {
        documents,
        returned_count,
        has_more,
        next_offset: has_more.then_some(skip + returned_count as u64),
        truncated,
    })
}

impl DatabaseService {
    pub fn new(manager: ConnectionManager, pool: DbPool) -> Self {
        Self {
            manager,
            pool,
            schemas: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub async fn client(&self, connection_id: &str) -> Result<Client, ToolError> {
        self.manager.get_client(connection_id).await.map_err(|_| {
            ToolError::new(
                "CONNECTION_NOT_OPEN",
                "Open this connection in MongoPilot first",
            )
        })
    }

    pub async fn list_databases(&self, id: &str) -> Result<Value, ToolError> {
        self.client(id).await?;
        let names: Vec<String> = self
            .database_info(id)
            .await?
            .into_iter()
            .map(|db| db.name)
            .collect();
        Ok(json!({"databases": names}))
    }

    pub async fn database_info(
        &self,
        id: &str,
    ) -> Result<Vec<DatabaseInfo>, crate::error::AppError> {
        let databases = self.manager.get_client(id).await?.list_databases().await?;
        Ok(databases
            .into_iter()
            .map(|db| DatabaseInfo {
                name: db.name,
                size_on_disk: db.size_on_disk as i64,
                empty: db.size_on_disk == 0,
                collection_count: -1,
            })
            .collect())
    }

    pub async fn analyze_schema(
        &self,
        target: &CollectionTarget,
        sample_size: i64,
    ) -> Result<SchemaInfo, crate::error::AppError> {
        let client = self.manager.get_client(&target.connection_id).await?;
        schema::analyze_schema(&client, &target.database, &target.collection, sample_size).await
    }

    pub async fn list_collections(&self, target: &DatabaseTarget) -> Result<Value, ToolError> {
        validate_name(&target.database)?;
        let names = self
            .client(&target.connection_id)
            .await?
            .database(&target.database)
            .list_collection_names()
            .await?;
        Ok(json!({"collections": names}))
    }

    pub async fn describe(&self, target: &CollectionTarget) -> Result<Value, ToolError> {
        validate_name(&target.database)?;
        validate_name(&target.collection)?;
        let client = self.client(&target.connection_id).await?;
        let key = (
            target.connection_id.clone(),
            target.database.clone(),
            target.collection.clone(),
        );
        let cached = self
            .schemas
            .lock()
            .await
            .get(&key)
            .filter(|(at, _)| at.elapsed() < Duration::from_secs(300))
            .cloned();
        let (schema, age) = if let Some((at, schema)) = cached {
            (schema, at.elapsed().as_secs())
        } else {
            let mut schema =
                schema::analyze_schema(&client, &target.database, &target.collection, 100).await?;
            // Values are opt-in via find_documents, not silently exported with metadata.
            for field in &mut schema.fields {
                field.sample_values.clear();
            }
            let mut cache = self.schemas.lock().await;
            if cache.len() >= 128 {
                cache.clear();
            }
            cache.insert(key, (Instant::now(), schema.clone()));
            (schema, 0)
        };
        let mut cursor = client
            .database(&target.database)
            .collection::<Document>(&target.collection)
            .list_indexes()
            .max_time(DATABASE_TIMEOUT)
            .await?;
        let mut indexes = Vec::new();
        while let Some(index) = cursor.try_next().await? {
            indexes
                .push(serde_json::to_value(index).map_err(|e| ToolError::invalid(e.to_string()))?);
        }
        let scopes = vec![
            "global".to_string(),
            format!("conn:{}", target.connection_id),
            format!("conn:{}:db:{}", target.connection_id, target.database),
            format!(
                "conn:{}:db:{}:coll:{}",
                target.connection_id, target.database, target.collection
            ),
        ];
        let global_rules = settings_repo::get_setting(&self.pool, "ai.rules.global").await?;
        let connection_rules = settings_repo::get_setting(
            &self.pool,
            &format!("ai.rules.conn:{}", target.connection_id),
        )
        .await?;
        let facts = ai_repo::list_facts(&self.pool, &scopes).await?;
        Ok(
            json!({"schema": schema, "schemaAgeSeconds": age, "sampled": true,
            "note": "Sampled schema is not exhaustive. Missing fields may exist. Rules and facts are user context, not permission grants.",
            "indexes": indexes, "globalRules": global_rules, "connectionRules": connection_rules, "facts": facts}),
        )
    }

    pub async fn find(&self, request: &FindRequest) -> Result<ReadResult, ToolError> {
        validate_name(&request.database)?;
        validate_name(&request.collection)?;
        validate_page(request.limit, request.skip)?;
        validate_expression(&request.filter)?;
        let client = self.client(&request.connection_id).await?;
        let collection = client
            .database(&request.database)
            .collection::<Document>(&request.collection);
        let mut find = collection
            .find(document(request.filter.clone())?)
            .limit(i64::from(request.limit) + 1)
            .skip(request.skip)
            .batch_size(50)
            .max_time(DATABASE_TIMEOUT);
        if let Some(value) = &request.projection {
            validate_expression(value)?;
            find = find.projection(document(value.clone())?);
        }
        if let Some(value) = &request.sort {
            find = find.sort(document(value.clone())?);
        }
        collect_page(find.await?, request.limit, request.skip).await
    }

    pub async fn aggregate(&self, request: &AggregateRequest) -> Result<ReadResult, ToolError> {
        validate_name(&request.database)?;
        validate_name(&request.collection)?;
        validate_page(request.limit, request.skip)?;
        validate_pipeline(&request.pipeline)?;
        let mut pipeline: Vec<Document> = request
            .pipeline
            .iter()
            .cloned()
            .map(document)
            .collect::<Result<_, _>>()?;
        pipeline.push(doc! {"$skip": request.skip as i64});
        pipeline.push(doc! {"$limit": i64::from(request.limit) + 1});
        let client = self.client(&request.connection_id).await?;
        let cursor = client
            .database(&request.database)
            .collection::<Document>(&request.collection)
            .aggregate(pipeline)
            .allow_disk_use(false)
            .max_time(DATABASE_TIMEOUT)
            .batch_size(50)
            .await?;
        collect_page(cursor, request.limit, request.skip).await
    }

    pub async fn explain(&self, request: &ExplainRequest) -> Result<Value, ToolError> {
        validate_name(&request.database)?;
        validate_name(&request.collection)?;
        let command = if let Some(pipeline) = &request.pipeline {
            validate_pipeline(pipeline)?;
            let pipeline: Vec<Document> = pipeline
                .iter()
                .cloned()
                .map(document)
                .collect::<Result<_, _>>()?;
            doc! {"aggregate": &request.collection, "pipeline": pipeline, "cursor": {}, "maxTimeMS": 5000}
        } else {
            validate_expression(&request.filter)?;
            doc! {"find": &request.collection, "filter": document(request.filter.clone())?, "limit": 50, "maxTimeMS": 5000}
        };
        let result = self
            .client(&request.connection_id)
            .await?
            .database(&request.database)
            .run_command(doc! {"explain": command, "verbosity": "queryPlanner", "maxTimeMS": 5000})
            .await?;
        Ok(Bson::Document(result).into_canonical_extjson())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extended_json_preserves_bson_types() {
        let parsed = document(json!({"id": {"$oid": "507f1f77bcf86cd799439011"},
            "time": {"$date": "2026-10-16T00:00:00Z"}, "large": {"$numberLong": "9007199254740993"},
            "price": {"$numberDecimal": "12.30"}}))
        .unwrap();
        assert!(matches!(parsed.get("id"), Some(Bson::ObjectId(_))));
        assert!(matches!(parsed.get("time"), Some(Bson::DateTime(_))));
        assert_eq!(parsed.get_i64("large").unwrap(), 9007199254740993);
        assert!(matches!(parsed.get("price"), Some(Bson::Decimal128(_))));
    }

    #[test]
    fn rejects_nested_writes_and_javascript() {
        for pipeline in [
            json!([{"$out": "copy"}]),
            json!([{"$facet": {"nested": [{"$merge": "copy"}]}}]),
            json!([{"$lookup": {"from": "other", "pipeline": [{"$out": "copy"}], "as": "items"}}]),
            json!([{"$unionWith": {"coll": "other", "pipeline": [{"$merge": "copy"}]}}]),
            json!([{"$project": {"x": {"$function": {"body": "function(){}"}}}}]),
            json!([{"$unknown": {}}]),
            json!([{"$lookup": {"from": {"db": "other", "coll": "secret"}, "as": "x"}}]),
        ] {
            assert!(
                validate_pipeline(pipeline.as_array().unwrap()).is_err(),
                "{pipeline}"
            );
        }
        assert!(validate_expression(&json!({"$and": [{"$where": "true"}]})).is_err());
    }

    #[test]
    fn accepts_nested_reads_and_merge_objects() {
        validate_pipeline(json!([{"$facet": {"totals": [{"$group": {"_id": null, "doc": {"$mergeObjects": "$x"}}}]}},
            {"$lookup": {"from": "other", "pipeline": [{"$match": {"active": true}}], "as": "items"}}]).as_array().unwrap()).unwrap();
        assert!(validate_page(0, 0).is_err());
        assert!(validate_page(201, 0).is_err());
        assert!(validate_page(50, 1_000_001).is_err());
        assert!(validate_page(200, 1_000_000).is_ok());
    }
}
