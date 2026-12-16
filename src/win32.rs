//! The Windows calls the app needs: low-level keyboard and mouse hooks (on
//! their own thread), SendInput typing, window and focus helpers, the
//! clipboard, DPAPI for stored keys, and the tray icon picture.

use crate::controller::{KeyEvent, Mods, Platform};
use crate::keys::{self, Step};
use std::ffi::c_void;
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};
use std::sync::OnceLock;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Security::Cryptography::*;
use windows_sys::Win32::System::DataExchange::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::*;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// Marks keystrokes we send ourselves.
pub const INJECT_TAG: usize = 0x4C54_524E;
const TOUNICODE_NO_STATE_CHANGE: u32 = 0x4; // Windows 10 1607+: keep dead-key state
const CF_UNICODETEXT: u32 = 13;
const LLMHF_INJECTED: u32 = 0x1;

const WM_APP_MOUSE_ON: u32 = WM_APP + 1;
const WM_APP_MOUSE_OFF: u32 = WM_APP + 2;
const WM_APP_HEAL: u32 = WM_APP + 3;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn hwnd(h: isize) -> HWND {
    h as HWND
}

// ---- hooks ------------------------------------------------------------------

/// What the hook thread calls into. Both run on the hook thread and must be
/// quick: Windows drops a hook that is too slow.
pub struct HookHandlers {
    /// Return true to swallow the key.
    pub on_key: Box<dyn Fn(KeyEvent) -> bool + Send + Sync>,
    pub on_mouse_down: Box<dyn Fn(i32, i32) + Send + Sync>,
}

static HANDLERS: OnceLock<HookHandlers> = OnceLock::new();
static KB_HOOK: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static MOUSE_HOOK: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static HOOK_THREAD: AtomicU32 = AtomicU32::new(0);

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points to a KBDLLHOOKSTRUCT.
        let kb = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        let injected = kb.flags & LLKHF_INJECTED != 0;
        // Our own typing goes straight through, without touching any lock.
        if !(injected && kb.dwExtraInfo == INJECT_TAG) {
            if let Some(h) = HANDLERS.get() {
                let event = KeyEvent {
                    vk: kb.vkCode as u16,
                    scan: kb.scanCode as u16,
                    down: wparam as u32 == WM_KEYDOWN || wparam as u32 == WM_SYSKEYDOWN,
                    injected,
                };
                let swallow = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (h.on_key)(event)));
                match swallow {
                    Ok(true) => return 1,
                    Ok(false) => {}
                    Err(_) => log::error!("keyboard hook handler panicked"),
                }
            }
        }
    }
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let msg = wparam as u32;
        if matches!(msg, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN) {
            // SAFETY: for HC_ACTION, lparam points to an MSLLHOOKSTRUCT.
            let ms = unsafe { &*(lparam as *const MSLLHOOKSTRUCT) };
            if ms.flags & LLMHF_INJECTED == 0 {
                if let Some(h) = HANDLERS.get() {
                    let (x, y) = (ms.pt.x, ms.pt.y);
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (h.on_mouse_down)(x, y))).is_err() {
                        log::error!("mouse hook handler panicked");
                    }
                }
            }
        }
    }
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}

fn install(slot: &AtomicPtr<c_void>, id: WINDOWS_HOOK_ID, proc_: HOOKPROC) -> bool {
    if !slot.load(Ordering::SeqCst).is_null() {
        return true;
    }
    let h = unsafe { SetWindowsHookExW(id, proc_, GetModuleHandleW(std::ptr::null()), 0) };
    if h.is_null() {
        log::error!("SetWindowsHookExW({id}) failed: error {}", unsafe { GetLastError() });
        return false;
    }
    slot.store(h, Ordering::SeqCst);
    true
}

fn uninstall(slot: &AtomicPtr<c_void>) {
    let h = slot.swap(std::ptr::null_mut(), Ordering::SeqCst);
    if !h.is_null() {
        unsafe { UnhookWindowsHookEx(h) };
    }
}

/// Start the hook thread. It installs the keyboard hook straight away and
/// the mouse hook on request, and runs until [`stop_hooks`].
pub fn start_hooks(handlers: HookHandlers, on_mouse_failed: Box<dyn Fn() + Send>) -> std::io::Result<()> {
    if HANDLERS.set(handlers).is_err() {
        return Err(std::io::Error::other("hooks already started"));
    }
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new().name("hooks".into()).spawn(move || {
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        // Make sure this thread has a message queue before anyone posts to it.
        unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), WM_USER, WM_USER, PM_NOREMOVE) };
        HOOK_THREAD.store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
        let ok = install(&KB_HOOK, WH_KEYBOARD_LL, Some(keyboard_proc));
        let _ = tx.send(ok);
        loop {
            let r = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
            if r <= 0 {
                break; // WM_QUIT or error
            }
            match msg.message {
                WM_APP_MOUSE_ON => {
                    if !install(&MOUSE_HOOK, WH_MOUSE_LL, Some(mouse_proc)) {
                        on_mouse_failed();
                    }
                }
                WM_APP_MOUSE_OFF => uninstall(&MOUSE_HOOK),
                WM_APP_HEAL => {
                    // Windows silently removes a hook whose callback was ever
                    // too slow; re-attaching while idle makes that harmless.
                    uninstall(&KB_HOOK);
                    install(&KB_HOOK, WH_KEYBOARD_LL, Some(keyboard_proc));
                    if msg.wParam != 0 {
                        uninstall(&MOUSE_HOOK);
                        if !install(&MOUSE_HOOK, WH_MOUSE_LL, Some(mouse_proc)) {
                            on_mouse_failed();
                        }
                    }
                }
                _ => unsafe {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                },
            }
        }
        uninstall(&MOUSE_HOOK);
        uninstall(&KB_HOOK);
    })?;
    match rx.recv() {
        Ok(true) => Ok(()),
        _ => Err(std::io::Error::other("the keyboard hook could not be installed")),
    }
}

fn post_hook_thread(msg: u32, wparam: usize) {
    let id = HOOK_THREAD.load(Ordering::SeqCst);
    if id != 0 {
        unsafe { PostThreadMessageW(id, msg, wparam, 0) };
    }
}

pub fn stop_hooks() {
    post_hook_thread(WM_QUIT, 0);
}

pub fn keyboard_hook_installed() -> bool {
    !KB_HOOK.load(Ordering::SeqCst).is_null()
}

pub fn mouse_hook_installed() -> bool {
    !MOUSE_HOOK.load(Ordering::SeqCst).is_null()
}

// ---- keyboard ---------------------------------------------------------------

fn down(vk: u16) -> bool {
    unsafe { GetAsyncKeyState(vk as i32) as u16 & 0x8000 != 0 }
}

pub fn modifiers() -> Mods {
    Mods {
        shift: down(keys::VK_SHIFT),
        ctrl: down(keys::VK_CONTROL),
        alt: down(keys::VK_MENU),
        win: down(keys::VK_LWIN) || down(keys::VK_RWIN),
    }
}

pub fn caps_lock_on() -> bool {
    unsafe { GetKeyState(keys::VK_CAPITAL as i32) & 1 != 0 }
}

/// The input language of the window's thread (what the user types with).
pub fn keyboard_layout(window: isize) -> isize {
    let thread = if window != 0 { unsafe { GetWindowThreadProcessId(hwnd(window), std::ptr::null_mut()) } } else { 0 };
    unsafe { GetKeyboardLayout(thread) as isize }
}

/// (text, is_dead_key) the key would produce in the given layout.
pub fn key_to_text(vk: u16, scan: u16, mods: Mods, caps: bool, layout: isize) -> (String, bool) {
    let mut state = [0u8; 256];
    if mods.shift {
        state[keys::VK_SHIFT as usize] = 0x80;
        state[keys::VK_LSHIFT as usize] = 0x80;
    }
    if mods.ctrl {
        state[keys::VK_CONTROL as usize] = 0x80;
        state[keys::VK_LCONTROL as usize] = 0x80;
    }
    if mods.alt {
        state[keys::VK_MENU as usize] = 0x80;
        state[keys::VK_RMENU as usize] = 0x80;
    }
    if caps {
        state[keys::VK_CAPITAL as usize] = 0x01;
    }
    let mut buf = [0u16; 8];
    let n = unsafe {
        ToUnicodeEx(vk as u32, scan as u32, state.as_ptr(), buf.as_mut_ptr(), buf.len() as i32, TOUNICODE_NO_STATE_CHANGE, layout as HKL)
    };
    if n < 0 {
        return (String::from_utf16_lossy(&buf[..1]), true);
    }
    let text = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
    if text.chars().any(|c| (c as u32) < 0x20 || c as u32 == 0x7F) {
        return (String::new(), false); // control characters (Ctrl+letter etc.)
    }
    (text, false)
}

// ---- typing -----------------------------------------------------------------

fn key_input(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: INJECT_TAG } },
    }
}

fn build_inputs(steps: &[Step]) -> Vec<INPUT> {
    let mut out = Vec::with_capacity(steps.len() * 2);
    for step in steps {
        match *step {
            Step::Vk(vk) => {
                let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
                out.push(key_input(vk, scan, 0));
                out.push(key_input(vk, scan, KEYEVENTF_KEYUP));
            }
            Step::Unit(unit) => {
                out.push(key_input(0, unit, KEYEVENTF_UNICODE));
                out.push(key_input(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
            }
        }
    }
    out
}

/// Press Backspace `backspaces` times, then type `text`, into the window with
/// keyboard focus. One SendInput call, so it can't interleave with the
/// user's own keys.
pub fn send_text(backspaces: usize, text: &str) -> bool {
    let steps = keys::plan_keystrokes(backspaces, text);
    if steps.is_empty() {
        return true;
    }
    let inputs = build_inputs(&steps);
    let sent = unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), std::mem::size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        log::warn!("SendInput sent {sent} of {} events (error {})", inputs.len(), unsafe { GetLastError() });
        return false;
    }
    true
}

/// After swallowing a key while Alt is held, Windows would open the app's
/// menu bar when Alt is released; an unassigned key in between prevents that.
pub fn send_mask_key() {
    let inputs = build_inputs(&[Step::Vk(keys::VK_MASK)]);
    unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), std::mem::size_of::<INPUT>() as i32) };
}

// ---- windows ----------------------------------------------------------------

pub fn foreground_window() -> isize {
    unsafe { GetForegroundWindow() as isize }
}

pub fn window_pid(window: isize) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd(window), &mut pid) };
    pid
}

pub fn window_title(window: isize) -> String {
    let n = unsafe { GetWindowTextLengthW(hwnd(window)) };
    if n <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; n as usize + 1];
    let got = unsafe { GetWindowTextW(hwnd(window), buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..got.max(0) as usize])
}

pub fn window_class(window: isize) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd(window), buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// Taskbar, tray, desktop, Start/search, Alt+Tab: never a place to type into.
const SHELL_CLASSES: &[&str] = &[
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "NotifyIconOverflowWindow",
    "TopLevelWindowForOverflowXamlIsland",
    "Progman",
    "WorkerW",
    "Windows.UI.Core.CoreWindow",
    "XamlExplorerHostIslandWindow",
    "MultitaskingViewFrame",
    "ForegroundStaging",
    "TaskListThumbnailWnd",
];

pub fn is_shell_window(window: isize) -> bool {
    SHELL_CLASSES.contains(&window_class(window).as_str())
}

pub fn is_window(window: isize) -> bool {
    window != 0 && unsafe { IsWindow(hwnd(window)) } != 0
}

/// Top-level window under a screen point (the WebView inside the overlay
/// belongs to another process, so its own window would mislead).
pub fn root_window_at(x: i32, y: i32) -> isize {
    let w = unsafe { WindowFromPoint(POINT { x, y }) };
    if w.is_null() {
        return 0;
    }
    unsafe { GetAncestor(w, GA_ROOT) as isize }
}

/// A menu is open on the window's thread (menu mode, as for the tray menu).
pub fn menu_open(window: isize) -> bool {
    let thread = unsafe { GetWindowThreadProcessId(hwnd(window), std::ptr::null_mut()) };
    if thread == 0 {
        return false;
    }
    let mut info: GUITHREADINFO = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
    let ok = unsafe { GetGUIThreadInfo(thread, &mut info) } != 0;
    ok && info.flags & (GUI_INMENUMODE | GUI_POPUPMENUMODE | GUI_SYSTEMMENUMODE) != 0
}

pub fn focus_window(window: isize) -> bool {
    unsafe {
        if IsIconic(hwnd(window)) != 0 {
            ShowWindow(hwnd(window), SW_RESTORE);
        }
        SetForegroundWindow(hwnd(window)) != 0
    }
}

/// Clicking the overlay must never take focus away from Word or Docs, and
/// it has no taskbar button or Alt+Tab entry. tao sets WS_EX_APPWINDOW,
/// which would force both back, so it is cleared. Call before the window
/// is first shown.
pub fn make_overlay_window(window: isize) {
    unsafe {
        let style = GetWindowLongPtrW(hwnd(window), GWL_EXSTYLE) & !(WS_EX_APPWINDOW as isize);
        SetWindowLongPtrW(hwnd(window), GWL_EXSTYLE, style | (WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW) as isize);
    }
}

pub fn ex_style(window: isize) -> u32 {
    unsafe { GetWindowLongPtrW(hwnd(window), GWL_EXSTYLE) as u32 }
}

pub fn show_no_activate(window: isize, show: bool) {
    unsafe {
        ShowWindow(hwnd(window), if show { SW_SHOWNOACTIVATE } else { SW_HIDE });
        if show {
            SetWindowPos(hwnd(window), HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }
}

pub fn is_visible(window: isize) -> bool {
    unsafe { IsWindowVisible(hwnd(window)) != 0 }
}

/// Some part of the rectangle is on a screen.
pub fn on_a_screen(x: i32, y: i32) -> bool {
    !unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONULL) }.is_null()
}

/// Work area of the primary screen: (left, top, right, bottom).
pub fn primary_work_area() -> (i32, i32, i32, i32) {
    unsafe {
        let mon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        GetMonitorInfoW(mon, &mut info);
        let r = info.rcWork;
        (r.left, r.top, r.right, r.bottom)
    }
}

pub fn clipboard_text() -> Option<String> {
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return None;
        }
        let mut out = None;
        let handle = GetClipboardData(CF_UNICODETEXT);
        if !handle.is_null() {
            let ptr = GlobalLock(handle) as *const u16;
            if !ptr.is_null() {
                let mut len = 0;
                while *ptr.add(len) != 0 {
                    len += 1;
                }
                out = Some(String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len)));
                GlobalUnlock(handle);
            }
        }
        CloseClipboard();
        out
    }
}

/// (handle, first instance). Keep the handle for the app's lifetime.
pub fn single_instance(name: &str) -> (isize, bool) {
    let n = wide(&format!("Local\\{name}"));
    unsafe {
        let h = CreateMutexW(std::ptr::null(), 0, n.as_ptr());
        let first = GetLastError() != ERROR_ALREADY_EXISTS;
        (h as isize, first)
    }
}

pub fn message_box(text: &str, title: &str) {
    let (t, c) = (wide(text), wide(title));
    unsafe { MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), MB_OK | MB_ICONINFORMATION) };
}

// ---- stored secrets (DPAPI) ---------------------------------------------------

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(B64[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let mut buf = 0u32;
    let mut bits = 0;
    for c in text.bytes().filter(|c| !c.is_ascii_whitespace()) {
        if c == b'=' {
            break;
        }
        let v = B64.iter().position(|&x| x == c)? as u32;
        buf = buf << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits & 0xFF) as u8);
        }
    }
    Some(out)
}

fn dpapi(data: &[u8], protect: bool) -> Option<Vec<u8>> {
    unsafe {
        let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
        let mut output = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
        let ok = if protect {
            CryptProtectData(&input, std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut output)
        } else {
            CryptUnprotectData(&input, std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut output)
        };
        if ok == 0 || output.pbData.is_null() {
            return None;
        }
        let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(output.pbData as HLOCAL);
        Some(bytes)
    }
}

pub fn protect(secret: &str) -> Option<String> {
    dpapi(secret.as_bytes(), true).map(|b| base64_encode(&b))
}

pub fn unprotect(blob: &str) -> Option<String> {
    let data = base64_decode(blob)?;
    String::from_utf8(dpapi(&data, false)?).ok()
}

// ---- tray icon picture --------------------------------------------------------

/// "A文" in white on a rounded blue square, as RGBA.
pub fn draw_icon(size: i32) -> Vec<u8> {
    let s = size as usize;
    let mut rgba = vec![0u8; s * s * 4];
    unsafe {
        let dc = CreateCompatibleDC(std::ptr::null_mut());
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = size;
        info.bmiHeader.biHeight = -size; // top-down
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        let mut bits: *mut c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
        if bmp.is_null() || bits.is_null() {
            DeleteDC(dc);
            return rgba;
        }
        let old = SelectObject(dc, bmp);
        let px = std::slice::from_raw_parts_mut(bits as *mut u32, s * s);
        px.fill(0x000284c7); // BGRX: #0284c7
        let face = wide("Segoe UI");
        let font = CreateFontW(-(size * 5 / 16), 0, 0, 0, FW_BOLD as i32, 0, 0, 0, DEFAULT_CHARSET as u32, OUT_DEFAULT_PRECIS as u32, CLIP_DEFAULT_PRECIS as u32, ANTIALIASED_QUALITY as u32, (DEFAULT_PITCH | FF_DONTCARE) as u32, face.as_ptr());
        let old_font = SelectObject(dc, font);
        SetTextColor(dc, 0x00FFFFFF);
        SetBkMode(dc, TRANSPARENT as i32);
        let mut text = wide("A文");
        let mut rect = RECT { left: 0, top: 0, right: size, bottom: size };
        DrawTextW(dc, text.as_mut_ptr(), -1, &mut rect, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
        SelectObject(dc, old_font);
        DeleteObject(font);
        GdiFlush();
        // Rounded-square mask with soft edges.
        let (inset, radius) = (size as f32 / 16.0, size as f32 * 14.0 / 64.0);
        for y in 0..s {
            for x in 0..s {
                let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
                let (lo, hi) = (inset + radius, size as f32 - inset - radius);
                let dx = if fx < lo { lo - fx } else if fx > hi { fx - hi } else { 0.0 };
                let dy = if fy < lo { lo - fy } else if fy > hi { fy - hi } else { 0.0 };
                let d = (dx * dx + dy * dy).sqrt() - radius;
                let a = (0.5 - d).clamp(0.0, 1.0);
                let p = px[y * s + x];
                let i = (y * s + x) * 4;
                rgba[i] = (p >> 16 & 0xFF) as u8;
                rgba[i + 1] = (p >> 8 & 0xFF) as u8;
                rgba[i + 2] = (p & 0xFF) as u8;
                rgba[i + 3] = (a * 255.0).round() as u8;
            }
        }
        SelectObject(dc, old);
        DeleteObject(bmp);
        DeleteDC(dc);
    }
    rgba
}

// ---- the real platform ----------------------------------------------------------

/// [`Platform`] backed by Win32.
pub struct Win32Platform;

impl Platform for Win32Platform {
    fn modifiers(&self) -> Mods {
        modifiers()
    }
    fn caps_lock_on(&self) -> bool {
        caps_lock_on()
    }
    fn key_to_text(&self, vk: u16, scan: u16, mods: Mods, caps: bool, window: isize) -> (String, bool) {
        key_to_text(vk, scan, mods, caps, keyboard_layout(window))
    }
    fn foreground_window(&self) -> isize {
        foreground_window()
    }
    fn is_own_window(&self, window: isize) -> bool {
        window != 0 && window_pid(window) == std::process::id()
    }
    fn window_title(&self, window: isize) -> String {
        window_title(window)
    }
    fn is_shell_window(&self, window: isize) -> bool {
        is_shell_window(window)
    }
    fn is_window(&self, window: isize) -> bool {
        is_window(window)
    }
    fn menu_open(&self, window: isize) -> bool {
        menu_open(window)
    }
    fn is_own_window_at(&self, x: i32, y: i32) -> bool {
        // The overlay, or the tray menu (a top-level popup of this process).
        let root = root_window_at(x, y);
        root != 0 && window_pid(root) == std::process::id()
    }
    fn focus_window(&self, window: isize) -> bool {
        focus_window(window)
    }
    fn send_text(&self, backspaces: usize, text: &str) -> bool {
        send_text(backspaces, text)
    }
    fn send_mask_key(&self) {
        send_mask_key()
    }
    fn clipboard_text(&self) -> Option<String> {
        clipboard_text()
    }
    fn set_mouse_hook(&self, on: bool) {
        post_hook_thread(if on { WM_APP_MOUSE_ON } else { WM_APP_MOUSE_OFF }, 0);
    }
    fn heal_hooks(&self, mouse: bool) {
        post_hook_thread(WM_APP_HEAL, usize::from(mouse));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_round_trip() {
        for s in ["", "f", "fo", "foo", "foob", "fooba", "foobar"] {
            assert_eq!(base64_decode(&base64_encode(s.as_bytes())).unwrap(), s.as_bytes());
        }
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert!(base64_decode("!!").is_none());
    }

    #[test]
    fn dpapi_round_trip() {
        let blob = protect("sk-ant-secret").unwrap();
        assert!(!blob.contains("secret"));
        assert_eq!(unprotect(&blob).unwrap(), "sk-ant-secret");
        assert!(unprotect("AAAA").is_none());
    }

    #[test]
    fn icon_has_opaque_middle_and_clear_corners() {
        let px = draw_icon(32);
        assert_eq!(px.len(), 32 * 32 * 4);
        assert_eq!(px[3], 0); // corner transparent
        let mid = (16 * 32 + 2) * 4;
        assert_eq!(px[mid + 3], 255);
    }

    #[test]
    fn inputs_are_tagged_and_paired() {
        let inputs = build_inputs(&keys::plan_keystrokes(1, "a\n"));
        assert_eq!(inputs.len(), 6);
        for i in &inputs {
            assert_eq!(unsafe { i.Anonymous.ki.dwExtraInfo }, INJECT_TAG);
        }
    }
}
