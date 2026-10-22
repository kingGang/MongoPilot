//! Read-only probes for statically resolved filters. Never accepts shell text,
//! updates, pipelines, arbitrary commands, or an authorization token.
use crate::{
    connection::manager::ConnectionManager,
    error::AppError,
    services::database::{document, validate_expression, validate_name},
};
use futures::{stream, StreamExt};
use mongodb::bson::{doc, Document};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeSet, time::Duration};
use tauri::State;

const CAP: u64 = 10001;
static ACTIVE_BATCH: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FilterProbe {
    id: String,
    database: String,
    collection: String,
    filter: Value,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeResult {
    id: String,
    matched: Option<u64>,
    at_least: bool,
    stages: Vec<String>,
    indexes: Vec<String>,
    notes: Vec<String>,
    checked_at: i64,
}
fn validated(probe: &FilterProbe) -> Result<Document, AppError> {
    let invalid = |message| AppError::InvalidInput(message);
    validate_name(&probe.database).map_err(|e| invalid(e.message))?;
    validate_name(&probe.collection).map_err(|e| invalid(e.message))?;
    if probe.id.len() > 100 || probe.filter.to_string().len() > 32000 {
        return Err(invalid("预估筛选条件过大".into()));
    }
    validate_expression(&probe.filter).map_err(|e| invalid(e.message))?;
    document(probe.filter.clone()).map_err(|e| invalid(e.message))
}

fn plan_labels(value: &Value, stages: &mut BTreeSet<String>, indexes: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            if let Some(stage) = map.get("stage").and_then(Value::as_str) {
                stages.insert(stage.into());
            }
            if let Some(name) = map.get("indexName").and_then(Value::as_str) {
                indexes.insert(name.into());
            }
            for (key, child) in map {
                if key != "rejectedPlans" {
                    plan_labels(child, stages, indexes);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                plan_labels(item, stages, indexes);
            }
        }
        _ => {}
    }
}

#[tauri::command]
pub async fn probe_shell_filters(
    manager: State<'_, ConnectionManager>,
    connection_id: String,
    probes: Vec<FilterProbe>,
) -> Result<Vec<ProbeResult>, AppError> {
    if probes.len() > 20 {
        return Err(AppError::InvalidInput("一次最多检查 20 个筛选条件".into()));
    }
    // Validate the entire batch before any network access. Read-only connections
    // are intentionally allowed: these are bounded count/find-plan operations.
    let parsed: Vec<_> = probes.iter().map(validated).collect::<Result<_, _>>()?;
    let _batch = ACTIVE_BATCH
        .try_acquire()
        .map_err(|_| AppError::InvalidInput("已有预估检查正在运行，请稍后重试".into()))?;
    let client = manager.get_client(&connection_id).await?;
    Ok(stream::iter(probes.into_iter().zip(parsed)).map(|(probe, filter)| {
        let client = client.clone();
        async move {
            let mut result = ProbeResult { id: probe.id, matched: None, at_least: false,
                stages: vec![], indexes: vec![], notes: vec![], checked_at: chrono::Utc::now().timestamp_millis() };
            let db = client.database(&probe.database);
            let coll = db.collection::<Document>(&probe.collection);
            let count = async {
                tokio::time::timeout(Duration::from_secs(3), coll.count_documents(filter.clone()).limit(CAP)
                    .max_time(Duration::from_millis(1500)).into_future()).await
            };
            let plan = async {
                tokio::time::timeout(Duration::from_secs(3), db.run_command(doc! {
                    "explain": {"find": &probe.collection, "filter": filter.clone(), "maxTimeMS": 1000},
                    "verbosity": "queryPlanner", "maxTimeMS": 1000
                }).into_future()).await
            };
            let (count, plan) = tokio::join!(count, plan);
            match count {
                Ok(Ok(n)) => { result.matched = Some(n); result.at_least = n >= CAP; }
                Ok(Err(e)) => result.notes.push(format!("匹配计数未完成，数量未知：{e}")),
                Err(_) => result.notes.push("匹配计数超时，数量未知".into()),
            }
            match plan {
                Ok(Ok(doc)) => {
                    let mut stages = BTreeSet::new(); let mut indexes = BTreeSet::new();
                    if let Ok(value) = serde_json::to_value(doc) { plan_labels(&value, &mut stages, &mut indexes); }
                    result.stages = stages.into_iter().collect(); result.indexes = indexes.into_iter().collect();
                }
                Ok(Err(e)) => result.notes.push(format!("等价筛选计划不可用：{e}")),
                Err(_) => result.notes.push("等价筛选计划超时，扫描方式未知".into()),
            }
            result
        }
    }).buffer_unordered(4).collect().await)
}

use std::future::IntoFuture;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn probes_reject_javascript_arbitrary_commands_and_non_document_filters() {
        for filter in [
            json!({"$where":"return true"}),
            json!({"x":{"$function":{}}}),
            json!([]),
        ] {
            assert!(validated(&FilterProbe {
                id: "1".into(),
                database: "shop".into(),
                collection: "orders".into(),
                filter
            })
            .is_err());
        }
        assert!(serde_json::from_value::<FilterProbe>(json!({"id":"1","database":"shop","collection":"orders","filter":{},"update":{"$set":{"x":1}}})).is_err());
        assert!(validated(&FilterProbe {
            id: "1".into(),
            database: "shop".into(),
            collection: "orders".into(),
            filter: json!({"_id":{"$oid":"507f1f77bcf86cd799439011"}})
        })
        .is_ok());
    }
    #[test]
    fn plan_labels_cover_shards_but_ignore_rejected_plans() {
        let mut stages = BTreeSet::new();
        let mut indexes = BTreeSet::new();
        plan_labels(
            &json!({"queryPlanner":{"winningPlan":{"shards":[{"winningPlan":{"stage":"IXSCAN","indexName":"tenant_1"}}]},"rejectedPlans":[{"stage":"COLLSCAN"}]}}),
            &mut stages,
            &mut indexes,
        );
        assert!(stages.contains("IXSCAN"));
        assert!(!stages.contains("COLLSCAN"));
        assert!(indexes.contains("tenant_1"));
    }
}
