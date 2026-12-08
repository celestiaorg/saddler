//! The compatible branch of the model catalogue, its flag dimensions, and
//! `/v1/models` parsing.

use std::collections::HashSet;

use saddler_core::{FlagDimension, FlagOption, ModelChoice, ModelRef};
use serde_json::Value;

use super::config::{CompatibleFlagDim, CompatibleModel, CompatibleProvider};

/// One picker choice per declared model with an id, labelled by its label or
/// id, refs qualified with the provider slug.
pub fn compatible_catalog_models(p: &CompatibleProvider) -> Vec<ModelChoice> {
    p.models
        .iter()
        .filter(|m| !m.id.is_empty())
        .map(|m| ModelChoice {
            model_ref: ModelRef {
                provider: p.id.clone(),
                id: m.id.clone(),
            }
            .to_string(),
            label: if m.label.is_empty() {
                m.id.clone()
            } else {
                m.label.clone()
            },
            flags: compatible_flag_dims(&m.flags),
            context_window: m.context_window,
        })
        .collect()
}

/// Picker dimensions without their wire paths.
pub fn compatible_flag_dims(dims: &[CompatibleFlagDim]) -> Vec<FlagDimension> {
    dims.iter()
        .map(|d| FlagDimension {
            id: d.id.clone(),
            label: d.label.clone(),
            options: d
                .options
                .iter()
                .map(|o| FlagOption {
                    value: o.value.clone(),
                    label: o.label.clone(),
                    default: o.default,
                })
                .collect(),
        })
        .collect()
}

/// A `/v1/models` body as models sorted by id: `{"data": [...]}`,
/// `{"models": [...]}` or a bare array, of objects or plain id strings.
/// Objects may lack anything but an id (`id`, else `name` / `model`); the
/// label comes from `display_name` / `name` and the context window from
/// `context_length` (OpenRouter, LM Studio), `context_window`,
/// `max_model_len` (vLLM) or `max_context_length`.
pub fn parse_models(body: &[u8]) -> Result<Vec<CompatibleModel>, String> {
    let v: Value = serde_json::from_slice(body).map_err(|e| format!("models decode: {e}"))?;
    let list = match &v {
        Value::Array(a) => a,
        Value::Object(o) => ["data", "models"]
            .iter()
            .find_map(|k| o.get(*k).and_then(Value::as_array))
            .ok_or("models decode: no model list")?,
        _ => return Err("models decode: no model list".into()),
    };
    let str_of = |m: &Value, keys: &[&str]| {
        keys.iter()
            .find_map(|k| {
                m.get(*k)
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
            })
            .map(|s| s.trim().to_owned())
    };
    let mut seen = HashSet::new();
    let mut out: Vec<CompatibleModel> = list
        .iter()
        .filter_map(|m| {
            let id = match m {
                Value::String(s) => s.trim().to_owned(),
                _ => str_of(m, &["id", "name", "model"])?,
            };
            if id.is_empty() || !seen.insert(id.clone()) {
                return None;
            }
            let context_window = [
                "context_length",
                "context_window",
                "max_model_len",
                "max_context_length",
            ]
            .iter()
            .find_map(|k| m.get(*k).and_then(Value::as_i64))
            .unwrap_or(0)
            .max(0);
            Some(CompatibleModel {
                label: str_of(m, &["display_name", "name"]).unwrap_or_else(|| id.clone()),
                id,
                context_window,
                flags: Vec::new(),
            })
        })
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_model_lists() {
        let ids = |body: &str| -> Vec<String> {
            parse_models(body.as_bytes())
                .unwrap()
                .into_iter()
                .map(|m| m.id)
                .collect()
        };
        assert_eq!(
            ids(r#"{"object":"list","data":[{"id":"b","object":"model"},{"id":"a"}]}"#),
            ["a", "b"]
        );
        assert_eq!(
            ids(r#"[{"id":"x"},"y",{"name":"z"},{"id":""},{"id":"x"},7]"#),
            ["x", "y", "z"]
        );
        assert_eq!(ids(r#"{"models":[{"model":"m"}]}"#), ["m"]);
        assert!(ids(r#"{"data":[]}"#).is_empty());
        let m = parse_models(
            br#"{"data":[{"id":"o/m","name":"O: M","context_length":131072},{"id":"v","max_model_len":8192}]}"#,
        )
        .unwrap();
        assert_eq!((m[0].label.as_str(), m[0].context_window), ("O: M", 131072));
        assert_eq!((m[1].label.as_str(), m[1].context_window), ("v", 8192));
        for bad in ["{}", "null", "<html>", r#"{"data":{}}"#] {
            assert!(parse_models(bad.as_bytes()).is_err(), "{bad}");
        }
    }
}
