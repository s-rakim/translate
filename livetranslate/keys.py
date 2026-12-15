"""Keyboard helpers with no Windows calls: virtual-key codes, key groups,
dead-key composition and the keystroke plan used to type text."""

from __future__ import annotations

import unicodedata

VK_BACK = 0x08
VK_TAB = 0x09
VK_RETURN = 0x0D
VK_SHIFT = 0x10
VK_CONTROL = 0x11
VK_MENU = 0x12  # Alt
VK_PAUSE = 0x13
VK_CAPITAL = 0x14
VK_ESCAPE = 0x1B
VK_SNAPSHOT = 0x2C
VK_T = 0x54
VK_V = 0x56
VK_LWIN = 0x5B
VK_RWIN = 0x5C
VK_NUMLOCK = 0x90
VK_SCROLL = 0x91
VK_LSHIFT = 0xA0
VK_RSHIFT = 0xA1
VK_LCONTROL = 0xA2
VK_RCONTROL = 0xA3
VK_LMENU = 0xA4
VK_RMENU = 0xA5
# Unassigned key, sent after swallowing a key while Alt is held so the target
# app doesn't read the Alt release as a lone Alt tap and open its menu.
VK_MASK = 0xE8

MODIFIER_VKS = frozenset({
    VK_SHIFT, VK_CONTROL, VK_MENU, VK_LSHIFT, VK_RSHIFT, VK_LCONTROL,
    VK_RCONTROL, VK_LMENU, VK_RMENU, VK_LWIN, VK_RWIN, VK_CAPITAL,
    VK_NUMLOCK, VK_SCROLL,
})
# Keys that never move the caret in the target app.
NEUTRAL_VKS = MODIFIER_VKS | {VK_PAUSE, VK_SNAPSHOT} | set(range(0xAD, 0xB8))  # volume, media


def plan_keystrokes(backspaces: int, text: str) -> list[tuple[str, int]]:
    """Steps to type: ("vk", code) presses a virtual key, ("unit", n) types
    one UTF-16 code unit. Newline and tab are real Enter and Tab presses."""
    steps: list[tuple[str, int]] = [("vk", VK_BACK)] * backspaces
    for ch in text:
        if ch == "\n":
            steps.append(("vk", VK_RETURN))
        elif ch == "\t":
            steps.append(("vk", VK_TAB))
        else:
            data = ch.encode("utf-16-le")
            for i in range(0, len(data), 2):
                steps.append(("unit", int.from_bytes(data[i:i + 2], "little")))
    return steps


# Spacing accent (what a dead key reports) -> combining accent.
_COMBINING = {
    "`": "̀", "´": "́", "'": "́", "^": "̂", "ˆ": "̂",
    "~": "̃", "˜": "̃", "¯": "̄", "˘": "̆", "˙": "̇",
    "¨": "̈", '"': "̈", "˚": "̊", "°": "̊", "˝": "̋",
    "ˇ": "̌", "¸": "̧", "˛": "̨",
}


def compose(dead: str, ch: str) -> str:
    if ch == " ":
        return dead
    combining = _COMBINING.get(dead)
    if combining:
        composed = unicodedata.normalize("NFC", ch + combining)
        if len(composed) == 1:
            return composed
    return dead + ch


class DeadKeyComposer:
    """Joins a dead key (´ ` ^ ~ ¨ …) with the next character, the way
    Windows does it for keyboard layouts that have dead keys."""

    def __init__(self) -> None:
        self.pending: str | None = None

    def dead(self, accent: str) -> str:
        if self.pending is not None:
            out = self.pending + accent
            self.pending = None
            return out
        self.pending = accent
        return ""

    def feed(self, text: str) -> str:
        if self.pending is None or not text:
            return text
        dead, self.pending = self.pending, None
        return compose(dead, text[0]) + text[1:]

    def reset(self) -> None:
        self.pending = None
