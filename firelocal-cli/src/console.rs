//! `firelocal console` — a local web UI for browsing and administering a
//! database, in the spirit of the Firebase console.
//!
//! Hybrid attach model: browsing always goes through the read-only
//! [`DbReader`] (which tails the WAL, so it stays live even when another
//! process owns the database). If the exclusive process lock is free the
//! console additionally opens the database read-write, enabling document
//! edits, deletes, flush, and compaction. If an app holds the lock the
//! console runs as a live read-only viewer.
//!
//! The server binds to 127.0.0.1 only and has no authentication — it is a
//! development tool, like the Firebase emulator UI.

use anyhow::{Context, Result};
use firelocal_core::reader::DbReader;
use firelocal_core::FireLocal;
use owo_colors::OwoColorize;
use serde_json::{json, Value};
use std::io::Read;

const ALLOW_ALL_RULES: &str = "service cloud.firestore { match /databases/{database}/documents { match /{document=**} { allow read, write: if true; } } }";
const CONSOLE_HTML: &str = include_str!("console.html");
const MAX_BODY_BYTES: u64 = 110 * 1024 * 1024; // above the engine's max value size

struct ConsoleState {
    path: String,
    reader: DbReader,
    /// Present when this process holds the exclusive lock.
    writer: Option<FireLocal>,
}

pub fn run(db_path: &str, port: u16) -> Result<()> {
    let writer = match FireLocal::new(db_path) {
        Ok(mut db) => {
            db.load_rules(ALLOW_ALL_RULES)
                .context("failed to load console rules")?;
            Some(db)
        }
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => None,
        Err(e) => return Err(e).context("failed to open database"),
    };

    let reader = DbReader::open(db_path).context("failed to attach to database")?;
    let mut state = ConsoleState {
        path: db_path.to_string(),
        reader,
        writer,
    };

    let addr = format!("127.0.0.1:{port}");
    let server = tiny_http::Server::http(&addr)
        .map_err(|e| anyhow::anyhow!("failed to bind {addr}: {e}"))?;

    println!(
        "FireLocal console for {} on {}",
        state.path.green(),
        format!("http://{addr}").cyan()
    );
    if state.writer.is_some() {
        println!(
            "mode: {} (this console holds the database lock)",
            "read-write".green()
        );
    } else {
        println!(
            "mode: {} (another process holds the lock; following its WAL live)",
            "read-only".yellow()
        );
    }

    for request in server.incoming_requests() {
        let response = handle(&mut state, request);
        if let Err(e) = response {
            eprintln!("{}: {e}", "request error".red());
        }
    }
    Ok(())
}

fn handle(state: &mut ConsoleState, mut request: tiny_http::Request) -> Result<()> {
    let url = request.url().to_string();
    let (path, query) = match url.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (url, String::new()),
    };
    let method = request.method().to_string();

    let outcome = match (method.as_str(), path.as_str()) {
        ("GET", "/") => {
            let response = tiny_http::Response::from_string(CONSOLE_HTML).with_header(
                tiny_http::Header::from_bytes("Content-Type", "text/html; charset=utf-8")
                    .expect("static header"),
            );
            return Ok(request.respond(response)?);
        }
        ("GET", "/api/info") => api_info(state),
        ("GET", "/api/docs") => api_docs(state, &query),
        ("POST", "/api/doc") => {
            let body = read_body(&mut request)?;
            api_put_doc(state, &body)
        }
        ("DELETE", "/api/doc") => api_delete_doc(state, &query),
        ("POST", "/api/flush") => api_flush(state),
        ("POST", "/api/compact") => api_compact(state),
        _ => Err((404, "not found".to_string())),
    };

    let (status, body) = match outcome {
        Ok(value) => (200, value),
        Err((status, message)) => (status, json!({ "error": message })),
    };
    let response = tiny_http::Response::from_string(body.to_string())
        .with_status_code(status)
        .with_header(
            tiny_http::Header::from_bytes("Content-Type", "application/json").expect("static"),
        );
    Ok(request.respond(response)?)
}

type ApiResult = std::result::Result<Value, (u16, String)>;

fn internal(e: impl std::fmt::Display) -> (u16, String) {
    (500, e.to_string())
}

fn read_only() -> (u16, String) {
    (
        409,
        "database is locked by another process; console is read-only".to_string(),
    )
}

fn api_info(state: &mut ConsoleState) -> ApiResult {
    let _ = state.reader.refresh().map_err(internal)?;
    let stats = state.reader.stats();
    Ok(json!({
        "path": state.path,
        "mode": if state.writer.is_some() { "read-write" } else { "read-only" },
        "documents": stats.documents,
        "sst_files": stats.sst_files,
        "wal_bytes": stats.wal_bytes,
    }))
}

fn api_docs(state: &mut ConsoleState, query: &str) -> ApiResult {
    let prefix = query_param(query, "prefix").unwrap_or_default();
    let limit = query_param(query, "limit")
        .and_then(|l| l.parse::<usize>().ok())
        .unwrap_or(500);
    let _ = state.reader.refresh().map_err(internal)?;
    let docs: Vec<Value> = state
        .reader
        .scan_prefix(&prefix, limit)
        .into_iter()
        .map(|(key, value)| json!({ "key": key, "value": parse_value(value) }))
        .collect();
    Ok(json!({ "docs": docs }))
}

fn api_put_doc(state: &mut ConsoleState, body: &[u8]) -> ApiResult {
    let writer = state.writer.as_mut().ok_or_else(read_only)?;
    let payload: Value =
        serde_json::from_slice(body).map_err(|e| (400, format!("invalid JSON body: {e}")))?;
    let key = payload["key"]
        .as_str()
        .ok_or((400, "missing 'key'".to_string()))?
        .to_string();
    let value = payload
        .get("value")
        .ok_or((400, "missing 'value'".to_string()))?;
    let bytes = serde_json::to_vec(value).map_err(internal)?;
    writer
        .put(key.clone(), bytes)
        .map_err(|e| (400, e.to_string()))?;
    Ok(json!({ "ok": true, "key": key }))
}

fn api_delete_doc(state: &mut ConsoleState, query: &str) -> ApiResult {
    let writer = state.writer.as_mut().ok_or_else(read_only)?;
    let key = query_param(query, "key").ok_or((400, "missing 'key'".to_string()))?;
    writer
        .delete(key.clone())
        .map_err(|e| (400, e.to_string()))?;
    Ok(json!({ "ok": true, "key": key }))
}

fn api_flush(state: &mut ConsoleState) -> ApiResult {
    let writer = state.writer.as_mut().ok_or_else(read_only)?;
    writer.flush().map_err(internal)?;
    Ok(json!({ "ok": true }))
}

fn api_compact(state: &mut ConsoleState) -> ApiResult {
    let writer = state.writer.as_mut().ok_or_else(read_only)?;
    let stats = writer.compact().map_err(internal)?;
    Ok(json!({
        "ok": true,
        "files_before": stats.files_before,
        "files_after": stats.files_after,
        "tombstones_removed": stats.tombstones_removed,
        "size_before": stats.size_before,
        "size_after": stats.size_after,
    }))
}

fn read_body(request: &mut tiny_http::Request) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    request
        .as_reader()
        .take(MAX_BODY_BYTES)
        .read_to_end(&mut body)?;
    Ok(body)
}

fn parse_value(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(bytes).into_owned()))
}

fn query_param(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == name).then(|| percent_decode(v))
    })
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                if let (Some(h), Some(l)) = (
                    bytes.get(i + 1).and_then(|b| (*b as char).to_digit(16)),
                    bytes.get(i + 2).and_then(|b| (*b as char).to_digit(16)),
                ) {
                    out.push((h * 16 + l) as u8);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_percent_sequences() {
        assert_eq!(percent_decode("users%2Falice"), "users/alice");
        assert_eq!(percent_decode("a+b%20c"), "a b c");
        assert_eq!(percent_decode("plain"), "plain");
        assert_eq!(percent_decode("bad%2"), "bad%2");
    }

    #[test]
    fn extracts_query_params() {
        assert_eq!(
            query_param("prefix=users%2F&limit=10", "prefix").as_deref(),
            Some("users/")
        );
        assert_eq!(
            query_param("prefix=users%2F&limit=10", "limit").as_deref(),
            Some("10")
        );
        assert_eq!(query_param("a=1", "missing"), None);
    }
}
