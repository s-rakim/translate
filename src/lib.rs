//! Live Translate: type in one language, and the translation is typed live
//! into whatever Windows app you were in.

pub mod config;
pub mod controller;
pub mod engine;
pub mod keys;
pub mod languages;
pub mod llm;
pub mod logging;
pub mod translators;
pub mod workers;

#[cfg(windows)]
pub mod app;
#[cfg(windows)]
pub mod win32;
