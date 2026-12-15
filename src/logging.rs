//! A small file logger: %APPDATA%\LiveTranslate\livetranslate.log.
//! Never log text the user typed or API keys.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const MAX_BYTES: u64 = 1_000_000;

struct FileLogger {
    file: Mutex<Option<File>>,
    start: Instant,
}

static LOGGER: OnceLock<FileLogger> = OnceLock::new();

impl log::Log for FileLogger {
    fn enabled(&self, m: &log::Metadata) -> bool {
        // Our own messages from Info up; other crates only when something is wrong.
        if m.target().starts_with("livetranslate") {
            m.level() <= log::Level::Info
        } else {
            m.level() <= log::Level::Warn
        }
    }

    fn log(&self, r: &log::Record) {
        if !self.enabled(r.metadata()) {
            return;
        }
        let line = format!("{:>9.3} {:<5} {}\n", self.start.elapsed().as_secs_f64(), r.level(), r.args());
        if let Ok(mut f) = self.file.lock() {
            if let Some(f) = f.as_mut() {
                let _ = f.write_all(line.as_bytes());
            }
        }
        if cfg!(debug_assertions) {
            eprint!("{line}");
        }
    }

    fn flush(&self) {
        if let Ok(mut f) = self.file.lock() {
            if let Some(f) = f.as_mut() {
                let _ = f.flush();
            }
        }
    }
}

/// Start logging to `path` (the old log is kept as *.old.log once it is big).
pub fn init(path: &Path) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_BYTES) {
        let _ = std::fs::rename(path, path.with_extension("old.log"));
    }
    let file = OpenOptions::new().create(true).append(true).open(path).ok();
    let logger = LOGGER.get_or_init(|| FileLogger { file: Mutex::new(file), start: Instant::now() });
    if log::set_logger(logger).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    log::info!("Live Translate {} started (unix time {secs})", env!("CARGO_PKG_VERSION"));
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log::error!("panic: {info}");
        log::logger().flush();
        previous(info);
    }));
}
