//! Tests against the real Google endpoint. They need the internet, so they
//! only run when asked: `cargo test --test live -- --ignored`.

use livetranslate::translators::{make_client, GoogleTranslator, PoolEvent, TranslationPool, Translator, USER_AGENT};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[test]
#[ignore]
fn google_translates_and_suggests_spelling() {
    let g = GoogleTranslator::new();
    let t = g.translate("hello world", "en", "es").expect("translation");
    assert_eq!(t.text.to_lowercase().trim_end_matches('.'), "hola mundo");
    // A whole sentence, so detection is stable (Google calls "helo wrld" Dutch).
    let t = g.translate("I wnat to go hoem", "auto", "es").expect("translation");
    assert_eq!(t.detected, "en");
    assert_eq!(t.correction.as_deref(), Some("I want to go home"));
    // No suggestion for text that is already right.
    let t = g.translate("I want to go home", "auto", "es").expect("translation");
    assert_eq!(t.correction, None);
}

#[test]
#[ignore]
fn google_speaks_http2() {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("user-agent", reqwest::header::HeaderValue::from_static(USER_AGENT));
    let client = make_client(headers, Duration::from_secs(10));
    let r = client.get(format!("{}?client=gtx&sl=en&tl=es&dt=t&q=hi", GoogleTranslator::URL)).send().expect("response");
    assert!(r.status().is_success());
    assert_eq!(r.version(), reqwest::Version::HTTP_2);
}

#[test]
#[ignore]
fn warm_pool_answers_fast() {
    let (tx, rx) = mpsc::channel();
    let tx = std::sync::Mutex::new(tx);
    let pool = TranslationPool::new(
        Arc::new(GoogleTranslator::new()),
        Arc::new(move |e| {
            let _ = tx.lock().unwrap().send(e);
        }),
        4,
    );
    pool.warm();
    assert!(pool.wait_idle(Duration::from_secs(10)));
    let mut times = Vec::new();
    for (i, word) in ["good morning", "thank you very much", "where is the station"].iter().enumerate() {
        let started = Instant::now();
        pool.request(i as u64, 1, word, "en", "fr");
        match rx.recv_timeout(Duration::from_secs(10)).expect("an answer") {
            PoolEvent::Result { translation, .. } => assert!(!translation.is_empty()),
            PoolEvent::Error { message, .. } => panic!("{message}"),
        }
        times.push(started.elapsed().as_millis());
    }
    eprintln!("warm round trips (ms): {times:?}");
}
