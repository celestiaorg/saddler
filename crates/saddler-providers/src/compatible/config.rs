//! User-defined OpenAI-compatible endpoints driven via
//! `POST {api_root}/responses` or `POST {api_root}/chat/completions` (see
//! [`CompatibleProvider::base_url`]).
//! Each has its own slug (the ModelRef provider prefix), models, and flag
//! dimensions.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

/// Slugs of saddler's other harnesses. "openai" is allowed: users add it as
/// a compatible endpoint.
const RESERVED_PROVIDER_SLUGS: [&str; 5] = [
    saddler_core::catalog::PROVIDER_CLAUDE_CODE,
    saddler_core::catalog::PROVIDER_CODEX,
    "antigravity",
    "opencode",
    "grok",
];

/// Allowlisted JSON paths a CompatibleFlagDim.wire may set on the Responses
/// body.
const RESPONSES_WIRES: [&str; 5] = [
    "reasoning.effort",
    "reasoning.summary",
    "text.verbosity",
    "temperature",
    "max_output_tokens",
];

/// Allowlisted JSON paths on the Chat Completions body.
const CHAT_WIRES: [&str; 5] = [
    "reasoning_effort",
    "verbosity",
    "temperature",
    "max_tokens",
    "max_completion_tokens",
];

/// The wire API an endpoint speaks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompatibleApi {
    /// `POST {api_root}/responses`.
    #[default]
    Responses,
    /// `POST {api_root}/chat/completions`.
    ChatCompletions,
}

impl CompatibleApi {
    /// The request path under the API root.
    pub fn path(self) -> &'static str {
        match self {
            Self::Responses => "/responses",
            Self::ChatCompletions => "/chat/completions",
        }
    }

    /// The prefix of this API's error messages.
    pub fn label(self) -> &'static str {
        match self {
            Self::Responses => "responses",
            Self::ChatCompletions => "chat completions",
        }
    }

    /// Whether a flag wire applies to this API's request body.
    pub fn accepts_wire(self, path: &str) -> bool {
        let path = path.trim();
        match self {
            Self::Responses => RESPONSES_WIRES.contains(&path),
            Self::ChatCompletions => CHAT_WIRES.contains(&path),
        }
    }
}

/// One user-defined OpenAI-compatible LLM endpoint.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CompatibleProvider {
    /// The provider slug: lowercase kebab-case, not a built-in provider's id
    /// (`claude-code`, `codex`, `opencode`, ...). It is
    /// [`saddler_core::Provider::id`] and the `<provider>/` prefix of model
    /// refs.
    pub id: String,
    /// The display name ([`saddler_core::Provider::label`]); empty uses `id`.
    pub name: String,
    /// The server root or the full API root. A URL without a path
    /// (`https://api.openai.com`, `http://localhost:1234`) gets `/v1`
    /// appended; a URL with one is the API root as given
    /// (`https://api.openai.com/v1`,
    /// `https://generativelanguage.googleapis.com/v1beta/openai`, Azure's
    /// `https://<resource>.openai.azure.com/openai/v1`). Requests go to
    /// `{api_root}/responses`, `/chat/completions` and `/models`. Trailing
    /// slashes are ignored.
    pub base_url: String,
    /// Sent as `Authorization: Bearer <key>`; empty for local servers that need
    /// none.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub api_key: String,
    /// Extra headers on every request (OpenRouter's `HTTP-Referer`, an org
    /// header). Never log them.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_headers: BTreeMap<String, String>,
    /// Which wire API turns use. Default: Responses.
    #[serde(skip_serializing_if = "is_default")]
    pub api: CompatibleApi,
    /// Empty means the server's `/v1/models` list.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<CompatibleModel>,
}

/// One model the user declared this endpoint supports.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CompatibleModel {
    /// The model id the server expects.
    pub id: String,
    /// The picker label; empty uses `id`.
    pub label: String,
    /// The model's context window in tokens, for the context meter; 0 =
    /// unknown.
    #[serde(skip_serializing_if = "is_zero")]
    pub context_window: i64,
    /// Picker axes, each written into the request body at its `wire` path. Only
    /// declared models carry flags; models listed by `/v1/models` have none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub flags: Vec<CompatibleFlagDim>,
}

/// One picker axis on a compatible model, mapped onto a request field via
/// Wire (e.g. "reasoning.effort" for Responses, "reasoning_effort" for Chat
/// Completions).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompatibleFlagDim {
    /// The [`saddler_core::Flags`] key (`effort`).
    pub id: String,
    /// The picker heading.
    pub label: String,
    /// The request-body JSON path the selected value is written to. Must be on
    /// the selected API's allowlist ([`CompatibleApi::accepts_wire`]); empty
    /// sets nothing.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub wire: String,
    /// The values, in display order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<CompatibleFlagOption>,
}

/// One selectable value inside a CompatibleFlagDim.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompatibleFlagOption {
    /// The value written to the wire (numbers for `temperature` and the token
    /// caps).
    pub value: String,
    /// The picker text.
    pub label: String,
    /// Preselected in the picker. The harness does not apply defaults itself:
    /// send them in [`saddler_core::TurnRequest::flags`]
    /// ([`saddler_core::catalog::default_flags_from_dims`] over
    /// [`saddler_core::Provider::models`]).
    #[serde(skip_serializing_if = "is_false")]
    pub default: bool,
}

/// Why a compatible provider was rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CompatibleError {
    /// `id` is not lowercase kebab-case.
    #[error("compatible provider id {0:?} must be kebab-case (a-z, digits, hyphen)")]
    InvalidId(String),
    /// `id` is a built-in provider's.
    #[error("compatible provider id {0:?} is reserved")]
    ReservedId(String),
    /// Two providers in one list share an id.
    #[error("duplicate compatible provider {0:?}")]
    DuplicateProvider(String),
    /// `base_url` is blank.
    #[error("base URL is required")]
    MissingBaseUrl,
    /// `base_url` does not parse as a URL with a host.
    #[error("invalid base URL {0:?}")]
    InvalidBaseUrl(String),
    /// `base_url` is not http or https.
    #[error("base URL must be http or https")]
    BaseUrlScheme,
    /// Two models of one provider share an id.
    #[error("compatible provider {provider:?}: duplicate model id {model:?}")]
    DuplicateModel {
        /// The provider id.
        provider: String,
        /// The repeated model id.
        model: String,
    },
    /// Two flag dimensions of one model share an id.
    #[error("compatible provider {provider:?}: duplicate flag id {flag:?}")]
    DuplicateFlag {
        /// The provider id.
        provider: String,
        /// The repeated flag id.
        flag: String,
    },
    /// Two options of one flag dimension share a value.
    #[error("compatible provider {provider:?}: flag {flag:?}: duplicate flag option {option:?}")]
    DuplicateFlagOption {
        /// The provider id.
        provider: String,
        /// The flag id.
        flag: String,
        /// The repeated option value.
        option: String,
    },
}

/// Reports whether path is an allowlisted JSON path of either API (empty is
/// allowed: no wire). Each request applies only its own API's wires, so
/// switching an endpoint's API keeps the other set.
pub fn valid_compatible_wire(path: &str) -> bool {
    path.trim().is_empty()
        || CompatibleApi::Responses.accepts_wire(path)
        || CompatibleApi::ChatCompletions.accepts_wire(path)
}

/// Stock flag dimensions for a provider editor. Unknown names yield no
/// flags.
pub fn compatible_flag_preset(name: &str) -> Vec<CompatibleFlagDim> {
    let opt = |value: &str, label: &str, default: bool| CompatibleFlagOption {
        value: value.to_owned(),
        label: label.to_owned(),
        default,
    };
    let effort = CompatibleFlagDim {
        id: "effort".into(),
        label: "Effort".into(),
        wire: "reasoning.effort".into(),
        options: vec![
            opt("none", "None", false),
            opt("low", "Low", false),
            opt("medium", "Medium", true),
            opt("high", "High", false),
            opt("xhigh", "Extra High", false),
        ],
    };
    let verbosity = CompatibleFlagDim {
        id: "verbosity".into(),
        label: "Verbosity".into(),
        wire: "text.verbosity".into(),
        options: vec![
            opt("low", "Low", false),
            opt("medium", "Medium", true),
            opt("high", "High", false),
        ],
    };
    let chat_effort = CompatibleFlagDim {
        wire: "reasoning_effort".into(),
        ..effort.clone()
    };
    let chat_verbosity = CompatibleFlagDim {
        wire: "verbosity".into(),
        ..verbosity.clone()
    };
    match name.trim().to_lowercase().as_str() {
        "openai" | "openai-reasoning" | "reasoning" => vec![effort, verbosity],
        "effort" => vec![effort],
        "openai-chat" => vec![chat_effort, chat_verbosity],
        "chat-effort" => vec![chat_effort],
        _ => Vec::new(),
    }
}

impl CompatibleProvider {
    /// Whether the provider has a base URL. An API key is optional (local
    /// servers) and so are models (the server lists them).
    pub fn configured(&self) -> bool {
        !self.base_url.trim().is_empty()
    }

    /// The declared model with this id.
    pub fn model_by_id(&self, id: &str) -> Option<&CompatibleModel> {
        let id = id.trim();
        self.models.iter().find(|m| m.id == id)
    }
}

/// The first validation error, without omitting any provider, so a bad edit
/// cannot drop a saved provider.
///
/// # Errors
///
/// The [`CompatibleError`] of the first provider that fails
/// [`normalize_compatible_provider`].
pub fn validate_compatible_providers(
    providers: &[CompatibleProvider],
) -> Result<(), CompatibleError> {
    let mut seen = HashSet::new();
    for p in providers {
        let np = normalize_compatible_provider(p.clone(), &seen)?;
        seen.insert(np.id);
    }
    Ok(())
}

/// Canonicalizes one provider: lower-case trimmed id, Name defaulting to the
/// id, base URL without a trailing slash, invalid extra-header keys dropped,
/// models/flags/options trimmed and deduped. `seen` holds ids already
/// accepted in this slice (duplicates are rejected).
///
/// # Errors
///
/// A [`CompatibleError`] for a bad or duplicate id, a missing base URL, or
/// an invalid model, flag or option.
pub fn normalize_compatible_provider(
    mut p: CompatibleProvider,
    seen: &HashSet<String>,
) -> Result<CompatibleProvider, CompatibleError> {
    p.id = p.id.trim().to_lowercase();
    if !kebab_slug(&p.id, 47) {
        return Err(CompatibleError::InvalidId(p.id));
    }
    if RESERVED_PROVIDER_SLUGS.contains(&p.id.as_str()) {
        return Err(CompatibleError::ReservedId(p.id));
    }
    if seen.contains(&p.id) {
        return Err(CompatibleError::DuplicateProvider(p.id));
    }
    p.name = p.name.trim().to_owned();
    if p.name.is_empty() {
        p.name = p.id.clone();
    }
    p.base_url = normalize_base_url(&p.base_url)?;
    p.api_key = p.api_key.trim().to_owned();
    p.extra_headers = clean_extra_headers(&p.extra_headers);
    unique_model_ids(&p.id, &p.models)?;
    unique_flags(&p.id, &p.models)?;
    p.models = normalize_models(std::mem::take(&mut p.models));
    Ok(p)
}

fn normalize_base_url(raw: &str) -> Result<String, CompatibleError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(CompatibleError::MissingBaseUrl);
    }
    let raw = raw.trim_end_matches('/');
    let url = reqwest::Url::parse(raw)
        .ok()
        .filter(|u| u.host_str().is_some_and(|h| !h.is_empty()))
        .ok_or_else(|| CompatibleError::InvalidBaseUrl(raw.to_owned()))?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(CompatibleError::BaseUrlScheme);
    }
    Ok(raw.to_owned())
}

fn kebab_slug(s: &str, max_rest: usize) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= max_rest + 1
        && b[0].is_ascii_lowercase()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

fn clean_extra_headers(headers: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    headers
        .iter()
        .filter_map(|(k, v)| {
            let k = k.trim();
            if k.is_empty() || k.contains([' ', '\t', '\r', '\n', ':']) {
                return None;
            }
            Some((k.to_owned(), v.trim().to_owned()))
        })
        .collect()
}

fn unique_model_ids(provider: &str, models: &[CompatibleModel]) -> Result<(), CompatibleError> {
    let mut seen = HashSet::new();
    for m in models {
        let id = m.id.trim();
        if !id.is_empty() && !seen.insert(id) {
            return Err(CompatibleError::DuplicateModel {
                provider: provider.to_owned(),
                model: id.to_owned(),
            });
        }
    }
    Ok(())
}

fn unique_flags(provider: &str, models: &[CompatibleModel]) -> Result<(), CompatibleError> {
    for m in models {
        let mut seen = HashSet::new();
        for d in &m.flags {
            let id = d.id.trim();
            if id.is_empty() {
                continue;
            }
            if !seen.insert(id) {
                return Err(CompatibleError::DuplicateFlag {
                    provider: provider.to_owned(),
                    flag: id.to_owned(),
                });
            }
            let mut values = HashSet::new();
            for o in &d.options {
                let v = o.value.trim();
                if !v.is_empty() && !values.insert(v) {
                    return Err(CompatibleError::DuplicateFlagOption {
                        provider: provider.to_owned(),
                        flag: id.to_owned(),
                        option: v.to_owned(),
                    });
                }
            }
        }
    }
    Ok(())
}

fn normalize_models(models: Vec<CompatibleModel>) -> Vec<CompatibleModel> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(models.len());
    for mut m in models {
        m.id = m.id.trim().to_owned();
        if m.id.is_empty() || !seen.insert(m.id.clone()) {
            continue;
        }
        m.label = m.label.trim().to_owned();
        if m.label.is_empty() {
            m.label = m.id.clone();
        }
        m.context_window = m.context_window.max(0);
        m.flags = normalize_flags(std::mem::take(&mut m.flags));
        out.push(m);
    }
    out
}

fn normalize_flags(flags: Vec<CompatibleFlagDim>) -> Vec<CompatibleFlagDim> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(flags.len());
    for mut d in flags {
        d.id = d.id.trim().to_owned();
        if d.id.is_empty() || !seen.insert(d.id.clone()) {
            continue;
        }
        d.label = d.label.trim().to_owned();
        if d.label.is_empty() {
            d.label = d.id.clone();
        }
        d.wire = d.wire.trim().to_owned();
        if !valid_compatible_wire(&d.wire) {
            d.wire.clear();
        }
        d.options = normalize_flag_options(std::mem::take(&mut d.options));
        out.push(d);
    }
    out
}

fn normalize_flag_options(options: Vec<CompatibleFlagOption>) -> Vec<CompatibleFlagOption> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(options.len());
    for mut o in options {
        o.value = o.value.trim().to_owned();
        if o.value.is_empty() || !seen.insert(o.value.clone()) {
            continue;
        }
        o.label = o.label.trim().to_owned();
        if o.label.is_empty() {
            o.label = o.value.clone();
        }
        out.push(o);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(id: &str) -> CompatibleModel {
        CompatibleModel {
            id: id.into(),
            ..Default::default()
        }
    }

    fn provider(id: &str, base: &str, models: Vec<CompatibleModel>) -> CompatibleProvider {
        CompatibleProvider {
            id: id.into(),
            base_url: base.into(),
            models,
            ..Default::default()
        }
    }

    fn opt(value: &str, label: &str, default: bool) -> CompatibleFlagOption {
        CompatibleFlagOption {
            value: value.into(),
            label: label.into(),
            default,
        }
    }

    fn dim(
        id: &str,
        label: &str,
        wire: &str,
        options: Vec<CompatibleFlagOption>,
    ) -> CompatibleFlagDim {
        CompatibleFlagDim {
            id: id.into(),
            label: label.into(),
            wire: wire.into(),
            options,
        }
    }

    #[test]
    fn normalize_provider() {
        let p = normalize_compatible_provider(
            CompatibleProvider {
                models: vec![CompatibleModel {
                    label: "GPT-5".into(),
                    ..model("gpt-5")
                }],
                ..provider(" OpenAI ", "https://api.openai.com/", vec![])
            },
            &HashSet::new(),
        )
        .unwrap();
        assert_eq!(p.id, "openai");
        assert_eq!(p.name, "openai");
        assert_eq!(p.base_url, "https://api.openai.com");
    }

    #[test]
    fn normalize_provider_cleans_everything() {
        let p = normalize_compatible_provider(
            CompatibleProvider {
                name: "  Local  ".into(),
                api_key: " k ".into(),
                extra_headers: [
                    (" X-A ".to_string(), " 1 ".to_string()),
                    ("Bad Key".to_string(), "x".to_string()),
                    ("a:b".to_string(), "x".to_string()),
                    ("  ".to_string(), "x".to_string()),
                ]
                .into_iter()
                .collect(),
                ..provider(
                    "local",
                    "http://localhost:11434//",
                    vec![
                        CompatibleModel {
                            context_window: -5,
                            flags: vec![
                                dim(
                                    " e ",
                                    "",
                                    "tools.foo",
                                    vec![opt(" low ", "", false), opt("", "x", false)],
                                ),
                                dim("", "skip", "", vec![]),
                            ],
                            ..model(" m1 ")
                        },
                        model(""),
                    ],
                )
            },
            &HashSet::new(),
        )
        .unwrap();
        assert_eq!(p.name, "Local");
        assert_eq!(p.api_key, "k");
        assert_eq!(p.base_url, "http://localhost:11434");
        assert_eq!(
            p.extra_headers,
            [("X-A".to_string(), "1".to_string())]
                .into_iter()
                .collect::<BTreeMap<_, _>>()
        );
        assert_eq!(p.models.len(), 1);
        let m = &p.models[0];
        assert_eq!(
            (m.id.as_str(), m.label.as_str(), m.context_window),
            ("m1", "m1", 0)
        );
        assert_eq!(
            m.flags,
            vec![dim("e", "e", "", vec![opt("low", "low", false)])]
        );
    }

    #[test]
    fn normalize_provider_rejections() {
        let none = HashSet::new();
        let models = || vec![model("x")];
        assert_eq!(
            normalize_compatible_provider(
                provider("claude-code", "https://example.com", models()),
                &none
            ),
            Err(CompatibleError::ReservedId("claude-code".into()))
        );
        let seen: HashSet<String> = ["openai".to_string()].into_iter().collect();
        assert_eq!(
            normalize_compatible_provider(
                provider("openai", "https://api.openai.com", models()),
                &seen
            ),
            Err(CompatibleError::DuplicateProvider("openai".into()))
        );
        assert_eq!(
            normalize_compatible_provider(provider("Bad_Id", "https://x", models()), &none),
            Err(CompatibleError::InvalidId("bad_id".into()))
        );
        assert_eq!(
            normalize_compatible_provider(provider(&"a".repeat(49), "https://x", models()), &none),
            Err(CompatibleError::InvalidId("a".repeat(49)))
        );
        assert!(
            normalize_compatible_provider(provider(&"a".repeat(48), "https://x", models()), &none)
                .is_ok()
        );
        assert_eq!(
            normalize_compatible_provider(provider("p", "  ", models()), &none),
            Err(CompatibleError::MissingBaseUrl)
        );
        assert_eq!(
            normalize_compatible_provider(provider("p", "localhost:8080", models()), &none),
            Err(CompatibleError::InvalidBaseUrl("localhost:8080".into()))
        );
        assert_eq!(
            normalize_compatible_provider(provider("p", "ftp://x/", models()), &none),
            Err(CompatibleError::BaseUrlScheme)
        );
        assert_eq!(
            normalize_compatible_provider(provider("p", "https://", models()), &none),
            Err(CompatibleError::InvalidBaseUrl("https:".into()))
        );
        assert!(
            normalize_compatible_provider(provider("p", "http://[::1]:8080/", models()), &none)
                .is_ok()
        );
        assert!(
            normalize_compatible_provider(provider("p", "https://x", vec![model(" ")]), &none)
                .is_ok_and(|p| p.models.is_empty()),
            "models are optional: the server lists them"
        );
    }

    #[test]
    fn lookup() {
        let p = provider("openai", "https://api.openai.com", vec![model("gpt-5")]);
        assert!(p.configured());
        assert_eq!(p.model_by_id(" gpt-5 ").unwrap().id, "gpt-5");
        assert!(p.model_by_id("nope").is_none());
        assert!(!CompatibleProvider::default().configured());
        assert!(provider("p", "https://x", vec![]).configured());
    }

    #[test]
    fn flag_preset() {
        let dims = compatible_flag_preset("openai");
        assert_eq!(dims.len(), 2);
        assert_eq!(
            (dims[0].wire.as_str(), dims[1].wire.as_str()),
            ("reasoning.effort", "text.verbosity")
        );
        assert_eq!(compatible_flag_preset(" Effort ").len(), 1);
        let chat = compatible_flag_preset("openai-chat");
        assert_eq!(
            (chat[0].wire.as_str(), chat[1].wire.as_str()),
            ("reasoning_effort", "verbosity")
        );
        assert_eq!(compatible_flag_preset("chat-effort").len(), 1);
        assert!(compatible_flag_preset("none").is_empty());
    }

    #[test]
    fn wire_allowlist() {
        assert!(valid_compatible_wire("reasoning.effort") && valid_compatible_wire(""));
        assert!(valid_compatible_wire(" max_output_tokens "));
        assert!(!valid_compatible_wire("tools.foo"));
        assert!(
            valid_compatible_wire("max_completion_tokens") && valid_compatible_wire("verbosity")
        );
        let chat = CompatibleApi::ChatCompletions;
        assert!(chat.accepts_wire("reasoning_effort") && !chat.accepts_wire("reasoning.effort"));
        assert!(!CompatibleApi::Responses.accepts_wire("max_tokens"));
    }

    #[test]
    fn api_serde() {
        let p: CompatibleProvider =
            serde_json::from_str(r#"{"id":"x","api":"chat_completions"}"#).unwrap();
        assert_eq!(p.api, CompatibleApi::ChatCompletions);
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v["api"], "chat_completions");
        let v = serde_json::to_value(CompatibleProvider::default()).unwrap();
        assert!(v.get("api").is_none(), "Responses stays implicit");
        assert_eq!(CompatibleApi::ChatCompletions.path(), "/chat/completions");
    }

    #[test]
    fn validate_rejects_empty_url_and_duplicates() {
        assert!(
            validate_compatible_providers(&[provider("openai", "", vec![model("gpt-5")])]).is_err()
        );
        let dup_models = provider(
            "openai",
            "https://api.openai.com",
            vec![
                CompatibleModel {
                    label: "GPT-5".into(),
                    context_window: 128000,
                    ..model("gpt-5")
                },
                CompatibleModel {
                    label: "Also GPT-5".into(),
                    context_window: 64000,
                    ..model(" gpt-5 ")
                },
            ],
        );
        assert_eq!(
            validate_compatible_providers(&[dup_models]),
            Err(CompatibleError::DuplicateModel {
                provider: "openai".into(),
                model: "gpt-5".into()
            })
        );
        let dup_flags = provider(
            "openai",
            "https://api.openai.com",
            vec![CompatibleModel {
                flags: vec![
                    dim(
                        "effort",
                        "Effort",
                        "reasoning.effort",
                        vec![opt("low", "", false)],
                    ),
                    dim(
                        "effort",
                        "Clobber",
                        "text.verbosity",
                        vec![opt("high", "", true)],
                    ),
                ],
                ..model("gpt-5")
            }],
        );
        assert!(matches!(
            validate_compatible_providers(&[dup_flags]),
            Err(CompatibleError::DuplicateFlag { .. })
        ));
        let dup_options = provider(
            "openai",
            "https://api.openai.com",
            vec![CompatibleModel {
                flags: vec![dim(
                    "effort",
                    "Effort",
                    "reasoning.effort",
                    vec![
                        opt("low", "Low", false),
                        opt("medium", "Medium", true),
                        opt("low", "Also low", false),
                    ],
                )],
                ..model("gpt-5")
            }],
        );
        let err = validate_compatible_providers(&[dup_options]).unwrap_err();
        assert_eq!(
            err.to_string(),
            r#"compatible provider "openai": flag "effort": duplicate flag option "low""#
        );
        let dup_providers = [
            provider("a", "https://a", vec![model("m")]),
            provider(" A ", "https://a", vec![model("m")]),
        ];
        assert_eq!(
            validate_compatible_providers(&dup_providers),
            Err(CompatibleError::DuplicateProvider("a".into()))
        );
    }
}
