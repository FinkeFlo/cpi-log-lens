//! The description of the query API for LLM tool use. The text is what external tools read, so it only changes on
//! purpose: the contract test compares it with `contract/golden/query_schema.json`.

use serde_json::{Value, json};

/// The schema with the tenants that can be asked for.
pub fn query_schema(available_tenants: Vec<Value>) -> Value {
    let mut schema = json!({
        "description": "CPI Log Lens query API. Use POST /api/query to search SAP CPI log entries. Use GET /api/stats to get aggregated statistics.",
        "endpoints": {
            "POST /api/query": {
                "description": "Search log entries with optional filters.",
                "body": {
                    "tenant": "string | null — tenant id to filter; null means all tenants",
                    "level": "string | null — log level: ERROR, WARN, INFO, DEBUG",
                    "iflow": "string | null — partial IFlow name (case-insensitive substring match; % and _ are ordinary characters)",
                    "grep": "string | null — case-insensitive substring search in message and logger; when no range is supplied, searches the last 24 hours",
                    "date_from": "string | null — inclusive ISO date/datetime lower bound; timezone-less values are interpreted as UTC and offset-aware values are normalized to UTC",
                    "date_to": "string | null — inclusive ISO date/datetime upper bound; a bare date includes the full day",
                    "limit": "integer 1–200 — max entries to return (default 50)"
                },
                "response": {
                    "total_matching": "total rows matching the filter (may exceed limit)",
                    "returned": "number of rows returned",
                    "summary": "short natural-language summary of the result",
                    "items": "array of log entries",
                    "item_fields": "id, tenant, log_type, filename, timestamp, level, logger, iflow, message, ip, node"
                }
            },
            "GET /api/stats": {
                "description": "Aggregated statistics (level distribution, top error iflows, timeline).",
                "params": {
                    "tenant": "optional tenant id"
                }
            },
            "GET /api/tenants": {
                "description": "List configured tenants."
            }
        },
        "available_tenants": [],
        "tip": "Start with GET /api/query/schema to understand the data, then POST /api/query with filters."
    });
    schema["available_tenants"] = Value::Array(available_tenants);
    schema
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_schema_is_the_one_of_the_python_backend_with_the_tenants_filled_in() {
        let golden: Value =
            serde_json::from_str(include_str!("../../../../contract/golden/query_schema.json")).unwrap();
        assert_eq!(query_schema(Vec::new()), golden);
        let tenants = vec![json!({"id": "a", "name": "Ay"})];
        assert_eq!(query_schema(tenants.clone())["available_tenants"], Value::Array(tenants));
    }
}
