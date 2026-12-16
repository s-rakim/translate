//! Translation services and the request pool that keeps translation fast.
//!
//! Speed measures:
//! - one HTTP/2 connection per service, opened at start and kept warm, so
//!   requests skip the DNS + TCP + TLS setup (1.5-2 s on a slow link vs ~0.35 s);
//! - several requests in flight at once over that one connection (HTTP/2
//!   multiplexing), so a slow reply never blocks newer text;
//! - a request that a newer one for the same text segment has overtaken is
//!   dropped before it is sent ("latest wins");
//! - an in-memory cache keyed on the text without surrounding spaces, so
//!   typing a space, backspacing or retyping a word costs no round trip.

use crate::workers::Workers;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) LiveTranslate/0.2";

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Translation {
    pub text: String,
    /// Language the service detected ("" if it didn't say).
    pub detected: String,
    /// Google's spelling correction of the source, if it suggested one.
    pub correction: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TranslationError {
    pub message: String,
    /// Seconds to slow down for (rate limits).
    pub retry_after: f64,
}

impl TranslationError {
    pub fn new(message: impl Into<String>) -> Self {
        TranslationError { message: message.into(), retry_after: 0.0 }
    }
}

pub trait Translator: Send + Sync {
    fn name(&self) -> &'static str;
    fn translate(&self, text: &str, source: &str, target: &str) -> Result<Translation, TranslationError>;
    /// Open the HTTPS connection ahead of time.
    fn warm(&self) {}
}

/// HTTP/2 client shared by all workers (HTTP/2 is negotiated through ALPN).
pub fn make_client(headers: reqwest::header::HeaderMap, timeout: Duration) -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .user_agent(USER_AGENT)
        .default_headers(headers)
        .timeout(timeout)
        .connect_timeout(Duration::from_millis(2500))
        .pool_idle_timeout(Duration::from_secs(300))
        .pool_max_idle_per_host(2)
        .build()
        .expect("HTTP client")
}

/// Send once, and once more straight away if the connection dropped. Google
/// sometimes closes a busy HTTP/2 connection; the retry goes out on a fresh one.
/// Timeouts are not retried: that would only make a slow reply slower.
pub fn send_with_retry(
    build: impl Fn() -> reqwest::blocking::RequestBuilder,
    service: &str,
) -> Result<reqwest::blocking::Response, TranslationError> {
    let mut last = None;
    for _ in 0..2 {
        match build().send() {
            Ok(r) => return Ok(r),
            Err(e) if e.is_timeout() => {
                return Err(TranslationError::new(format!("{service} took too long to answer")));
            }
            Err(e) if e.is_connect() || e.is_request() => last = Some(e),
            Err(e) => return Err(TranslationError::new(format!("Can't reach {service} ({})", short_error(&e)))),
        }
    }
    let e = last.expect("an error was recorded");
    Err(TranslationError::new(format!("Can't reach {service} ({})", short_error(&e))))
}

fn short_error(e: &reqwest::Error) -> &'static str {
    if e.is_connect() {
        "no connection"
    } else if e.is_timeout() {
        "timed out"
    } else if e.is_decode() || e.is_body() {
        "bad reply"
    } else {
        "connection dropped"
    }
}

/// (leading, core, trailing). Services drop surrounding spaces, but they
/// matter when the translation is typed piece by piece.
pub fn split_whitespace(text: &str) -> (&str, &str, &str) {
    let core_start = text.len() - text.trim_start().len();
    let core_end = text.trim_end().len();
    if core_end <= core_start {
        return (text, "", "");
    }
    (&text[..core_start], &text[core_start..core_end], &text[core_end..])
}

// ---- Google ---------------------------------------------------------------

pub fn parse_google(data: &Value) -> Option<Translation> {
    if let Some(obj) = data.as_object() {
        // dj=1 format
        let text = obj
            .get("sentences")?
            .as_array()?
            .iter()
            .filter_map(|s| s.get("trans").and_then(Value::as_str))
            .collect::<String>();
        let detected = obj.get("src").and_then(Value::as_str).unwrap_or("").to_string();
        return Some(Translation { text, detected, correction: None });
    }
    let arr = data.as_array()?;
    let parts = arr.first()?;
    let text = match parts {
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p.as_array().and_then(|p| p.first()).and_then(Value::as_str))
            .collect::<String>(),
        Value::Null => String::new(),
        _ => return None,
    };
    let detected = arr.get(2).and_then(Value::as_str).unwrap_or("").to_string();
    // With dt=qca, index 7 holds [html, plain corrected text, ...] when
    // Google thinks the source has a typo.
    let correction = arr
        .get(7)
        .and_then(Value::as_array)
        .and_then(|c| c.get(1))
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|c| !c.trim().is_empty());
    Some(Translation { text, detected, correction })
}

/// Google Translate's free web endpoint: no key needed. Speed is mostly one
/// network round trip on a warm connection. It is unofficial, so Google may
/// rate-limit heavy use.
pub struct GoogleTranslator {
    client: reqwest::blocking::Client,
    /// Ask for spelling corrections too (dt=qca); costs no extra request.
    pub spell_check: bool,
}

impl GoogleTranslator {
    pub const URL: &'static str = "https://translate.googleapis.com/translate_a/single";

    pub fn new() -> Self {
        GoogleTranslator { client: make_client(Default::default(), Duration::from_secs(4)), spell_check: true }
    }

    fn params<'a>(&self, source: &'a str, target: &'a str) -> Vec<(&'static str, &'a str)> {
        let mut p = vec![
            ("client", "gtx"),
            ("sl", if source.is_empty() { "auto" } else { source }),
            ("tl", target),
            ("dt", "t"),
            ("ie", "UTF-8"),
            ("oe", "UTF-8"),
        ];
        if self.spell_check {
            p.push(("dt", "qca"));
        }
        p
    }
}

impl Default for GoogleTranslator {
    fn default() -> Self {
        Self::new()
    }
}

impl Translator for GoogleTranslator {
    fn name(&self) -> &'static str {
        "google"
    }

    fn translate(&self, text: &str, source: &str, target: &str) -> Result<Translation, TranslationError> {
        let params = self.params(source, target);
        let response = if text.len() > 1500 {
            // keep long text out of the URL
            let url = reqwest::Url::parse_with_params(Self::URL, &params).expect("valid URL");
            let body = form_urlencoded::Serializer::new(String::new()).append_pair("q", text).finish();
            send_with_retry(
                || {
                    self.client
                        .post(url.clone())
                        .header("Content-Type", "application/x-www-form-urlencoded;charset=utf-8")
                        .body(body.clone())
                },
                "Google Translate",
            )?
        } else {
            let mut all = params.clone();
            all.push(("q", text));
            let url = reqwest::Url::parse_with_params(Self::URL, &all).expect("valid URL");
            send_with_retry(|| self.client.get(url.clone()), "Google Translate")?
        };
        match response.status().as_u16() {
            200 => {}
            429 => {
                return Err(TranslationError {
                    message: "Google is rate-limiting; slowing down for a moment".into(),
                    retry_after: 20.0,
                })
            }
            code => return Err(TranslationError::new(format!("Google Translate returned HTTP {code}"))),
        }
        let data: Value = response
            .json()
            .map_err(|_| TranslationError::new("Unexpected reply from Google Translate"))?;
        parse_google(&data).ok_or_else(|| TranslationError::new("Unexpected reply from Google Translate"))
    }

    fn warm(&self) {
        let url = reqwest::Url::parse_with_params(
            Self::URL,
            &[("client", "gtx"), ("sl", "en"), ("tl", "es"), ("dt", "t"), ("q", "hi")],
        )
        .expect("valid URL");
        let _ = self.client.get(url).send().and_then(|r| r.bytes());
    }
}

// ---- DeepL ----------------------------------------------------------------

pub fn deepl_target(code: &str) -> String {
    match code {
        "en" => "EN-US".into(),
        "pt" => "PT-BR".into(),
        "zh-CN" => "ZH-HANS".into(),
        "zh-TW" => "ZH-HANT".into(),
        "no" => "NB".into(),
        _ => code.split('-').next().unwrap_or(code).to_uppercase(),
    }
}

pub fn deepl_source(code: &str) -> String {
    match code {
        "zh-CN" | "zh-TW" => "ZH".into(),
        "no" => "NB".into(),
        _ => code.split('-').next().unwrap_or(code).to_uppercase(),
    }
}

/// DeepL API (free or pro key). Often better quality, a little slower, and
/// supports fewer languages.
pub struct DeepLTranslator {
    client: reqwest::blocking::Client,
    base: String,
}

impl DeepLTranslator {
    pub fn new(api_key: &str) -> Self {
        let key = api_key.trim();
        let mut headers = reqwest::header::HeaderMap::new();
        if let Ok(v) = reqwest::header::HeaderValue::from_str(&format!("DeepL-Auth-Key {key}")) {
            headers.insert(reqwest::header::AUTHORIZATION, v);
        }
        let host = if key.ends_with(":fx") { "api-free.deepl.com" } else { "api.deepl.com" };
        DeepLTranslator { client: make_client(headers, Duration::from_secs(4)), base: format!("https://{host}/v2") }
    }
}

impl Translator for DeepLTranslator {
    fn name(&self) -> &'static str {
        "deepl"
    }

    fn translate(&self, text: &str, source: &str, target: &str) -> Result<Translation, TranslationError> {
        let mut body = serde_json::json!({ "text": [text], "target_lang": deepl_target(target) });
        if !source.is_empty() && source != "auto" {
            body["source_lang"] = Value::String(deepl_source(source));
        }
        let url = format!("{}/translate", self.base);
        let bytes = serde_json::to_vec(&body).expect("serializable");
        let response = send_with_retry(
            || self.client.post(&url).header("Content-Type", "application/json").body(bytes.clone()),
            "DeepL",
        )?;
        match response.status().as_u16() {
            200 => {}
            403 => return Err(TranslationError::new("DeepL rejected the API key")),
            456 => return Err(TranslationError::new("DeepL quota used up for this month")),
            429 => {
                return Err(TranslationError { message: "DeepL is rate-limiting; slowing down".into(), retry_after: 5.0 })
            }
            400 => return Err(TranslationError::new("DeepL doesn't support this language pair")),
            code => return Err(TranslationError::new(format!("DeepL returned HTTP {code}"))),
        }
        let data: Value = response.json().map_err(|_| TranslationError::new("Unexpected reply from DeepL"))?;
        let t = data
            .get("translations")
            .and_then(|t| t.get(0))
            .ok_or_else(|| TranslationError::new("Unexpected reply from DeepL"))?;
        let text = t
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| TranslationError::new("Unexpected reply from DeepL"))?;
        let detected = t.get("detected_source_language").and_then(Value::as_str).unwrap_or("").to_lowercase();
        Ok(Translation { text: text.to_string(), detected, correction: None })
    }

    fn warm(&self) {
        let _ = self.client.get(format!("{}/usage", self.base)).send().and_then(|r| r.bytes());
    }
}

/// (translator, note for the user or "").
pub fn make_translator(backend: &str, deepl_key: &str, spell_check: bool) -> (Arc<dyn Translator>, String) {
    if backend == "deepl" {
        let env = std::env::var("DEEPL_API_KEY").unwrap_or_default();
        let key = if env.trim().is_empty() { deepl_key.trim().to_string() } else { env.trim().to_string() };
        if !key.is_empty() {
            return (Arc::new(DeepLTranslator::new(&key)), String::new());
        }
        let mut g = GoogleTranslator::new();
        g.spell_check = spell_check;
        return (Arc::new(g), "DeepL needs an API key, so Google is used for now".into());
    }
    let mut g = GoogleTranslator::new();
    g.spell_check = spell_check;
    (Arc::new(g), String::new())
}

// ---- cache ------------------------------------------------------------------

/// Small least-recently-used cache.
pub struct LruCache<K, V> {
    map: HashMap<K, V>,
    order: VecDeque<K>,
    size: usize,
}

impl<K: std::hash::Hash + Eq + Clone, V: Clone> LruCache<K, V> {
    pub fn new(size: usize) -> Self {
        LruCache { map: HashMap::new(), order: VecDeque::new(), size }
    }

    fn touch(&mut self, key: &K) {
        if let Some(i) = self.order.iter().position(|k| k == key) {
            let k = self.order.remove(i).expect("present");
            self.order.push_back(k);
        }
    }

    pub fn get(&mut self, key: &K) -> Option<V> {
        let value = self.map.get(key).cloned()?;
        self.touch(key);
        Some(value)
    }

    pub fn put(&mut self, key: K, value: V) {
        if self.map.insert(key.clone(), value).is_some() {
            self.touch(&key);
        } else {
            self.order.push_back(key);
            while self.order.len() > self.size {
                if let Some(old) = self.order.pop_front() {
                    self.map.remove(&old);
                }
            }
        }
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

// ---- pool -------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum PoolEvent {
    Result {
        key: u64,
        seq: u64,
        source: String,
        translation: String,
        detected: String,
        /// Spelling correction of `source` (whitespace kept), if any.
        correction: Option<String>,
        /// How long the request took; 0 for cache hits.
        ms: f64,
    },
    Error {
        key: u64,
        message: String,
        retry_after: f64,
    },
}

type CacheKey = (&'static str, String, String, String);

pub struct TranslationPool {
    translator: RwLock<Arc<dyn Translator>>,
    latest: Arc<Mutex<HashMap<u64, u64>>>,
    cache: Arc<Mutex<LruCache<CacheKey, Translation>>>,
    workers: Workers,
    on_event: Arc<dyn Fn(PoolEvent) + Send + Sync>,
}

impl TranslationPool {
    pub fn new(translator: Arc<dyn Translator>, on_event: Arc<dyn Fn(PoolEvent) + Send + Sync>, workers: usize) -> Self {
        TranslationPool {
            translator: RwLock::new(translator),
            latest: Arc::new(Mutex::new(HashMap::new())),
            cache: Arc::new(Mutex::new(LruCache::new(4096))),
            workers: Workers::new(workers, "translate"),
            on_event,
        }
    }

    pub fn translator(&self) -> Arc<dyn Translator> {
        self.translator.read().expect("lock").clone()
    }

    pub fn set_translator(&self, translator: Arc<dyn Translator>) {
        *self.translator.write().expect("lock") = translator;
        self.cache.lock().expect("lock").clear();
    }

    /// Translate `text` for stream `key`. Every answer, cache hits included,
    /// arrives through `on_event`.
    pub fn request(&self, key: u64, seq: u64, text: &str, source: &str, target: &str) {
        let (lead, core, trail) = split_whitespace(text);
        {
            let mut latest = self.latest.lock().expect("lock");
            let e = latest.entry(key).or_insert(0);
            *e = (*e).max(seq);
        }
        if core.is_empty() {
            (self.on_event)(PoolEvent::Result {
                key,
                seq,
                source: text.into(),
                translation: text.into(),
                detected: String::new(),
                correction: None,
                ms: 0.0,
            });
            return;
        }
        let translator = self.translator();
        let cache_key: CacheKey = (translator.name(), source.into(), target.into(), core.into());
        if let Some(hit) = self.cache.lock().expect("lock").get(&cache_key) {
            (self.on_event)(PoolEvent::Result {
                key,
                seq,
                source: text.into(),
                translation: format!("{lead}{}{trail}", hit.text),
                detected: hit.detected,
                correction: hit.correction.map(|c| format!("{lead}{c}{trail}")),
                ms: 0.0,
            });
            return;
        }
        let (latest, cache, on_event) = (self.latest.clone(), self.cache.clone(), self.on_event.clone());
        let (text, lead, core, trail) = (text.to_string(), lead.to_string(), core.to_string(), trail.to_string());
        let (source, target) = (source.to_string(), target.to_string());
        self.workers.submit(move || {
            if latest.lock().expect("lock").get(&key).copied().unwrap_or(0) > seq {
                return; // newer text for this segment is already queued
            }
            let started = Instant::now();
            match translator.translate(&core, &source, &target) {
                Err(e) => on_event(PoolEvent::Error { key, message: e.message, retry_after: e.retry_after }),
                Ok(result) => {
                    let ms = started.elapsed().as_secs_f64() * 1000.0;
                    let out = result.text.trim().to_string();
                    // Ignore "corrections" that only change spacing or case.
                    let correction = result.correction.map(|c| c.trim().to_string()).filter(|c| {
                        c.split_whitespace().ne(core.split_whitespace()) && c.to_lowercase() != core.to_lowercase()
                    });
                    let stored = Translation { text: out.clone(), detected: result.detected.clone(), correction: correction.clone() };
                    cache.lock().expect("lock").put(cache_key, stored);
                    on_event(PoolEvent::Result {
                        key,
                        seq,
                        source: text.clone(),
                        translation: format!("{lead}{out}{trail}"),
                        detected: result.detected,
                        correction: correction.map(|c| format!("{lead}{c}{trail}")),
                        ms,
                    });
                }
            }
        });
    }

    pub fn warm(&self) {
        let translator = self.translator();
        self.workers.submit(move || translator.warm());
    }

    /// Wait for queued work to finish (tests).
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        self.workers.wait_idle(timeout)
    }

    /// Drop queued requests and stop the worker threads.
    pub fn shutdown(&self) {
        self.workers.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    #[test]
    fn parse_google_list_format_with_correction() {
        let data: Value = serde_json::from_str(
            r#"[[["Hola ","Hello ",null,null,10],["mundo","world",null,null,10]],null,"en",null,null,null,null,
                ["<b><i>hello</i></b> world","hello world",null,null,null,true]]"#,
        )
        .unwrap();
        let t = parse_google(&data).unwrap();
        assert_eq!(t.text, "Hola mundo");
        assert_eq!(t.detected, "en");
        assert_eq!(t.correction.as_deref(), Some("hello world"));
    }

    #[test]
    fn parse_google_without_correction_and_dict_format() {
        let data: Value = serde_json::from_str(r#"[[["Hola","Hi",null,null,1]],null,"en"]"#).unwrap();
        assert_eq!(parse_google(&data).unwrap(), Translation { text: "Hola".into(), detected: "en".into(), correction: None });
        let data: Value =
            serde_json::from_str(r#"{"sentences":[{"trans":"Hola ","orig":"Hello "},{"trans":"mundo"}],"src":"en"}"#).unwrap();
        assert_eq!(parse_google(&data).unwrap().text, "Hola mundo");
        assert!(parse_google(&Value::String("nope".into())).is_none());
    }

    #[test]
    fn split_whitespace_keeps_both_ends() {
        assert_eq!(split_whitespace("  hi there "), ("  ", "hi there", " "));
        assert_eq!(split_whitespace("   "), ("   ", "", ""));
        assert_eq!(split_whitespace("x"), ("", "x", ""));
    }

    #[test]
    fn deepl_codes() {
        assert_eq!(deepl_target("en"), "EN-US");
        assert_eq!(deepl_target("zh-CN"), "ZH-HANS");
        assert_eq!(deepl_target("de"), "DE");
        assert_eq!(deepl_source("zh-TW"), "ZH");
    }

    #[test]
    fn lru_cache_evicts_oldest() {
        let mut c = LruCache::new(2);
        c.put(1, "a");
        c.put(2, "b");
        assert_eq!(c.get(&1), Some("a")); // 1 is now newest
        c.put(3, "c");
        assert_eq!(c.get(&2), None);
        assert_eq!(c.len(), 2);
    }

    struct Fake {
        calls: Mutex<Vec<String>>,
        gate: Mutex<mpsc::Receiver<()>>,
        gated: bool,
        started: AtomicBool,
    }

    impl Fake {
        fn new(gated: bool) -> (Arc<Fake>, mpsc::Sender<()>) {
            let (tx, rx) = mpsc::channel();
            (
                Arc::new(Fake { calls: Mutex::new(vec![]), gate: Mutex::new(rx), gated, started: AtomicBool::new(false) }),
                tx,
            )
        }
    }

    impl Translator for Fake {
        fn name(&self) -> &'static str {
            "fake"
        }
        fn translate(&self, text: &str, _: &str, _: &str) -> Result<Translation, TranslationError> {
            self.calls.lock().unwrap().push(text.to_string());
            self.started.store(true, Ordering::SeqCst);
            if self.gated {
                let _ = self.gate.lock().unwrap().recv_timeout(Duration::from_secs(5));
            }
            if text == "boom" {
                return Err(TranslationError { message: "nope".into(), retry_after: 3.0 });
            }
            let correction = (text == "helo").then(|| "hello".to_string());
            Ok(Translation { text: text.to_uppercase(), detected: "en".into(), correction })
        }
    }

    fn collector() -> (Arc<dyn Fn(PoolEvent) + Send + Sync>, Arc<Mutex<Vec<PoolEvent>>>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        (Arc::new(move |e| sink.lock().unwrap().push(e)), events)
    }

    fn results(events: &Mutex<Vec<PoolEvent>>) -> Vec<(u64, String, String, f64)> {
        events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                PoolEvent::Result { seq, source, translation, ms, .. } => Some((*seq, source.clone(), translation.clone(), *ms)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn pool_keeps_whitespace_and_caches() {
        let (fake, _gate) = Fake::new(false);
        let (sink, events) = collector();
        let pool = TranslationPool::new(fake.clone(), sink, 1);
        pool.request(1, 1, " hi ", "auto", "es");
        assert!(pool.wait_idle(Duration::from_secs(5)));
        pool.request(1, 2, "hi  ", "auto", "es"); // same core text: answered from the cache
        let r = results(&events);
        assert_eq!((r[0].1.as_str(), r[0].2.as_str()), (" hi ", " HI "));
        assert_eq!((r[1].0, r[1].2.as_str(), r[1].3), (2, "HI  ", 0.0));
        assert_eq!(*fake.calls.lock().unwrap(), ["hi"]);
    }

    #[test]
    fn pool_passes_spelling_corrections_with_whitespace() {
        let (fake, _gate) = Fake::new(false);
        let (sink, events) = collector();
        let pool = TranslationPool::new(fake, sink, 1);
        pool.request(4, 1, "helo ", "auto", "es");
        assert!(pool.wait_idle(Duration::from_secs(5)));
        pool.request(4, 2, "helo  ", "auto", "es"); // cached, correction too
        let corrections: Vec<Option<String>> = events
            .lock()
            .unwrap()
            .iter()
            .map(|e| match e {
                PoolEvent::Result { correction, .. } => correction.clone(),
                _ => None,
            })
            .collect();
        assert_eq!(corrections, [Some("hello ".to_string()), Some("hello  ".to_string())]);
    }

    #[test]
    fn pool_skips_requests_overtaken_by_newer_ones() {
        let (fake, gate) = Fake::new(true);
        let (sink, events) = collector();
        let pool = TranslationPool::new(fake.clone(), sink, 1);
        pool.request(7, 1, "a", "auto", "es"); // occupies the only worker
        let t0 = Instant::now();
        while !fake.started.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        pool.request(7, 2, "ab", "auto", "es"); // queued, then overtaken
        pool.request(7, 3, "abc", "auto", "es");
        gate.send(()).unwrap();
        gate.send(()).unwrap();
        assert!(pool.wait_idle(Duration::from_secs(5)));
        assert_eq!(*fake.calls.lock().unwrap(), ["a", "abc"]);
        let seqs: Vec<u64> = results(&events).iter().map(|r| r.0).collect();
        assert_eq!(seqs, [1, 3]);
    }

    #[test]
    fn pool_reports_errors() {
        let (fake, _gate) = Fake::new(false);
        let (sink, events) = collector();
        let pool = TranslationPool::new(fake, sink, 1);
        pool.request(3, 1, "boom", "auto", "es");
        assert!(pool.wait_idle(Duration::from_secs(5)));
        assert_eq!(
            *events.lock().unwrap(),
            [PoolEvent::Error { key: 3, message: "nope".into(), retry_after: 3.0 }]
        );
    }

    #[test]
    fn whitespace_only_needs_no_request() {
        let (fake, _gate) = Fake::new(false);
        let (sink, events) = collector();
        let pool = TranslationPool::new(fake.clone(), sink, 1);
        pool.request(1, 1, "  ", "auto", "es");
        assert_eq!(results(&events)[0].2, "  ");
        assert!(fake.calls.lock().unwrap().is_empty());
    }
}
