//! Small readers for tolerant parsing: a field that is missing, `null` or of the wrong type is
//! `None`; the whole object is always kept by the caller in a `raw` field.

use serde_json::{Map, Value};

/// The object, or why it is not one.
pub(crate) fn object<'a>(v: &'a Value, what: &str) -> Result<&'a Map<String, Value>, String> {
    v.as_object()
        .ok_or_else(|| format!("{what} is not an object but {}", kind(v)))
}

/// A text field. Numbers and booleans are turned into text (a name `5` is still a name).
pub(crate) fn text(o: &Map<String, Value>, key: &str) -> Option<String> {
    match o.get(key)? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

pub(crate) fn number(o: &Map<String, Value>, key: &str) -> Option<f64> {
    o.get(key)?.as_f64()
}

pub(crate) fn integer(o: &Map<String, Value>, key: &str) -> Option<i64> {
    o.get(key)?.as_i64()
}

pub(crate) fn boolean(o: &Map<String, Value>, key: &str) -> Option<bool> {
    o.get(key)?.as_bool()
}

/// A field that is an enum text.
pub(crate) fn enum_of<T: for<'a> From<&'a str>>(o: &Map<String, Value>, key: &str) -> Option<T> {
    text(o, key).map(|s| T::from(s.as_str()))
}

/// A field that is an object, or `None`.
pub(crate) fn sub<'a>(o: &'a Map<String, Value>, key: &str) -> Option<&'a Map<String, Value>> {
    o.get(key)?.as_object()
}

pub(crate) fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "text",
        Value::Array(_) => "a list",
        Value::Object(_) => "an object",
    }
}
