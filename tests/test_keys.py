from livetranslate.keys import VK_BACK, VK_RETURN, VK_TAB, DeadKeyComposer, compose, plan_keystrokes


def test_plan_backspaces_text_newline_and_emoji():
    steps = plan_keystrokes(2, "a😀\n\t")
    assert steps == [
        ("vk", VK_BACK), ("vk", VK_BACK),
        ("unit", 0x61),
        ("unit", 0xD83D), ("unit", 0xDE00),  # surrogate pair
        ("vk", VK_RETURN),
        ("vk", VK_TAB),
    ]


def test_plan_empty():
    assert plan_keystrokes(0, "") == []


def test_compose_accents():
    assert compose("´", "e") == "é"
    assert compose("^", "o") == "ô"
    assert compose("¨", "u") == "ü"
    assert compose("~", "n") == "ñ"
    assert compose("´", " ") == "´"
    assert compose("´", "x") == "´x"


def test_composer_flow():
    c = DeadKeyComposer()
    assert c.dead("`") == ""
    assert c.feed("a") == "à"
    assert c.feed("b") == "b"
    assert c.dead("^") == ""
    assert c.dead("^") == "^^"
    c.dead("~")
    c.reset()
    assert c.feed("n") == "n"
