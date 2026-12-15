from livetranslate.engine import Engine, common_prefix_len


def answer(engine, fn):
    """Translate every pending request with fn, in order."""
    for seg_id, seq, text in engine.take_requests():
        engine.apply_translation(seg_id, seq, text, fn(text))


def up(text):
    return text.upper()


def test_common_prefix_len():
    assert common_prefix_len("hola amigo", "hola amiga") == 9
    assert common_prefix_len("", "abc") == 0
    assert common_prefix_len("abc", "abc") == 3


def test_translation_is_typed_and_updated_by_diff():
    e = Engine()
    e.insert("hel")
    answer(e, up)
    assert e.sync() == (0, "HEL")
    e.insert("lo")
    answer(e, up)
    assert e.sync() == (0, "LO")
    e.delete_back()
    answer(e, up)
    assert e.sync() == (1, "")


def test_changed_word_only_backspaces_the_changed_tail():
    e = Engine()
    e.insert("hello friend")
    answer(e, lambda t: "hola amigo")
    assert e.sync() == (0, "hola amigo")
    e.insert("s")
    answer(e, lambda t: "hola amigos")
    assert e.sync() == (0, "s")
    e.delete_back()
    e.insert(" (f)")
    answer(e, lambda t: "hola amiga (f)")
    assert e.sync() == (2, "a (f)")  # "os" -> "a (f)"


def test_stale_result_never_overwrites_a_newer_one():
    e = Engine()
    e.insert("a")
    (old,) = e.take_requests()
    e.insert("b")
    (new,) = e.take_requests()
    assert e.apply_translation(new[0], new[1], new[2], "AB")
    assert not e.apply_translation(old[0], old[1], old[2], "A")
    assert e.sync() == (0, "AB")


def test_result_for_older_text_shows_progress_until_newer_lands():
    e = Engine()
    e.insert("hel")
    (first,) = e.take_requests()
    e.insert("lo")
    (second,) = e.take_requests()
    e.apply_translation(*first, "HEL")
    assert e.sync() == (0, "HEL")
    e.apply_translation(*second, "HELLO")
    assert e.sync() == (0, "LO")


def test_sentence_end_closes_segment_and_freezes_when_settled():
    e = Engine()
    e.insert("Hi. How")
    reqs = e.take_requests()
    assert [text for _, _, text in reqs] == ["Hi. ", "How"]
    table = {"Hi. ": "Hola. ", "How": "Cómo"}
    for seg_id, seq, text in reqs:
        e.apply_translation(seg_id, seq, text, table[text])
    assert e.sync() == (0, "Hola. Cómo")
    assert len(e.segments) == 1  # the finished sentence was frozen
    assert e.typed == "Cómo"
    assert e.display() == ("Hi. How", "Hola. Cómo")


def test_no_split_when_disabled():
    e = Engine(split_sentences=False)
    e.insert("Hi. How")
    assert [text for _, _, text in e.take_requests()] == ["Hi. How"]


def test_enter_types_newline_after_translation():
    e = Engine()
    e.insert("hi")
    e.newline()
    answer(e, up)
    assert e.sync() == (0, "HI\n")
    assert e.typed == ""  # frozen


def test_later_segment_waits_for_earlier_one():
    e = Engine()
    e.insert("one")
    e.newline()
    e.insert("two")
    first, second = e.take_requests()
    e.apply_translation(*second, "TWO")
    assert e.sync() == (0, "")
    e.apply_translation(*first, "ONE")
    assert e.sync() == (0, "ONE\nTWO")


def test_backspace_steps_back_into_previous_live_segment():
    e = Engine()
    e.insert("hi")
    e.newline()
    assert e.delete_back() is True  # removes the newline
    assert len(e.segments) == 1 and e.current.source == "hi" and not e.current.closed
    assert e.delete_back() is True
    assert e.current.source == "h"


def test_backspace_with_nothing_live_goes_to_the_app():
    e = Engine()
    assert e.delete_back() is False
    e.insert("hi")
    e.newline()
    answer(e, up)
    e.sync()  # frozen now
    assert e.delete_back() is False


def test_ctrl_backspace_deletes_last_word():
    e = Engine(split_sentences=False)
    e.insert("hello world  ")
    e.delete_back(word=True)
    assert e.current.source == "hello "
    e.delete_back(word=True)
    assert e.current.source == ""


def test_hard_commit_drops_live_region_and_late_results():
    e = Engine()
    e.insert("hi")
    (req,) = e.take_requests()
    e.apply_translation(*req, "HI")
    e.sync()
    e.hard_commit()
    assert e.typed == "" and not e.has_live()
    assert not e.apply_translation(*req, "HI AGAIN")


def test_language_change_rewrites_typed_text():
    e = Engine()
    e.insert("hi")
    answer(e, up)
    e.sync()
    e.retranslate_all()
    assert e.pending_edit()[:2] == (0, "")  # old text stays until the new one lands
    e.finish()
    e.sync()
    assert len(e.segments) == 2  # not frozen: its translation is stale
    answer(e, lambda t: "hola")
    assert e.sync() == (2, "hola")
    assert e.typed == ""


def test_line_break_waits_for_the_final_translation():
    e = Engine()
    e.insert("hel")
    (early,) = e.take_requests()
    e.insert("lo")
    e.newline()
    e.insert("x")
    final, empty_line = e.take_requests()
    assert final[2] == "hello"
    e.apply_translation(*early, "HEL")
    e.apply_translation(*empty_line, "X")
    assert e.sync() == (0, "HEL")  # no Enter yet, and nothing after it
    e.apply_translation(*final, "HELLO")
    assert e.sync() == (0, "LO\nX")
    assert e.typed == "X"  # the finished line was locked in


def test_late_reply_in_old_language_is_ignored_after_switch():
    e = Engine()
    e.insert("Hi. ")
    (old,) = e.take_requests()
    e.retranslate_all()  # user picked another target language
    (new,) = e.take_requests()
    assert not e.apply_translation(*old, "HOLA. ")  # arrived late: ignored
    assert e.sync() == (0, "")
    assert e.apply_translation(*new, "BONJOUR. ")
    assert e.sync() == (0, "BONJOUR. ")
    assert e.typed == ""  # frozen with the new language only


def test_whitespace_only_segment_needs_no_request():
    e = Engine()
    e.insert("  ")
    assert e.take_requests() == []
    assert e.sync() == (0, "  ")


def test_paste_with_newlines_splits_segments():
    e = Engine(split_sentences=False)
    e.insert("one\r\ntwo")
    assert [s.source for s in e.segments] == ["one", "two"]
    assert e.segments[0].suffix == "\n"
