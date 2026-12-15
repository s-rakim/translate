"""Translation services and the request pool that keeps translation fast.

Speed measures:
- one HTTP/2 connection per service, opened at start and kept warm, so
  requests skip the DNS + TCP + TLS setup (1.5-2 s on a slow link vs ~0.35 s);
- several requests in flight at once over that one connection (HTTP/2
  multiplexing), so a slow reply never blocks newer text and parallel
  requests never pay for a new connection;
- a request that a newer one for the same text segment has overtaken is
  dropped before it is sent ("latest wins");
- an in-memory cache keyed on the text without surrounding spaces, so typing a
  space, backspacing or retyping a word costs no network round trip.
"""

from __future__ import annotations

import logging
import os
import threading
import time
from collections import OrderedDict
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from typing import Callable

import httpx

log = logging.getLogger(__name__)

TIMEOUT = httpx.Timeout(4.0, connect=2.5)
# Dropped connections worth one immediate retry (timeouts are not: too slow).
_TRANSIENT = (httpx.RemoteProtocolError, httpx.ReadError, httpx.WriteError, httpx.ConnectError)


@dataclass(frozen=True)
class Translation:
    text: str
    detected: str = ""


class TranslationError(Exception):
    def __init__(self, message: str, retry_after: float = 0.0):
        super().__init__(message)
        self.retry_after = retry_after


def make_client(headers: dict | None = None) -> httpx.Client:
    """Thread-safe HTTP/2 client shared by all translation workers."""
    return httpx.Client(
        http2=True,
        timeout=TIMEOUT,
        headers={"User-Agent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) LiveTranslate/0.1",
                 **(headers or {})},
        limits=httpx.Limits(max_connections=4, max_keepalive_connections=2, keepalive_expiry=300),
    )


def split_whitespace(text: str) -> tuple[str, str, str]:
    """(leading, core, trailing). Services drop surrounding spaces, but they
    matter when the translation is typed piece by piece."""
    start = len(text) - len(text.lstrip())
    end = len(text.rstrip())
    if end <= start:
        return text, "", ""
    return text[:start], text[start:end], text[end:]


class Translator:
    name = "base"

    def __init__(self, client: httpx.Client | None = None):
        self.client = client or make_client()

    def translate(self, text: str, source: str, target: str) -> Translation:
        raise NotImplementedError

    def _send(self, method: str, url: str, service: str, **kwargs) -> httpx.Response:
        """Send once, and once more straight away if the connection dropped.
        Google sometimes closes a busy HTTP/2 connection ("Server
        disconnected"); the retry goes out on a fresh one."""
        for attempt in (1, 2):
            try:
                return self.client.request(method, url, **kwargs)
            except _TRANSIENT as e:
                if attempt == 2:
                    raise TranslationError(f"Can't reach {service} ({e.__class__.__name__})") from e
            except httpx.HTTPError as e:
                raise TranslationError(f"Can't reach {service} ({e.__class__.__name__})") from e
        raise AssertionError("unreachable")

    def warm(self) -> None:
        """Open the HTTPS connection ahead of time."""


def parse_google(data) -> Translation:
    if isinstance(data, dict):  # dj=1 format
        text = "".join(s.get("trans", "") for s in data.get("sentences", []))
        return Translation(text, data.get("src", "") or "")
    parts = data[0] or []
    text = "".join(p[0] for p in parts if p and isinstance(p[0], str))
    detected = data[2] if len(data) > 2 and isinstance(data[2], str) else ""
    return Translation(text, detected)


class GoogleTranslator(Translator):
    """Google Translate's free web endpoint: no key needed. Speed is mostly
    one network round trip on a warm connection. It is unofficial, so
    Google may rate-limit heavy use."""

    name = "google"
    URL = "https://translate.googleapis.com/translate_a/single"

    def translate(self, text: str, source: str, target: str) -> Translation:
        params = {"client": "gtx", "sl": source or "auto", "tl": target,
                  "dt": "t", "ie": "UTF-8", "oe": "UTF-8"}
        if len(text) > 1500:  # keep long text out of the URL
            r = self._send("POST", self.URL, "Google Translate", params=params, data={"q": text})
        else:
            r = self._send("GET", self.URL, "Google Translate", params={**params, "q": text})
        if r.status_code == 429:
            raise TranslationError("Google is rate-limiting; slowing down for a moment", retry_after=20)
        if r.status_code != 200:
            raise TranslationError(f"Google Translate returned HTTP {r.status_code}")
        try:
            return parse_google(r.json())
        except (ValueError, LookupError, TypeError, AttributeError) as e:
            raise TranslationError("Unexpected reply from Google Translate") from e

    def warm(self) -> None:
        try:
            self.client.get(self.URL, params={"client": "gtx", "sl": "en", "tl": "es",
                                              "dt": "t", "q": "hi"})
        except httpx.HTTPError:
            pass


_DEEPL_TARGET = {"en": "EN-US", "pt": "PT-BR", "zh-CN": "ZH-HANS", "zh-TW": "ZH-HANT", "no": "NB"}
_DEEPL_SOURCE = {"zh-CN": "ZH", "zh-TW": "ZH", "no": "NB"}


def deepl_target(code: str) -> str:
    return _DEEPL_TARGET.get(code, code.split("-")[0].upper())


def deepl_source(code: str) -> str:
    return _DEEPL_SOURCE.get(code, code.split("-")[0].upper())


class DeepLTranslator(Translator):
    """DeepL API (free or pro key). Often better quality, a little slower,
    and supports fewer languages."""

    name = "deepl"

    def __init__(self, api_key: str, client: httpx.Client | None = None):
        self.api_key = api_key.strip()
        super().__init__(client or make_client({"Authorization": f"DeepL-Auth-Key {self.api_key}"}))
        host = "api-free.deepl.com" if self.api_key.endswith(":fx") else "api.deepl.com"
        self.base = f"https://{host}/v2"

    def translate(self, text: str, source: str, target: str) -> Translation:
        body = {"text": [text], "target_lang": deepl_target(target)}
        if source and source != "auto":
            body["source_lang"] = deepl_source(source)
        r = self._send("POST", f"{self.base}/translate", "DeepL", json=body)
        if r.status_code == 403:
            raise TranslationError("DeepL rejected the API key")
        if r.status_code == 456:
            raise TranslationError("DeepL quota used up for this month")
        if r.status_code == 429:
            raise TranslationError("DeepL is rate-limiting; slowing down", retry_after=5)
        if r.status_code == 400:
            raise TranslationError("DeepL doesn't support this language pair")
        if r.status_code != 200:
            raise TranslationError(f"DeepL returned HTTP {r.status_code}")
        try:
            t = r.json()["translations"][0]
            return Translation(t["text"], (t.get("detected_source_language") or "").lower())
        except (ValueError, LookupError, TypeError) as e:
            raise TranslationError("Unexpected reply from DeepL") from e

    def warm(self) -> None:
        try:
            self.client.get(f"{self.base}/usage")
        except httpx.HTTPError:
            pass


def make_translator(backend: str, deepl_key: str = "") -> tuple[Translator, str]:
    """(translator, note for the user or '')."""
    if backend == "deepl":
        key = os.environ.get("DEEPL_API_KEY", "").strip() or deepl_key.strip()
        if key:
            return DeepLTranslator(key), ""
        return GoogleTranslator(), "DeepL needs an API key, so Google is used for now"
    return GoogleTranslator(), ""


class LRUCache:
    def __init__(self, size: int = 4096):
        self._data: OrderedDict = OrderedDict()
        self._size = size
        self._lock = threading.Lock()

    def get(self, key):
        with self._lock:
            value = self._data.get(key)
            if value is not None:
                self._data.move_to_end(key)
            return value

    def put(self, key, value) -> None:
        with self._lock:
            self._data[key] = value
            self._data.move_to_end(key)
            if len(self._data) > self._size:
                self._data.popitem(last=False)

    def clear(self) -> None:
        with self._lock:
            self._data.clear()


# (segment id, seq, source text, translation, detected language, milliseconds)
ResultCallback = Callable[[int, int, str, str, str, float], None]
# (segment id, message, retry after seconds)
ErrorCallback = Callable[[int, str, float], None]


class TranslationPool:
    def __init__(self, translator: Translator, on_result: ResultCallback,
                 on_error: ErrorCallback, workers: int = 4, cache_size: int = 4096):
        self._translator = translator
        self._on_result = on_result
        self._on_error = on_error
        self._executor = ThreadPoolExecutor(max_workers=workers, thread_name_prefix="translate")
        self._latest: dict[int, int] = {}
        self._cache = LRUCache(cache_size)

    @property
    def translator(self) -> Translator:
        return self._translator

    def set_translator(self, translator: Translator) -> None:
        self._translator = translator
        self._cache.clear()

    def request(self, key: int, seq: int, text: str, source: str, target: str) -> None:
        """Translate `text` for stream `key`. Cache hits call back right away,
        on the calling thread; everything else calls back from a worker."""
        lead, core, trail = split_whitespace(text)
        self._latest[key] = max(seq, self._latest.get(key, 0))
        if not core:
            self._on_result(key, seq, text, text, "", 0.0)
            return
        translator = self._translator
        hit = self._cache.get((translator.name, source, target, core))
        if hit is not None:
            self._on_result(key, seq, text, lead + hit.text + trail, hit.detected, 0.0)
            return
        self._executor.submit(self._run, translator, key, seq, text, lead, core, trail, source, target)

    def _run(self, translator: Translator, key: int, seq: int, text: str,
             lead: str, core: str, trail: str, source: str, target: str) -> None:
        if self._latest.get(key, 0) > seq:
            return  # newer text for this segment is already queued
        started = time.perf_counter()
        try:
            result = translator.translate(core, source, target)
        except TranslationError as e:
            self._on_error(key, str(e), e.retry_after)
            return
        except Exception as e:  # never let a worker die silently
            log.exception("translation failed")
            self._on_error(key, f"Translation failed: {e}", 0.0)
            return
        ms = (time.perf_counter() - started) * 1000
        out = result.text.strip()
        self._cache.put((translator.name, source, target, core), Translation(out, result.detected))
        self._on_result(key, seq, text, lead + out + trail, result.detected, ms)

    def warm(self) -> None:
        self._executor.submit(self._translator.warm)

    def shutdown(self) -> None:
        self._executor.shutdown(wait=False, cancel_futures=True)
