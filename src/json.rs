//! Reading JSON that others wrote, which may have any shape.

use serde_json::Value;

static NULL: Value = Value::Null;

pub(crate) trait Fields {
    /// The value at `key`, or `null` if there is none.
    fn field(&self, key: &str) -> &Value;

    /// The string at `key`, if it is one.
    fn text(&self, key: &str) -> Option<&str> {
        self.field(key).as_str()
    }
}

impl Fields for Value {
    fn field(&self, key: &str) -> &Value {
        self.get(key).unwrap_or(&NULL)
    }
}
