//! Structured, Firestore-style queries: several filters, ordering, limits.
//!
//! [`StructuredQuery`] is plain data; [`crate::FireLocal::run_query`]
//! executes it. Equality filters on top-level fields are served by the
//! inverted index; everything else is evaluated over the collection.
//!
//! Semantics follow Firestore where it matters:
//! - a document missing a filtered field never matches (including `!=`)
//! - a document missing an `order_by` field is excluded
//! - values of different types order as
//!   null < bool < number < string < array < object

use crate::index::{QueryAst, QueryOperator};
use crate::model::Document;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cmp::Ordering;
use std::io;

/// A filter operator, spelled as in the Firestore SDKs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FilterOp {
    Equal,
    NotEqual,
    LessThan,
    LessThanOrEqual,
    GreaterThan,
    GreaterThanOrEqual,
    In,
    NotIn,
    ArrayContains,
    ArrayContainsAny,
}

impl FilterOp {
    /// Parse `"=="`, `"!="`, `"<"`, `"<="`, `">"`, `">="`, `"in"`,
    /// `"not-in"`, `"array-contains"` or `"array-contains-any"`.
    pub fn parse(op: &str) -> io::Result<Self> {
        Ok(match op {
            "==" => FilterOp::Equal,
            "!=" => FilterOp::NotEqual,
            "<" => FilterOp::LessThan,
            "<=" => FilterOp::LessThanOrEqual,
            ">" => FilterOp::GreaterThan,
            ">=" => FilterOp::GreaterThanOrEqual,
            "in" => FilterOp::In,
            "not-in" => FilterOp::NotIn,
            "array-contains" => FilterOp::ArrayContains,
            "array-contains-any" => FilterOp::ArrayContainsAny,
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unknown query operator '{other}'"),
                ))
            }
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Filter {
    /// Field name; dots address nested fields (`"address.city"`).
    pub field: String,
    pub op: FilterOp,
    pub value: Value,
}

impl Filter {
    pub fn new(field: impl Into<String>, op: FilterOp, value: Value) -> io::Result<Self> {
        let needs_array = matches!(
            op,
            FilterOp::In | FilterOp::NotIn | FilterOp::ArrayContainsAny
        );
        if needs_array && !value.is_array() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("operator {op:?} needs an array value"),
            ));
        }
        Ok(Self {
            field: field.into(),
            op,
            value,
        })
    }

    pub fn matches(&self, doc: &Document) -> bool {
        let Some(actual) = field_value(&doc.fields, &self.field) else {
            return false;
        };
        let list = || self.value.as_array().map(Vec::as_slice).unwrap_or(&[]);
        match self.op {
            FilterOp::Equal => actual == &self.value,
            FilterOp::NotEqual => actual != &self.value,
            FilterOp::LessThan => same_kind_cmp(actual, &self.value) == Some(Ordering::Less),
            FilterOp::LessThanOrEqual => matches!(
                same_kind_cmp(actual, &self.value),
                Some(Ordering::Less | Ordering::Equal)
            ),
            FilterOp::GreaterThan => same_kind_cmp(actual, &self.value) == Some(Ordering::Greater),
            FilterOp::GreaterThanOrEqual => matches!(
                same_kind_cmp(actual, &self.value),
                Some(Ordering::Greater | Ordering::Equal)
            ),
            FilterOp::In => list().contains(actual),
            FilterOp::NotIn => !list().contains(actual),
            FilterOp::ArrayContains => actual
                .as_array()
                .is_some_and(|arr| arr.contains(&self.value)),
            FilterOp::ArrayContainsAny => actual
                .as_array()
                .is_some_and(|arr| list().iter().any(|v| arr.contains(v))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Direction {
    #[default]
    Ascending,
    Descending,
}

impl Direction {
    /// Parse `"asc"`/`"ascending"` or `"desc"`/`"descending"`.
    pub fn parse(s: &str) -> io::Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "asc" | "ascending" => Ok(Direction::Ascending),
            "desc" | "descending" => Ok(Direction::Descending),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unknown sort direction '{other}'"),
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrderBy {
    pub field: String,
    pub direction: Direction,
}

/// A query over one collection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StructuredQuery {
    /// Collection path, e.g. `"users"` or `"users/alice/posts"`.
    pub collection: String,
    pub filters: Vec<Filter>,
    pub order_by: Vec<OrderBy>,
    pub limit: Option<usize>,
    pub offset: usize,
}

impl StructuredQuery {
    pub fn new(collection: impl Into<String>) -> Self {
        Self {
            collection: collection.into(),
            filters: Vec::new(),
            order_by: Vec::new(),
            limit: None,
            offset: 0,
        }
    }

    /// An equality filter on a top-level field the index can serve, if any.
    pub(crate) fn indexed_equality(&self) -> Option<QueryAst> {
        self.filters
            .iter()
            .find(|f| f.op == FilterOp::Equal && !f.field.contains('.'))
            .map(|f| QueryAst {
                collection: Some(self.collection.clone()),
                field: f.field.clone(),
                operator: QueryOperator::Equal(f.value.clone()),
            })
    }

    /// Filter, sort, and page an already-fetched candidate set.
    pub(crate) fn apply(&self, mut docs: Vec<Document>) -> Vec<Document> {
        docs.retain(|d| self.filters.iter().all(|f| f.matches(d)));
        docs.retain(|d| {
            self.order_by
                .iter()
                .all(|o| field_value(&d.fields, &o.field).is_some())
        });
        docs.sort_by(|a, b| {
            for o in &self.order_by {
                let (Some(x), Some(y)) = (
                    field_value(&a.fields, &o.field),
                    field_value(&b.fields, &o.field),
                ) else {
                    continue;
                };
                let ord = total_cmp(x, y);
                let ord = match o.direction {
                    Direction::Ascending => ord,
                    Direction::Descending => ord.reverse(),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            // Firestore's implicit final ordering: by document path.
            a.path.cmp(&b.path)
        });
        let iter = docs.into_iter().skip(self.offset);
        match self.limit {
            Some(n) => iter.take(n).collect(),
            None => iter.collect(),
        }
    }
}

impl From<QueryAst> for StructuredQuery {
    fn from(ast: QueryAst) -> Self {
        let (op, value) = match ast.operator {
            QueryOperator::Equal(v) => (FilterOp::Equal, v),
            QueryOperator::In(v) => (FilterOp::In, Value::Array(v)),
            QueryOperator::NotIn(v) => (FilterOp::NotIn, Value::Array(v)),
            QueryOperator::ArrayContains(v) => (FilterOp::ArrayContains, v),
            QueryOperator::ArrayContainsAny(v) => (FilterOp::ArrayContainsAny, Value::Array(v)),
            QueryOperator::LessThan(v) => (FilterOp::LessThan, v),
            QueryOperator::LessThanOrEqual(v) => (FilterOp::LessThanOrEqual, v),
            QueryOperator::GreaterThan(v) => (FilterOp::GreaterThan, v),
            QueryOperator::GreaterThanOrEqual(v) => (FilterOp::GreaterThanOrEqual, v),
        };
        let mut q = StructuredQuery::new(ast.collection.unwrap_or_else(|| "default".into()));
        q.filters.push(Filter {
            field: ast.field,
            op,
            value,
        });
        q
    }
}

/// Look up a possibly dotted field path (`"a.b.c"`) in a document's fields.
pub fn field_value<'a>(
    fields: &'a serde_json::Map<String, Value>,
    path: &str,
) -> Option<&'a Value> {
    if let Some(v) = fields.get(path) {
        return Some(v);
    }
    let mut parts = path.split('.');
    let mut cur = fields.get(parts.next()?)?;
    for part in parts {
        cur = cur.as_object()?.get(part)?;
    }
    Some(cur)
}

fn type_rank(v: &Value) -> u8 {
    match v {
        Value::Null => 0,
        Value::Bool(_) => 1,
        Value::Number(_) => 2,
        Value::String(_) => 3,
        Value::Array(_) => 4,
        Value::Object(_) => 5,
    }
}

/// Range comparison: only values of the same kind compare (Firestore
/// semantics — `age > 5` never matches a string `age`).
fn same_kind_cmp(a: &Value, b: &Value) -> Option<Ordering> {
    (type_rank(a) == type_rank(b)).then(|| total_cmp(a, b))
}

/// Total order over JSON values, used for sorting.
pub fn total_cmp(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::Number(x), Value::Number(y)) => match (x.as_i64(), y.as_i64()) {
            (Some(i), Some(j)) => i.cmp(&j),
            _ => {
                let (f, g) = (
                    x.as_f64().unwrap_or(f64::NAN),
                    y.as_f64().unwrap_or(f64::NAN),
                );
                f.total_cmp(&g)
            }
        },
        (Value::String(x), Value::String(y)) => x.cmp(y),
        (Value::Array(x), Value::Array(y)) => {
            for (p, q) in x.iter().zip(y) {
                let o = total_cmp(p, q);
                if o != Ordering::Equal {
                    return o;
                }
            }
            x.len().cmp(&y.len())
        }
        (Value::Object(x), Value::Object(y)) => {
            // Compare as sorted (key, value) sequences.
            let mut xs: Vec<_> = x.iter().collect();
            let mut ys: Vec<_> = y.iter().collect();
            xs.sort_by(|p, q| p.0.cmp(q.0));
            ys.sort_by(|p, q| p.0.cmp(q.0));
            for ((k1, v1), (k2, v2)) in xs.iter().zip(&ys) {
                let o = k1.cmp(k2).then_with(|| total_cmp(v1, v2));
                if o != Ordering::Equal {
                    return o;
                }
            }
            xs.len().cmp(&ys.len())
        }
        _ => type_rank(a).cmp(&type_rank(b)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn d(path: &str, v: Value) -> Document {
        Document {
            path: path.into(),
            fields: v.as_object().unwrap().clone(),
            version: 0,
        }
    }

    #[test]
    fn filters_order_and_limit() {
        let docs = vec![
            d("u/a", json!({"age": 30, "city": {"name": "Pune"}})),
            d("u/b", json!({"age": 20, "city": {"name": "Kolkata"}})),
            d("u/c", json!({"age": "old"})),
            d("u/d", json!({"age": 40, "city": {"name": "Kolkata"}})),
            d("u/e", json!({"name": "no age"})),
        ];
        let mut q = StructuredQuery::new("u");
        q.filters
            .push(Filter::new("age", FilterOp::GreaterThanOrEqual, json!(20)).unwrap());
        q.order_by.push(OrderBy {
            field: "age".into(),
            direction: Direction::Descending,
        });
        let got: Vec<_> = q.apply(docs.clone()).into_iter().map(|d| d.path).collect();
        assert_eq!(
            got,
            ["u/d", "u/a", "u/b"],
            "string 'old' and missing age excluded"
        );

        q.limit = Some(1);
        q.offset = 1;
        assert_eq!(q.apply(docs.clone())[0].path, "u/a");

        let mut nested = StructuredQuery::new("u");
        nested
            .filters
            .push(Filter::new("city.name", FilterOp::Equal, json!("Kolkata")).unwrap());
        assert_eq!(nested.apply(docs.clone()).len(), 2);

        let mut ne = StructuredQuery::new("u");
        ne.filters
            .push(Filter::new("age", FilterOp::NotEqual, json!(30)).unwrap());
        assert_eq!(ne.apply(docs).len(), 3, "missing field never matches !=");
    }

    #[test]
    fn operator_parsing() {
        assert_eq!(
            FilterOp::parse("array-contains").unwrap(),
            FilterOp::ArrayContains
        );
        assert!(FilterOp::parse("~=").is_err());
        assert!(Filter::new("x", FilterOp::In, json!(1)).is_err());
    }
}
