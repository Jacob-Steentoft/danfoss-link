//! The shape of a JSON value: its keys and the types of its values, never the values themselves.
//!
//! The controller's answers can hold things that must not end up in a log or a chat (the name of
//! a Wi-Fi network, a location, serial numbers). The survey tool prints only what this module
//! makes of an answer:
//!
//! ```text
//! {id: integer, name: string, setpoint: {temperature: number, type: string}, tags: [3 x string]}
//! ```
//!
//! * a string is `string`, a number `integer` or `number`, `true`/`false` is `bool`, `null` is `null`;
//!   not one character or digit of a value is shown. (Not even the length of a string.)
//! * an object lists its keys (sorted) with the shape of each value. Keys are part of the
//!   structure; **a key is text from the controller too**, so a key that does not look like a plain
//!   field name (letters, digits, `_`, `-`, at most 40 characters) is shown as `<key>` and counted.
//!   That keeps a map from, say, device names to values from leaking its names.
//! * an array shows its length and the merged shape of its elements: `[10 x {...}]`. A key that
//!   only some of the elements have is marked `?`. Elements of different kinds give `a | b`.
//! * nesting deeper than [`MAX_DEPTH`] is `...`; an object with more than [`MAX_KEYS`] keys shows
//!   the first ones and `+N more`.

use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt::Write;

/// How many levels of objects and arrays are shown.
pub const MAX_DEPTH: usize = 6;
/// How many keys of one object are shown.
pub const MAX_KEYS: usize = 40;
const MAX_KEY_LEN: usize = 40;

/// What is known about the values seen at one place.
#[derive(Debug, Default, Clone)]
struct Seen {
    nulls: usize,
    bools: usize,
    integers: usize,
    numbers: usize,
    strings: usize,
    arrays: Vec<Seen>, // one entry: all elements of all arrays seen, merged
    array_lens: Vec<usize>,
    objects: usize,
    fields: BTreeMap<String, (Seen, usize)>, // key -> (what it held, in how many objects)
    opaque_keys: usize,
}

impl Seen {
    fn add(&mut self, v: &Value, depth: usize) {
        match v {
            Value::Null => self.nulls += 1,
            Value::Bool(_) => self.bools += 1,
            Value::Number(n) => {
                if n.is_f64() {
                    self.numbers += 1
                } else {
                    self.integers += 1
                }
            }
            Value::String(_) => self.strings += 1,
            Value::Array(items) => {
                self.array_lens.push(items.len());
                if self.arrays.is_empty() {
                    self.arrays.push(Seen::default());
                }
                if depth < MAX_DEPTH {
                    for item in items {
                        self.arrays[0].add(item, depth + 1);
                    }
                }
            }
            Value::Object(map) => {
                self.objects += 1;
                if depth >= MAX_DEPTH {
                    return;
                }
                for (key, value) in map {
                    if !plain_key(key) {
                        self.opaque_keys += 1;
                        continue;
                    }
                    let entry = self.fields.entry(key.clone()).or_default();
                    entry.0.add(value, depth + 1);
                    entry.1 += 1;
                }
            }
        }
    }

    fn render(&self, out: &mut String, depth: usize) {
        let mut parts: Vec<String> = Vec::new();
        let mut leaf = |count: usize, name: &str| {
            if count > 0 {
                parts.push(name.to_owned());
            }
        };
        leaf(self.nulls, "null");
        leaf(self.bools, "bool");
        leaf(self.integers, "integer");
        leaf(self.numbers, "number");
        leaf(self.strings, "string");
        if !self.array_lens.is_empty() {
            let mut s = String::new();
            let (min, max) = (
                *self.array_lens.iter().min().expect("not empty"),
                *self.array_lens.iter().max().expect("not empty"),
            );
            let len = if min == max {
                format!("{min}")
            } else {
                format!("{min}..{max}")
            };
            if depth >= MAX_DEPTH {
                let _ = write!(s, "[{len} x ...]");
            } else if max == 0 {
                let _ = write!(s, "[0]");
            } else {
                let _ = write!(s, "[{len} x ");
                self.arrays[0].render(&mut s, depth + 1);
                s.push(']');
            }
            parts.push(s);
        }
        if self.objects > 0 {
            let mut s = String::new();
            if depth >= MAX_DEPTH {
                s.push_str("{...}");
            } else {
                s.push('{');
                let mut first = true;
                for (key, (seen, count)) in self.fields.iter().take(MAX_KEYS) {
                    if !first {
                        s.push_str(", ");
                    }
                    first = false;
                    s.push_str(key);
                    if *count < self.objects {
                        s.push('?');
                    }
                    s.push_str(": ");
                    seen.render(&mut s, depth + 1);
                }
                let hidden = self.fields.len().saturating_sub(MAX_KEYS);
                if hidden > 0 {
                    let _ = write!(s, "{}+{hidden} more", if first { "" } else { ", " });
                    first = false;
                }
                if self.opaque_keys > 0 {
                    let _ = write!(
                        s,
                        "{}<key>: ... x{}",
                        if first { "" } else { ", " },
                        self.opaque_keys
                    );
                }
                s.push('}');
            }
            parts.push(s);
        }
        if parts.is_empty() {
            out.push_str("(nothing)");
        } else {
            out.push_str(&parts.join(" | "));
        }
    }
}

/// A key that is certainly a field name and not data: short, letters, digits, `_` and `-`.
fn plain_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_KEY_LEN
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The shape of `value` as one line of text. Contains no value of the JSON, see the module docs.
pub fn shape(value: &Value) -> String {
    let mut seen = Seen::default();
    seen.add(value, 0);
    let mut out = String::new();
    seen.render(&mut out, 0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn shows_keys_and_types() {
        let v = json!({"id": 3, "name": "Hall", "t": 21.5, "on": true, "x": null,
                       "setpoint": {"temperature": 21.0, "type": "Adjustable"}});
        assert_eq!(
            shape(&v),
            "{id: integer, name: string, on: bool, setpoint: {temperature: number, type: string}, t: number, x: null}"
        );
    }

    #[test]
    fn arrays_show_length_and_merged_element_shape() {
        let v = json!([
            {"id": 1, "name": "a", "zone": "None"},
            {"id": 2, "name": "b"},
            {"id": 3, "name": "c", "zone": null},
        ]);
        assert_eq!(
            shape(&v),
            "[3 x {id: integer, name: string, zone?: null | string}]"
        );
        assert_eq!(shape(&json!([])), "[0]");
        assert_eq!(
            shape(&json!([1, "a", [true]])),
            "[3 x integer | string | [1 x bool]]"
        );
        assert_eq!(shape(&json!(null)), "null");
        assert_eq!(shape(&json!("x")), "string");
    }

    #[test]
    fn never_prints_a_string_or_a_number() {
        let secret_text = "Wifi-Network-Of-The-Smiths";
        let secret_number = 8675309;
        let secret_float = 59.912345;
        let v = json!({
            "wifi": secret_text,
            "serial": secret_number,
            "lat": secret_float,
            "list": [secret_text, secret_number, secret_float],
            "deep": {"a": {"b": {"c": {"d": {"e": {"f": {"g": {"h": secret_text}}}}}}}},
            "mixed": [{"k": secret_text}, {"k": secret_number}],
            "text with spaces and a Secret-Place": secret_text,
            "0123456789012345678901234567890123456789-too-long-a-key": 1,
        });
        let s = shape(&v);
        for leaked in [
            secret_text,
            "Wifi",
            "Smiths",
            "8675309",
            "59.9",
            "912345",
            "Secret-Place",
            "spaces",
            "too-long",
        ] {
            assert!(!s.contains(leaked), "{leaked:?} leaked into {s}");
        }
        assert!(s.contains("wifi: string"));
        assert!(s.contains("<key>"));
    }

    #[test]
    fn no_value_survives_at_any_depth_or_size() {
        // Many keys, deep nesting, long arrays, strings that look like shapes themselves.
        let mut map = serde_json::Map::new();
        for i in 0..100 {
            map.insert(format!("key{i:03}"), json!(format!("value-{i}-SECRET")));
        }
        let v = json!({"big": Value::Object(map), "arr": (0..500).map(|i| json!({"n": i, "s": "SECRET"})).collect::<Vec<_>>(),
                       "looks": "{id: integer}"});
        let s = shape(&v);
        assert!(!s.contains("SECRET"), "{s}");
        assert!(!s.contains("value-"), "{s}");
        assert!(s.contains("+60 more"), "{s}");
        assert!(s.contains("[500 x {n: integer, s: string}]"), "{s}");
        assert!(!s.contains("{id: integer}"));
        // Every digit in the output belongs to a count, never to a value: 500, 60, and the
        // numbered keys. Values were 0..500 (n) and 0..100 (in "value-i"); a digit string such as
        // 499 must not appear.
        assert!(!s.contains("499"), "{s}");
    }

    #[test]
    fn depth_is_limited() {
        let mut v = json!("SECRET");
        for _ in 0..20 {
            v = json!({"k": v});
        }
        let s = shape(&v);
        assert!(s.contains("..."), "{s}");
        assert!(!s.contains("SECRET"));
        let mut a = json!(["SECRET"]);
        for _ in 0..20 {
            a = json!([a]);
        }
        let s = shape(&a);
        assert!(s.contains("..."), "{s}");
        assert!(!s.contains("SECRET"));
    }
}
