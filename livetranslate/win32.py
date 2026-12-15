"""Thin ctypes layer over the Win32 calls the app needs: a low-level
keyboard hook (to capture what you type while translation is on), a mouse
hook (to notice when you click somewhere else), SendInput (to type the
translation into the focused app) and a few window helpers."""

from __future__ import annotations

import ctypes
import logging
import sys
from ctypes import wintypes as wt
from dataclasses import dataclass
from typing import Callable

from . import keys

if sys.platform != "win32":  # pragma: no cover
    raise ImportError("livetranslate.win32 only works on Windows")

log = logging.getLogger(__name__)

user32 = ctypes.WinDLL("user32", use_last_error=True)
kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)

LRESULT = ctypes.c_ssize_t
LONG_PTR = ctypes.c_ssize_t
ULONG_PTR = ctypes.c_size_t
HOOKPROC = ctypes.WINFUNCTYPE(LRESULT, ctypes.c_int, wt.WPARAM, wt.LPARAM)

WH_KEYBOARD_LL = 13
WH_MOUSE_LL = 14
HC_ACTION = 0
WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP = 0x100, 0x101, 0x104, 0x105
MOUSE_DOWN_MESSAGES = {0x201, 0x204, 0x207, 0x20B}  # left, right, middle, x button
LLKHF_INJECTED = 0x10
INPUT_KEYBOARD = 1
KEYEVENTF_KEYUP = 0x2
KEYEVENTF_UNICODE = 0x4
GWL_EXSTYLE = -20
WS_EX_NOACTIVATE = 0x08000000
WS_EX_TOOLWINDOW = 0x00000080
SW_RESTORE = 9
ERROR_ALREADY_EXISTS = 183
TOUNICODE_NO_STATE_CHANGE = 0x4  # Windows 10 1607+: don't disturb dead-key state
INJECT_TAG = 0x4C54524E  # marks keystrokes we send ourselves


class KBDLLHOOKSTRUCT(ctypes.Structure):
    _fields_ = [("vkCode", wt.DWORD), ("scanCode", wt.DWORD), ("flags", wt.DWORD),
                ("time", wt.DWORD), ("dwExtraInfo", ULONG_PTR)]


class MSLLHOOKSTRUCT(ctypes.Structure):
    _fields_ = [("pt", wt.POINT), ("mouseData", wt.DWORD), ("flags", wt.DWORD),
                ("time", wt.DWORD), ("dwExtraInfo", ULONG_PTR)]


class KEYBDINPUT(ctypes.Structure):
    _fields_ = [("wVk", wt.WORD), ("wScan", wt.WORD), ("dwFlags", wt.DWORD),
                ("time", wt.DWORD), ("dwExtraInfo", ULONG_PTR)]


class MOUSEINPUT(ctypes.Structure):
    _fields_ = [("dx", wt.LONG), ("dy", wt.LONG), ("mouseData", wt.DWORD),
                ("dwFlags", wt.DWORD), ("time", wt.DWORD), ("dwExtraInfo", ULONG_PTR)]


class HARDWAREINPUT(ctypes.Structure):
    _fields_ = [("uMsg", wt.DWORD), ("wParamL", wt.WORD), ("wParamH", wt.WORD)]


class _INPUTUNION(ctypes.Union):
    _fields_ = [("mi", MOUSEINPUT), ("ki", KEYBDINPUT), ("hi", HARDWAREINPUT)]


class INPUT(ctypes.Structure):
    _anonymous_ = ("u",)
    _fields_ = [("type", wt.DWORD), ("u", _INPUTUNION)]


def _fn(dll, name, restype, *argtypes):
    f = getattr(dll, name)
    f.restype = restype
    f.argtypes = list(argtypes)
    return f


SetWindowsHookExW = _fn(user32, "SetWindowsHookExW", wt.HHOOK, ctypes.c_int, HOOKPROC, wt.HINSTANCE, wt.DWORD)
CallNextHookEx = _fn(user32, "CallNextHookEx", LRESULT, wt.HHOOK, ctypes.c_int, wt.WPARAM, wt.LPARAM)
UnhookWindowsHookEx = _fn(user32, "UnhookWindowsHookEx", wt.BOOL, wt.HHOOK)
GetModuleHandleW = _fn(kernel32, "GetModuleHandleW", wt.HMODULE, wt.LPCWSTR)
CreateMutexW = _fn(kernel32, "CreateMutexW", wt.HANDLE, ctypes.c_void_p, wt.BOOL, wt.LPCWSTR)
SendInput = _fn(user32, "SendInput", wt.UINT, wt.UINT, ctypes.POINTER(INPUT), ctypes.c_int)
MapVirtualKeyW = _fn(user32, "MapVirtualKeyW", wt.UINT, wt.UINT, wt.UINT)
GetAsyncKeyState = _fn(user32, "GetAsyncKeyState", ctypes.c_short, ctypes.c_int)
GetKeyState = _fn(user32, "GetKeyState", ctypes.c_short, ctypes.c_int)
ToUnicodeEx = _fn(user32, "ToUnicodeEx", ctypes.c_int, wt.UINT, wt.UINT, ctypes.POINTER(ctypes.c_ubyte),
                  wt.LPWSTR, ctypes.c_int, wt.UINT, wt.HKL)
GetKeyboardLayout = _fn(user32, "GetKeyboardLayout", wt.HKL, wt.DWORD)
GetForegroundWindow = _fn(user32, "GetForegroundWindow", wt.HWND)
SetForegroundWindow = _fn(user32, "SetForegroundWindow", wt.BOOL, wt.HWND)
ShowWindow = _fn(user32, "ShowWindow", wt.BOOL, wt.HWND, ctypes.c_int)
IsWindow = _fn(user32, "IsWindow", wt.BOOL, wt.HWND)
IsIconic = _fn(user32, "IsIconic", wt.BOOL, wt.HWND)
GetWindowThreadProcessId = _fn(user32, "GetWindowThreadProcessId", wt.DWORD, wt.HWND, ctypes.POINTER(wt.DWORD))
GetWindowTextLengthW = _fn(user32, "GetWindowTextLengthW", ctypes.c_int, wt.HWND)
GetWindowTextW = _fn(user32, "GetWindowTextW", ctypes.c_int, wt.HWND, wt.LPWSTR, ctypes.c_int)
GetClassNameW = _fn(user32, "GetClassNameW", ctypes.c_int, wt.HWND, wt.LPWSTR, ctypes.c_int)
WindowFromPoint = _fn(user32, "WindowFromPoint", wt.HWND, wt.POINT)
GetWindowLongPtrW = _fn(user32, "GetWindowLongPtrW", LONG_PTR, wt.HWND, ctypes.c_int)
SetWindowLongPtrW = _fn(user32, "SetWindowLongPtrW", LONG_PTR, wt.HWND, ctypes.c_int, LONG_PTR)


# ---- keyboard state ------------------------------------------------------

@dataclass(frozen=True)
class Mods:
    shift: bool
    ctrl: bool
    alt: bool
    win: bool

    @property
    def any(self) -> bool:
        return self.shift or self.ctrl or self.alt or self.win


def _down(vk: int) -> bool:
    return bool(GetAsyncKeyState(vk) & 0x8000)


def modifiers() -> Mods:
    return Mods(_down(keys.VK_SHIFT), _down(keys.VK_CONTROL), _down(keys.VK_MENU),
                _down(keys.VK_LWIN) or _down(keys.VK_RWIN))


def caps_lock_on() -> bool:
    return bool(GetKeyState(keys.VK_CAPITAL) & 1)


def keyboard_layout(hwnd) -> int:
    """The input language of the window's thread (what the user types with)."""
    thread = GetWindowThreadProcessId(hwnd, None) if hwnd else 0
    return GetKeyboardLayout(thread)


def key_to_text(vk: int, scan: int, mods: Mods, caps: bool, layout) -> tuple[str, bool]:
    """(text, is_dead_key) the key would produce in the given layout."""
    state = (ctypes.c_ubyte * 256)()
    if mods.shift:
        state[keys.VK_SHIFT] = state[keys.VK_LSHIFT] = 0x80
    if mods.ctrl:
        state[keys.VK_CONTROL] = state[keys.VK_LCONTROL] = 0x80
    if mods.alt:
        state[keys.VK_MENU] = state[keys.VK_RMENU] = 0x80
    if caps:
        state[keys.VK_CAPITAL] = 0x01
    buf = ctypes.create_unicode_buffer(8)
    n = ToUnicodeEx(vk, scan, state, buf, len(buf), TOUNICODE_NO_STATE_CHANGE, layout)
    if n < 0:
        return buf[:1], True
    text = buf[:n] if n > 0 else ""
    if any(ord(c) < 0x20 or ord(c) == 0x7F for c in text):
        return "", False  # control characters (Ctrl+letter etc.)
    return text, False


# ---- hooks ---------------------------------------------------------------

@dataclass(frozen=True)
class KeyEvent:
    vk: int
    scan: int
    down: bool
    injected: bool


class KeyboardHook:
    """Low-level keyboard hook. The callback returns True to swallow the key
    (the focused app never sees it). It runs on the thread that installed the
    hook, inside Windows' input path, so it must return quickly."""

    def __init__(self, callback: Callable[[KeyEvent], bool]):
        self._callback = callback
        self._proc = HOOKPROC(self._handle)  # keep a reference or it gets freed
        self._hook = None

    @property
    def installed(self) -> bool:
        return bool(self._hook)

    def install(self) -> None:
        if self._hook:
            return
        self._hook = SetWindowsHookExW(WH_KEYBOARD_LL, self._proc, GetModuleHandleW(None), 0)
        if not self._hook:
            raise ctypes.WinError(ctypes.get_last_error())

    def uninstall(self) -> None:
        if self._hook:
            UnhookWindowsHookEx(self._hook)
            self._hook = None

    def _handle(self, code, wparam, lparam):
        if code == HC_ACTION:
            try:
                kb = KBDLLHOOKSTRUCT.from_address(lparam)
                event = KeyEvent(kb.vkCode, kb.scanCode, wparam in (WM_KEYDOWN, WM_SYSKEYDOWN),
                                 bool(kb.flags & LLKHF_INJECTED))
                if self._callback(event):
                    return 1
            except Exception:
                log.exception("keyboard hook callback failed")
        return CallNextHookEx(self._hook, code, wparam, lparam)


class MouseHook:
    """Low-level mouse hook that reports button presses (never swallows)."""

    def __init__(self, on_button_down: Callable[[int, int], None]):
        self._callback = on_button_down
        self._proc = HOOKPROC(self._handle)
        self._hook = None

    def install(self) -> None:
        if self._hook:
            return
        self._hook = SetWindowsHookExW(WH_MOUSE_LL, self._proc, GetModuleHandleW(None), 0)
        if not self._hook:
            raise ctypes.WinError(ctypes.get_last_error())

    def uninstall(self) -> None:
        if self._hook:
            UnhookWindowsHookEx(self._hook)
            self._hook = None

    def _handle(self, code, wparam, lparam):
        if code == HC_ACTION and wparam in MOUSE_DOWN_MESSAGES:
            try:
                ms = MSLLHOOKSTRUCT.from_address(lparam)
                if not ms.flags & 0x1:  # LLMHF_INJECTED
                    self._callback(ms.pt.x, ms.pt.y)
            except Exception:
                log.exception("mouse hook callback failed")
        return CallNextHookEx(self._hook, code, wparam, lparam)


# ---- typing ----------------------------------------------------------------

def build_inputs(steps: list[tuple[str, int]]):
    events = []
    for kind, value in steps:
        if kind == "vk":
            scan = MapVirtualKeyW(value, 0)
            events.append((value, scan, 0))
            events.append((value, scan, KEYEVENTF_KEYUP))
        else:
            events.append((0, value, KEYEVENTF_UNICODE))
            events.append((0, value, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP))
    arr = (INPUT * len(events))()
    for item, (vk, scan, flags) in zip(arr, events):
        item.type = INPUT_KEYBOARD
        item.ki.wVk = vk
        item.ki.wScan = scan
        item.ki.dwFlags = flags
        item.ki.dwExtraInfo = INJECT_TAG
    return arr


def send_text(backspaces: int, text: str) -> bool:
    """Press Backspace `backspaces` times, then type `text`, into whatever
    window has keyboard focus. All in one SendInput call, so it's instant and
    can't interleave with the user's own keys."""
    steps = keys.plan_keystrokes(backspaces, text)
    if not steps:
        return True
    arr = build_inputs(steps)
    sent = SendInput(len(arr), arr, ctypes.sizeof(INPUT))
    if sent != len(arr):
        log.warning("SendInput sent %d of %d events (error %d)", sent, len(arr), ctypes.get_last_error())
        return False
    return True


def send_mask_key() -> None:
    arr = build_inputs([("vk", keys.VK_MASK)])
    SendInput(len(arr), arr, ctypes.sizeof(INPUT))


# ---- windows ---------------------------------------------------------------

def foreground_window():
    return GetForegroundWindow()


def window_pid(hwnd) -> int:
    pid = wt.DWORD(0)
    GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
    return pid.value


def window_title(hwnd) -> str:
    n = GetWindowTextLengthW(hwnd)
    if n <= 0:
        return ""
    buf = ctypes.create_unicode_buffer(n + 1)
    GetWindowTextW(hwnd, buf, n + 1)
    return buf.value


def window_class(hwnd) -> str:
    buf = ctypes.create_unicode_buffer(256)
    GetClassNameW(hwnd, buf, len(buf))
    return buf.value


# Taskbar, tray, desktop, Start/search, Alt+Tab: never a place to type into.
SHELL_CLASSES = frozenset({
    "Shell_TrayWnd", "Shell_SecondaryTrayWnd", "NotifyIconOverflowWindow",
    "TopLevelWindowForOverflowXamlIsland", "Progman", "WorkerW",
    "Windows.UI.Core.CoreWindow", "XamlExplorerHostIslandWindow",
    "MultitaskingViewFrame", "ForegroundStaging", "TaskListThumbnailWnd",
})


def is_shell_window(hwnd) -> bool:
    return window_class(hwnd) in SHELL_CLASSES


def is_window(hwnd) -> bool:
    return bool(hwnd) and bool(IsWindow(hwnd))


def window_at(x: int, y: int):
    return WindowFromPoint(wt.POINT(x, y))


def focus_window(hwnd) -> bool:
    if IsIconic(hwnd):
        ShowWindow(hwnd, SW_RESTORE)
    return bool(SetForegroundWindow(hwnd))


def make_overlay_window(hwnd: int) -> None:
    """Clicking the overlay must never take focus away from Word or Docs."""
    style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE)
    SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW)


def single_instance(name: str):
    """(handle, is_first). Keep the handle alive for the app's lifetime."""
    handle = CreateMutexW(None, False, f"Local\\{name}")
    return handle, ctypes.get_last_error() != ERROR_ALREADY_EXISTS
