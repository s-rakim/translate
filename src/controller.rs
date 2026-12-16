//! Wires keyboard input, the translation pool, the Claude add-on, the engine
//! and the overlay together.
//!
//! Flow while translation is ON:
//!   key press -> keyboard hook swallows it -> Engine::insert (overlay shows it)
//!   -> after `debounce_ms`, changed segments go to the TranslationPool
//!   -> newest result comes back -> Engine works out backspaces + new text
//!   -> SendInput types that into the app you were in (Word, Docs, ...).
//! The target app keeps keyboard focus the whole time; the overlay never takes
//! it. Even the overlay's pickers and API-key field get their keys from the
//! hook, so typing in them doesn't move focus either.
//!
//! The controller lives behind a mutex: the hook thread calls [`Controller::on_key`]
//! and [`Controller::on_mouse_down`]; everything else runs on the main thread.
//! Windows is reached only through [`Platform`], so tests can drive it.

use crate::config::{self, Config, Secrets, LLM_MODELS, OPACITIES};
use crate::engine::{Engine, View};
use crate::keys::{self, DeadKeyComposer};
use crate::languages::{language_name, normalize, AUTO, LANGUAGES};
use crate::llm::{Claude, LlmError, Polished, PolishRequest};
use crate::translators::{make_translator, PoolEvent, TranslationPool};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// After turning off, how long late translations may still be typed.
const DRAIN: Duration = Duration::from_millis(2500);
const HEAL_EVERY: Duration = Duration::from_secs(20);
const HEAL_IDLE: Duration = Duration::from_secs(3);
const FOREGROUND_EVERY: Duration = Duration::from_millis(120);
const WARM_EVERY: Duration = Duration::from_secs(45);
const STATUS_FOR: Duration = Duration::from_secs(6);

const VK_PRIOR: u16 = 0x21;
const VK_NEXT: u16 = 0x22;
const VK_UP: u16 = 0x26;
const VK_DOWN: u16 = 0x28;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Mods {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub win: bool,
}

impl Mods {
    pub fn any(&self) -> bool {
        self.shift || self.ctrl || self.alt || self.win
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    pub vk: u16,
    pub scan: u16,
    pub down: bool,
    pub injected: bool,
}

/// Everything the controller needs from Windows.
pub trait Platform: Send {
    fn modifiers(&self) -> Mods;
    fn caps_lock_on(&self) -> bool;
    /// (text, is_dead_key) for a key in the keyboard layout of `window`.
    fn key_to_text(&self, vk: u16, scan: u16, mods: Mods, caps: bool, window: isize) -> (String, bool);
    fn foreground_window(&self) -> isize;
    /// A window of this process (the overlay).
    fn is_own_window(&self, window: isize) -> bool;
    fn window_title(&self, window: isize) -> String;
    fn is_shell_window(&self, window: isize) -> bool;
    fn is_window(&self, window: isize) -> bool;
    /// A menu is open on the window's thread. For our own windows that is
    /// the tray menu, which closes the moment it loses the keyboard.
    fn menu_open(&self, window: isize) -> bool;
    /// The point is on the overlay or another window of ours (the tray menu).
    fn is_own_window_at(&self, x: i32, y: i32) -> bool;
    fn focus_window(&self, window: isize) -> bool;
    fn send_text(&self, backspaces: usize, text: &str) -> bool;
    fn send_mask_key(&self);
    fn clipboard_text(&self) -> Option<String>;
    fn set_mouse_hook(&self, on: bool);
    fn heal_hooks(&self, mouse: bool);
}

/// Results that come back from worker threads.
#[derive(Debug)]
pub enum Notice {
    Pool(PoolEvent),
    Polish(PolishRequest, Result<Polished, LlmError>),
    KeyCheck(Result<(), LlmError>),
    MouseHookFailed,
}

pub type Notify = Arc<dyn Fn(Notice) + Send + Sync>;

/// Things only the main loop can do.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Show (Some(true)), hide (Some(false)) or flip the overlay.
    Overlay(Option<bool>),
    Drag,
    Resize,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Source,
    Target,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    Deepl,
    Llm,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Panel {
    Settings,
    Picker { side: Side, filter: String, index: usize },
    Key { kind: KeyKind, buffer: String, enable: bool },
}

impl Panel {
    fn captures_keys(&self) -> bool {
        !matches!(self, Panel::Settings)
    }
}

fn mask(key: &str) -> String {
    let n = key.chars().count();
    if n == 0 {
        return String::new();
    }
    if n <= 10 {
        return "\u{2022}".repeat(n.min(8));
    }
    let head: String = key.chars().take(7).collect();
    let tail: String = key.chars().skip(n - 4).collect();
    format!("{head}\u{2026}{tail}")
}

pub fn picker_items(side: Side, filter: &str) -> Vec<(&'static str, &'static str)> {
    let mut all: Vec<(&'static str, &'static str)> = Vec::new();
    if side == Side::Source {
        all.push((AUTO, "Detect language"));
    }
    all.extend_from_slice(LANGUAGES);
    let f = filter.trim().to_lowercase();
    if f.is_empty() {
        return all;
    }
    let (mut first, mut rest) = (Vec::new(), Vec::new());
    for (code, name) in all {
        let n = name.to_lowercase();
        if n.starts_with(&f) || n.split([' ', '(']).any(|w| w.starts_with(&f)) || code.to_lowercase() == f {
            first.push((code, name));
        } else if n.contains(&f) {
            rest.push((code, name));
        }
    }
    first.extend(rest);
    first
}

pub struct Controller {
    pub cfg: Config,
    config_path: Option<PathBuf>,
    secrets: Secrets,
    pub engine: Engine,
    pool: TranslationPool,
    claude: Option<Claude>,
    notify: Notify,
    platform: Box<dyn Platform>,
    composer: DeadKeyComposer,

    pub active: bool,
    pub target: isize,
    target_title: String,
    pressed: HashSet<u16>,
    swallowed: HashSet<u16>,
    caps_on: bool,
    last_toggle: Option<Instant>,
    backoff_until: Option<Instant>,
    focus_attempts: u32,
    detected: String,
    last_key: Instant,
    mouse_hook_on: bool,
    /// Debug builds only: treat simulated keys as typed (end-to-end tests).
    accept_injected: bool,
    pub panel: Option<Panel>,

    latency_ms: Option<f64>,
    claude_ms: Option<f64>,
    status: Option<(String, bool)>,
    claude_paused_until: Option<Instant>,
    claude_blocked: bool,
    polish_deadlines: HashMap<(u64, u64), Instant>,

    // timers (deadlines)
    flush_at: Option<Instant>,
    sync_at: Option<Instant>,
    status_until: Option<Instant>,
    save_at: Option<Instant>,
    drain_at: Option<Instant>,
    drain_started: Option<Instant>,
    poll_at: Option<Instant>,
    warm_at: Option<Instant>,
    heal_at: Option<Instant>,

    // requests from the hook thread, done on the main loop
    pending_toggle: bool,
    pending_paste: bool,
    pending_mask: bool,
    wake: bool,
    ui_dirty: bool,
    effects: Vec<Effect>,
}

impl Controller {
    pub fn new(cfg: Config, config_path: Option<PathBuf>, secrets: Secrets, platform: Box<dyn Platform>, notify: Notify) -> Self {
        let (translator, note) = make_translator(&cfg.backend, &cfg.deepl_api_key, true);
        let pool_notify = notify.clone();
        let pool = TranslationPool::new(translator, Arc::new(move |e| pool_notify(Notice::Pool(e))), 4);
        let mut engine = Engine::new(cfg.split_sentences);
        engine.autocorrect = cfg.autocorrect;
        engine.flag_mistakes = cfg.flag_mistakes;
        let caps_on = platform.caps_lock_on();
        let mut c = Controller {
            cfg,
            config_path,
            secrets,
            engine,
            pool,
            claude: None,
            notify,
            platform,
            composer: DeadKeyComposer::new(),
            active: false,
            target: 0,
            target_title: String::new(),
            pressed: HashSet::new(),
            swallowed: HashSet::new(),
            caps_on,
            last_toggle: None,
            backoff_until: None,
            focus_attempts: 0,
            detected: String::new(),
            last_key: Instant::now(),
            mouse_hook_on: false,
            accept_injected: cfg!(debug_assertions) && std::env::var_os("LIVETRANSLATE_TEST_INPUT").is_some(),
            panel: None,
            latency_ms: None,
            claude_ms: None,
            status: None,
            claude_paused_until: None,
            claude_blocked: false,
            polish_deadlines: HashMap::new(),
            flush_at: None,
            sync_at: None,
            status_until: None,
            save_at: None,
            drain_at: None,
            drain_started: None,
            poll_at: None,
            warm_at: None,
            heal_at: None,
            pending_toggle: false,
            pending_paste: false,
            pending_mask: false,
            wake: false,
            ui_dirty: true,
            effects: Vec::new(),
        };
        c.rebuild_claude(false);
        if !note.is_empty() {
            c.show_status(&note, true);
        }
        c
    }

    // ---- lifecycle ------------------------------------------------------

    pub fn start(&mut self) {
        let now = Instant::now();
        self.poll_at = Some(now);
        self.warm_at = Some(now + WARM_EVERY);
        self.heal_at = Some(now + HEAL_EVERY);
        self.pool.warm();
        self.poll_foreground();
        self.ui_dirty = true;
    }

    pub fn stop(&mut self) {
        self.pool.shutdown();
        self.save_now();
    }

    pub fn toggle(&mut self) {
        let now = Instant::now();
        if self.last_toggle.is_some_and(|t| now.duration_since(t) < Duration::from_millis(300)) {
            return;
        }
        self.last_toggle = Some(now);
        self.set_active(!self.active);
    }

    pub fn set_active(&mut self, on: bool) {
        if on == self.active {
            return;
        }
        self.active = on;
        self.composer.reset();
        if on {
            self.drain_at = None;
            self.drain_started = None;
            self.poll_foreground();
            self.pool.warm();
            if let Some(c) = &self.claude {
                c.warm();
            }
        } else {
            // Let the last translation land, but stop capturing keys now.
            self.engine.finish();
            self.flush();
            let now = Instant::now();
            self.drain_started = Some(now);
            self.drain_at = Some(now + DRAIN);
        }
        self.update_mouse_hook();
        self.ui_dirty = true;
    }

    fn draining(&self) -> bool {
        self.drain_at.is_some()
    }

    fn drain_tick(&mut self, now: Instant) {
        if self.active {
            self.drain_at = None;
            return;
        }
        let started = self.drain_started.unwrap_or(now);
        let limit = DRAIN.max(Duration::from_millis(self.cfg.llm_timeout_ms + 1000));
        if self.engine.polish_pending() && now.duration_since(started) < limit {
            self.drain_at = Some(now + Duration::from_millis(200)); // Claude is still working
            return;
        }
        self.drain_at = None;
        self.drain_started = None;
        self.update_mouse_hook();
        if self.engine.has_live() {
            self.engine.hard_commit();
            self.polish_deadlines.clear();
            self.ui_dirty = true;
        }
    }

    fn update_mouse_hook(&mut self) {
        let want = self.active || self.draining() || self.panel.is_some();
        if want != self.mouse_hook_on {
            self.mouse_hook_on = want;
            self.platform.set_mouse_hook(want);
        }
    }

    pub fn mouse_hook_failed(&mut self) {
        self.mouse_hook_on = false;
        self.show_status("Can't watch mouse clicks: click into the app, then press Esc before typing", true);
    }

    // ---- keyboard (runs on the hook thread: keep it quick) -----------------

    pub fn on_key(&mut self, ev: KeyEvent) -> bool {
        if ev.injected && !self.accept_injected {
            return false; // another tool's typing
        }
        self.last_key = Instant::now();
        let vk = ev.vk;
        if !ev.down {
            self.pressed.remove(&vk);
            return self.swallowed.remove(&vk);
        }
        let repeat = !self.pressed.insert(vk);
        if vk == keys::VK_CAPITAL && !repeat {
            self.caps_on = !self.caps_on;
        }
        let mods = self.platform.modifiers();
        if vk == keys::VK_T && mods.ctrl && mods.alt && !mods.shift && !mods.win {
            self.swallow(vk, mods);
            self.pending_toggle = true;
            self.wake = true;
            return true;
        }
        if self.panel.as_ref().is_some_and(Panel::captures_keys) {
            if self.panel_key(ev, mods) {
                self.swallow(vk, mods);
                return true;
            }
            return false;
        }
        if !self.active {
            // Typing straight into the app while a late translation is still
            // due: drop it, so we never backspace over the user's own text.
            if !keys::is_modifier(vk) && self.engine.has_live() {
                self.caret_moved();
            }
            return false;
        }
        if self.handle_key(ev, mods) {
            self.swallow(vk, mods);
            return true;
        }
        false
    }

    fn swallow(&mut self, vk: u16, mods: Mods) {
        self.swallowed.insert(vk);
        if mods.alt {
            self.pending_mask = true;
            self.wake = true;
        }
    }

    fn handle_key(&mut self, ev: KeyEvent, mods: Mods) -> bool {
        let vk = ev.vk;
        if keys::is_modifier(vk) {
            return false;
        }
        if mods.win || (mods.alt && !mods.ctrl) {
            self.caret_moved(); // Alt+Tab, Win+..., menu keys
            return false;
        }
        if mods.ctrl && !mods.alt {
            if vk == keys::VK_BACK {
                let handled = self.engine.delete_back(true);
                return self.edited(handled);
            }
            if vk == keys::VK_V {
                self.pending_paste = true;
                self.wake = true;
                return true;
            }
            self.caret_moved(); // Ctrl+Z, Ctrl+S, Ctrl+arrows ... go to the app
            return false;
        }
        match vk {
            keys::VK_BACK => {
                self.composer.reset();
                let handled = self.engine.delete_back(false);
                return self.edited(handled);
            }
            keys::VK_RETURN => {
                self.composer.reset();
                self.engine.newline();
                return self.edited(true);
            }
            keys::VK_ESCAPE => {
                self.composer.reset();
                if self.engine.has_live() {
                    self.engine.finish();
                    return self.edited(true);
                }
                self.engine.clear_history();
                self.ui_dirty = true;
                self.wake = true;
                return false;
            }
            keys::VK_TAB => {
                self.caret_moved();
                return false;
            }
            _ => {}
        }
        let window = if self.target != 0 { self.target } else { self.platform.foreground_window() };
        let (text, dead) = self.platform.key_to_text(vk, ev.scan, mods, self.caps_on, window);
        if dead {
            let out = self.composer.dead(&text);
            if !out.is_empty() {
                self.engine.insert(&out);
                self.edited(true);
            }
            return true;
        }
        if !text.is_empty() {
            let out = self.composer.feed(&text);
            self.engine.insert(&out);
            return self.edited(true);
        }
        self.composer.reset();
        if !keys::is_neutral(vk) {
            self.caret_moved(); // arrows, Home/End, Delete, F-keys ...
        }
        false
    }

    /// Keys while a picker or the API-key field is open.
    fn panel_key(&mut self, ev: KeyEvent, mods: Mods) -> bool {
        let vk = ev.vk;
        if keys::is_modifier(vk) {
            return false;
        }
        if mods.win || (mods.alt && !mods.ctrl) {
            self.close_panel(); // switching away
            return false;
        }
        self.ui_dirty = true;
        self.wake = true;
        match vk {
            keys::VK_ESCAPE => self.close_panel(),
            keys::VK_RETURN => self.confirm_panel(),
            keys::VK_BACK => match &mut self.panel {
                Some(Panel::Picker { filter, index, .. }) => {
                    if mods.ctrl { filter.clear() } else { filter.pop(); }
                    *index = 0;
                }
                Some(Panel::Key { buffer, .. }) => {
                    if mods.ctrl { buffer.clear() } else { buffer.pop(); }
                }
                _ => {}
            },
            VK_UP | VK_DOWN | VK_PRIOR | VK_NEXT => {
                if let Some(Panel::Picker { side, filter, index }) = &mut self.panel {
                    let count = picker_items(*side, filter).len();
                    if count > 0 {
                        let step: isize = match vk {
                            VK_UP => -1,
                            VK_DOWN => 1,
                            VK_PRIOR => -8,
                            _ => 8,
                        };
                        *index = (*index as isize + step).clamp(0, count as isize - 1) as usize;
                    }
                }
            }
            keys::VK_V if mods.ctrl && !mods.alt => self.pending_paste = true,
            _ if mods.ctrl && !mods.alt => {} // other shortcuts do nothing here
            _ => {
                let window = if self.target != 0 { self.target } else { self.platform.foreground_window() };
                let (text, dead) = self.platform.key_to_text(vk, ev.scan, mods, self.caps_on, window);
                if !dead && !text.is_empty() {
                    self.panel_type(&text);
                }
            }
        }
        true
    }

    fn panel_type(&mut self, text: &str) {
        match &mut self.panel {
            Some(Panel::Picker { filter, index, .. }) => {
                filter.push_str(text);
                *index = 0;
            }
            Some(Panel::Key { buffer, .. }) => buffer.extend(text.chars().filter(|c| !c.is_whitespace())),
            _ => {}
        }
        self.ui_dirty = true;
    }

    fn edited(&mut self, handled: bool) -> bool {
        if handled {
            if self.flush_at.is_none() {
                self.flush_at = Some(Instant::now() + self.debounce());
            }
            self.ui_dirty = true;
            self.wake = true;
        }
        handled
    }

    /// The caret in the target may have moved: what's typed there is final.
    fn caret_moved(&mut self) {
        self.composer.reset();
        if !self.engine.typed.is_empty() || (!self.active && self.engine.has_live()) {
            self.engine.hard_commit();
            self.polish_deadlines.clear();
            self.ui_dirty = true;
            self.wake = true;
        }
    }

    pub fn on_mouse_down(&mut self, x: i32, y: i32) {
        if self.platform.is_own_window_at(x, y) {
            return; // click on the overlay or the tray menu: the caret stays put
        }
        if self.panel.is_some() {
            self.close_panel();
        }
        self.caret_moved();
    }

    fn paste(&mut self) {
        let Some(text) = self.platform.clipboard_text() else { return };
        if text.is_empty() {
            return;
        }
        if self.panel.as_ref().is_some_and(Panel::captures_keys) {
            let first_line = text.lines().next().unwrap_or("").trim().to_string();
            self.panel_type(&first_line);
        } else if self.active {
            self.engine.insert(&text);
            self.edited(true);
        }
    }

    /// The hook thread asked for work on the main loop (consumed once).
    pub fn take_wake(&mut self) -> bool {
        std::mem::take(&mut self.wake)
    }

    // ---- translation --------------------------------------------------------

    fn debounce(&self) -> Duration {
        let ms = self.cfg.debounce_ms;
        if self.backoff_until.is_some_and(|t| Instant::now() < t) {
            return Duration::from_millis(ms.max(500));
        }
        Duration::from_millis(ms)
    }

    fn flush(&mut self) {
        for r in self.engine.take_requests() {
            self.pool.request(r.seg_id, r.seq, &r.text, &self.cfg.source_lang, &self.cfg.target_lang);
        }
        self.dispatch_polish();
        self.schedule_sync(Duration::ZERO);
        self.ui_dirty = true;
    }

    pub fn on_notice(&mut self, notice: Notice) {
        match notice {
            Notice::Pool(e) => self.on_pool(e),
            Notice::Polish(req, result) => self.on_polish(req, result),
            Notice::KeyCheck(result) => match result {
                Ok(()) => {
                    let name = self.model_label();
                    self.show_status(&format!("Claude add-on is on ({name})"), false);
                }
                Err(e) => {
                    self.claude_blocked = e.fatal;
                    self.show_status(&e.message, true);
                }
            },
            Notice::MouseHookFailed => self.mouse_hook_failed(),
        }
    }

    fn spelling_on(&self) -> bool {
        self.cfg.autocorrect || self.cfg.flag_mistakes
    }

    fn on_pool(&mut self, event: PoolEvent) {
        match event {
            PoolEvent::Result { key, seq, source, translation, detected, correction, ms } => {
                let applied = self.engine.apply_translation(key, seq, &source, &translation);
                let mut fixed = false;
                if self.spelling_on() && self.engine.apply_spelling(key, seq, &source, correction.as_deref()) {
                    fixed = true;
                    self.edited(true); // translate the corrected text
                }
                if !applied {
                    if self.spelling_on() {
                        self.ui_dirty = true;
                    }
                    if !fixed {
                        return;
                    }
                }
                if !detected.is_empty() && self.cfg.source_lang == AUTO && detected != self.detected {
                    self.detected = detected;
                }
                if ms > 0.0 {
                    self.latency_ms = Some(ms);
                }
                self.dispatch_polish();
                self.schedule_sync(Duration::ZERO);
                self.ui_dirty = true;
            }
            PoolEvent::Error { key, message, retry_after } => {
                log::warn!("translation error: {message}");
                self.engine.invalidate(key);
                self.show_status(&message, true);
                let delay = Duration::from_secs_f64(retry_after.max(1.5));
                let now = Instant::now();
                self.backoff_until = Some(now + delay);
                self.flush_at = Some(now + delay);
            }
        }
    }

    // ---- Claude add-on ---------------------------------------------------------

    fn model_label(&self) -> String {
        LLM_MODELS
            .iter()
            .find(|(id, _)| *id == self.cfg.llm_model)
            .map(|(_, label)| label.split(" (").next().unwrap_or(label).to_string())
            .unwrap_or_else(|| self.cfg.llm_model.clone())
    }

    /// Recreate the Claude client after a settings change.
    fn rebuild_claude(&mut self, check_key: bool) {
        self.claude = None;
        self.claude_paused_until = None;
        self.claude_blocked = false;
        for (seg_id, token) in self.polish_deadlines.drain().map(|(k, _)| k).collect::<Vec<_>>() {
            self.engine.skip_polish(seg_id, token);
        }
        let key = self.cfg.llm_api_key.trim().to_string();
        if self.cfg.llm_enabled && !key.is_empty() {
            let notify = self.notify.clone();
            let claude = Claude::new(&key, &self.cfg.llm_model, Arc::new(move |req, res| notify(Notice::Polish(req, res))));
            if check_key {
                let notify = self.notify.clone();
                claude.check_key(Box::new(move |res| notify(Notice::KeyCheck(res))));
            } else {
                claude.warm();
            }
            self.claude = Some(claude);
        }
        self.engine.polish = self.claude.is_some();
        self.schedule_sync(Duration::ZERO);
        self.ui_dirty = true;
    }

    fn source_name(&self) -> String {
        if self.cfg.source_lang == AUTO {
            if self.detected.is_empty() {
                "the language it is written in".into()
            } else {
                language_name(&self.detected)
            }
        } else {
            language_name(&self.cfg.source_lang)
        }
    }

    fn dispatch_polish(&mut self) {
        if !self.engine.polish {
            return;
        }
        let now = Instant::now();
        let ready = !self.claude_blocked && self.claude_paused_until.is_none_or(|t| now >= t);
        let (source_name, target_name) = (self.source_name(), language_name(&self.cfg.target_lang));
        for job in self.engine.take_polish_jobs() {
            match &self.claude {
                Some(claude) if ready => {
                    self.polish_deadlines.insert((job.seg_id, job.token), now + Duration::from_millis(self.cfg.llm_timeout_ms));
                    claude.polish(
                        PolishRequest {
                            seg_id: job.seg_id,
                            token: job.token,
                            source: job.source,
                            draft: job.draft,
                            source_lang: self.cfg.source_lang.clone(),
                            target_lang: self.cfg.target_lang.clone(),
                            context_source: job.context_source,
                            context_target: job.context_target,
                        },
                        source_name.clone(),
                        target_name.clone(),
                    );
                }
                _ => {
                    self.engine.skip_polish(job.seg_id, job.token);
                }
            }
        }
    }

    fn on_polish(&mut self, req: PolishRequest, result: Result<Polished, LlmError>) {
        self.polish_deadlines.remove(&(req.seg_id, req.token));
        match result {
            Ok(p) => {
                if self.engine.apply_polish(req.seg_id, req.token, &p.translation, p.issues) {
                    self.claude_ms = Some(p.ms);
                }
            }
            Err(e) => {
                log::warn!("Claude: {}", e.message);
                self.engine.skip_polish(req.seg_id, req.token);
                if e.fatal {
                    self.claude_blocked = true;
                } else if e.retry_after > 0.0 {
                    self.claude_paused_until = Some(Instant::now() + Duration::from_secs_f64(e.retry_after));
                }
                self.show_status(&e.message, true);
            }
        }
        self.schedule_sync(Duration::ZERO);
        self.ui_dirty = true;
    }

    fn polish_timeouts(&mut self, now: Instant) {
        let expired: Vec<(u64, u64)> = self.polish_deadlines.iter().filter(|(_, t)| now >= **t).map(|(k, _)| *k).collect();
        if expired.is_empty() {
            return;
        }
        for (seg_id, token) in expired {
            self.polish_deadlines.remove(&(seg_id, token));
            self.engine.skip_polish(seg_id, token);
        }
        self.show_status("Claude took too long; kept Google's translation", false);
        self.schedule_sync(Duration::ZERO);
        self.ui_dirty = true;
    }

    // ---- typing into the target app ----------------------------------------------

    fn schedule_sync(&mut self, after: Duration) {
        let at = Instant::now() + after;
        if self.sync_at.is_none_or(|t| at < t) {
            self.sync_at = Some(at);
        }
    }

    fn sync(&mut self) {
        let (backspaces, text, desired) = self.engine.pending_edit();
        if backspaces == 0 && text.is_empty() {
            self.engine.mark_typed(desired);
            return;
        }
        if self.platform.modifiers().any() {
            self.schedule_sync(Duration::from_millis(25)); // never type while Ctrl/Shift/Alt is held
            return;
        }
        let target = self.target;
        if !self.platform.is_window(target) {
            self.show_status("Click into the app you want to type in", false);
            return;
        }
        let fg = self.platform.foreground_window();
        if fg != target {
            let own = self.platform.is_own_window(fg);
            if fg != 0 && !own && !self.platform.is_shell_window(fg) {
                self.poll_foreground(); // the user switched apps: that's the target now
                self.schedule_sync(Duration::ZERO);
                return;
            }
            if own && !self.own_ui_busy(fg) {
                if self.focus_attempts >= 5 {
                    self.focus_attempts = 0;
                    self.show_status("Couldn't switch back to the app; click into it", true);
                    return;
                }
                self.focus_attempts += 1;
                self.platform.focus_window(target); // hand the keyboard back to the app
                self.schedule_sync(Duration::from_millis(40));
                return;
            }
            if !own {
                // taskbar, Start menu, desktop: wait for the user
                self.show_status("Waiting: click back into the app you're typing in", false);
            }
            self.schedule_sync(Duration::from_millis(120)); // (or a panel or the tray menu is open)
            return;
        }
        self.focus_attempts = 0;
        if self.platform.send_text(backspaces, &text) {
            self.engine.mark_typed(desired);
        } else {
            self.show_status("Windows blocked typing into this app (is it running as administrator?)", true);
            self.engine.hard_commit();
            self.polish_deadlines.clear();
        }
        self.ui_dirty = true;
    }

    /// Leave the keyboard with our own window for now: a panel is open, or
    /// the tray menu is (tray-icon makes its hidden window the foreground
    /// window while the menu is up).
    fn own_ui_busy(&self, fg: isize) -> bool {
        self.panel.is_some() || self.platform.menu_open(fg)
    }

    fn poll_foreground(&mut self) {
        let fg = self.platform.foreground_window();
        if fg == 0 {
            return;
        }
        if self.platform.is_own_window(fg) {
            // The overlay got the keyboard (a click on it, or the tray menu
            // just closed); give it straight back so typing goes on where
            // it was.
            if !self.own_ui_busy(fg) && self.platform.is_window(self.target) {
                self.platform.focus_window(self.target);
            }
            return;
        }
        if self.platform.is_shell_window(fg) {
            return; // taskbar, tray, Start menu: keep the app the user was in
        }
        if fg != self.target {
            if !self.engine.typed.is_empty() {
                self.engine.hard_commit(); // the old app keeps what it has
                self.polish_deadlines.clear();
            }
            if self.panel.is_some() {
                self.close_panel();
            }
            self.target = fg;
            self.schedule_sync(Duration::ZERO); // anything still waiting goes to the new app
            self.ui_dirty = true;
        }
        let title = self.platform.window_title(fg);
        if title != self.target_title {
            self.target_title = title;
            self.ui_dirty = true;
        }
    }

    // ---- timers ----------------------------------------------------------------

    fn due(slot: &mut Option<Instant>, now: Instant) -> bool {
        if slot.is_some_and(|t| now >= t) {
            *slot = None;
            return true;
        }
        false
    }

    /// Run whatever is due. Called by the main loop after every event.
    pub fn tick(&mut self, now: Instant) {
        if std::mem::take(&mut self.pending_mask) {
            self.platform.send_mask_key();
        }
        if std::mem::take(&mut self.pending_toggle) {
            self.toggle();
        }
        if std::mem::take(&mut self.pending_paste) {
            self.paste();
        }
        if Self::due(&mut self.flush_at, now) {
            self.flush();
        }
        self.polish_timeouts(now);
        if Self::due(&mut self.sync_at, now) {
            self.sync();
        }
        if Self::due(&mut self.status_until, now) {
            self.status = None;
            self.ui_dirty = true;
        }
        if Self::due(&mut self.save_at, now) {
            self.save_now();
        }
        if self.drain_at.is_some_and(|t| now >= t) {
            self.drain_tick(now);
        }
        if Self::due(&mut self.poll_at, now) {
            self.poll_at = Some(now + FOREGROUND_EVERY);
            self.poll_foreground();
        }
        if Self::due(&mut self.warm_at, now) {
            self.warm_at = Some(now + WARM_EVERY);
            // A tiny request keeps the HTTP/2 connection open, so the first
            // word after turning translation on doesn't pay ~1.5 s of setup.
            if self.active || self.cfg.keep_connection_warm {
                self.pool.warm();
            }
            if self.active {
                if let Some(c) = &self.claude {
                    c.warm();
                }
            }
        }
        if Self::due(&mut self.heal_at, now) {
            self.heal_at = Some(now + HEAL_EVERY);
            if now.duration_since(self.last_key) >= HEAL_IDLE {
                self.platform.heal_hooks(self.mouse_hook_on);
            }
        }
    }

    /// When [`Controller::tick`] next has something to do.
    pub fn next_deadline(&self) -> Option<Instant> {
        [
            self.flush_at,
            self.sync_at,
            self.status_until,
            self.save_at,
            self.drain_at,
            self.poll_at,
            self.warm_at,
            self.heal_at,
            self.polish_deadlines.values().min().copied(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub fn take_effects(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.effects)
    }

    // ---- overlay ------------------------------------------------------------------

    fn show_status(&mut self, message: &str, error: bool) {
        if message.is_empty() {
            self.status = None;
        } else {
            self.status = Some((message.to_string(), error));
            self.status_until = Some(Instant::now() + STATUS_FOR);
        }
        self.ui_dirty = true;
        self.wake = true;
    }

    /// The overlay needs redrawing (consumed once).
    pub fn take_ui_dirty(&mut self) -> bool {
        std::mem::take(&mut self.ui_dirty)
    }

    pub fn view(&self) -> View {
        self.engine.view()
    }

    /// Everything the overlay shows, as JSON for the page.
    pub fn ui_state(&self) -> Value {
        let view = self.engine.view();
        let mut info = if self.target_title.is_empty() {
            "Click into Word, Google Docs or any text box".to_string()
        } else {
            format!("Typing into: {}", self.target_title)
        };
        if self.cfg.source_lang == AUTO && !self.detected.is_empty() {
            info = format!("Detected {} \u{b7} {info}", language_name(&self.detected));
        }
        let panel = match &self.panel {
            None => Value::Null,
            Some(Panel::Settings) => json!({"kind": "settings"}),
            Some(Panel::Picker { side, filter, index }) => {
                let items: Vec<Value> = picker_items(*side, filter).iter().map(|(c, n)| json!([c, n])).collect();
                json!({"kind": "picker", "side": if *side == Side::Source {"source"} else {"target"},
                       "filter": filter, "items": items, "index": index})
            }
            Some(Panel::Key { kind, buffer, .. }) => json!({
                "kind": "key",
                "for": if *kind == KeyKind::Llm {"llm"} else {"deepl"},
                "masked": "\u{2022}".repeat(buffer.chars().count().min(32)),
                "length": buffer.chars().count(),
            }),
        };
        json!({
            "active": self.active,
            "source": view.source,
            "target": view.target,
            "marks": view.marks.iter().map(|m| json!({
                "start": m.start, "end": m.end, "kind": m.kind, "suggestion": m.suggestion, "note": m.note
            })).collect::<Vec<_>>(),
            "info": info,
            "latency": self.latency_ms.map(|ms| format!("{ms:.0} ms")).unwrap_or_default(),
            "claude": if self.engine.polish { self.claude_ms.map(|ms| format!("Claude {:.1} s", ms / 1000.0)).unwrap_or_default() } else { String::new() },
            "status": self.status.as_ref().map(|(t, e)| json!({"text": t, "error": e})),
            "panel": panel,
            "settings": {
                "source": self.cfg.source_lang,
                "target": self.cfg.target_lang,
                "sourceName": if self.cfg.source_lang == AUTO { "Detect language".to_string() } else { language_name(&self.cfg.source_lang) },
                "targetName": language_name(&self.cfg.target_lang),
                "backend": if self.pool.translator().name() == "deepl" { "deepl" } else { "google" },
                "split": self.cfg.split_sentences,
                "autocorrect": self.cfg.autocorrect,
                "flags": self.cfg.flag_mistakes,
                "opacity": self.cfg.opacity,
                "opacities": OPACITIES,
                "llm": self.cfg.llm_enabled,
                "llmReady": self.claude.is_some() && !self.claude_blocked,
                "llmModel": self.cfg.llm_model,
                "models": LLM_MODELS.iter().map(|(id, label)| json!([id, label])).collect::<Vec<_>>(),
                "llmKey": mask(&self.cfg.llm_api_key),
                "deeplKey": mask(&self.cfg.deepl_api_key),
            },
        })
    }

    // ---- commands from the overlay and tray ------------------------------------------

    pub fn open_panel(&mut self, panel: Option<Panel>) {
        self.panel = panel;
        self.update_mouse_hook();
        self.ui_dirty = true;
    }

    fn close_panel(&mut self) {
        self.open_panel(None);
    }

    fn confirm_panel(&mut self) {
        match self.panel.clone() {
            Some(Panel::Picker { side, filter, index }) => {
                let items = picker_items(side, &filter);
                if let Some((code, _)) = items.get(index.min(items.len().saturating_sub(1))) {
                    self.pick(side, code);
                } else {
                    self.close_panel();
                }
            }
            Some(Panel::Key { kind, buffer, enable }) => self.save_key(kind, &buffer, enable),
            _ => self.close_panel(),
        }
    }

    fn pick(&mut self, side: Side, code: &str) {
        self.close_panel();
        let (mut source, mut target) = (self.cfg.source_lang.clone(), self.cfg.target_lang.clone());
        match side {
            Side::Source => source = code.to_string(),
            Side::Target => target = code.to_string(),
        }
        if source == target {
            // picking the other side's language swaps them
            match side {
                Side::Source => target = self.cfg.source_lang.clone(),
                Side::Target => source = self.cfg.target_lang.clone(),
            }
            if source == target || target == AUTO {
                return;
            }
        }
        self.set_languages(&source, &target);
    }

    fn set_languages(&mut self, source: &str, target: &str) {
        if source == self.cfg.source_lang && target == self.cfg.target_lang {
            return;
        }
        self.cfg.source_lang = source.to_string();
        self.cfg.target_lang = target.to_string();
        self.detected.clear();
        self.polish_deadlines.clear();
        self.engine.retranslate_all();
        self.edited(true);
        self.save_soon();
    }

    fn swap(&mut self) {
        let (source, target) = (self.cfg.source_lang.clone(), self.cfg.target_lang.clone());
        let mut new_target = if source == AUTO { normalize(&self.detected) } else { source };
        if new_target.is_empty() || new_target == target {
            new_target = if target != "en" { "en".into() } else { "es".into() };
        }
        self.set_languages(&target, &new_target);
    }

    fn choose_backend(&mut self, backend: &str) {
        let have_key = !self.cfg.deepl_api_key.trim().is_empty()
            || std::env::var("DEEPL_API_KEY").is_ok_and(|k| !k.trim().is_empty());
        if backend == "deepl" && !have_key {
            self.open_panel(Some(Panel::Key { kind: KeyKind::Deepl, buffer: String::new(), enable: true }));
            return;
        }
        self.use_backend(backend);
    }

    fn use_backend(&mut self, backend: &str) {
        self.cfg.backend = backend.to_string();
        let (translator, note) = make_translator(backend, &self.cfg.deepl_api_key, true);
        self.pool.set_translator(translator);
        self.pool.warm();
        if !note.is_empty() {
            self.show_status(&note, true);
        }
        self.engine.retranslate_all();
        self.polish_deadlines.clear();
        self.edited(true);
        self.save_soon();
    }

    fn save_key(&mut self, kind: KeyKind, key: &str, enable: bool) {
        self.close_panel();
        let key = key.trim();
        if key.is_empty() {
            return;
        }
        match kind {
            KeyKind::Deepl => {
                self.cfg.deepl_api_key = key.to_string();
                if enable || self.cfg.backend == "deepl" {
                    self.use_backend("deepl");
                }
            }
            KeyKind::Llm => {
                self.cfg.llm_api_key = key.to_string();
                if enable {
                    self.cfg.llm_enabled = true;
                }
                self.rebuild_claude(self.cfg.llm_enabled);
            }
        }
        self.save_soon();
    }

    fn set_llm(&mut self, on: bool) {
        if on && self.cfg.llm_api_key.trim().is_empty() {
            self.open_panel(Some(Panel::Key { kind: KeyKind::Llm, buffer: String::new(), enable: true }));
            return;
        }
        self.cfg.llm_enabled = on;
        self.rebuild_claude(on);
        if !on {
            self.show_status("Claude add-on is off", false);
        }
        self.save_soon();
    }

    pub fn on_geometry(&mut self, x: i32, y: i32, width: u32, height: u32) {
        self.cfg.x = Some(x);
        self.cfg.y = Some(y);
        self.cfg.width = width.max(config::MIN_WIDTH);
        self.cfg.height = height.max(config::MIN_HEIGHT);
        self.save_at = Some(Instant::now() + Duration::from_millis(800));
    }

    fn save_soon(&mut self) {
        self.save_at = Some(Instant::now() + Duration::from_millis(300));
    }

    fn save_now(&mut self) {
        self.save_at = None;
        if let Some(path) = &self.config_path {
            if let Err(e) = self.cfg.save(path, &self.secrets) {
                log::error!("could not save settings: {e}");
            }
        }
    }

    pub fn tray_toggle(&mut self) {
        self.toggle();
    }

    /// A message from the overlay page.
    pub fn handle_ui(&mut self, message: &str) {
        let Ok(msg) = serde_json::from_str::<Value>(message) else {
            log::warn!("bad message from the overlay");
            return;
        };
        let s = |k: &str| msg.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let b = |k: &str| msg.get(k).and_then(Value::as_bool).unwrap_or(false);
        self.ui_dirty = true;
        match s("cmd").as_str() {
            "ready" => {}
            "toggle" => self.toggle(),
            "swap" => self.swap(),
            "panel" => {
                let panel = match s("name").as_str() {
                    "settings" => Some(Panel::Settings),
                    "source" | "target" => {
                        let side = if s("name") == "source" { Side::Source } else { Side::Target };
                        let current = if side == Side::Source { &self.cfg.source_lang } else { &self.cfg.target_lang };
                        let index = picker_items(side, "").iter().position(|(c, _)| c == current).unwrap_or(0);
                        Some(Panel::Picker { side, filter: String::new(), index })
                    }
                    "deeplKey" => Some(Panel::Key { kind: KeyKind::Deepl, buffer: String::new(), enable: false }),
                    "llmKey" => Some(Panel::Key { kind: KeyKind::Llm, buffer: String::new(), enable: !self.cfg.llm_enabled }),
                    _ => None,
                };
                self.open_panel(panel);
            }
            "pick" => {
                if let Some(Panel::Picker { side, .. }) = self.panel.clone() {
                    let code = s("value");
                    if code == AUTO || crate::languages::is_known(&code) {
                        self.pick(side, &code);
                    }
                }
            }
            "keySave" => self.confirm_panel(),
            "keyPaste" => {
                self.pending_paste = true;
                self.wake = true;
            }
            "keyClear" => match s("for").as_str() {
                "llm" => {
                    self.cfg.llm_api_key.clear();
                    self.cfg.llm_enabled = false;
                    self.rebuild_claude(false);
                    self.save_soon();
                }
                "deepl" => {
                    self.cfg.deepl_api_key.clear();
                    if self.cfg.backend == "deepl" {
                        self.use_backend("google");
                    }
                    self.save_soon();
                }
                _ => {}
            },
            "backend" => self.choose_backend(&s("value")),
            "split" => {
                self.cfg.split_sentences = b("on");
                self.engine.split_sentences = b("on");
                self.save_soon();
            }
            "autocorrect" => {
                self.cfg.autocorrect = b("on");
                self.engine.autocorrect = b("on");
                self.save_soon();
            }
            "flags" => {
                self.cfg.flag_mistakes = b("on");
                self.engine.flag_mistakes = b("on");
                self.save_soon();
            }
            "llm" => self.set_llm(b("on")),
            "llmModel" => {
                let model = s("value");
                if LLM_MODELS.iter().any(|(id, _)| *id == model) && model != self.cfg.llm_model {
                    self.cfg.llm_model = model;
                    self.rebuild_claude(self.cfg.llm_enabled);
                    self.save_soon();
                }
            }
            "opacity" => {
                if let Some(v) = msg.get("value").and_then(Value::as_f64) {
                    self.cfg.opacity = v.clamp(0.3, 1.0);
                    self.save_soon();
                }
            }
            "drag" => self.effects.push(Effect::Drag),
            "resize" => self.effects.push(Effect::Resize),
            "hide" => {
                self.close_panel();
                self.effects.push(Effect::Overlay(Some(false)));
            }
            "quit" => self.effects.push(Effect::Quit),
            other => log::warn!("unknown overlay command {other:?}"),
        }
    }

    pub fn request_effect(&mut self, effect: Effect) {
        self.effects.push(effect);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::translators::{Translation, TranslationError, Translator};
    use std::sync::Mutex;

    /// Stands in for Google so these tests never touch the network: requests
    /// stay unanswered, and each test answers them itself via `on_notice`.
    struct NoNetwork;

    impl Translator for NoNetwork {
        fn name(&self) -> &'static str {
            "google"
        }
        fn translate(&self, _: &str, _: &str, _: &str) -> Result<Translation, TranslationError> {
            std::thread::sleep(Duration::from_secs(600));
            Err(TranslationError::new("offline"))
        }
    }

    /// A pretend desktop: one app window (7) and the overlay (99).
    #[derive(Default)]
    struct FakeState {
        foreground: isize,
        typed: String,
        sends: Vec<(usize, String)>,
        focus_calls: Vec<isize>,
        mouse_hook: Option<bool>,
        clipboard: Option<String>,
        mods: Mods,
        menu_open: bool,
    }

    struct Fake(Arc<Mutex<FakeState>>);

    impl Platform for Fake {
        fn modifiers(&self) -> Mods {
            self.0.lock().unwrap().mods
        }
        fn caps_lock_on(&self) -> bool {
            false
        }
        fn key_to_text(&self, vk: u16, _: u16, mods: Mods, _: bool, _: isize) -> (String, bool) {
            match vk {
                0x41..=0x5A => {
                    let c = (vk as u8 as char).to_ascii_lowercase();
                    (if mods.shift { c.to_ascii_uppercase() } else { c }.to_string(), false)
                }
                0x20 => (" ".into(), false),
                0xBE => (".".into(), false),
                0xDE => ("\u{b4}".into(), true), // dead acute
                _ => (String::new(), false),
            }
        }
        fn foreground_window(&self) -> isize {
            self.0.lock().unwrap().foreground
        }
        fn is_own_window(&self, w: isize) -> bool {
            w == 99 || w == 98 // overlay, tray icon's hidden window
        }
        fn window_title(&self, w: isize) -> String {
            format!("Window {w}")
        }
        fn is_shell_window(&self, w: isize) -> bool {
            w == 50
        }
        fn is_window(&self, w: isize) -> bool {
            w != 0
        }
        fn menu_open(&self, w: isize) -> bool {
            w == 98 && self.0.lock().unwrap().menu_open
        }
        fn is_own_window_at(&self, x: i32, _: i32) -> bool {
            x >= 1000
        }
        fn focus_window(&self, w: isize) -> bool {
            let mut s = self.0.lock().unwrap();
            s.focus_calls.push(w);
            s.foreground = w;
            true
        }
        fn send_text(&self, backspaces: usize, text: &str) -> bool {
            let mut s = self.0.lock().unwrap();
            for _ in 0..backspaces {
                s.typed.pop();
            }
            s.typed.push_str(text);
            s.sends.push((backspaces, text.to_string()));
            true
        }
        fn send_mask_key(&self) {}
        fn clipboard_text(&self) -> Option<String> {
            self.0.lock().unwrap().clipboard.clone()
        }
        fn set_mouse_hook(&self, on: bool) {
            self.0.lock().unwrap().mouse_hook = Some(on);
        }
        fn heal_hooks(&self, _: bool) {}
    }

    /// Controller with the fake desktop; notices are collected, not applied.
    fn setup() -> (Controller, Arc<Mutex<FakeState>>, Arc<Mutex<Vec<Notice>>>) {
        let state = Arc::new(Mutex::new(FakeState { foreground: 7, ..Default::default() }));
        let notices = Arc::new(Mutex::new(Vec::new()));
        let sink = notices.clone();
        let notify: Notify = Arc::new(move |n| sink.lock().unwrap().push(n));
        let secrets = Secrets { protect: |s| Some(s.to_string()), unprotect: |s| Some(s.to_string()) };
        let mut cfg = Config::default();
        cfg.target_lang = "fr".into();
        let mut c = Controller::new(cfg, None, secrets, Box::new(Fake(state.clone())), notify);
        c.pool.set_translator(Arc::new(NoNetwork));
        c.start();
        (c, state, notices)
    }

    fn key(c: &mut Controller, vk: u16) -> bool {
        let swallowed = c.on_key(KeyEvent { vk, scan: 0, down: true, injected: false });
        c.on_key(KeyEvent { vk, scan: 0, down: false, injected: false });
        swallowed
    }

    fn type_text(c: &mut Controller, text: &str) {
        for ch in text.chars() {
            let vk = match ch {
                ' ' => 0x20,
                '.' => 0xBE,
                c => c.to_ascii_uppercase() as u16,
            };
            assert!(key(c, vk), "key {ch:?} should be swallowed");
        }
    }

    /// The pool's answer to request `seq` for segment `key`.
    fn answer(c: &mut Controller, key: u64, seq: u64, source: &str, translation: &str) {
        c.on_notice(Notice::Pool(PoolEvent::Result {
            key,
            seq,
            source: source.into(),
            translation: translation.into(),
            detected: String::new(),
            correction: None,
            ms: 0.0,
        }));
    }

    fn later() -> Instant {
        Instant::now() + Duration::from_secs(1)
    }

    #[test]
    fn keys_pass_through_while_off() {
        let (mut c, _, _) = setup();
        assert!(!key(&mut c, 0x41));
        assert_eq!(c.engine.current().source, "");
    }

    #[test]
    fn ctrl_alt_t_toggles_on_the_main_loop() {
        let (mut c, state, _) = setup();
        state.lock().unwrap().mods = Mods { ctrl: true, alt: true, ..Default::default() };
        assert!(c.on_key(KeyEvent { vk: keys::VK_T, scan: 0, down: true, injected: false }));
        assert!(c.take_wake());
        state.lock().unwrap().mods = Mods::default();
        assert!(c.on_key(KeyEvent { vk: keys::VK_T, scan: 0, down: false, injected: false })); // key-up swallowed too
        c.tick(Instant::now());
        assert!(c.active);
        assert_eq!(state.lock().unwrap().mouse_hook, Some(true));
    }

    #[test]
    fn typing_is_translated_and_typed_into_the_target() {
        let (mut c, state, notices) = setup();
        c.set_active(true);
        type_text(&mut c, "hi");
        assert_eq!(c.engine.current().source, "hi");
        c.tick(later()); // flush
        // answer the request the way the pool would
        let reqs: Vec<Notice> = notices.lock().unwrap().drain(..).collect();
        assert!(reqs.is_empty(), "the real pool answers asynchronously");
        c.on_notice(Notice::Pool(PoolEvent::Result {
            key: c.engine.current().id,
            seq: 1,
            source: "hi".into(),
            translation: "salut".into(),
            detected: "en".into(),
            correction: None,
            ms: 120.0,
        }));
        c.tick(later());
        assert_eq!(state.lock().unwrap().typed, "salut");
        let ui = c.ui_state();
        assert_eq!(ui["source"], "hi");
        assert_eq!(ui["target"], "salut");
        assert_eq!(ui["latency"], "120 ms");
        assert!(ui["info"].as_str().unwrap().starts_with("Detected English"));
    }

    #[test]
    fn dead_keys_compose_accents() {
        let (mut c, _, _) = setup();
        c.set_active(true);
        assert!(key(&mut c, 0xDE));
        type_text(&mut c, "e");
        assert_eq!(c.engine.current().source, "\u{e9}");
    }

    #[test]
    fn arrow_keys_commit_and_go_to_the_app() {
        let (mut c, state, _) = setup();
        c.set_active(true);
        type_text(&mut c, "a");
        c.engine.take_requests();
        let id = c.engine.current().id;
        c.engine.apply_translation(id, 1, "a", "A");
        c.tick(later());
        assert_eq!(state.lock().unwrap().typed, "A");
        assert!(!key(&mut c, 0x25)); // Left arrow
        assert!(!c.engine.has_live());
    }

    #[test]
    fn click_elsewhere_commits_but_click_on_overlay_does_not() {
        let (mut c, _, _) = setup();
        c.set_active(true);
        c.engine.insert("x");
        c.engine.take_requests();
        let id = c.engine.current().id;
        c.engine.apply_translation(id, 1, "x", "X");
        c.tick(later());
        c.on_mouse_down(1200, 10);
        assert_eq!(c.engine.typed, "X");
        c.on_mouse_down(10, 10);
        assert_eq!(c.engine.typed, "");
    }

    #[test]
    fn focus_is_handed_back_when_the_overlay_takes_it() {
        let (mut c, state, _) = setup();
        state.lock().unwrap().foreground = 99;
        c.tick(later());
        assert_eq!(state.lock().unwrap().focus_calls, [7]);
        // but not while a panel is open
        c.open_panel(Some(Panel::Settings));
        state.lock().unwrap().foreground = 99;
        c.poll_foreground();
        assert_eq!(state.lock().unwrap().focus_calls, [7]);
    }

    #[test]
    fn the_tray_menu_keeps_the_keyboard_until_it_closes() {
        let (mut c, state, _) = setup();
        c.set_active(true);
        type_text(&mut c, "hi");
        c.tick(later()); // "hi" goes out as request 1
        let id = c.engine.current().id;
        {
            // tray-icon makes its hidden window the foreground one while its menu is up
            let mut s = state.lock().unwrap();
            s.foreground = 98;
            s.menu_open = true;
        }
        answer(&mut c, id, 1, "hi", "salut");
        c.tick(later());
        {
            let s = state.lock().unwrap();
            assert!(s.focus_calls.is_empty(), "taking the keyboard back would close the menu");
            assert_eq!(s.typed, "");
        }
        state.lock().unwrap().menu_open = false; // an item was picked, or Esc
        c.tick(later() + Duration::from_secs(1)); // hands the keyboard back to the app
        c.tick(later() + Duration::from_secs(2)); // and types
        let s = state.lock().unwrap();
        assert_eq!(s.focus_calls, [7]);
        assert_eq!(s.typed, "salut");
        assert_eq!(c.target, 7);
    }

    #[test]
    fn switching_apps_moves_the_target() {
        let (mut c, state, _) = setup();
        assert_eq!(c.target, 7);
        state.lock().unwrap().foreground = 8;
        c.tick(later());
        assert_eq!(c.target, 8);
        state.lock().unwrap().foreground = 50; // taskbar: ignored
        c.tick(later() + Duration::from_secs(1));
        assert_eq!(c.target, 8);
    }

    #[test]
    fn picker_takes_keys_without_focus_and_picks() {
        let (mut c, _, _) = setup();
        c.set_active(true);
        c.handle_ui(r#"{"cmd":"panel","name":"target"}"#);
        type_text(&mut c, "ger");
        match &c.panel {
            Some(Panel::Picker { filter, .. }) => assert_eq!(filter, "ger"),
            other => panic!("{other:?}"),
        }
        assert_eq!(c.engine.current().source, ""); // not translated text
        assert!(key(&mut c, keys::VK_RETURN));
        assert_eq!(c.cfg.target_lang, "de");
        assert!(c.panel.is_none());
    }

    #[test]
    fn picker_filter_ranks_prefix_matches_first() {
        let items = picker_items(Side::Target, "chin");
        assert_eq!(items[0].0, "zh-CN");
        let items = picker_items(Side::Source, "");
        assert_eq!(items[0].0, AUTO);
        assert!(picker_items(Side::Target, "zzz").is_empty());
        assert_eq!(picker_items(Side::Target, "simpl")[0].0, "zh-CN"); // word inside the name
    }

    #[test]
    fn picking_the_other_sides_language_swaps() {
        let (mut c, _, _) = setup();
        c.cfg.source_lang = "en".into();
        c.handle_ui(r#"{"cmd":"panel","name":"source"}"#);
        c.handle_ui(r#"{"cmd":"pick","value":"fr"}"#);
        assert_eq!((c.cfg.source_lang.as_str(), c.cfg.target_lang.as_str()), ("fr", "en"));
    }

    #[test]
    fn api_key_is_typed_or_pasted_and_never_sent_to_the_page() {
        let (mut c, state, notices) = setup();
        state.lock().unwrap().clipboard = Some("  sk-ant-abcdefghijklmnop  \nsecond line".into());
        c.handle_ui(r#"{"cmd":"llm","on":true}"#); // no key yet: asks for one
        assert!(matches!(c.panel, Some(Panel::Key { kind: KeyKind::Llm, enable: true, .. })));
        state.lock().unwrap().mods = Mods { ctrl: true, ..Default::default() };
        assert!(c.on_key(KeyEvent { vk: keys::VK_V, scan: 0, down: true, injected: false }));
        state.lock().unwrap().mods = Mods::default();
        c.tick(Instant::now()); // paste happens on the main loop
        let ui = c.ui_state().to_string();
        assert!(!ui.contains("abcdefghijklmnop"));
        assert!(key(&mut c, keys::VK_RETURN));
        assert_eq!(c.cfg.llm_api_key, "sk-ant-abcdefghijklmnop");
        assert!(c.cfg.llm_enabled && c.engine.polish);
        assert!(c.ui_state()["settings"]["llmKey"].as_str().unwrap().ends_with("mnop"));
        assert!(!c.ui_state().to_string().contains("abcdefghijklmnop"));
        drop(notices);
    }

    #[test]
    fn escape_closes_a_panel_without_saving() {
        let (mut c, _, _) = setup();
        c.handle_ui(r#"{"cmd":"panel","name":"deeplKey"}"#);
        type_text(&mut c, "abc");
        assert!(key(&mut c, keys::VK_ESCAPE));
        assert!(c.panel.is_none());
        assert_eq!(c.cfg.deepl_api_key, "");
    }

    #[test]
    fn click_outside_closes_panels() {
        let (mut c, state, _) = setup();
        c.handle_ui(r#"{"cmd":"panel","name":"settings"}"#);
        assert_eq!(state.lock().unwrap().mouse_hook, Some(true));
        c.on_mouse_down(10, 10);
        assert!(c.panel.is_none());
        assert_eq!(state.lock().unwrap().mouse_hook, Some(false));
    }

    #[test]
    fn swap_uses_the_detected_language() {
        let (mut c, _, _) = setup();
        c.detected = "de".into();
        c.handle_ui(r#"{"cmd":"swap"}"#);
        assert_eq!((c.cfg.source_lang.as_str(), c.cfg.target_lang.as_str()), ("fr", "de"));
    }

    #[test]
    fn turning_off_drains_then_commits() {
        let (mut c, _, _) = setup();
        c.set_active(true);
        c.engine.insert("hello");
        c.set_active(false);
        assert!(c.engine.has_live());
        c.tick(Instant::now() + Duration::from_secs(5));
        assert!(!c.engine.has_live());
    }

    #[test]
    fn a_late_translation_is_still_typed_after_turning_off() {
        let (mut c, state, _) = setup();
        c.set_active(true);
        type_text(&mut c, "hi");
        c.tick(later());
        let id = c.engine.current().id;
        c.set_active(false);
        answer(&mut c, id, 1, "hi", "salut");
        c.tick(Instant::now());
        assert_eq!(state.lock().unwrap().typed, "salut");
        assert_eq!(state.lock().unwrap().mouse_hook, Some(true), "clicks still count while draining");
        c.tick(Instant::now() + Duration::from_secs(5));
        assert!(!c.engine.has_live());
        assert_eq!(state.lock().unwrap().mouse_hook, Some(false));
    }

    #[test]
    fn typing_into_the_app_while_draining_drops_the_late_translation() {
        let (mut c, state, _) = setup();
        c.set_active(true);
        type_text(&mut c, "hi");
        c.tick(later());
        let id = c.engine.current().id;
        c.set_active(false);
        assert!(!key(&mut c, 0x41), "keys go to the app once off");
        assert!(!c.engine.has_live());
        answer(&mut c, id, 1, "hi", "salut");
        c.tick(Instant::now());
        assert_eq!(state.lock().unwrap().typed, "", "never typed over the user's own text");
    }

    #[test]
    fn turning_back_on_while_draining_keeps_the_text_live() {
        let (mut c, _, _) = setup();
        c.set_active(true);
        c.engine.insert("hello");
        c.set_active(false);
        c.set_active(true);
        c.tick(Instant::now() + Duration::from_secs(5));
        assert!(c.engine.has_live());
    }

    #[test]
    fn polish_timeout_keeps_googles_translation() {
        let (mut c, state, notices) = setup();
        c.cfg.llm_api_key = "sk-ant-test".into();
        c.cfg.llm_enabled = true;
        c.cfg.llm_timeout_ms = 1000;
        c.rebuild_claude(false);
        c.set_active(true);
        c.engine.insert("Hi.");
        c.engine.newline();
        c.engine.take_requests();
        let id = c.engine.segments[0].id;
        c.on_notice(Notice::Pool(PoolEvent::Result {
            key: id, seq: 1, source: "Hi.".into(), translation: "Salut.".into(),
            detected: String::new(), correction: None, ms: 50.0,
        }));
        c.tick(Instant::now());
        assert_eq!(state.lock().unwrap().typed, "Salut."); // no line break until polished
        assert_eq!(c.polish_deadlines.len(), 1);
        c.tick(Instant::now() + Duration::from_secs(2)); // Claude never answered
        assert_eq!(state.lock().unwrap().typed, "Salut.\n");
        assert!(c.polish_deadlines.is_empty());
        drop(notices);
    }

    #[test]
    fn polish_result_replaces_the_sentence() {
        let (mut c, state, _) = setup();
        c.cfg.llm_api_key = "sk-ant-test".into();
        c.cfg.llm_enabled = true;
        c.rebuild_claude(false);
        c.set_active(true);
        c.engine.insert("Hi. ");
        c.engine.take_requests();
        let id = c.engine.segments[0].id;
        c.on_notice(Notice::Pool(PoolEvent::Result {
            key: id, seq: 1, source: "Hi. ".into(), translation: "Salut. ".into(),
            detected: String::new(), correction: None, ms: 50.0,
        }));
        c.tick(Instant::now());
        let (&(seg_id, token), _) = c.polish_deadlines.iter().next().unwrap();
        let req = PolishRequest {
            seg_id, token, source: "Hi. ".into(), draft: "Salut. ".into(), source_lang: "auto".into(),
            target_lang: "fr".into(), context_source: String::new(), context_target: String::new(),
        };
        c.on_notice(Notice::Polish(req, Ok(Polished { translation: "Bonjour. ".into(), issues: vec![], ms: 800.0 })));
        c.tick(Instant::now());
        assert_eq!(state.lock().unwrap().typed, "Bonjour. ");
        assert_eq!(c.ui_state()["claude"], "Claude 0.8 s");
        assert!(!c.engine.has_live());
    }

    #[test]
    fn fatal_claude_error_stops_asking() {
        let (mut c, _, _) = setup();
        c.cfg.llm_api_key = "sk-ant-bad".into();
        c.cfg.llm_enabled = true;
        c.rebuild_claude(false);
        c.on_notice(Notice::KeyCheck(Err(LlmError { message: "Claude rejected the API key".into(), retry_after: 0.0, fatal: true })));
        assert_eq!(c.ui_state()["settings"]["llmReady"], false);
        c.engine.insert("Hi. ");
        c.engine.take_requests();
        let id = c.engine.segments[0].id;
        c.engine.apply_translation(id, 1, "Hi. ", "Salut. ");
        c.dispatch_polish();
        assert!(c.polish_deadlines.is_empty()); // skipped, not sent
        assert!(!c.engine.polish_pending());
    }

    #[test]
    fn mask_keeps_only_the_ends() {
        assert_eq!(mask(""), "");
        assert_eq!(mask("short"), "\u{2022}".repeat(5));
        assert_eq!(mask("sk-ant-api03-abcdefWXYZ"), "sk-ant-\u{2026}WXYZ");
    }
}
