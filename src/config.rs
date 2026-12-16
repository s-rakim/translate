//! Settings, saved as JSON in %APPDATA%\LiveTranslate\config.json.
//!
//! The file is shared with the earlier Python version, so its field names are
//! kept. API keys are stored encrypted with Windows DPAPI (readable only by
//! this Windows user); a plain-text key from the old version is read once and
//! saved encrypted from then on.

use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

pub const LLM_MODELS: &[(&str, &str)] = &[
    ("claude-opus-5-5", "Claude Opus 5.5 (best quality)"),
    ("claude-sonnet-5-5", "Claude Sonnet 5.5 (faster)"),
    ("claude-haiku-5-5", "Claude Haiku 5.5 (fastest)"),
];
pub const DEFAULT_LLM_MODEL: &str = "claude-opus-5-5";
pub const OPACITIES: &[f64] = &[0.6, 0.75, 0.92, 1.0];
pub const MIN_WIDTH: u32 = 400;
pub const MIN_HEIGHT: u32 = 150;

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub source_lang: String,
    pub target_lang: String,
    /// "google" or "deepl".
    pub backend: String,
    /// The DEEPL_API_KEY environment variable wins if set.
    pub deepl_api_key: String,
    /// Wait after a keystroke before translating.
    pub debounce_ms: u64,
    pub split_sentences: bool,
    /// Tiny request every 45 s, even while off, so the connection stays open.
    pub keep_connection_warm: bool,
    pub opacity: f64,
    /// Window position in screen pixels.
    pub x: Option<i32>,
    pub y: Option<i32>,
    /// Window size in logical (96-DPI) pixels.
    pub width: u32,
    pub height: u32,
    /// Fix typos (Google's spell check) when a sentence is finished.
    pub autocorrect: bool,
    /// Underline likely mistakes in what you typed.
    pub flag_mistakes: bool,
    /// Claude add-on: polish each finished sentence and check its grammar.
    pub llm_enabled: bool,
    /// Only the key pasted in the settings is used, never one from the
    /// environment, so nothing is billed without it being set here.
    pub llm_api_key: String,
    pub llm_model: String,
    /// How long a finished sentence waits for Claude before Google's
    /// translation is kept as final.
    pub llm_timeout_ms: u64,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            source_lang: "auto".into(),
            target_lang: "es".into(),
            backend: "google".into(),
            deepl_api_key: String::new(),
            debounce_ms: 30,
            split_sentences: true,
            keep_connection_warm: true,
            opacity: 0.92,
            x: None,
            y: None,
            width: 540,
            height: 210,
            autocorrect: true,
            flag_mistakes: true,
            llm_enabled: false,
            llm_api_key: String::new(),
            llm_model: DEFAULT_LLM_MODEL.into(),
            llm_timeout_ms: 6000,
        }
    }
}

/// Encrypts and decrypts stored secrets (DPAPI in the app, identity in tests).
pub struct Secrets {
    pub protect: fn(&str) -> Option<String>,
    pub unprotect: fn(&str) -> Option<String>,
}

pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("LiveTranslate")
}

pub fn default_path() -> PathBuf {
    config_dir().join("config.json")
}

fn get_str(m: &Map<String, Value>, key: &str, default: &str) -> String {
    m.get(key).and_then(Value::as_str).unwrap_or(default).to_string()
}

fn get_bool(m: &Map<String, Value>, key: &str, default: bool) -> bool {
    m.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn get_num(m: &Map<String, Value>, key: &str) -> Option<f64> {
    m.get(key).and_then(Value::as_f64).filter(|v| v.is_finite())
}

fn get_secret(m: &Map<String, Value>, key: &str, secrets: &Secrets) -> String {
    let protected = format!("{key}_protected");
    if let Some(blob) = m.get(&protected).and_then(Value::as_str) {
        if let Some(plain) = (secrets.unprotect)(blob) {
            return plain;
        }
        log::warn!("could not decrypt {key}; it needs to be entered again");
        return String::new();
    }
    get_str(m, key, "")
}

impl Config {
    /// Read settings; anything missing, unreadable or of the wrong type falls
    /// back to its default, one field at a time.
    pub fn load(path: &Path, secrets: &Secrets) -> Config {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Config::default(),
            Err(e) => {
                log::warn!("could not read {}: {e}; using defaults", path.display());
                return Config::default();
            }
        };
        match serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) {
            Ok(Value::Object(m)) => Config::from_map(&m, secrets),
            _ => {
                log::warn!("{} is not valid settings JSON; using defaults", path.display());
                Config::default()
            }
        }
    }

    fn from_map(m: &Map<String, Value>, secrets: &Secrets) -> Config {
        let d = Config::default();
        let llm_model = get_str(m, "llm_model", &d.llm_model);
        let backend = get_str(m, "backend", &d.backend);
        Config {
            source_lang: get_str(m, "source_lang", &d.source_lang),
            target_lang: get_str(m, "target_lang", &d.target_lang),
            backend: if backend == "deepl" { backend } else { "google".into() },
            deepl_api_key: get_secret(m, "deepl_api_key", secrets),
            debounce_ms: get_num(m, "debounce_ms").map_or(d.debounce_ms, |v| v.clamp(0.0, 2000.0) as u64),
            split_sentences: get_bool(m, "split_sentences", d.split_sentences),
            keep_connection_warm: get_bool(m, "keep_connection_warm", d.keep_connection_warm),
            opacity: get_num(m, "opacity").map_or(d.opacity, |v| v.clamp(0.3, 1.0)),
            x: get_num(m, "x").map(|v| v.round() as i32),
            y: get_num(m, "y").map(|v| v.round() as i32),
            width: get_num(m, "width").map_or(d.width, |v| (v.round().max(0.0) as u32).clamp(MIN_WIDTH, 4000)),
            height: get_num(m, "height").map_or(d.height, |v| (v.round().max(0.0) as u32).clamp(MIN_HEIGHT, 3000)),
            autocorrect: get_bool(m, "autocorrect", d.autocorrect),
            flag_mistakes: get_bool(m, "flag_mistakes", d.flag_mistakes),
            llm_enabled: get_bool(m, "llm_enabled", d.llm_enabled),
            llm_api_key: get_secret(m, "llm_api_key", secrets),
            llm_model: if LLM_MODELS.iter().any(|(id, _)| *id == llm_model) { llm_model } else { d.llm_model },
            llm_timeout_ms: get_num(m, "llm_timeout_ms").map_or(d.llm_timeout_ms, |v| v.clamp(1000.0, 30000.0) as u64),
        }
    }

    pub fn to_json(&self, secrets: &Secrets) -> Value {
        let mut v = json!({
            "source_lang": self.source_lang,
            "target_lang": self.target_lang,
            "backend": self.backend,
            "debounce_ms": self.debounce_ms,
            "split_sentences": self.split_sentences,
            "keep_connection_warm": self.keep_connection_warm,
            "opacity": self.opacity,
            "x": self.x,
            "y": self.y,
            "width": self.width,
            "height": self.height,
            "autocorrect": self.autocorrect,
            "flag_mistakes": self.flag_mistakes,
            "llm_enabled": self.llm_enabled,
            "llm_model": self.llm_model,
            "llm_timeout_ms": self.llm_timeout_ms,
        });
        let m = v.as_object_mut().expect("object");
        for (key, value) in [("deepl_api_key", &self.deepl_api_key), ("llm_api_key", &self.llm_api_key)] {
            if value.is_empty() {
                continue;
            }
            match (secrets.protect)(value) {
                Some(blob) => {
                    m.insert(format!("{key}_protected"), Value::String(blob));
                }
                None => {
                    log::warn!("could not encrypt {key}; saving it as plain text");
                    m.insert(key.to_string(), Value::String(value.clone()));
                }
            }
        }
        v
    }

    /// Write to a temporary file, then replace the old one, so a crash can
    /// never leave half a settings file behind.
    pub fn save(&self, path: &Path, secrets: &Secrets) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("tmp");
        let text = serde_json::to_string_pretty(&self.to_json(secrets)).expect("serializable");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain() -> Secrets {
        Secrets { protect: |s| Some(format!("enc:{s}")), unprotect: |s| s.strip_prefix("enc:").map(str::to_string) }
    }

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lt-config-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("config.json")
    }

    #[test]
    fn missing_file_gives_defaults() {
        assert_eq!(Config::load(&temp_path("missing").with_file_name("nope.json"), &plain()), Config::default());
    }

    #[test]
    fn round_trip_encrypts_keys() {
        let path = temp_path("roundtrip");
        let mut c = Config::default();
        c.deepl_api_key = "abc:fx".into();
        c.llm_api_key = "sk-ant-test".into();
        c.x = Some(-1200);
        c.save(&path, &plain()).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"llm_api_key_protected\": \"enc:sk-ant-test\""));
        assert!(!text.contains("\"llm_api_key\""));
        assert_eq!(Config::load(&path, &plain()), c);
    }

    #[test]
    fn bad_values_fall_back_per_field_and_are_clamped() {
        let path = temp_path("bad");
        std::fs::write(
            &path,
            r#"{"source_lang": 5, "target_lang": "fr", "debounce_ms": 99999, "opacity": 0.01,
                "width": 10, "backend": "weird", "llm_model": "gpt", "split_sentences": "yes",
                "deepl_api_key": "legacy-plain", "unknown": true}"#,
        )
        .unwrap();
        let c = Config::load(&path, &plain());
        assert_eq!(c.source_lang, "auto");
        assert_eq!(c.target_lang, "fr");
        assert_eq!(c.debounce_ms, 2000);
        assert_eq!(c.opacity, 0.3);
        assert_eq!(c.width, MIN_WIDTH);
        assert_eq!(c.backend, "google");
        assert_eq!(c.llm_model, DEFAULT_LLM_MODEL);
        assert!(c.split_sentences);
        assert_eq!(c.deepl_api_key, "legacy-plain"); // old plain-text key still works
    }

    #[test]
    fn broken_json_gives_defaults() {
        let path = temp_path("broken");
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(Config::load(&path, &plain()), Config::default());
    }
}
