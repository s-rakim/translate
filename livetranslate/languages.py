"""Languages offered in the overlay (Google Translate codes)."""

LANGUAGES: list[tuple[str, str]] = [
    ("af", "Afrikaans"), ("sq", "Albanian"), ("am", "Amharic"), ("ar", "Arabic"),
    ("hy", "Armenian"), ("az", "Azerbaijani"), ("eu", "Basque"), ("be", "Belarusian"),
    ("bn", "Bengali"), ("bs", "Bosnian"), ("bg", "Bulgarian"), ("ca", "Catalan"),
    ("zh-CN", "Chinese (Simplified)"), ("zh-TW", "Chinese (Traditional)"),
    ("hr", "Croatian"), ("cs", "Czech"), ("da", "Danish"), ("nl", "Dutch"),
    ("en", "English"), ("eo", "Esperanto"), ("et", "Estonian"), ("tl", "Filipino"),
    ("fi", "Finnish"), ("fr", "French"), ("gl", "Galician"), ("ka", "Georgian"),
    ("de", "German"), ("el", "Greek"), ("gu", "Gujarati"), ("ht", "Haitian Creole"),
    ("ha", "Hausa"), ("he", "Hebrew"), ("hi", "Hindi"), ("hu", "Hungarian"),
    ("is", "Icelandic"), ("ig", "Igbo"), ("id", "Indonesian"), ("ga", "Irish"),
    ("it", "Italian"), ("ja", "Japanese"), ("kn", "Kannada"), ("kk", "Kazakh"),
    ("km", "Khmer"), ("ko", "Korean"), ("ku", "Kurdish"), ("lo", "Lao"),
    ("lv", "Latvian"), ("lt", "Lithuanian"), ("mk", "Macedonian"), ("ms", "Malay"),
    ("ml", "Malayalam"), ("mt", "Maltese"), ("mr", "Marathi"), ("mn", "Mongolian"),
    ("ne", "Nepali"), ("no", "Norwegian"), ("fa", "Persian"), ("pl", "Polish"),
    ("pt", "Portuguese"), ("pa", "Punjabi"), ("ro", "Romanian"), ("ru", "Russian"),
    ("sr", "Serbian"), ("si", "Sinhala"), ("sk", "Slovak"), ("sl", "Slovenian"),
    ("so", "Somali"), ("es", "Spanish"), ("sw", "Swahili"), ("sv", "Swedish"),
    ("ta", "Tamil"), ("te", "Telugu"), ("th", "Thai"), ("tr", "Turkish"),
    ("uk", "Ukrainian"), ("ur", "Urdu"), ("uz", "Uzbek"), ("vi", "Vietnamese"),
    ("cy", "Welsh"), ("yo", "Yoruba"), ("zu", "Zulu"),
]

AUTO = "auto"
_NAMES = dict(LANGUAGES)
# Codes translation services report that differ from the list above.
_ALIASES = {"iw": "he", "zh": "zh-CN", "zh-hans": "zh-CN", "zh-hant": "zh-TW",
            "nb": "no", "fil": "tl", "pt-br": "pt", "pt-pt": "pt",
            "en-us": "en", "en-gb": "en"}


def normalize(code: str) -> str:
    """Map a reported language code onto one from LANGUAGES ('' if unknown)."""
    if not code:
        return ""
    if code in _NAMES:
        return code
    low = code.lower()
    if low in _ALIASES:
        return _ALIASES[low]
    base = low.split("-")[0]
    return base if base in _NAMES else ""


def language_name(code: str) -> str:
    return _NAMES.get(normalize(code), code)
