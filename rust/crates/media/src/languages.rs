//! Language tags and their English names. The TypeScript used `Intl`; these tables were made
//! with `Intl.DisplayNames(['en'])` of Node 26, and the tag rules follow `Intl.getCanonicalLocales`
//! for the tags that media files carry.

/// ISO 639-2 (bibliographic and terminology) to 639-1 for the common ones, plus old codes.
#[rustfmt::skip]
const ISO3: &[(&str, &str)] = &[
    ("eng", "en"), ("ger", "de"), ("deu", "de"), ("fre", "fr"), ("fra", "fr"), ("spa", "es"),
    ("ita", "it"), ("por", "pt"), ("dut", "nl"), ("nld", "nl"), ("swe", "sv"), ("nor", "no"),
    ("nob", "nb"), ("nno", "nn"), ("dan", "da"), ("fin", "fi"), ("pol", "pl"), ("cze", "cs"),
    ("ces", "cs"), ("slo", "sk"), ("slk", "sk"), ("rus", "ru"), ("ukr", "uk"), ("tur", "tr"),
    ("jpn", "ja"), ("chi", "zh"), ("zho", "zh"), ("kor", "ko"), ("ara", "ar"), ("heb", "he"),
    ("hin", "hi"), ("gre", "el"), ("ell", "el"), ("hun", "hu"), ("rum", "ro"), ("ron", "ro"),
    ("bul", "bg"), ("hrv", "hr"), ("srp", "sr"), ("slv", "sl"), ("est", "et"), ("lav", "lv"),
    ("lit", "lt"), ("tha", "th"), ("vie", "vi"), ("ind", "id"), ("may", "ms"), ("msa", "ms"),
    ("per", "fa"), ("fas", "fa"), ("cat", "ca"), ("ice", "is"), ("isl", "is"), ("gle", "ga"),
    ("wel", "cy"), ("cym", "cy"), ("baq", "eu"), ("eus", "eu"), ("glg", "gl"),
    // Deprecated codes that Intl replaces.
    ("iw", "he"), ("in", "id"), ("ji", "yi"), ("jw", "jv"), ("mo", "ro"),
];

/// English names, from `Intl.DisplayNames`.
#[rustfmt::skip]
const NAMES: &[(&str, &str)] = &[
    ("aa", "Afar"), ("ab", "Abkhazian"), ("ae", "Avestan"), ("af", "Afrikaans"), ("ak", "Akan"),
    ("am", "Amharic"), ("an", "Aragonese"), ("ar", "Arabic"), ("as", "Assamese"),
    ("av", "Avaric"), ("ay", "Aymara"), ("az", "Azerbaijani"), ("ba", "Bashkir"),
    ("be", "Belarusian"), ("bg", "Bulgarian"), ("bi", "Bislama"), ("bm", "Bambara"),
    ("bn", "Bangla"), ("bo", "Tibetan"), ("br", "Breton"), ("bs", "Bosnian"), ("ca", "Catalan"),
    ("ce", "Chechen"), ("ch", "Chamorro"), ("co", "Corsican"), ("cr", "Cree"), ("cs", "Czech"),
    ("cu", "Church Slavic"), ("cv", "Chuvash"), ("cy", "Welsh"), ("da", "Danish"),
    ("de", "German"), ("dv", "Divehi"), ("dz", "Dzongkha"), ("ee", "Ewe"), ("el", "Greek"),
    ("en", "English"), ("eo", "Esperanto"), ("es", "Spanish"), ("et", "Estonian"),
    ("eu", "Basque"), ("fa", "Persian"), ("ff", "Fula"), ("fi", "Finnish"), ("fj", "Fijian"),
    ("fo", "Faroese"), ("fr", "French"), ("fy", "Western Frisian"), ("ga", "Irish"),
    ("gd", "Scottish Gaelic"), ("gl", "Galician"), ("gn", "Guarani"), ("gu", "Gujarati"),
    ("gv", "Manx"), ("ha", "Hausa"), ("he", "Hebrew"), ("hi", "Hindi"), ("ho", "Hiri Motu"),
    ("hr", "Croatian"), ("ht", "Haitian Creole"), ("hu", "Hungarian"), ("hy", "Armenian"),
    ("hz", "Herero"), ("ia", "Interlingua"), ("id", "Indonesian"), ("ie", "Interlingue"),
    ("ig", "Igbo"), ("ii", "Sichuan Yi"), ("ik", "Inupiaq"), ("io", "Ido"), ("is", "Icelandic"),
    ("it", "Italian"), ("iu", "Inuktitut"), ("ja", "Japanese"), ("jv", "Javanese"),
    ("ka", "Georgian"), ("kg", "Kongo"), ("ki", "Kikuyu"), ("kj", "Kuanyama"), ("kk", "Kazakh"),
    ("kl", "Kalaallisut"), ("km", "Khmer"), ("kn", "Kannada"), ("ko", "Korean"),
    ("kr", "Kanuri"), ("ks", "Kashmiri"), ("ku", "Kurdish"), ("kv", "Komi"), ("kw", "Cornish"),
    ("ky", "Kyrgyz"), ("la", "Latin"), ("lb", "Luxembourgish"), ("lg", "Ganda"),
    ("li", "Limburgish"), ("ln", "Lingala"), ("lo", "Lao"), ("lt", "Lithuanian"),
    ("lu", "Luba-Katanga"), ("lv", "Latvian"), ("mg", "Malagasy"), ("mh", "Marshallese"),
    ("mi", "Māori"), ("mk", "Macedonian"), ("ml", "Malayalam"), ("mn", "Mongolian"),
    ("mr", "Marathi"), ("ms", "Malay"), ("mt", "Maltese"), ("my", "Burmese"), ("na", "Nauru"),
    ("nb", "Norwegian Bokmål"), ("nd", "North Ndebele"), ("ne", "Nepali"), ("ng", "Ndonga"),
    ("nl", "Dutch"), ("nn", "Norwegian Nynorsk"), ("no", "Norwegian"), ("nr", "South Ndebele"),
    ("nv", "Navajo"), ("ny", "Nyanja"), ("oc", "Occitan"), ("oj", "Ojibwa"), ("om", "Oromo"),
    ("or", "Odia"), ("os", "Ossetic"), ("pa", "Punjabi"), ("pi", "Pali"), ("pl", "Polish"),
    ("ps", "Pashto"), ("pt", "Portuguese"), ("qu", "Quechua"), ("rm", "Romansh"),
    ("rn", "Rundi"), ("ro", "Romanian"), ("ru", "Russian"), ("rw", "Kinyarwanda"),
    ("sa", "Sanskrit"), ("sc", "Sardinian"), ("sd", "Sindhi"), ("se", "Northern Sami"),
    ("sg", "Sango"), ("si", "Sinhala"), ("sk", "Slovak"), ("sl", "Slovenian"), ("sm", "Samoan"),
    ("sn", "Shona"), ("so", "Somali"), ("sq", "Albanian"), ("sr", "Serbian"), ("ss", "Swati"),
    ("st", "Southern Sotho"), ("su", "Sundanese"), ("sv", "Swedish"), ("sw", "Swahili"),
    ("ta", "Tamil"), ("te", "Telugu"), ("tg", "Tajik"), ("th", "Thai"), ("ti", "Tigrinya"),
    ("tk", "Turkmen"), ("tl", "Filipino"), ("tn", "Tswana"), ("to", "Tongan"),
    ("tr", "Turkish"), ("ts", "Tsonga"), ("tt", "Tatar"), ("tw", "Akan"), ("ty", "Tahitian"),
    ("ug", "Uyghur"), ("uk", "Ukrainian"), ("ur", "Urdu"), ("uz", "Uzbek"), ("ve", "Venda"),
    ("vi", "Vietnamese"), ("vo", "Volapük"), ("wa", "Walloon"), ("wo", "Wolof"),
    ("xh", "Xhosa"), ("yi", "Yiddish"), ("yo", "Yoruba"), ("za", "Zhuang"), ("zh", "Chinese"),
    ("zu", "Zulu"), ("fil", "Filipino"), ("yue", "Cantonese"), ("haw", "Hawaiian"),
    ("ast", "Asturian"), ("ckb", "Central Kurdish"), ("cmn", "Chinese"),
    ("hak", "Hakka Chinese"), ("nan", "Min Nan Chinese"), ("wuu", "Wu Chinese"),
    ("gsw", "Swiss German"), ("sco", "Scots"),
    // Tags with a region or script that have a name of their own.
    ("en-US", "American English"), ("en-GB", "British English"),
    ("en-AU", "Australian English"), ("en-CA", "Canadian English"),
    ("pt-BR", "Brazilian Portuguese"), ("pt-PT", "European Portuguese"),
    ("es-ES", "European Spanish"), ("es-MX", "Mexican Spanish"),
    ("es-419", "Latin American Spanish"), ("fr-CA", "Canadian French"),
    ("fr-CH", "Swiss French"), ("de-AT", "Austrian German"), ("de-CH", "Swiss High German"),
    ("zh-Hans", "Simplified Chinese"), ("zh-Hant", "Traditional Chinese"), ("nl-BE", "Flemish"),
    ("ro-MD", "Moldavian"), ("sw-CD", "Congo Swahili"),
];

/// Codes that name no language.
const NO_LANGUAGE: &[&str] = &["und", "mul", "zxx", "mis"];

/// A language tag in canonical form (ISO 639-2 codes become 639-1); `None` for "und" and junk.
pub fn normalize_language(raw: Option<&str>) -> Option<String> {
    let tag = raw?.trim().replace('_', "-");
    let mut parts = tag.split('-');
    let primary = parts.next()?.to_ascii_lowercase();
    if !(2..=3).contains(&primary.len()) || !primary.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    if NO_LANGUAGE.contains(&primary.as_str()) {
        return None;
    }
    let primary = ISO3
        .iter()
        .find(|(from, _)| *from == primary)
        .map_or(primary.clone(), |(_, to)| (*to).to_owned());
    let mut out = vec![primary];
    // Position: 0 script may follow, 1 region may follow, 2 variants, 3 inside an extension.
    let mut stage = 0;
    let mut singleton = false;
    for part in parts {
        let valid =
            !part.is_empty() && part.len() <= 8 && part.bytes().all(|b| b.is_ascii_alphanumeric());
        if !valid {
            return None;
        }
        let alpha = part.bytes().all(|b| b.is_ascii_alphabetic());
        let digits = part.bytes().all(|b| b.is_ascii_digit());
        let lower = part.to_ascii_lowercase();
        if singleton {
            // The subtags of an extension or of private use.
            if part.len() < 2 && lower != "x" {
                return None;
            }
            singleton = part.len() == 1;
            out.push(lower);
        } else if part.len() == 1 {
            stage = 3;
            singleton = true;
            out.push(lower);
        } else if stage == 3 {
            out.push(lower);
        } else if stage == 0 && part.len() == 4 && alpha {
            let mut script = lower;
            if let Some(first) = script.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            out.push(script);
            stage = 1;
        } else if stage <= 1 && ((part.len() == 2 && alpha) || (part.len() == 3 && digits)) {
            out.push(part.to_ascii_uppercase());
            stage = 2;
        } else if part.len() >= 5 || (part.len() == 4 && part.as_bytes()[0].is_ascii_digit()) {
            if out.contains(&lower) {
                return None;
            }
            out.push(lower);
            stage = 2;
        } else {
            return None;
        }
    }
    if singleton {
        return None;
    }
    Some(out.join("-"))
}

/// "English", "Brazilian Portuguese" and so on, or `None` when unknown. A tag whose region has
/// no name of its own gets the name of its language (`Intl` added the region in brackets).
pub fn language_name(tag: Option<&str>) -> Option<&'static str> {
    let tag = tag?;
    let find = |key: &str| NAMES.iter().find(|(code, _)| *code == key).map(|(_, n)| *n);
    if let Some(name) = find(tag) {
        return Some(name);
    }
    let mut parts = tag.split('-');
    let primary = parts.next()?;
    if let Some(second) = parts.next()
        && let Some(name) = find(&format!("{primary}-{second}"))
    {
        return Some(name);
    }
    find(primary)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Outputs of the TypeScript `normalizeLanguage` in Node 26.
    #[test]
    fn tags_are_normalised_like_intl() {
        let cases: &[(&str, Option<&str>)] = &[
            ("ger", Some("de")),
            ("pt_BR", Some("pt-BR")),
            ("und", None),
            ("<script>", None),
            ("iw", Some("he")),
            ("in", Some("id")),
            ("ji", Some("yi")),
            ("zh-hant-tw", Some("zh-Hant-TW")),
            ("en-US", Some("en-US")),
            ("EN-us", Some("en-US")),
            ("en-a", None),
            ("en-12", None),
            ("x", None),
            ("en-x-foo", Some("en-x-foo")),
            ("de-1996", Some("de-1996")),
            ("sr-latn-rs", Some("sr-Latn-RS")),
            ("zh-yue", None),
            ("eng", Some("en")),
            ("fre", Some("fr")),
            ("mul", None),
            ("zxx", None),
            ("e", None),
            ("abcd", None),
            ("en--us", None),
            ("en-us-", None),
            ("tlh", Some("tlh")),
            ("en-u-ca-gregory", Some("en-u-ca-gregory")),
            ("es-419", Some("es-419")),
            ("en-Latn", Some("en-Latn")),
            ("EN", Some("en")),
            ("de-de-de", None),
            ("en-12345", Some("en-12345")),
            ("iw-IL", Some("he-IL")),
            ("mo", Some("ro")),
            ("ckb", Some("ckb")),
            ("jpn", Some("ja")),
        ];
        for (raw, want) in cases {
            assert_eq!(normalize_language(Some(raw)).as_deref(), *want, "{raw}");
        }
    }

    #[test]
    fn names() {
        assert_eq!(language_name(Some("de")), Some("German"));
        assert_eq!(language_name(Some("pt-BR")), Some("Brazilian Portuguese"));
        assert_eq!(
            language_name(Some("zh-Hant-TW")),
            Some("Traditional Chinese")
        );
        assert_eq!(language_name(Some("en-IN")), Some("English"));
        assert_eq!(language_name(Some("tlh")), None);
        assert_eq!(language_name(None), None);
    }
}
