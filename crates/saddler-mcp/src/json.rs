//! Decoding of MCP requests into runtime [`Shape`]s.
//!
//! Absent fields and `null` decode to the zero value, keys match exactly or
//! else ASCII case-insensitively, and the first type error wins.

use std::borrow::Cow;

use serde_json::{Map, Value};

/// The type a decoded value is assigned to.
#[derive(Debug)]
pub(crate) enum Ty {
    Str,
    /// Any JSON value, kept as compact JSON text.
    Raw,
}

/// One struct field by its JSON name.
#[derive(Debug)]
pub(crate) struct Field {
    pub json: &'static str,
    pub ty: Ty,
}

#[derive(Debug)]
pub(crate) struct Shape {
    pub fields: &'static [Field],
}

impl Shape {
    pub const fn anon(fields: &'static [Field]) -> Shape {
        Shape { fields }
    }
}

/// Shorthand for a [`Field`].
pub(crate) const fn field(json: &'static str, ty: Ty) -> Field {
    Field { json, ty }
}

fn ty_name(ty: &Ty) -> &'static str {
    match ty {
        Ty::Str => "string",
        Ty::Raw => "JSON value",
    }
}

fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

struct Decoder {
    err: Option<String>,
}

impl Decoder {
    fn fail(&mut self, msg: String) {
        self.err.get_or_insert(msg);
    }

    fn value(&mut self, v: &Value, ty: &Ty, path: &str) -> String {
        match (ty, v) {
            (Ty::Raw, v) => v.to_string(),
            (_, Value::Null) => String::new(),
            (Ty::Str, Value::String(s)) => s.clone(),
            (Ty::Str, v) => {
                self.fail(format!("{path}: expected {}, got {}", ty_name(ty), kind(v)));
                String::new()
            }
        }
    }

    fn object(&mut self, v: &Value, shape: &Shape) -> Vec<String> {
        let mut vals = vec![String::new(); shape.fields.len()];
        let m: &Map<String, Value> = match v {
            Value::Object(m) => m,
            Value::Null => return vals,
            v => {
                self.fail(format!("expected object, got {}", kind(v)));
                return vals;
            }
        };
        for (key, v) in m {
            let found = shape.fields.iter().position(|f| f.json == key).or_else(|| {
                shape
                    .fields
                    .iter()
                    .position(|f| f.json.eq_ignore_ascii_case(key))
            });
            if let Some(i) = found {
                let f = &shape.fields[i];
                vals[i] = self.value(v, &f.ty, f.json);
            }
        }
        vals
    }
}

/// `data` with lone UTF-16 surrogate escapes replaced by `�`.
/// JavaScript clients can emit them, and serde_json rejects them.
fn repair_surrogates(data: &str) -> Cow<'_, str> {
    if !data.contains("\\ud") && !data.contains("\\uD") {
        return Cow::Borrowed(data);
    }
    let unit = |i: usize| {
        let hex = data.get(i..i + 6)?.strip_prefix("\\u")?;
        u16::from_str_radix(hex, 16).ok()
    };
    let mut out = String::with_capacity(data.len());
    let mut i = 0;
    while let Some(off) = data[i..].find('\\') {
        let at = i + off;
        out.push_str(&data[i..at]);
        match unit(at) {
            Some(0xD800..=0xDBFF) if matches!(unit(at + 6), Some(0xDC00..=0xDFFF)) => {
                out.push_str(&data[at..at + 12]);
                i = at + 12;
            }
            Some(0xD800..=0xDFFF) => {
                out.push_str("\\ufffd");
                i = at + 6;
            }
            _ => {
                let end = at + 1 + data[at + 1..].chars().next().map_or(0, char::len_utf8);
                out.push_str(&data[at..end]);
                i = end;
            }
        }
    }
    out.push_str(&data[i..]);
    Cow::Owned(out)
}

/// Decodes `data` as a struct, ignoring unknown fields.
pub(crate) fn unmarshal(data: &str, shape: &'static Shape) -> Result<Obj, String> {
    let v: Value = serde_json::from_str(&repair_surrogates(data)).map_err(|e| e.to_string())?;
    let mut d = Decoder { err: None };
    let vals = d.object(&v, shape);
    d.err.map_or(Ok(Obj { shape, vals }), Err)
}

/// Best-effort decode: invalid JSON yields the zero struct; a type error
/// zeroes only its own field.
pub(crate) fn unmarshal_ignoring_errors(data: &str, shape: &'static Shape) -> Obj {
    let v = serde_json::from_str(&repair_surrogates(data)).unwrap_or(Value::Null);
    let vals = Decoder { err: None }.object(&v, shape);
    Obj { shape, vals }
}

/// A decoded struct, read by JSON field name.
#[derive(Debug, Clone)]
pub(crate) struct Obj {
    shape: &'static Shape,
    vals: Vec<String>,
}

impl Obj {
    /// A `Str` field's value, or a `Raw` field's JSON text (empty when
    /// absent). Panics on a name not in the shape.
    pub fn str(&self, name: &str) -> &str {
        let i = self
            .shape
            .fields
            .iter()
            .position(|f| f.json == name)
            .unwrap_or_else(|| panic!("field {name} not in shape"));
        &self.vals[i]
    }
}

/// `data` re-encoded as compact JSON. Errors on invalid JSON.
pub(crate) fn compact(data: &str) -> Result<String, String> {
    serde_json::from_str::<Value>(data)
        .map(|v| v.to_string())
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    static IN: Shape = Shape::anon(&[field("file", Ty::Str), field("input", Ty::Raw)]);

    #[test]
    fn decodes_fields() {
        let o = unmarshal(r#"{"FILE":"a","input":{ "b" : 1, "a": 2 },"extra":1}"#, &IN).unwrap();
        assert_eq!(o.str("file"), "a");
        assert_eq!(o.str("input"), r#"{"b":1,"a":2}"#);
        let o = unmarshal(r#"{"input":null,"file":null}"#, &IN).unwrap();
        assert_eq!((o.str("input"), o.str("file")), ("null", ""));
        assert_eq!(unmarshal("{}", &IN).unwrap().str("input"), "");
    }

    #[test]
    fn type_errors_name_the_field() {
        assert_eq!(
            unmarshal(r#"{"file":5}"#, &IN).unwrap_err(),
            "file: expected string, got integer"
        );
        assert_eq!(
            unmarshal("[]", &IN).unwrap_err(),
            "expected object, got array"
        );
        assert!(unmarshal("", &IN).is_err());
        assert!(unmarshal(r#"{"file":"a"} trailing"#, &IN).is_err());
    }

    #[test]
    fn ignoring_errors_keeps_other_fields() {
        let o = unmarshal_ignoring_errors(r#"{"file":1,"input":"x"}"#, &IN);
        assert_eq!((o.str("file"), o.str("input")), ("", r#""x""#));
        assert_eq!(unmarshal_ignoring_errors("{", &IN).str("file"), "");
    }

    #[test]
    fn lone_surrogates_become_replacement_chars() {
        let o = unmarshal(r#"{"file":"a\ud800b\udc00c😀\\ud800"}"#, &IN).unwrap();
        assert_eq!(o.str("file"), "a\u{FFFD}b\u{FFFD}c😀\\ud800");
        assert_eq!(repair_surrogates(r#"{"a":"\n"}"#), r#"{"a":"\n"}"#);
        assert_eq!(repair_surrogates("\\ud800\\é\\"), "\\ufffd\\é\\");
    }

    #[test]
    fn compacts() {
        assert_eq!(
            compact("{ \"a\" : [1, 2], \"s\": \"x y<\" }").unwrap(),
            r#"{"a":[1,2],"s":"x y<"}"#
        );
        assert!(compact("{").is_err());
    }
}
