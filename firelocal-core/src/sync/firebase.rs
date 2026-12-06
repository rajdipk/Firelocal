//! [`RemoteStore`] backed by the Cloud Firestore REST API (v1).
//!
//! Works against production Firestore (with an OAuth2 / Firebase ID token)
//! and against the Firestore emulator (set `FIRESTORE_EMULATOR_HOST`).

use crate::model::Document;
use crate::sync::time::parse_rfc3339_ms;
use crate::sync::{RemoteDocument, RemoteStore};
use reqwest::blocking::{Client, RequestBuilder, Response};
use serde_json::Value;
use std::env;

/// Page size used when listing a collection.
const LIST_PAGE_SIZE: usize = 300;

pub struct FirebaseClient {
    client: Client,
    base_url: String,
    /// `projects/{p}/databases/{d}/documents`: prefix of every document name.
    name_prefix: String,
    auth_token: Option<String>,
}

impl FirebaseClient {
    /// Configure from the environment (a `.env` file is honoured):
    ///
    /// - `FIREBASE_PROJECT_ID` (required for real use; defaults to
    ///   `demo-project`, which the emulator accepts)
    /// - `FIREBASE_DATABASE_ID` (default `(default)`)
    /// - `FIREBASE_AUTH_TOKEN`: bearer token sent with every request
    /// - `FIRESTORE_EMULATOR_HOST`: e.g. `127.0.0.1:8080`; when set, requests
    ///   go to the emulator over plain HTTP.
    pub fn new() -> Self {
        dotenvy::dotenv().ok();
        let project_id =
            env::var("FIREBASE_PROJECT_ID").unwrap_or_else(|_| "demo-project".to_string());
        let database_id =
            env::var("FIREBASE_DATABASE_ID").unwrap_or_else(|_| "(default)".to_string());
        let mut client = Self::with_project(&project_id, &database_id);
        client.auth_token = env::var("FIREBASE_AUTH_TOKEN").ok();
        if let Ok(host) = env::var("FIRESTORE_EMULATOR_HOST") {
            client = client.with_emulator(&host);
        }
        client
    }

    /// Configure explicitly for a project and database
    /// (`"(default)"` for the default database).
    pub fn with_project(project_id: &str, database_id: &str) -> Self {
        let name_prefix = format!("projects/{project_id}/databases/{database_id}/documents");
        Self {
            client: Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .unwrap_or_default(),
            base_url: format!("https://firestore.googleapis.com/v1/{name_prefix}"),
            name_prefix,
            auth_token: None,
        }
    }

    /// Send requests to a Firestore emulator at `host` (`"127.0.0.1:8080"`).
    pub fn with_emulator(mut self, host: &str) -> Self {
        self.base_url = format!("http://{host}/v1/{}", self.name_prefix);
        if self.auth_token.is_none() {
            // The emulator treats the `owner` token as an admin, bypassing
            // security rules — the right default for a sync backend.
            self.auth_token = Some("owner".to_string());
        }
        self
    }

    /// Set the bearer token (an OAuth2 access token, or a Firebase ID token
    /// for rules-checked user access). Tokens expire; refresh by calling
    /// this again.
    pub fn with_auth_token(mut self, token: impl Into<String>) -> Self {
        self.auth_token = Some(token.into());
        self
    }

    pub fn set_auth_token(&mut self, token: Option<String>) {
        self.auth_token = token;
    }

    fn authed(&self, req: RequestBuilder) -> RequestBuilder {
        match &self.auth_token {
            Some(token) => req.header("Authorization", format!("Bearer {token}")),
            None => req,
        }
    }

    fn check(resp: Response) -> Result<Response, String> {
        if resp.status().is_success() {
            return Ok(resp);
        }
        let status = resp.status();
        let body = resp.text().unwrap_or_default();
        let snippet: String = body.chars().take(300).collect();
        Err(format!("Firestore error {status}: {snippet}"))
    }

    /// Turn a REST `Document` resource into a [`RemoteDocument`].
    fn parse_document(&self, json: &Value) -> Option<RemoteDocument> {
        let name = json.get("name")?.as_str()?;
        let path = name
            .strip_prefix(&self.name_prefix)?
            .trim_start_matches('/')
            .to_string();
        let fields = json
            .get("fields")
            .and_then(|f| f.as_object())
            .map(map_from_firestore_json)
            .unwrap_or_default();
        let update_time_ms = json
            .get("updateTime")
            .and_then(|t| t.as_str())
            .and_then(parse_rfc3339_ms);
        Some(RemoteDocument {
            doc: Document {
                path,
                fields,
                version: 0,
            },
            update_time_ms,
        })
    }
}

impl Default for FirebaseClient {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoteStore for FirebaseClient {
    fn push(&self, doc: &Document) -> Result<(), String> {
        // PATCH without an update mask replaces the whole document
        // (creating it if needed) — i.e. `set()` semantics.
        let url = format!("{}/{}", self.base_url, doc.path);
        let body = serde_json::json!({ "fields": map_to_firestore_json(&doc.fields) });
        let resp = self
            .authed(self.client.patch(&url).json(&body))
            .send()
            .map_err(|e| e.to_string())?;
        Self::check(resp).map(|_| ())
    }

    fn delete(&self, path: &str) -> Result<(), String> {
        let url = format!("{}/{}", self.base_url, path);
        let resp = self
            .authed(self.client.delete(&url))
            .send()
            .map_err(|e| e.to_string())?;
        // Firestore returns 200 for deleting a missing document; tolerate a
        // 404 from proxies/emulators too.
        if resp.status() == 404 {
            return Ok(());
        }
        Self::check(resp).map(|_| ())
    }

    fn pull(&self, path: &str) -> Result<Option<RemoteDocument>, String> {
        let url = format!("{}/{}", self.base_url, path);
        let resp = self
            .authed(self.client.get(&url))
            .send()
            .map_err(|e| e.to_string())?;
        if resp.status() == 404 {
            return Ok(None);
        }
        let json: Value = Self::check(resp)?.json().map_err(|e| e.to_string())?;
        self.parse_document(&json)
            .map(Some)
            .ok_or_else(|| format!("unexpected Firestore response for '{path}'"))
    }

    fn list(&self, collection: &str) -> Result<Vec<RemoteDocument>, String> {
        let url = format!("{}/{}", self.base_url, collection);
        let mut out = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let mut query = vec![("pageSize", LIST_PAGE_SIZE.to_string())];
            if let Some(token) = &page_token {
                query.push(("pageToken", token.clone()));
            }
            let resp = self
                .authed(self.client.get(&url).query(&query))
                .send()
                .map_err(|e| e.to_string())?;
            let json: Value = Self::check(resp)?.json().map_err(|e| e.to_string())?;
            if let Some(docs) = json.get("documents").and_then(|d| d.as_array()) {
                out.extend(docs.iter().filter_map(|d| self.parse_document(d)));
            }
            match json.get("nextPageToken").and_then(|t| t.as_str()) {
                Some(token) if !token.is_empty() => page_token = Some(token.to_string()),
                _ => break,
            }
        }
        Ok(out)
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
    if let Some(g) = obj.get("geoPointValue") {
        // {"latitude": .., "longitude": ..} (Firestore omits zero values).
        let lat = g.get("latitude").cloned().unwrap_or(serde_json::json!(0.0));
        let lng = g
            .get("longitude")
            .cloned()
            .unwrap_or(serde_json::json!(0.0));
        return Some(serde_json::json!({ "latitude": lat, "longitude": lng }));
    }
    if let Some(b) = obj.get("bytesValue") {
        // Base64 string, as the REST API transmits it.
        return Some(b.clone());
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
    fn firestore_specific_types_are_kept_as_json() {
        let fields = json!({
            "when": {"timestampValue": "2024-01-15T10:30:00Z"},
            "where": {"geoPointValue": {"latitude": 22.5, "longitude": 88.3}},
            "blob": {"bytesValue": "aGk="},
            "ref": {"referenceValue": "projects/p/databases/(default)/documents/a/b"}
        });
        let back = map_from_firestore_json(fields.as_object().unwrap());
        assert_eq!(back.len(), 4, "no field may be silently dropped");
        assert_eq!(back["where"], json!({"latitude": 22.5, "longitude": 88.3}));
    }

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
