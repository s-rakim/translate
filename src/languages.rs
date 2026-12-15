//! Languages offered in the overlay (Google Translate codes).

pub const AUTO: &str = "auto";

pub const LANGUAGES: &[(&str, &str)] = &[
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
];

/// Codes translation services report that differ from the list above.
const ALIASES: &[(&str, &str)] = &[
    ("iw", "he"), ("zh", "zh-CN"), ("zh-hans", "zh-CN"), ("zh-hant", "zh-TW"),
    ("nb", "no"), ("fil", "tl"), ("pt-br", "pt"), ("pt-pt", "pt"),
    ("en-us", "en"), ("en-gb", "en"),
];

fn known(code: &str) -> Option<&'static str> {
    LANGUAGES.iter().find(|(c, _)| *c == code).map(|(c, _)| *c)
}

/// Map a reported language code onto one from [`LANGUAGES`] ("" if unknown).
pub fn normalize(code: &str) -> String {
    if code.is_empty() {
        return String::new();
    }
    if let Some(c) = known(code) {
        return c.to_string();
    }
    let low = code.to_lowercase();
    if let Some((_, to)) = ALIASES.iter().find(|(from, _)| *from == low) {
        return to.to_string();
    }
    let base = low.split('-').next().unwrap_or("");
    known(base).map(str::to_string).unwrap_or_default()
}

/// English name of a language code, or the code itself if unknown.
pub fn language_name(code: &str) -> String {
    let norm = normalize(code);
    LANGUAGES
        .iter()
        .find(|(c, _)| *c == norm)
        .map(|(_, name)| name.to_string())
        .unwrap_or_else(|| code.to_string())
}

pub fn is_known(code: &str) -> bool {
    known(code).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_names_and_aliases() {
        assert_eq!(normalize("iw"), "he");
        assert_eq!(normalize("ZH"), "zh-CN");
        assert_eq!(normalize("pt-BR"), "pt");
        assert_eq!(language_name("fr"), "French");
        assert_eq!(normalize("xx"), "");
        assert_eq!(language_name("xx"), "xx");
        assert_eq!(LANGUAGES.len(), 81);
    }
}
