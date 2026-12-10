use serde::{Deserialize, Serialize};
use serde_json::Map;
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Document {
    pub path: String,
    pub fields: Map<String, Value>,
    #[serde(default)]
    pub version: u64,
}

impl Document {
    /// The last path segment: `"alice"` for `"users/alice"`.
    pub fn id(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }

    /// The fields as a JSON object value.
    pub fn data(&self) -> Value {
        Value::Object(self.fields.clone())
    }

    /// A field by name; dots address nested fields (`"address.city"`).
    pub fn get(&self, field: &str) -> Option<&Value> {
        crate::query::field_value(&self.fields, field)
    }

    /// Deserialize the fields into a typed struct.
    pub fn to<T: serde::de::DeserializeOwned>(&self) -> serde_json::Result<T> {
        T::deserialize(Value::Object(self.fields.clone()))
    }

    pub fn from_json(json_str: &str) -> serde_json::Result<Self> {
        serde_json::from_str(json_str)
    }

    pub fn to_json(&self) -> serde_json::Result<String> {
        serde_json::to_string(self)
    }
}
