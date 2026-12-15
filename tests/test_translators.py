import threading

from livetranslate.languages import language_name, normalize
from livetranslate.translators import (Translation, TranslationError, TranslationPool, Translator,
                                       deepl_source, deepl_target, parse_google, split_whitespace)


def test_parse_google_list_format():
    data = [[["Hola ", "Hello ", None, None, 10], ["mundo", "world", None, None, 10]], None, "en"]
    assert parse_google(data) == Translation("Hola mundo", "en")


def test_parse_google_dict_format():
    data = {"sentences": [{"trans": "Hola ", "orig": "Hello "}, {"trans": "mundo"}], "src": "en"}
    assert parse_google(data) == Translation("Hola mundo", "en")


def test_split_whitespace():
    assert split_whitespace("  hi there ") == ("  ", "hi there", " ")
    assert split_whitespace("   ") == ("   ", "", "")
    assert split_whitespace("x") == ("", "x", "")


def test_deepl_codes():
    assert deepl_target("en") == "EN-US"
    assert deepl_target("zh-CN") == "ZH-HANS"
    assert deepl_target("de") == "DE"
    assert deepl_source("zh-TW") == "ZH"


def test_language_names():
    assert normalize("iw") == "he"
    assert normalize("ZH") == "zh-CN"
    assert language_name("fr") == "French"
    assert normalize("xx") == ""


class FakeTranslator(Translator):
    name = "fake"

    def __init__(self, gate=None):
        super().__init__(client=object())
        self.calls = []
        self.gate = gate
        self.started = threading.Event()

    def translate(self, text, source, target):
        self.calls.append(text)
        self.started.set()
        if self.gate is not None:
            self.gate.wait(5)
        if text == "boom":
            raise TranslationError("nope", retry_after=3)
        return Translation(text.upper(), "en")


class Collector:
    def __init__(self):
        self.results = []
        self.errors = []
        self.done = threading.Event()

    def on_result(self, *args):
        self.results.append(args)
        self.done.set()

    def on_error(self, *args):
        self.errors.append(args)
        self.done.set()


def test_pool_keeps_whitespace_and_caches():
    c = Collector()
    t = FakeTranslator()
    pool = TranslationPool(t, c.on_result, c.on_error, workers=1)
    pool.request(1, 1, " hi ", "auto", "es")
    assert c.done.wait(5)
    assert c.results[0][:4] == (1, 1, " hi ", " HI ")
    c.done.clear()
    pool.request(1, 2, "hi  ", "auto", "es")  # same core text: answered from cache, synchronously
    assert c.results[1][:4] == (1, 2, "hi  ", "HI  ")
    assert c.results[1][5] == 0.0
    assert t.calls == ["hi"]
    pool.shutdown()


def test_pool_skips_requests_overtaken_by_newer_ones():
    c = Collector()
    gate = threading.Event()
    t = FakeTranslator(gate)
    pool = TranslationPool(t, c.on_result, c.on_error, workers=1)
    pool.request(7, 1, "a", "auto", "es")  # occupies the only worker
    assert t.started.wait(5)
    pool.request(7, 2, "ab", "auto", "es")  # queued, then overtaken
    pool.request(7, 3, "abc", "auto", "es")
    gate.set()
    pool._executor.shutdown(wait=True)
    assert t.calls == ["a", "abc"]
    assert [r[1] for r in c.results] == [1, 3]


def test_pool_reports_errors():
    c = Collector()
    pool = TranslationPool(FakeTranslator(), c.on_result, c.on_error, workers=1)
    pool.request(3, 1, "boom", "auto", "es")
    assert c.done.wait(5)
    assert c.errors == [(3, "nope", 3)]
    pool.shutdown()
