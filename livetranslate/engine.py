"""Translation session state, with no Windows or Qt code so it can be tested.

What the user types is split into segments (one sentence or one line each).
Each segment keeps the newest translation that has come back for it.

The *live region* is the translated text already typed into the target app
for segments that may still change. ``pending_edit()`` compares what the
target shows with what it should show and returns the backspaces and text
needed to fix it. Edits only ever happen at the end of the live region,
which is where the target app's caret is.

Once a closed segment has its final translation typed, it is *frozen*: it
leaves the live region and is never touched again, so a long text never
needs long chains of backspaces.
"""

from __future__ import annotations

import itertools
from dataclasses import dataclass

SENTENCE_END = ".!?…。！？؟।"
_CLOSERS = "\"'”’»)]」』"
# translated_source marker after a language change: the old translation stays
# visible (and typed) until the new one arrives, but never counts as final.
STALE = "\x00stale"


@dataclass
class Segment:
    id: int
    source: str = ""
    suffix: str = ""  # typed literally after the translation, e.g. "\n"
    closed: bool = False
    translation: str = ""
    translated_source: str | None = None  # the source `translation` belongs to
    applied_seq: int = 0
    requested_source: str | None = None

    @property
    def output(self) -> str:
        return self.translation + self.suffix

    @property
    def ready(self) -> bool:
        """True once there is something worth typing (maybe for older text)."""
        return self.translated_source is not None or not self.source.strip()

    @property
    def settled(self) -> bool:
        return self.closed and self.translated_source == self.source


def common_prefix_len(a: str, b: str) -> int:
    n = min(len(a), len(b))
    i = 0
    while i < n and a[i] == b[i]:
        i += 1
    return i


def _ends_sentence(text: str) -> bool:
    text = text.rstrip(_CLOSERS)
    return bool(text) and text[-1] in SENTENCE_END


class Engine:
    def __init__(self, split_sentences: bool = True, history_chars: int = 800):
        self.split_sentences = split_sentences
        self.history_chars = history_chars
        self._ids = itertools.count(1)
        self._seq = 0  # last request sequence number handed out
        self.segments: list[Segment] = [self._new()]
        self.typed = ""  # what we have typed into the target for the live region
        self.history_source = ""
        self.history_target = ""

    def _new(self) -> Segment:
        return Segment(next(self._ids))

    @property
    def current(self) -> Segment:
        return self.segments[-1]

    def has_live(self) -> bool:
        """Anything typed or waiting to be typed that may still change."""
        return bool(self.typed) or len(self.segments) > 1 or bool(self.current.source)

    # ---- editing the source text -------------------------------------

    def insert(self, text: str) -> None:
        for ch in text:
            if ch == "\r":
                continue
            if ch == "\n":
                self.newline()
                continue
            seg = self.current
            seg.source += ch
            if self.split_sentences and ch == " " and _ends_sentence(seg.source[:-1]):
                self._close("")

    def newline(self) -> None:
        self._close("\n")

    def finish(self) -> None:
        """Close the current segment so it can be frozen (Esc / turning off)."""
        if self.current.source:
            self._close("")

    def _close(self, suffix: str) -> None:
        seg = self.current
        seg.closed = True
        seg.suffix = suffix
        self.segments.append(self._new())

    def delete_back(self, word: bool = False) -> bool:
        """Backspace in the source. False means nothing live to delete, so the
        key should go to the target app as a normal backspace."""
        seg = self.current
        if not seg.source:
            if len(self.segments) == 1:
                return False
            self.segments.pop()  # step back into the previous, still-live segment
            seg = self.current
            seg.closed = False
            if seg.suffix:
                seg.suffix = ""
                return True
        if word:
            s = seg.source.rstrip()
            i = len(s)
            while i and not s[i - 1].isspace():
                i -= 1
            seg.source = s[:i]
        else:
            seg.source = seg.source[:-1]
        return True

    # ---- translation requests and results ----------------------------

    def take_requests(self) -> list[tuple[int, int, str]]:
        """(segment id, sequence number, source text) for every segment whose
        text changed since it was last requested. Whitespace-only segments are
        resolved here without a request."""
        out = []
        for seg in self.segments:
            if seg.requested_source == seg.source:
                continue
            seg.requested_source = seg.source
            self._seq += 1
            seq = self._seq
            if seg.source.strip():
                out.append((seg.id, seq, seg.source))
            else:
                self._apply(seg, seq, seg.source, seg.source)
        return out

    def apply_translation(self, seg_id: int, seq: int, source: str, translation: str) -> bool:
        """Use a result if it is newer than the one already applied. A result
        for slightly older text is still used: it shows progress while the
        user keeps typing, and the newer result replaces it when it lands."""
        for seg in self.segments:
            if seg.id == seg_id:
                return self._apply(seg, seq, source, translation)
        return False  # segment already frozen or dropped

    def _apply(self, seg: Segment, seq: int, source: str, translation: str) -> bool:
        if seq <= seg.applied_seq:
            return False
        seg.applied_seq = seq
        seg.translation = translation
        seg.translated_source = source
        return True

    def invalidate(self, seg_id: int) -> None:
        """A request failed: ask again on the next flush."""
        for seg in self.segments:
            if seg.id == seg_id:
                seg.requested_source = None

    def retranslate_all(self) -> None:
        """Languages or service changed: translate every live segment again.
        Replies to requests sent before now are ignored, so a late reply in
        the old language can never be locked in."""
        for seg in self.segments:
            seg.requested_source = None
            seg.applied_seq = max(seg.applied_seq, self._seq)
            if seg.translated_source is not None:
                seg.translated_source = STALE

    # ---- syncing the target app --------------------------------------

    def desired(self) -> str:
        parts = []
        for seg in self.segments:
            if not seg.ready:
                break  # never type a later segment before an earlier one
            parts.append(seg.translation)
            if seg.suffix:
                if not seg.settled:
                    # Type a line break only once the line's final translation
                    # is in: backspacing over it is unsafe (Enter sends the
                    # message in chat apps; in Word a backspace at a bulleted
                    # line removes the bullet, not the break).
                    break
                parts.append(seg.suffix)
        return "".join(parts)

    def pending_edit(self) -> tuple[int, str, str]:
        """(backspaces, text to type, resulting live text)."""
        desired = self.desired()
        p = common_prefix_len(self.typed, desired)
        return len(self.typed) - p, desired[p:], desired

    def mark_typed(self, desired: str) -> None:
        self.typed = desired
        self._freeze_settled()

    def sync(self) -> tuple[int, str]:
        backspaces, text, desired = self.pending_edit()
        self.mark_typed(desired)
        return backspaces, text

    def _freeze_settled(self) -> None:
        while len(self.segments) > 1 and self.segments[0].settled:
            seg = self.segments[0]
            out = seg.output
            if not self.typed.startswith(out):
                break
            self.segments.pop(0)
            self.typed = self.typed[len(out):]
            self._remember(seg.source + seg.suffix, out)

    def hard_commit(self) -> None:
        """The caret in the target moved (click, arrow key, app switch).
        Whatever is typed there stays as it is; start a fresh session."""
        self.segments = [self._new()]
        self.typed = ""
        self.clear_history()

    # ---- display -----------------------------------------------------

    def _remember(self, source: str, target: str) -> None:
        n = self.history_chars
        self.history_source = (self.history_source + source)[-n:]
        self.history_target = (self.history_target + target)[-n:]

    def clear_history(self) -> None:
        self.history_source = ""
        self.history_target = ""

    def display(self) -> tuple[str, str]:
        live_src = "".join(s.source + s.suffix for s in self.segments)
        live_tgt = "".join(s.output for s in self.segments)
        n = self.history_chars
        return (self.history_source + live_src)[-n:], (self.history_target + live_tgt)[-n:]
