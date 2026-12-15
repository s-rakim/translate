//! Optional Claude add-on: polishes each finished sentence and lists likely
//! mistakes in what was typed.
//!
//! Google's translation is still typed instantly while you type. When a
//! sentence is finished, Claude gets the sentence, Google's translation of it
//! and a little earlier text for context, and answers with JSON (structured
//! outputs): a better translation if one is needed, and the mistakes it saw.
//! The Messages API is called over HTTPS directly (Rust has no official SDK).

use crate::translators::{make_client, split_whitespace};
use crate::workers::Workers;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const API_URL: &str = "https://api.anthropic.com/v1/messages";
pub const MODELS_URL: &str = "https://api.anthropic.com/v1/models?limit=1";
pub const API_VERSION: &str = "2026-10-21";
/// Lets the API re-run a declined request on another model (Opus/Sonnet only).
pub const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";

const SYSTEM_PROMPT: &str = "\
You polish live translations. Someone is typing in one language, and an app types the \
translation into another app as they go. For each finished sentence you get the sentence, \
a machine translation of it (the draft) and some earlier text for context.

Return two things:
- translation: the best translation of the sentence into the target language. Keep the draft \
when it is already correct and natural; otherwise fix it. Keep the meaning, tone, register, \
names, numbers, emoji and formatting of the sentence. If the sentence has a typo or a grammar \
mistake, translate what the writer clearly meant. Translate only the sentence, not the earlier \
text, and add nothing else: no quotes, notes or alternatives.
- issues: clear mistakes in the sentence itself that the writer may want to fix: spelling, \
grammar, punctuation or a wrong word. For each one, copy the exact wrong text from the \
sentence into original, put the corrected text in suggestion, and add a short note (under 12 \
words) written in English. Do not report style preferences. Use an empty list when there are \
no mistakes.";

fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "translation": {"type": "string"},
            "issues": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "original": {"type": "string"},
                        "suggestion": {"type": "string"},
                        "kind": {"type": "string", "enum": ["spelling", "grammar", "punctuation", "word choice"]},
                        "note": {"type": "string"}
                    },
                    "required": ["original", "suggestion", "kind", "note"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["translation", "issues"],
        "additionalProperties": false
    })
}

pub use crate::engine::Issue;

#[derive(Debug, Clone)]
pub struct PolishRequest {
    pub seg_id: u64,
    /// The segment's `applied_seq` when asked; a newer Google result voids the answer.
    pub token: u64,
    /// Exact segment source (surrounding spaces included).
    pub source: String,
    /// Google's translation of `source` (surrounding spaces included).
    pub draft: String,
    pub source_lang: String,
    pub target_lang: String,
    pub context_source: String,
    pub context_target: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Polished {
    /// Polished translation with the draft's surrounding spaces.
    pub translation: String,
    pub issues: Vec<Issue>,
    pub ms: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LlmError {
    pub message: String,
    /// Pause polishing for this many seconds.
    pub retry_after: f64,
    /// Polishing can't work until the key or model changes.
    pub fatal: bool,
}

impl LlmError {
    fn soft(message: impl Into<String>, retry_after: f64) -> Self {
        LlmError { message: message.into(), retry_after, fatal: false }
    }
    fn fatal(message: impl Into<String>) -> Self {
        LlmError { message: message.into(), retry_after: 0.0, fatal: true }
    }
}

pub fn model_supports_fallbacks(model: &str) -> bool {
    model.starts_with("claude-opus-") || model.starts_with("claude-sonnet-")
}

pub fn user_message(r: &PolishRequest, source_name: &str, target_name: &str) -> String {
    let (_, sentence, _) = split_whitespace(&r.source);
    let (_, draft, _) = split_whitespace(&r.draft);
    let mut out = format!("Source language: {source_name}\nTarget language: {target_name}\n\n");
    if !r.context_source.trim().is_empty() {
        out.push_str(&format!(
            "Earlier text, for context only (already translated):\n<earlier_source>\n{}\n</earlier_source>\n\
             <earlier_translation>\n{}\n</earlier_translation>\n\n",
            r.context_source.trim(),
            r.context_target.trim()
        ));
    }
    out.push_str(&format!("<sentence>\n{sentence}\n</sentence>\n<draft>\n{draft}\n</draft>"));
    out
}

pub fn request_body(model: &str, user: &str) -> Value {
    let mut body = json!({
        "model": model,
        "max_tokens": 4096,
        "system": SYSTEM_PROMPT,
        "messages": [{"role": "user", "content": user}],
        "output_config": {"effort": "low", "format": {"type": "json_schema", "schema": schema()}},
    });
    if model_supports_fallbacks(model) {
        body["fallbacks"] = json!("default");
    }
    body
}

/// Turn an API reply into a result, keeping the draft's surrounding spaces.
pub fn parse_reply(reply: &Value, draft: &str) -> Result<(String, Vec<Issue>), LlmError> {
    match reply.get("stop_reason").and_then(Value::as_str) {
        Some("refusal") => return Err(LlmError::soft("Claude declined this sentence; kept Google's translation", 0.0)),
        Some("max_tokens") => return Err(LlmError::soft("Claude's answer was cut off; kept Google's translation", 0.0)),
        _ => {}
    }
    let text = reply
        .get("content")
        .and_then(Value::as_array)
        .and_then(|blocks| {
            blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .next()
        })
        .ok_or_else(|| LlmError::soft("Unexpected reply from Claude", 0.0))?;
    let parsed: Value = serde_json::from_str(text).map_err(|_| LlmError::soft("Unexpected reply from Claude", 0.0))?;
    let translation = parsed
        .get("translation")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| LlmError::soft("Unexpected reply from Claude", 0.0))?;
    let issues = parsed
        .get("issues")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|i| {
                    let s = |k: &str| i.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
                    let issue = Issue { original: s("original"), suggestion: s("suggestion"), kind: s("kind"), note: s("note") };
                    (!issue.original.is_empty() && issue.original != issue.suggestion).then_some(issue)
                })
                .collect()
        })
        .unwrap_or_default();
    let (lead, _, trail) = split_whitespace(draft);
    Ok((format!("{lead}{translation}{trail}"), issues))
}

/// Error to show for an HTTP status (branching on status and error type,
/// never on the message text).
pub fn error_for_status(status: u16, body: &Value, model: &str, retry_after_header: Option<f64>) -> LlmError {
    let kind = body.get("error").and_then(|e| e.get("type")).and_then(Value::as_str).unwrap_or("");
    match status {
        401 => LlmError::fatal("Claude rejected the API key"),
        403 => LlmError::fatal(format!("This Claude API key can't use {model}")),
        404 => LlmError::fatal(format!("{model} isn't available to your Claude account")),
        413 => LlmError::soft("Sentence too long for Claude; kept Google's translation", 0.0),
        429 => LlmError::soft(
            "Claude rate limit or spend limit reached; pausing polishing",
            retry_after_header.unwrap_or(30.0).clamp(5.0, 600.0),
        ),
        500 | 529 => LlmError::soft("Claude is busy; kept Google's translation", 5.0),
        400 if kind == "invalid_request_error" => LlmError::soft("Claude couldn't process this request", 10.0),
        _ => LlmError::soft(format!("Claude returned HTTP {status}"), 5.0),
    }
}

pub type PolishCallback = Arc<dyn Fn(PolishRequest, Result<Polished, LlmError>) + Send + Sync>;

pub struct Claude {
    client: reqwest::blocking::Client,
    model: String,
    workers: Workers,
    on_done: PolishCallback,
}

impl Claude {
    pub fn new(api_key: &str, model: &str, on_done: PolishCallback) -> Self {
        let mut headers = reqwest::header::HeaderMap::new();
        if let Ok(v) = reqwest::header::HeaderValue::from_str(api_key.trim()) {
            headers.insert("x-api-key", v);
        }
        headers.insert("anthropic-version", reqwest::header::HeaderValue::from_static(API_VERSION));
        if model_supports_fallbacks(model) {
            headers.insert("anthropic-beta", reqwest::header::HeaderValue::from_static(FALLBACK_BETA));
        }
        Claude {
            client: make_client(headers, Duration::from_secs(25)),
            model: model.to_string(),
            workers: Workers::new(2, "claude"),
            on_done,
        }
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn polish(&self, req: PolishRequest, source_name: String, target_name: String) {
        let (client, model, on_done) = (self.client.clone(), self.model.clone(), self.on_done.clone());
        self.workers.submit(move || {
            let started = Instant::now();
            let result = call(&client, &model, &req, &source_name, &target_name).map(|(translation, issues)| Polished {
                translation,
                issues,
                ms: started.elapsed().as_secs_f64() * 1000.0,
            });
            on_done(req, result);
        });
    }

    /// Check that the key works and may use the chosen model (free: it only
    /// looks the model up). Also opens the connection.
    pub fn check_key(&self, on_result: Box<dyn FnOnce(Result<(), LlmError>) + Send>) {
        let (client, model) = (self.client.clone(), self.model.clone());
        self.workers.submit(move || {
            let url = format!("https://api.anthropic.com/v1/models/{model}");
            let result = match client.get(&url).send() {
                Err(_) => Err(LlmError::soft("Can't reach Claude right now; will keep trying", 5.0)),
                Ok(r) if r.status().is_success() => Ok(()),
                Ok(r) => {
                    let status = r.status().as_u16();
                    let retry = r
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.trim().parse::<f64>().ok());
                    let body: Value = r.json().unwrap_or(Value::Null);
                    Err(error_for_status(status, &body, &model, retry))
                }
            };
            on_result(result);
        });
    }

    /// Open the HTTPS connection ahead of time (listing models is free).
    pub fn warm(&self) {
        let client = self.client.clone();
        self.workers.submit(move || {
            let _ = client.get(MODELS_URL).send().and_then(|r| r.bytes());
        });
    }
}

fn call(
    client: &reqwest::blocking::Client,
    model: &str,
    req: &PolishRequest,
    source_name: &str,
    target_name: &str,
) -> Result<(String, Vec<Issue>), LlmError> {
    let body = serde_json::to_vec(&request_body(model, &user_message(req, source_name, target_name))).expect("json");
    let send = || client.post(API_URL).header("content-type", "application/json").body(body.clone()).send();
    let response = match send() {
        Err(e) if !e.is_timeout() && (e.is_connect() || e.is_request()) => send(), // one retry on a dropped connection
        other => other,
    }
    .map_err(|e| {
        if e.is_timeout() {
            LlmError::soft("Claude took too long; kept Google's translation", 0.0)
        } else {
            LlmError::soft("Can't reach Claude; kept Google's translation", 5.0)
        }
    })?;
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<f64>().ok());
    let reply: Value = response.json().unwrap_or(Value::Null);
    if status != 200 {
        return Err(error_for_status(status, &reply, model, retry_after));
    }
    parse_reply(&reply, &req.draft)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req() -> PolishRequest {
        PolishRequest {
            seg_id: 1,
            token: 3,
            source: "I has a dog. ".into(),
            draft: "Tengo un perro. ".into(),
            source_lang: "en".into(),
            target_lang: "es".into(),
            context_source: "".into(),
            context_target: "".into(),
        }
    }

    #[test]
    fn body_uses_structured_output_low_effort_and_fallbacks_where_supported() {
        let body = request_body("claude-opus-5-5", "hi");
        assert_eq!(body["output_config"]["effort"], "low");
        assert_eq!(body["output_config"]["format"]["type"], "json_schema");
        assert_eq!(body["fallbacks"], "default");
        assert!(body.get("temperature").is_none() && body.get("thinking").is_none());
        let haiku = request_body("claude-haiku-5-5", "hi");
        assert!(haiku.get("fallbacks").is_none()); // Haiku 5.5 rejects fallbacks
    }

    #[test]
    fn user_message_trims_and_adds_context_only_when_present() {
        let m = user_message(&req(), "English", "Spanish");
        assert!(m.contains("<sentence>\nI has a dog.\n</sentence>"));
        assert!(m.contains("<draft>\nTengo un perro.\n</draft>"));
        assert!(!m.contains("earlier_source"));
        let mut r = req();
        r.context_source = "Hello. ".into();
        r.context_target = "Hola. ".into();
        assert!(user_message(&r, "English", "Spanish").contains("<earlier_source>\nHello.\n</earlier_source>"));
    }

    #[test]
    fn parse_reply_keeps_draft_spacing_and_reads_issues() {
        let reply = json!({
            "stop_reason": "end_turn",
            "content": [{"type": "text", "text": r#"{"translation": " Tengo un perro.", "issues": [
                {"original": "has", "suggestion": "have", "kind": "grammar", "note": "Use 'have' with 'I'."},
                {"original": "", "suggestion": "x", "kind": "spelling", "note": "empty is dropped"}]}"#}]
        });
        let (t, issues) = parse_reply(&reply, "Tengo un perro. ").unwrap();
        assert_eq!(t, "Tengo un perro. ");
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].suggestion, "have");
    }

    #[test]
    fn parse_reply_handles_refusal_and_garbage() {
        let refusal = json!({"stop_reason": "refusal", "content": []});
        assert!(!parse_reply(&refusal, "x").unwrap_err().fatal);
        let garbage = json!({"stop_reason": "end_turn", "content": [{"type": "text", "text": "not json"}]});
        assert!(parse_reply(&garbage, "x").is_err());
    }

    #[test]
    fn status_errors() {
        let body = json!({"type": "error", "error": {"type": "authentication_error", "message": "x"}});
        assert!(error_for_status(401, &body, "m", None).fatal);
        let rl = error_for_status(429, &Value::Null, "m", Some(12.0));
        assert!(!rl.fatal && rl.retry_after == 12.0);
        assert_eq!(error_for_status(529, &Value::Null, "m", None).retry_after, 5.0);
    }
}
