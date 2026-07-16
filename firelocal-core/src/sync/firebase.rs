use crate::model::Document;
use crate::sync::RemoteStore;
use reqwest::blocking::Client;
use serde_json::Value;
use std::env;

pub struct FirebaseClient {
    client: Client,
    project_id: String,
    auth_token: Option<String>,
}

impl FirebaseClient {
    pub fn new() -> Self {
        dotenv::dotenv().ok();

        let project_id =
            env::var("FIREBASE_PROJECT_ID").unwrap_or_else(|_| "test-project".to_string());

        Self {
            client: Client::new(),
            project_id,
            auth_token: env::var("FIREBASE_AUTH_TOKEN").ok(),
        }
    }

    fn base_url(&self) -> String {
        format!(
            "https://firestore.googleapis.com/v1/projects/{}/databases/(default)/documents",
            self.project_id
        )
    }
}

impl Default for FirebaseClient {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoteStore for FirebaseClient {
    fn push(&self, doc: &Document) -> Result<(), String> {
        let url = format!("{}/{}", self.base_url(), doc.path);

        let firestore_fields = map_to_firestore_json(&doc.fields);
        let body = serde_json::json!({
            "fields": firestore_fields
        });

        let mut req = self.client.patch(&url).json(&body);
        if let Some(token) = &self.auth_token {
            req = req.header("Authorization", format!("Bearer {}", token));
        }

        let resp = req.send().map_err(|e| e.to_string())?;

        if resp.status().is_success() {
            Ok(())
        } else {
            Err(format!("Remote error: {}", resp.status()))
        }
    }

    fn pull(&self, path: &str) -> Result<Option<Document>, String> {
        let url = format!("{}/{}", self.base_url(), path);
        let mut req = self.client.get(&url);
        if let Some(token) = &self.auth_token {
            req = req.header("Authorization", format!("Bearer {}", token));
        }

        let resp = req.send().map_err(|e| e.to_string())?;
        if resp.status() == 404 {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(format!("Remote error: {}", resp.status()));
        }

        let json: Value = resp.json().map_err(|e| e.to_string())?;

        if let Some(fields_map) = json.get("fields").and_then(|f| f.as_object()) {
            let simple_fields = map_from_firestore_json(fields_map);
            return Ok(Some(Document {
                path: path.to_string(),
                fields: simple_fields,
                version: 0,
            }));
        }

        Ok(None)
    }
}

/// Convert a plain JSON value to Firestore's typed value representation.
/// All JSON types round-trip: null, bool, integer, double, string, array,
/// and nested objects (maps).
fn to_firestore_value(v: &Value) -> Value {
    match v {
        Value::Null => serde_json::json!({ "nullValue": null }),
        Value::Bool(b) => serde_json::json!({ "booleanValue": b }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                serde_json::json!({ "integerValue": i.to_string() })
            } else {
                serde_json::json!({ "doubleValue": n.as_f64() })
            }
        }
        Value::String(s) => serde_json::json!({ "stringValue": s }),
        Value::Array(items) => {
            let values: Vec<Value> = items.iter().map(to_firestore_value).collect();
            serde_json::json!({ "arrayValue": { "values": values } })
        }
        Value::Object(map) => {
            let mut fields = serde_json::Map::new();
            for (k, val) in map {
                fields.insert(k.clone(), to_firestore_value(val));
            }
            serde_json::json!({ "mapValue": { "fields": fields } })
        }
    }
}

/// Convert a Firestore typed value back to plain JSON.
fn from_firestore_value(v: &Value) -> Option<Value> {
    let obj = v.as_object()?;

    if obj.contains_key("nullValue") {
        return Some(Value::Null);
    }
    if let Some(b) = obj.get("booleanValue") {
        return Some(b.clone());
    }
    if let Some(n) = obj.get("integerValue") {
        // Firestore encodes integers as strings.
        let parsed = match n {
            Value::String(s) => s.parse::<i64>().ok()?,
            Value::Number(num) => num.as_i64()?,
            _ => return None,
        };
        return Some(serde_json::json!(parsed));
    }
    if let Some(d) = obj.get("doubleValue") {
        return Some(d.clone());
    }
    if let Some(s) = obj.get("stringValue") {
        return Some(s.clone());
    }
    if let Some(ts) = obj.get("timestampValue") {
        // Preserved as its RFC3339 string form.
        return Some(ts.clone());
    }
    if let Some(r) = obj.get("referenceValue") {
        return Some(r.clone());
    }
    if let Some(arr) = obj.get("arrayValue") {
        let values = arr
            .get("values")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let items: Vec<Value> = values.iter().filter_map(from_firestore_value).collect();
        return Some(Value::Array(items));
    }
    if let Some(map) = obj.get("mapValue") {
        let fields = map
            .get("fields")
            .and_then(|f| f.as_object())
            .cloned()
            .unwrap_or_default();
        return Some(Value::Object(map_from_firestore_json(&fields)));
    }

    None
}

fn map_to_firestore_json(
    fields: &serde_json::Map<String, Value>,
) -> serde_json::Map<String, Value> {
    let mut out = serde_json::Map::new();
    for (k, v) in fields {
        out.insert(k.clone(), to_firestore_value(v));
    }
    out
}

fn map_from_firestore_json(
    fields: &serde_json::Map<String, Value>,
) -> serde_json::Map<String, Value> {
    let mut out = serde_json::Map::new();
    for (k, v) in fields {
        if let Some(plain) = from_firestore_value(v) {
            out.insert(k.clone(), plain);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn all_json_types_roundtrip() {
        let original = json!({
            "name": "Alice",
            "age": 30,
            "score": 1.5,
            "active": true,
            "nothing": null,
            "tags": ["a", "b", 1, {"nested": true}],
            "address": {"city": "Springfield", "zip": "12345"}
        });

        let fields = original.as_object().unwrap();
        let firestore = map_to_firestore_json(fields);
        let back = map_from_firestore_json(&firestore);

        assert_eq!(Value::Object(back), original);
    }
}
