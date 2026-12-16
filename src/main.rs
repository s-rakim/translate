// No console window for the release build.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(windows)]
fn main() {
    std::process::exit(livetranslate::app::run());
}

// The overlay is Windows-only; elsewhere only the library and its tests build.
#[cfg(not(windows))]
fn main() {
    eprintln!("Live Translate runs on Windows only.");
    std::process::exit(1);
}
