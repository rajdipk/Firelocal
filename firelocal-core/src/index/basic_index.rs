use crate::index::{IndexProvider, QueryAst, QueryOperator};
use crate::model::Document;
use anyhow::Result;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::RwLock;

// Map: Collection -> FieldName -> ValueKey -> Set<DocPath>
type InvertedIndex = HashMap<String, HashMap<String, HashMap<String, HashSet<String>>>>;

/// The collection of a document is its full parent path
/// (e.g. `users/alice/posts/p1` belongs to collection `users/alice/posts`).
pub fn parent_collection(doc_path: &str) -> &str {
    match doc_path.rfind('/') {
        Some(idx) => &doc_path[..idx],
        None => doc_path,
    }
}

#[derive(Default)]
struct IndexState {
    inverted: InvertedIndex,
    // Reverse map used to remove stale postings when a document changes:
    // doc_path -> (collection, [(field, value_key)])
    postings_by_doc: HashMap<String, (String, Vec<(String, String)>)>,
    // collection -> all doc paths (fallback scan for non-Equal operators)
    collections: HashMap<String, HashSet<String>>,
}

pub struct BasicIndexProvider {
    state: RwLock<IndexState>,
}

impl BasicIndexProvider {
    pub fn new() -> Self {
        Self {
            state: RwLock::new(IndexState::default()),
        }
    }

    fn value_to_key(v: &Value) -> String {
        match v {
            Value::String(s) => format!("s:{s}"),
            Value::Number(n) => format!("n:{n}"),
            Value::Bool(b) => format!("b:{b}"),
            Value::Null => "null".to_string(),
            // Arrays/objects: serialized form as an opaque equality key
            _ => format!("j:{v}"),
        }
    }

    fn remove_doc_locked(state: &mut IndexState, doc_path: &str) {
        if let Some((collection, postings)) = state.postings_by_doc.remove(doc_path) {
            if let Some(col_index) = state.inverted.get_mut(&collection) {
                for (field, val_key) in postings {
                    if let Some(field_index) = col_index.get_mut(&field) {
                        if let Some(docs) = field_index.get_mut(&val_key) {
                            docs.remove(doc_path);
                            if docs.is_empty() {
                                field_index.remove(&val_key);
                            }
                        }
                        if field_index.is_empty() {
                            col_index.remove(&field);
                        }
                    }
                }
            }
            if let Some(docs) = state.collections.get_mut(&collection) {
                docs.remove(doc_path);
                if docs.is_empty() {
                    state.collections.remove(&collection);
                }
            }
        }
    }
}

impl IndexProvider for BasicIndexProvider {
    fn on_put(&self, doc_path: &str, doc: &Document) -> Result<()> {
        let mut state = self.state.write().unwrap();

        // Remove any postings from a previous version of this document so
        // queries never return documents by stale field values.
        Self::remove_doc_locked(&mut state, doc_path);

        let collection = parent_collection(doc_path).to_string();
        let mut postings = Vec::with_capacity(doc.fields.len());

        for (field, value) in &doc.fields {
            let val_key = Self::value_to_key(value);
            state
                .inverted
                .entry(collection.clone())
                .or_default()
                .entry(field.clone())
                .or_default()
                .entry(val_key.clone())
                .or_default()
                .insert(doc_path.to_string());
            postings.push((field.clone(), val_key));
        }

        state
            .collections
            .entry(collection.clone())
            .or_default()
            .insert(doc_path.to_string());
        state
            .postings_by_doc
            .insert(doc_path.to_string(), (collection, postings));
        Ok(())
    }

    fn on_delete(&self, doc_path: &str) -> Result<()> {
        let mut state = self.state.write().unwrap();
        Self::remove_doc_locked(&mut state, doc_path);
        Ok(())
    }

    fn query(&self, query_ast: &QueryAst) -> Result<Vec<String>> {
        let state = self.state.read().unwrap();
        let collection = query_ast.collection.as_deref().unwrap_or("default");

        match &query_ast.operator {
            QueryOperator::Equal(value) => {
                let val_key = Self::value_to_key(value);
                let docs = state
                    .inverted
                    .get(collection)
                    .and_then(|c| c.get(&query_ast.field))
                    .and_then(|f| f.get(&val_key));
                Ok(docs
                    .map(|d| d.iter().cloned().collect())
                    .unwrap_or_default())
            }
            // All other operators: return every candidate in the collection;
            // FireLocal::query post-filters with the actual predicate.
            _ => Ok(Self::list_locked(&state, collection)),
        }
    }

    fn list(&self, collection: &str) -> Result<Vec<String>> {
        let state = self.state.read().unwrap();
        Ok(Self::list_locked(&state, collection))
    }
}

impl BasicIndexProvider {
    fn list_locked(state: &IndexState, collection: &str) -> Vec<String> {
        state
            .collections
            .get(collection)
            .map(|d| d.iter().cloned().collect())
            .unwrap_or_default()
    }
}

impl Default for BasicIndexProvider {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn doc(path: &str, fields: Value) -> Document {
        Document {
            path: path.to_string(),
            fields: fields.as_object().unwrap().clone(),
            version: 0,
        }
    }

    #[test]
    fn update_removes_stale_postings() {
        let idx = BasicIndexProvider::new();
        idx.on_put("users/dave", &doc("users/dave", json!({"role": "admin"})))
            .unwrap();
        idx.on_put("users/dave", &doc("users/dave", json!({"role": "viewer"})))
            .unwrap();

        let q = QueryAst {
            collection: Some("users".into()),
            field: "role".into(),
            operator: QueryOperator::Equal(json!("admin")),
        };
        assert!(idx.query(&q).unwrap().is_empty());

        let q2 = QueryAst {
            collection: Some("users".into()),
            field: "role".into(),
            operator: QueryOperator::Equal(json!("viewer")),
        };
        assert_eq!(idx.query(&q2).unwrap(), vec!["users/dave".to_string()]);
    }

    #[test]
    fn delete_removes_doc_from_collection_scan() {
        let idx = BasicIndexProvider::new();
        idx.on_put("users/a", &doc("users/a", json!({"age": 30})))
            .unwrap();
        idx.on_delete("users/a").unwrap();

        let q = QueryAst {
            collection: Some("users".into()),
            field: "age".into(),
            operator: QueryOperator::GreaterThan(json!(10)),
        };
        assert!(idx.query(&q).unwrap().is_empty());
    }

    #[test]
    fn subcollection_paths_use_full_parent() {
        let idx = BasicIndexProvider::new();
        idx.on_put(
            "users/alice/posts/p1",
            &doc("users/alice/posts/p1", json!({"title": "hi"})),
        )
        .unwrap();

        let q = QueryAst {
            collection: Some("users/alice/posts".into()),
            field: "title".into(),
            operator: QueryOperator::Equal(json!("hi")),
        };
        assert_eq!(idx.query(&q).unwrap().len(), 1);
    }
}
