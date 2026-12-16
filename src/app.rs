//! The overlay window (a WebView showing ui/), the tray icon and the event
//! loop. Everything here runs on the main thread, except the hook callbacks.

use crate::config::{self, Config, Secrets};
use crate::controller::{Controller, Effect, Notice, Notify};
use crate::win32::{self, HookHandlers, Win32Platform};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;
use tao::dpi::{LogicalSize, PhysicalPosition};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::platform::windows::{WindowBuilderExtWindows, WindowExtWindows};
use tao::window::{ResizeDirection, WindowBuilder};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use wry::{WebContext, WebViewBuilder};

const PAGE: &str = include_str!("../ui/index.html");
const STYLE: &str = include_str!("../ui/style.css");
const SCRIPT: &str = include_str!(concat!(env!("OUT_DIR"), "/app.js"));
const TOOLTIP_OFF: &str = "Live Translate (Ctrl+Alt+T to turn on/off)";
const TOOLTIP_ON: &str = "Live Translate: ON (Ctrl+Alt+T to turn off)";

/// The overlay page with its style and script inlined.
pub fn page() -> String {
    PAGE.replacen("/*STYLE*/", STYLE, 1).replacen("/*SCRIPT*/", SCRIPT, 1)
}

enum UserEvent {
    Wake,
    Notice(Notice),
    Ipc(String),
    Tray(TrayIconEvent),
    Menu(MenuEvent),
}

/// Posts events to the main loop from any thread.
#[derive(Clone)]
struct Waker(Arc<Mutex<EventLoopProxy<UserEvent>>>);

impl Waker {
    fn send(&self, event: UserEvent) {
        let proxy = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let _ = proxy.send_event(event);
    }
}

fn lock(c: &Mutex<Controller>) -> MutexGuard<'_, Controller> {
    c.lock().unwrap_or_else(|e| e.into_inner())
}

/// Start the app; returns the process exit code.
pub fn run() -> i32 {
    crate::logging::init(&config::config_dir().join("livetranslate.log"));
    let (_mutex, first) = win32::single_instance("LiveTranslateOverlay");
    if !first {
        win32::message_box(
            "Live Translate is already running.\nLook for its A\u{6587} icon in the taskbar tray.",
            "Live Translate",
        );
        return 0;
    }
    match start() {
        Ok(never) => match never {},
        Err(e) => {
            log::error!("could not start: {e}");
            win32::message_box(&format!("Live Translate could not start:\n\n{e}"), "Live Translate");
            1
        }
    }
}

fn webview_data_dir() -> std::path::PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from).unwrap_or_else(config::config_dir);
    base.join("LiveTranslate").join("webview")
}

fn start() -> Result<std::convert::Infallible, String> {
    let secrets = Secrets { protect: win32::protect, unprotect: win32::unprotect };
    let path = config::default_path();
    let cfg = Config::load(&path, &secrets);
    let (width, height, saved) = (cfg.width, cfg.height, cfg.x.zip(cfg.y));

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let waker = Waker(Arc::new(Mutex::new(event_loop.create_proxy())));

    // ---- window ---------------------------------------------------------------
    let window = WindowBuilder::new()
        .with_title("Live Translate")
        .with_decorations(false)
        .with_transparent(true)
        .with_always_on_top(true)
        .with_skip_taskbar(true)
        .with_undecorated_shadow(false)
        .with_focused(false)
        .with_visible(false)
        .with_min_inner_size(LogicalSize::new(config::MIN_WIDTH, config::MIN_HEIGHT))
        .with_inner_size(LogicalSize::new(width, height))
        .build(&event_loop)
        .map_err(|e| format!("could not create the window: {e}"))?;
    let hwnd = window.hwnd();
    // Clicking the overlay must never take the keyboard from Word or Docs.
    win32::make_overlay_window(hwnd);
    let size = window.outer_size();
    let (x, y) = match saved {
        Some((x, y)) if win32::on_a_screen(x + 40, y + 20) => (x, y),
        _ => {
            let (left, _, right, bottom) = win32::primary_work_area();
            let margin = (40.0 * window.scale_factor()) as i32;
            (left + (right - left - size.width as i32) / 2, bottom - size.height as i32 - margin)
        }
    };
    window.set_outer_position(PhysicalPosition::new(x, y));

    // ---- controller --------------------------------------------------------------
    let notify: Notify = {
        let w = waker.clone();
        Arc::new(move |n| w.send(UserEvent::Notice(n)))
    };
    let ctrl = Arc::new(Mutex::new(Controller::new(cfg, Some(path), secrets, Box::new(Win32Platform), notify)));

    // ---- overlay page --------------------------------------------------------------
    let mut context = WebContext::new(Some(webview_data_dir()));
    let ipc = waker.clone();
    let webview = WebViewBuilder::new_with_web_context(&mut context)
        .with_transparent(true)
        .with_focused(false)
        .with_html(page())
        .with_ipc_handler(move |req| ipc.send(UserEvent::Ipc(req.body().clone())))
        .build(&window)
        .map_err(|e| {
            format!("the WebView2 runtime is needed to draw the overlay ({e}).\nInstall it from https://go.microsoft.com/fwlink/p/?LinkId=2124703")
        })?;

    // ---- tray icon ---------------------------------------------------------------------
    let menu = Menu::new();
    let show_item = MenuItem::new("Show / hide overlay", true, None);
    let toggle_item = MenuItem::new("Translation on / off\tCtrl+Alt+T", true, None);
    let quit_item = MenuItem::new("Quit", true, None);
    menu.append_items(&[&show_item, &toggle_item, &PredefinedMenuItem::separator(), &quit_item])
        .map_err(|e| format!("tray menu: {e}"))?;
    let (show_id, toggle_id, quit_id) = (show_item.id().clone(), toggle_item.id().clone(), quit_item.id().clone());
    let icon = tray_icon::Icon::from_rgba(win32::draw_icon(32), 32, 32).map_err(|e| format!("tray icon: {e}"))?;
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip(TOOLTIP_OFF)
        .with_icon(icon)
        .build()
        .map_err(|e| format!("tray icon: {e}"))?;
    {
        let w = waker.clone();
        TrayIconEvent::set_event_handler(Some(move |e| w.send(UserEvent::Tray(e))));
        let w = waker.clone();
        MenuEvent::set_event_handler(Some(Arc::new(move |e| w.send(UserEvent::Menu(e)))));
    }

    // ---- keyboard and mouse hooks ------------------------------------------------------------
    let (key_ctrl, key_waker) = (ctrl.clone(), waker.clone());
    let (mouse_ctrl, mouse_waker) = (ctrl.clone(), waker.clone());
    let failed_waker = waker.clone();
    win32::start_hooks(
        HookHandlers {
            on_key: Box::new(move |ev| {
                let mut c = lock(&key_ctrl);
                let swallow = c.on_key(ev);
                if c.take_wake() {
                    key_waker.send(UserEvent::Wake);
                }
                swallow
            }),
            on_mouse_down: Box::new(move |x, y| {
                lock(&mouse_ctrl).on_mouse_down(x, y);
                mouse_waker.send(UserEvent::Wake);
            }),
        },
        Box::new(move || failed_waker.send(UserEvent::Notice(Notice::MouseHookFailed))),
    )
    .map_err(|e| format!("could not watch the keyboard: {e}"))?;

    lock(&ctrl).start();
    win32::show_no_activate(hwnd, true);
    log::info!("overlay ready (ex-style {:#x})", win32::ex_style(hwnd));

    // ---- event loop -----------------------------------------------------------------------------
    // Dropped on quit, which removes the icon; otherwise Windows can leave a
    // dead icon in the tray until the mouse passes over it.
    let mut tray = Some(tray);
    let mut tray_active = false;
    let mut quitting = false;
    event_loop.run(move |event, _, control_flow| {
        let _keep_alive = &context;
        match event {
            Event::UserEvent(UserEvent::Wake) => {}
            Event::UserEvent(UserEvent::Notice(n)) => lock(&ctrl).on_notice(n),
            Event::UserEvent(UserEvent::Ipc(message)) => lock(&ctrl).handle_ui(&message),
            Event::UserEvent(UserEvent::Tray(TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            })) => lock(&ctrl).request_effect(Effect::Overlay(None)),
            Event::UserEvent(UserEvent::Tray(_)) => {}
            Event::UserEvent(UserEvent::Menu(e)) => {
                let mut c = lock(&ctrl);
                if e.id == show_id {
                    c.request_effect(Effect::Overlay(None));
                } else if e.id == toggle_id {
                    c.tray_toggle();
                } else if e.id == quit_id {
                    c.request_effect(Effect::Quit);
                }
            }
            Event::WindowEvent { event: WindowEvent::Moved(_) | WindowEvent::Resized(_), .. } => {
                if let Ok(pos) = window.outer_position() {
                    let size = window.inner_size().to_logical::<f64>(window.scale_factor());
                    lock(&ctrl).on_geometry(pos.x, pos.y, size.width.round() as u32, size.height.round() as u32);
                }
            }
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => lock(&ctrl).request_effect(Effect::Quit),
            Event::LoopDestroyed => {
                win32::stop_hooks();
                tray = None;
                lock(&ctrl).stop();
                log::info!("stopped");
                log::logger().flush();
            }
            Event::MainEventsCleared => {
                let (effects, state, deadline, active) = {
                    let mut c = lock(&ctrl);
                    c.tick(Instant::now());
                    let state = c.take_ui_dirty().then(|| c.ui_state().to_string());
                    (c.take_effects(), state, c.next_deadline(), c.active)
                };
                if let Some(state) = state {
                    if let Err(e) = webview.evaluate_script(&format!("window.render&&window.render({state})")) {
                        log::warn!("overlay update failed: {e}");
                    }
                }
                if active != tray_active {
                    tray_active = active;
                    if let Some(tray) = &tray {
                        let _ = tray.set_tooltip(Some(if active { TOOLTIP_ON } else { TOOLTIP_OFF }));
                    }
                }
                for effect in effects {
                    match effect {
                        Effect::Overlay(show) => {
                            let show = show.unwrap_or(!win32::is_visible(hwnd));
                            win32::show_no_activate(hwnd, show);
                        }
                        Effect::Drag => {
                            let _ = window.drag_window();
                        }
                        Effect::Resize => {
                            let _ = window.drag_resize_window(ResizeDirection::SouthEast);
                        }
                        Effect::Quit => quitting = true,
                    }
                }
                *control_flow = if quitting {
                    ControlFlow::Exit
                } else if let Some(t) = deadline {
                    ControlFlow::WaitUntil(t)
                } else {
                    ControlFlow::Wait
                };
            }
            _ => {}
        }
    })
}
