"""Wires the keyboard hook, translation pool, engine and overlay together.

Flow while translation is ON:
  key press -> keyboard hook swallows it -> Engine.insert (overlay shows it)
  -> after debounce_ms, changed segments go to the TranslationPool
  -> newest result comes back -> Engine works out backspaces + new text
  -> SendInput types that into the app you were in (Word, Docs, ...).
The target app keeps keyboard focus the whole time; the overlay never takes it.
"""

from __future__ import annotations

import logging
import os
import sys
import time

from PySide6.QtCore import QObject, Qt, QTimer, Signal
from PySide6.QtGui import QAction, QColor, QFont, QIcon, QPainter, QPixmap
from PySide6.QtWidgets import QApplication, QInputDialog, QLineEdit, QMenu, QMessageBox, QSystemTrayIcon

from . import keys, win32
from .config import Config, config_dir
from .engine import Engine
from .languages import AUTO, language_name, normalize
from .overlay import Overlay
from .translators import TranslationPool, make_translator

log = logging.getLogger("livetranslate")

DRAIN_MS = 2500  # after turning off, how long late translations may still be typed
HEAL_EVERY_MS = 20_000  # how often to re-attach the hooks while the user is idle
HEAL_IDLE_S = 3.0


class Controller(QObject):
    _result = Signal(int, int, str, str, str, float)
    _error = Signal(int, str, float)

    def __init__(self, cfg: Config, overlay: Overlay):
        super().__init__()
        self.cfg = cfg
        self.overlay = overlay
        self.engine = Engine(split_sentences=cfg.split_sentences)
        translator, note = make_translator(cfg.backend, cfg.deepl_api_key)
        self.pool = TranslationPool(translator, self._result.emit, self._error.emit)
        self._result.connect(self._on_result)
        self._error.connect(self._on_error)
        self.composer = keys.DeadKeyComposer()
        self.kb_hook = win32.KeyboardHook(self._on_key)
        self.mouse_hook = win32.MouseHook(self._on_mouse_down)

        self.active = False
        self.target = None
        self._target_title = ""
        self._pid = os.getpid()
        self._pressed: set[int] = set()
        self._swallowed: set[int] = set()
        self._caps_on = win32.caps_lock_on()
        self._last_toggle = 0.0
        self._backoff_until = 0.0
        self._focus_attempts = 0
        self._detected = ""
        self._last_key = time.monotonic()
        self._drain_token = 0

        self._flush_timer = self._single_shot(self._flush)
        self._sync_timer = self._single_shot(self._sync)
        self._ui_timer = self._single_shot(self._refresh_ui)
        self._status_timer = self._single_shot(lambda: self.overlay.set_status(""))
        self._save_timer = self._single_shot(self.cfg.save)
        self._fg_timer = QTimer(self)
        self._fg_timer.setInterval(120)
        self._fg_timer.timeout.connect(self._poll_foreground)
        self._warm_timer = QTimer(self)
        self._warm_timer.setInterval(45_000)
        self._warm_timer.timeout.connect(self._keep_warm)
        self._heal_timer = QTimer(self)
        self._heal_timer.setInterval(HEAL_EVERY_MS)
        self._heal_timer.timeout.connect(self._heal_hooks)

        o = overlay
        o.toggle_clicked.connect(self.toggle)
        o.languages_changed.connect(self._on_languages)
        o.swap_clicked.connect(self._swap)
        o.backend_chosen.connect(self._on_backend)
        o.deepl_key_clicked.connect(self._ask_deepl_key)
        o.split_sentences_toggled.connect(self._on_split)
        o.opacity_chosen.connect(self._on_opacity)
        o.quit_clicked.connect(QApplication.quit)
        o.geometry_changed.connect(self._on_geometry)
        if note:
            self._show_status(note)

    def _single_shot(self, fn) -> QTimer:
        timer = QTimer(self)
        timer.setSingleShot(True)
        timer.timeout.connect(fn)
        return timer

    # ---- lifecycle ---------------------------------------------------

    def start(self) -> None:
        self.kb_hook.install()
        self._fg_timer.start()
        self._warm_timer.start()
        self._heal_timer.start()
        self.pool.warm()
        self._poll_foreground()
        self._refresh_ui()

    def stop(self) -> None:
        self._fg_timer.stop()
        self._warm_timer.stop()
        self._heal_timer.stop()
        self.kb_hook.uninstall()
        self.mouse_hook.uninstall()
        self.pool.shutdown()
        self._on_geometry()

    def toggle(self) -> None:
        now = time.monotonic()
        if now - self._last_toggle < 0.3:
            return
        self._last_toggle = now
        self.set_active(not self.active)

    def set_active(self, on: bool) -> None:
        if on == self.active:
            return
        self.active = on
        self.composer.reset()
        self._drain_token += 1
        if on:
            self._install_mouse_hook()
            self._poll_foreground()
            self.pool.warm()
        else:
            # Let the last translation land, but stop capturing keys now.
            self.engine.finish()
            self._flush()
            token = self._drain_token
            QTimer.singleShot(DRAIN_MS, lambda: self._drain_done(token))
        self.overlay.set_active(on)
        self._schedule_ui()

    def _install_mouse_hook(self) -> None:
        try:
            self.mouse_hook.install()
        except OSError:
            log.exception("mouse hook failed")
            self._show_status("Can't watch mouse clicks: click into the app, then press Esc before typing")

    def _drain_done(self, token: int) -> None:
        if self.active or token != self._drain_token:
            return  # turned on again (or off again later) since then
        self.mouse_hook.uninstall()
        if self.engine.has_live():
            self.engine.hard_commit()
            self._schedule_ui()

    # ---- keyboard (runs inside the hook: keep it quick) --------------

    def _on_key(self, ev: win32.KeyEvent) -> bool:
        if ev.injected:
            return False  # our own typing, or another tool's
        self._last_key = time.monotonic()
        vk = ev.vk
        if not ev.down:
            self._pressed.discard(vk)
            if vk in self._swallowed:
                self._swallowed.discard(vk)
                return True
            return False
        repeat = vk in self._pressed
        self._pressed.add(vk)
        if vk == keys.VK_CAPITAL and not repeat:
            self._caps_on = not self._caps_on

        mods = win32.modifiers()
        if vk == keys.VK_T and mods.ctrl and mods.alt and not mods.shift and not mods.win:
            self._swallow(vk, mods)
            QTimer.singleShot(0, self.toggle)
            return True

        if not self.active:
            # Typing straight into the app while a late translation is still
            # due: drop it, so we never backspace over the user's own text.
            if vk not in keys.MODIFIER_VKS and self.engine.has_live():
                self._caret_moved()
            return False

        if self._handle_key(ev, mods):
            self._swallow(vk, mods)
            return True
        return False

    def _swallow(self, vk: int, mods: win32.Mods) -> None:
        self._swallowed.add(vk)
        if mods.alt:
            QTimer.singleShot(0, win32.send_mask_key)

    def _handle_key(self, ev: win32.KeyEvent, mods: win32.Mods) -> bool:
        vk = ev.vk
        if vk in keys.MODIFIER_VKS:
            return False
        if mods.win or (mods.alt and not mods.ctrl):
            self._caret_moved()  # Alt+Tab, Win+..., menu keys
            return False
        if mods.ctrl and not mods.alt:
            if vk == keys.VK_BACK:
                return self._edited(self.engine.delete_back(word=True))
            if vk == keys.VK_V:
                QTimer.singleShot(0, self._paste)
                return True
            self._caret_moved()  # Ctrl+Z, Ctrl+S, Ctrl+arrows ... go to the app
            return False
        if vk == keys.VK_BACK:
            self.composer.reset()
            return self._edited(self.engine.delete_back())
        if vk == keys.VK_RETURN:
            self.composer.reset()
            self.engine.newline()
            return self._edited(True)
        if vk == keys.VK_ESCAPE:
            self.composer.reset()
            if self.engine.has_live():
                self.engine.finish()
                return self._edited(True)
            self.engine.clear_history()
            self._schedule_ui()
            return False
        if vk == keys.VK_TAB:
            self._caret_moved()
            return False

        text, dead = win32.key_to_text(vk, ev.scan, mods, self._caps_on, self._layout())
        if dead:
            out = self.composer.dead(text)
            if out:
                self.engine.insert(out)
                self._edited(True)
            return True
        if text:
            self.engine.insert(self.composer.feed(text))
            return self._edited(True)
        self.composer.reset()
        if vk not in keys.NEUTRAL_VKS:
            self._caret_moved()  # arrows, Home/End, Delete, F-keys ...
        return False

    def _layout(self):
        return win32.keyboard_layout(self.target or win32.foreground_window())

    def _edited(self, handled: bool) -> bool:
        if handled:
            if not self._flush_timer.isActive():
                self._flush_timer.start(self._debounce_ms())
            self._schedule_ui()
        return handled

    def _caret_moved(self) -> None:
        """The caret in the target may have moved: what's typed there is final."""
        self.composer.reset()
        if self.engine.typed or (not self.active and self.engine.has_live()):
            self.engine.hard_commit()
            self._schedule_ui()

    def _on_mouse_down(self, x: int, y: int) -> None:
        hwnd = win32.window_at(x, y)
        if hwnd and win32.window_pid(hwnd) == self._pid:
            return  # click on the overlay or its menus
        self._caret_moved()

    def _paste(self) -> None:
        text = QApplication.clipboard().text()
        if text:
            self.engine.insert(text)
            self._edited(True)

    # ---- translation -------------------------------------------------

    def _debounce_ms(self) -> int:
        if time.monotonic() < self._backoff_until:
            return max(self.cfg.debounce_ms, 500)
        return self.cfg.debounce_ms

    def _flush(self) -> None:
        for seg_id, seq, text in self.engine.take_requests():
            self.pool.request(seg_id, seq, text, self.cfg.source_lang, self.cfg.target_lang)
        self._schedule_sync()
        self._schedule_ui()

    def _on_result(self, seg_id: int, seq: int, source: str, translation: str,
                   detected: str, ms: float) -> None:
        if not self.engine.apply_translation(seg_id, seq, source, translation):
            return
        if detected and self.cfg.source_lang == AUTO and detected != self._detected:
            self._detected = detected
            self.overlay.set_detected(language_name(detected))
        if ms > 0:
            self.overlay.set_latency(ms)
        self._schedule_sync()
        self._schedule_ui()

    def _on_error(self, seg_id: int, message: str, retry_after: float) -> None:
        log.warning("translation error: %s", message)
        self.engine.invalidate(seg_id)
        self._show_status(message)
        delay = max(retry_after, 1.5)
        self._backoff_until = time.monotonic() + delay
        self._flush_timer.start(int(delay * 1000))

    def _heal_hooks(self) -> None:
        """Windows silently drops a low-level hook whose callback is ever too
        slow, and the app would quietly stop seeing keys. Re-attaching while
        the user is idle costs nothing and makes that impossible to last."""
        if time.monotonic() - self._last_key < HEAL_IDLE_S:
            return
        self.kb_hook.uninstall()
        self.kb_hook.install()
        if self.active:
            self.mouse_hook.uninstall()
            self._install_mouse_hook()

    def _keep_warm(self) -> None:
        # A tiny request every 45 s keeps the HTTP/2 connection open, so the
        # first word after turning translation on doesn't pay ~1.5 s of setup.
        if self.active or self.cfg.keep_connection_warm:
            self.pool.warm()

    # ---- typing into the target app ----------------------------------

    def _schedule_sync(self) -> None:
        if not self._sync_timer.isActive():
            self._sync_timer.start(0)

    def _sync(self) -> None:
        backspaces, text, desired = self.engine.pending_edit()
        if not backspaces and not text:
            self.engine.mark_typed(desired)
            return
        if win32.modifiers().any:
            self._sync_timer.start(25)  # never type while Ctrl/Shift/Alt is held
            return
        target = self.target
        if not win32.is_window(target):
            self._show_status("Click into the app you want to type in", error=False)
            return
        fg = win32.foreground_window()
        if fg != target:
            own = bool(fg) and win32.window_pid(fg) == self._pid
            if fg and not own and not win32.is_shell_window(fg):
                self._poll_foreground()  # the user switched apps: that's the target now
                self._schedule_sync()
                return
            if own and not self._ui_busy():
                if self._focus_attempts >= 5:
                    self._focus_attempts = 0
                    self._show_status("Couldn't switch back to the app; click into it")
                    return
                self._focus_attempts += 1
                win32.focus_window(target)  # hand the keyboard back to the app
                self._sync_timer.start(40)
                return
            if not own:  # taskbar, Start menu, desktop: wait for the user
                self._show_status("Waiting: click back into the app you're typing in", error=False)
            self._sync_timer.start(120)  # (or one of the overlay's menus is open)
            return
        self._focus_attempts = 0
        if not win32.send_text(backspaces, text):
            self._show_status("Windows blocked typing into this app (is it running as administrator?)")
            self.engine.hard_commit()
        else:
            self.engine.mark_typed(desired)
        self._schedule_ui()

    @staticmethod
    def _ui_busy() -> bool:
        """One of the overlay's menus, drop-downs or dialogs is open."""
        return QApplication.activePopupWidget() is not None or QApplication.activeModalWidget() is not None

    def _poll_foreground(self) -> None:
        fg = win32.foreground_window()
        if not fg:
            return
        if win32.window_pid(fg) == self._pid:
            # A drop-down or menu of the overlay took the keyboard; once it
            # closes, give it straight back so typing goes on where it was.
            if not self._ui_busy() and win32.is_window(self.target):
                win32.focus_window(self.target)
            return
        if win32.is_shell_window(fg):
            return  # taskbar, tray, Start menu: keep the app the user was in
        if fg != self.target:
            if self.engine.typed:
                self.engine.hard_commit()  # the old app keeps what it has
            self.target = fg
            self._schedule_sync()  # anything still waiting goes to the new app
            self._schedule_ui()
        title = win32.window_title(fg)
        if title != self._target_title:
            self._target_title = title
            self.overlay.set_target(title)

    # ---- overlay -----------------------------------------------------

    def _schedule_ui(self) -> None:
        if not self._ui_timer.isActive():
            self._ui_timer.start(0)

    def _refresh_ui(self) -> None:
        source, target = self.engine.display()
        self.overlay.set_text(source, target, self.active)

    def _show_status(self, message: str, error: bool = True) -> None:
        self.overlay.set_status(message, error)
        if message:
            self._status_timer.start(6000)

    def _on_languages(self, source: str, target: str) -> None:
        self.cfg.source_lang, self.cfg.target_lang = source, target
        self._detected = ""
        self.overlay.set_detected("")
        self.engine.retranslate_all()
        self._edited(True)
        self.cfg.save()

    def _swap(self) -> None:
        source, target = self.cfg.source_lang, self.cfg.target_lang
        new_target = normalize(self._detected) if source == AUTO else source
        if not new_target or new_target == target:
            new_target = "en" if target != "en" else "es"
        self.overlay.set_languages(target, new_target)
        self._on_languages(target, new_target)

    def _on_backend(self, backend: str) -> None:
        if backend == "deepl" and not (self.cfg.deepl_api_key or os.environ.get("DEEPL_API_KEY")):
            self._ask_deepl_key()
            return
        self._use_backend(backend)

    def _use_backend(self, backend: str) -> None:
        self.cfg.backend = backend
        translator, note = make_translator(backend, self.cfg.deepl_api_key)
        self.pool.set_translator(translator)
        self.pool.warm()
        self.overlay.set_backend(translator.name)
        if note:
            self._show_status(note)
        self.engine.retranslate_all()
        self._edited(True)
        self.cfg.save()

    def _ask_deepl_key(self) -> None:
        self.set_active(False)  # the dialog needs the keyboard
        key, ok = QInputDialog.getText(
            None, "DeepL API key", "Paste your DeepL API key (free keys end in “:fx”).\n"
            "It is saved in %APPDATA%\\LiveTranslate\\config.json.",
            QLineEdit.EchoMode.Password, self.cfg.deepl_api_key)
        if ok and key.strip():
            self.cfg.deepl_api_key = key.strip()
            self._use_backend("deepl")
        else:
            self.overlay.set_backend(self.pool.translator.name)

    def _on_split(self, on: bool) -> None:
        self.cfg.split_sentences = on
        self.engine.split_sentences = on
        self.cfg.save()

    def _on_opacity(self, value: float) -> None:
        self.cfg.opacity = value
        self.cfg.save()

    def _on_geometry(self) -> None:
        g = self.overlay.frameGeometry()
        self.cfg.x, self.cfg.y = g.x(), g.y()
        self.cfg.width, self.cfg.height = self.overlay.width(), self.overlay.height()
        self._save_timer.start(800)


def make_icon() -> QIcon:
    pixmap = QPixmap(64, 64)
    pixmap.fill(Qt.GlobalColor.transparent)
    painter = QPainter(pixmap)
    painter.setRenderHint(QPainter.RenderHint.Antialiasing)
    painter.setBrush(QColor("#0284c7"))
    painter.setPen(Qt.PenStyle.NoPen)
    painter.drawRoundedRect(4, 4, 56, 56, 14, 14)
    painter.setPen(QColor("white"))
    painter.setFont(QFont("Segoe UI", 20, QFont.Weight.Bold))
    painter.drawText(pixmap.rect(), Qt.AlignmentFlag.AlignCenter, "A文")
    painter.end()
    return QIcon(pixmap)


def build_tray(app: QApplication, overlay: Overlay, controller: Controller) -> QSystemTrayIcon:
    tray = QSystemTrayIcon(make_icon(), app)
    tray.setToolTip("Live Translate (Ctrl+Alt+T to turn on/off)")
    menu = QMenu()
    show = QAction("Show / hide overlay", menu)
    show.triggered.connect(lambda: overlay.setVisible(not overlay.isVisible()))
    toggle = QAction("Translation on / off   Ctrl+Alt+T", menu)
    toggle.triggered.connect(controller.toggle)
    quit_action = QAction("Quit", menu)
    quit_action.triggered.connect(app.quit)
    menu.addAction(show)
    menu.addAction(toggle)
    menu.addSeparator()
    menu.addAction(quit_action)
    tray.setContextMenu(menu)
    tray.activated.connect(lambda reason: overlay.setVisible(not overlay.isVisible())
                           if reason == QSystemTrayIcon.ActivationReason.Trigger else None)
    tray._menu = menu  # keep a reference
    tray.show()
    return tray


def _setup_logging() -> None:
    folder = config_dir()
    folder.mkdir(parents=True, exist_ok=True)
    logging.basicConfig(filename=folder / "livetranslate.log", level=logging.INFO,
                        format="%(asctime)s %(levelname)s %(name)s: %(message)s")

    def excepthook(kind, value, tb):
        log.error("unhandled error", exc_info=(kind, value, tb))
        sys.__excepthook__(kind, value, tb)

    sys.excepthook = excepthook


def main() -> int:
    _setup_logging()
    app = QApplication(sys.argv)
    app.setApplicationName("Live Translate")
    app.setQuitOnLastWindowClosed(False)
    app.setWindowIcon(make_icon())

    mutex, first = win32.single_instance("LiveTranslateOverlay")
    if not first:
        QMessageBox.information(None, "Live Translate", "Live Translate is already running.")
        return 0

    cfg = Config.load()
    overlay = Overlay(cfg)
    controller = Controller(cfg, overlay)
    tray = build_tray(app, overlay, controller)  # noqa: F841 (kept alive)
    overlay.show()
    win32.make_overlay_window(int(overlay.winId()))
    controller.start()
    try:
        return app.exec()
    finally:
        controller.stop()
        cfg.save()
        del mutex
