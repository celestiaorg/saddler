//! Cursor model context limits and the context window a turn resolves to.

use saddler_core::Flags;

/// A model's working window: `base` by default, `max` when the flags select
/// a larger context or Max Mode (0 = does not expand).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextLimits {
    /// The default window in tokens.
    pub base: i64,
    /// The window with a larger context or Max Mode selected; 0 = does not
    /// expand.
    pub max: i64,
}

const fn lim(base: i64, max: i64) -> ContextLimits {
    ContextLimits { base, max }
}

/// Normalized model-id prefixes (lowercase, '.' → '-'); the longest prefix
/// wins.
///
/// Sources (Cursor's per-model docs, Dec 2026): grok-4.7 256k ↔ 500k, 4.6 / 4.5
/// 256k; claude-fable-5, opus-4.8 and later, sonnet-5.6 and haiku-5.5 300k ↔
/// 1M, sonnet-5 / 5.5 200k ↔ 1M; gpt-6 272k ↔ 1M; gemini-3.1-pro, 3-flash,
/// 3.8-flash and 4 200k ↔ 1M, gemini-helium and muse 300k ↔ 1M; glm-5.3 1M.
/// Models without a page keep earlier values: composer-2.5 fixed (treated as
/// 200k); gpt-5.6 / 5.5 / 5.4 272k ↔ 1M from ListModels; mini/nano and older
/// GPT have no toggle. Unlisted families keep conservative prefixes.
const CONTEXT_WINDOWS: &[(&str, ContextLimits)] = &[
    ("composer", lim(200_000, 0)),
    ("grok-4-7", lim(256_000, 500_000)),
    ("grok-4-7-long", lim(500_000, 0)),
    ("grok-4-7-fast-long", lim(500_000, 0)),
    ("grok", lim(256_000, 0)),
    ("claude-sonnet-5", lim(200_000, 1_000_000)),
    ("claude-sonnet-5-6", lim(300_000, 1_000_000)),
    ("claude-opus-5", lim(300_000, 1_000_000)),
    ("claude-opus-4-8", lim(300_000, 1_000_000)),
    ("claude-sonnet", lim(200_000, 1_000_000)),
    ("claude-opus", lim(200_000, 1_000_000)),
    ("claude-fable", lim(300_000, 1_000_000)),
    ("claude-haiku", lim(200_000, 0)),
    ("claude-haiku-5", lim(300_000, 1_000_000)),
    ("gpt-6", lim(272_000, 1_000_000)),
    ("gpt-5-6", lim(272_000, 1_000_000)),
    ("gpt-5-5", lim(272_000, 1_000_000)),
    ("gpt-5-4-mini", lim(272_000, 0)),
    ("gpt-5-4-nano", lim(272_000, 0)),
    ("gpt-5-4", lim(272_000, 1_000_000)),
    ("gpt-5-3", lim(272_000, 0)),
    ("gpt-5-2", lim(272_000, 0)),
    ("gpt-5-1", lim(272_000, 0)),
    ("gpt-5", lim(272_000, 0)),
    ("gemini-helium", lim(300_000, 1_000_000)),
    ("gemini-4", lim(200_000, 1_000_000)),
    ("gemini-3-8", lim(200_000, 1_000_000)),
    ("gemini-3-1", lim(200_000, 1_000_000)),
    ("gemini-3-flash", lim(200_000, 1_000_000)),
    ("gemini", lim(1_000_000, 0)),
    ("kimi-k3", lim(200_000, 1_000_000)),
    ("kimi", lim(200_000, 1_000_000)),
    ("glm-5-3", lim(1_000_000, 0)),
    ("glm", lim(200_000, 0)),
    ("muse", lim(300_000, 1_000_000)),
    ("auto", lim(200_000, 0)),
];

/// When no prefix matches.
const DEFAULT_CONTEXT_WINDOW: i64 = 200_000;

fn normalize_model_id(id: &str) -> String {
    id.trim().to_lowercase().replace('.', "-")
}

/// The context limits for a bare Cursor model id; unknown ids get 200k.
pub fn limits_for(model_id: &str) -> ContextLimits {
    let m = normalize_model_id(model_id);
    if m.is_empty() {
        return lim(DEFAULT_CONTEXT_WINDOW, 0);
    }
    CONTEXT_WINDOWS
        .iter()
        .filter(|(p, _)| m.starts_with(p))
        .max_by_key(|(p, _)| p.len())
        .map_or(lim(DEFAULT_CONTEXT_WINDOW, 0), |(_, l)| *l)
}

/// The default (non-expanded) window.
pub fn base_context_window(model_id: &str) -> i64 {
    let l = limits_for(model_id);
    if l.base > 0 {
        l.base
    } else {
        DEFAULT_CONTEXT_WINDOW
    }
}

/// Picker order inside the Cursor group: house models (Composer / Auto /
/// Grok) first, then the lab that trained the rest.
pub fn vendor(model_id: &str) -> &'static str {
    let n = normalize_model_id(model_id);
    let has = |p: &str| n.starts_with(p);
    if has("composer") || has("auto") || has("grok") {
        "Cursor"
    } else if has("claude") {
        "Anthropic"
    } else if has("gpt") || has("o1") || has("o3") || has("o4") {
        "OpenAI"
    } else if has("gemini") {
        "Google"
    } else if has("kimi") {
        "Moonshot"
    } else if has("glm") {
        "Zhipu"
    } else {
        "Other"
    }
}

/// The order vendors appear in the model picker.
pub const VENDOR_ORDER: &[&str] = &[
    "Cursor",
    "Anthropic",
    "OpenAI",
    "Google",
    "Moonshot",
    "Zhipu",
    "Other",
];

/// The context limit of a Cursor turn: an explicit `context` flag ("1m",
/// "200k", authoritative because the options come from ListModels), else Max
/// Mode → the model's max, else the model's base, else 200k.
pub fn resolve_context_window(model: &str, flags: &Flags) -> i64 {
    let n = parse_context_flag(flags.get("context").map_or("", String::as_str));
    if n > 0 {
        return n;
    }
    let l = limits_for(model);
    if max_mode_enabled(flags) && l.max > 0 {
        return l.max;
    }
    if l.base > 0 {
        return l.base;
    }
    200_000
}

fn max_mode_enabled(flags: &Flags) -> bool {
    let get = |k: &str| flags.get(k).map_or("", |v| v.trim());
    if matches!(
        get("maxMode").to_lowercase().as_str(),
        "true" | "on" | "1" | "max"
    ) {
        return true;
    }
    get("max").eq_ignore_ascii_case("true")
}

/// "1m", "200k", "300000", …; 0 when unparseable.
pub fn parse_context_flag(s: &str) -> i64 {
    let s = s.trim().to_lowercase();
    if s.is_empty() {
        return 0;
    }
    let (num, mult) = if let Some(n) = s.strip_suffix('m') {
        (n, 1_000_000.0)
    } else if let Some(n) = s.strip_suffix('k') {
        (n, 1_000.0)
    } else {
        (s.as_str(), 1.0)
    };
    let num = num.trim();
    if num.is_empty() {
        return 0;
    }
    match num.parse::<f64>() {
        Ok(f) if f > 0.0 => (f * mult) as i64,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_for_documented_models() {
        for (id, base, max) in [
            ("composer-2.5", 200_000, 0),
            ("grok-4.7", 256_000, 500_000),
            ("grok-4.7-long", 500_000, 0),
            ("grok-4.6", 256_000, 0),
            ("grok-4.5", 256_000, 0),
            ("claude-sonnet-5", 200_000, 1_000_000),
            ("claude-opus-5", 300_000, 1_000_000),
            ("claude-opus-5-fast", 300_000, 1_000_000),
            ("claude-opus-5-6", 300_000, 1_000_000),
            ("claude-sonnet-5-5", 200_000, 1_000_000),
            ("claude-sonnet-5-6", 300_000, 1_000_000),
            ("claude-haiku-5-5", 300_000, 1_000_000),
            ("claude-haiku-4-5", 200_000, 0),
            ("claude-fable-5", 300_000, 1_000_000),
            ("claude-fable-5-2", 300_000, 1_000_000),
            ("gemini-3.1-pro", 200_000, 1_000_000),
            ("gemini-3-1-pro", 200_000, 1_000_000),
            ("gemini-4-argon", 200_000, 1_000_000),
            ("gemini-helium", 300_000, 1_000_000),
            ("muse-wonder", 300_000, 1_000_000),
            ("glm-5.3", 1_000_000, 0),
            ("gpt-6-luna", 272_000, 1_000_000),
            ("gpt-6.3-astra", 272_000, 1_000_000),
            ("gemini-3.6-flash", 1_000_000, 0),
            ("gpt-5.6-sol", 272_000, 1_000_000),
            ("gpt-5.6-sol-fast", 272_000, 1_000_000),
            ("gpt-5.6-terra", 272_000, 1_000_000),
            ("gpt-5.6-luna", 272_000, 1_000_000),
            ("gpt-5.5", 272_000, 1_000_000),
            ("gpt-5.4", 272_000, 1_000_000),
            ("gpt-5.4-mini", 272_000, 0),
            ("gpt-5.2", 272_000, 0),
            ("claude-opus-4-8", 300_000, 1_000_000),
        ] {
            assert_eq!(limits_for(id), lim(base, max), "{id}");
        }
    }

    #[test]
    fn normalize() {
        assert_eq!(normalize_model_id("GPT-5.6-Sol"), "gpt-5-6-sol");
    }

    #[test]
    fn vendors() {
        for (id, want) in [
            ("composer-2.5", "Cursor"),
            ("auto-smart", "Cursor"),
            ("grok-4.6", "Cursor"),
            ("claude-opus-5", "Anthropic"),
            ("gpt-5.6-sol", "OpenAI"),
            ("o3", "OpenAI"),
            ("gemini-3.1-pro", "Google"),
            ("kimi-k2", "Moonshot"),
            ("glm-4.6", "Zhipu"),
            ("mystery-9", "Other"),
        ] {
            assert_eq!(vendor(id), want, "{id}");
        }
    }

    fn flags(kv: &[(&str, &str)]) -> Flags {
        kv.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect()
    }

    #[test]
    fn resolve_window() {
        for (model, f, want) in [
            ("composer-2.5", flags(&[]), 200_000),
            ("grok-4.7", flags(&[]), 256_000),
            ("grok-4.6", flags(&[]), 256_000),
            ("grok-4.5", flags(&[]), 256_000),
            ("claude-sonnet-5", flags(&[]), 200_000),
            ("claude-sonnet-5", flags(&[("context", "1m")]), 1_000_000),
            ("claude-opus-5", flags(&[]), 300_000),
            ("claude-opus-5", flags(&[("maxMode", "true")]), 1_000_000),
            ("gpt-5.6-sol", flags(&[]), 272_000),
            ("gpt-5.6-sol", flags(&[("context", "1m")]), 1_000_000),
            ("gpt-5.6-terra", flags(&[]), 272_000),
            ("gpt-5.6-terra", flags(&[("maxMode", "true")]), 1_000_000),
            ("gpt-5.6-luna", flags(&[("maxMode", "true")]), 1_000_000),
            ("gpt-5.4-mini", flags(&[("context", "1m")]), 1_000_000),
            ("gemini-3.1-pro", flags(&[]), 200_000),
            ("gemini-3.1-pro", flags(&[("maxMode", "true")]), 1_000_000),
            ("gemini-3.6-flash", flags(&[]), 1_000_000),
            ("composer-2.5", flags(&[("maxMode", "true")]), 200_000),
            ("grok-4.7", flags(&[("maxMode", "true")]), 500_000),
            ("grok-4.6", flags(&[("maxMode", "true")]), 256_000),
            ("grok-4.5", flags(&[("maxMode", "true")]), 256_000),
            ("brand-new-model-9", flags(&[]), 200_000),
            ("brand-new-model-9", flags(&[("context", "1m")]), 1_000_000),
        ] {
            assert_eq!(resolve_context_window(model, &f), want, "{model} {f:?}");
        }
    }

    #[test]
    fn parse_flag() {
        for (input, want) in [
            ("", 0),
            ("272k", 272_000),
            ("1m", 1_000_000),
            ("1.0M", 1_000_000),
            ("200k", 200_000),
            ("300K", 300_000),
            ("200000", 200_000),
            ("garbage", 0),
        ] {
            assert_eq!(parse_context_flag(input), want, "{input}");
        }
    }
}
