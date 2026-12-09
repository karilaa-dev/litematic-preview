//! Installer UI language selection and TSV string-table parsing.
//!
//! `installer/build-msi.sh` turns `installer/l10n/en.tsv` into default MSI
//! `Property` rows and embeds `installer/l10n/ru.tsv` as the `L10nRu` `Binary`
//! stream. At install time, `SelectUiLanguage` inspects `LITEMATIC_LANG` and
//! `GetUserDefaultUILanguage()`, then applies the Russian table via
//! `MsiSetPropertyW` (UTF-16, independent of the MSI database ANSI codepage).

use std::collections::HashSet;

/// Win32 `LANG_RUSSIAN` primary language identifier (`PRIMARYLANGID(lgid)`).
pub const LANG_RUSSIAN: u16 = 0x19;

/// Name of the embedded `Binary` table stream containing `installer/l10n/ru.tsv`.
pub const RU_BINARY_NAME: &str = "L10nRu";

/// Public MSI property allowing command-line override (`LITEMATIC_LANG=en|ru`).
pub const OVERRIDE_PROPERTY: &str = "LITEMATIC_LANG";

/// Session property tracking the active wizard language (`"en"` or `"ru"`).
pub const ACTIVE_LANG_PROPERTY: &str = "LP_LANG";

/// Property holding the fallback text shown when the setup log is missing/empty.
pub const LOG_EMPTY_PROPERTY: &str = "LP_LogEmpty";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiLanguage {
    English,
    Russian,
}

impl UiLanguage {
    pub fn code(self) -> &'static str {
        match self {
            UiLanguage::English => "en",
            UiLanguage::Russian => "ru",
        }
    }
}

/// Decides the wizard UI language from an optional `LITEMATIC_LANG` override
/// and the Windows user display `LANGID` (`GetUserDefaultUILanguage()`).
pub fn select_language(override_prop: Option<&str>, user_ui_lang_id: u16) -> UiLanguage {
    if let Some(raw) = override_prop {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let lower = trimmed.to_ascii_lowercase();
            if lower == "ru"
                || lower == "russian"
                || lower.starts_with("ru-")
                || lower.starts_with("ru_")
            {
                return UiLanguage::Russian;
            }
            return UiLanguage::English;
        }
    }
    if (user_ui_lang_id & 0x03ff) == LANG_RUSSIAN {
        UiLanguage::Russian
    } else {
        UiLanguage::English
    }
}

/// Parses a `KEY<TAB>VALUE` UTF-8 localization table.
///
/// Blank lines and lines whose first character is `#` are ignored.
/// Keys must be valid MSI `LP_*` property identifiers (ASCII alphanumeric or `_`,
/// up to 72 characters), unique, and paired with non-empty single-line values.
pub fn parse_tsv(content: &str) -> Result<Vec<(String, String)>, String> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut entries = Vec::new();
    let mut seen = HashSet::new();

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('\t') else {
            return Err(format!("line {line_no}: expected KEY<TAB>VALUE"));
        };
        if !is_valid_l10n_key(key) {
            return Err(format!("line {line_no}: invalid l10n key {key:?}"));
        }
        if value.is_empty() {
            return Err(format!("line {line_no}: empty value for key {key}"));
        }
        if value.contains('\t') {
            return Err(format!("line {line_no}: unexpected tab in value for {key}"));
        }
        if !seen.insert(key.to_string()) {
            return Err(format!("line {line_no}: duplicate key {key}"));
        }
        entries.push((key.to_string(), value.to_string()));
    }

    Ok(entries)
}

fn is_valid_l10n_key(key: &str) -> bool {
    key.starts_with("LP_")
        && key.len() > 3
        && key.len() <= 72
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    const EN_TSV: &str = include_str!("../../../installer/l10n/en.tsv");
    const RU_TSV: &str = include_str!("../../../installer/l10n/ru.tsv");
    const NOTICE_EN_RTF: &str = include_str!("../../../installer/notice.rtf");
    const NOTICE_RU_RTF: &str = include_str!("../../../installer/notice.ru.rtf");

    #[test]
    fn select_language_auto_detects_russian_primary_langid() {
        assert_eq!(select_language(None, 0x0419), UiLanguage::Russian); // ru-RU
        assert_eq!(select_language(None, 0x0819), UiLanguage::Russian); // ru-MD
        assert_eq!(select_language(None, 0x0019), UiLanguage::Russian); // ru
        assert_eq!(select_language(None, 0x0409), UiLanguage::English); // en-US
        assert_eq!(select_language(None, 0x0407), UiLanguage::English); // de-DE
        assert_eq!(select_language(None, 0x0422), UiLanguage::English); // uk-UA
    }

    #[test]
    fn select_language_respects_override_property() {
        assert_eq!(select_language(Some("ru"), 0x0409), UiLanguage::Russian);
        assert_eq!(
            select_language(Some(" RU-ru "), 0x0409),
            UiLanguage::Russian
        );
        assert_eq!(
            select_language(Some("russian"), 0x0409),
            UiLanguage::Russian
        );
        assert_eq!(select_language(Some("en"), 0x0419), UiLanguage::English);
        assert_eq!(select_language(Some("en-US"), 0x0419), UiLanguage::English);
        assert_eq!(select_language(Some("de"), 0x0419), UiLanguage::English);
        assert_eq!(select_language(Some("   "), 0x0419), UiLanguage::Russian);
        assert_eq!(select_language(Some(""), 0x0409), UiLanguage::English);
    }

    #[test]
    fn parse_tsv_handles_comments_crlf_and_bom() {
        let input = "\u{feff}# header\r\n\r\nLP_Next\tДалее\r\nLP_Back\tНазад\n";
        let parsed = parse_tsv(input).expect("valid TSV");
        assert_eq!(
            parsed,
            vec![
                ("LP_Next".to_string(), "Далее".to_string()),
                ("LP_Back".to_string(), "Назад".to_string()),
            ]
        );
    }

    #[test]
    fn parse_tsv_rejects_malformed_empty_and_duplicate_keys() {
        assert!(parse_tsv("LP_NoTab").is_err());
        assert!(parse_tsv("BadKey\tValue").is_err());
        assert!(parse_tsv("LP_Empty\t").is_err());
        assert!(parse_tsv("LP_Extra\tOne\tTwo").is_err());
        assert!(parse_tsv("LP_Dup\tOne\nLP_Dup\tTwo\n").is_err());
    }

    #[test]
    fn repo_l10n_tables_match_and_are_valid() {
        let en = parse_tsv(EN_TSV).expect("en.tsv must parse");
        let ru = parse_tsv(RU_TSV).expect("ru.tsv must parse");
        assert!(!en.is_empty(), "en.tsv must not be empty");

        let en_keys: Vec<&str> = en.iter().map(|(k, _)| k.as_str()).collect();
        let ru_keys: Vec<&str> = ru.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            en_keys, ru_keys,
            "en.tsv and ru.tsv must have the exact same keys in the same order"
        );

        for (key, val) in &en {
            assert!(
                val.bytes().all(|b| (0x20..=0x7e).contains(&b)),
                "en.tsv value for {key} must be printable ASCII: {val:?}"
            );
            assert!(
                !val.contains("[ProductName]"),
                "en.tsv value for {key} must not contain [ProductName] (non-recursive MSI formatting)"
            );
            assert!(
                !val.contains('{') && !val.contains('}'),
                "en.tsv value for {key} must not contain RTF/font braces: {val:?}"
            );
        }

        for (key, val) in &ru {
            assert!(
                !val.contains("[ProductName]"),
                "ru.tsv value for {key} must not contain [ProductName] (non-recursive MSI formatting)"
            );
            assert!(
                !val.contains('{') && !val.contains('}'),
                "ru.tsv value for {key} must not contain RTF/font braces: {val:?}"
            );
            assert!(
                !val.chars().any(char::is_control),
                "ru.tsv value for {key} must not contain control characters"
            );
        }
    }

    #[test]
    fn repo_notice_rtfs_are_pure_ascii_and_balanced() {
        for (name, rtf) in [
            ("notice.rtf", NOTICE_EN_RTF),
            ("notice.ru.rtf", NOTICE_RU_RTF),
        ] {
            assert!(rtf.is_ascii(), "{name} must be pure ASCII");
            assert!(
                rtf.starts_with(r"{\rtf1"),
                "{name} must start with {{\\rtf1"
            );
            let mut depth = 0i32;
            let mut escaped = false;
            for ch in rtf.chars() {
                if escaped {
                    escaped = false;
                    continue;
                }
                match ch {
                    '\\' => escaped = true,
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        assert!(depth >= 0, "{name} has unmatched closing brace");
                    }
                    _ => {}
                }
            }
            assert_eq!(depth, 0, "{name} has unbalanced braces");
        }
        assert!(
            NOTICE_RU_RTF.contains(r"\u1044?"),
            "notice.ru.rtf should encode Cyrillic using \\uNNNN? escapes"
        );
        assert!(
            NOTICE_RU_RTF.contains("Litematic Preview"),
            "notice.ru.rtf should keep product name untranslated"
        );
    }
}
