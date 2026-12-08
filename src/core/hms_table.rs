//! Bambu's own code → text table for HMS alerts and `print_error` codes.
//!
//! We do **not** bundle this table (see the header of [`crate::core::hms`]):
//! Bambu publishes it and Bambu Studio caches it on disk, so the text is read
//! at run time from a file the user already has. This module only parses that
//! file and answers lookups — finding the file is I/O and lives in
//! `crate::hms_db`.
//!
//! Shape of the file Studio caches (`hms_<lang>_<device>.json`):
//!
//! ```text
//! { "ver": 202608050942, "result": 0, "t": …,
//!   "data": {
//!     "device_hms":   { "<lang>": [ { "ecode": "<16 hex>", "intro": "…" }, … ] },
//!     "device_error": { "<lang>": [ { "ecode": "<8 hex>",  "intro": "…" }, … ] },
//!     "": { … }   // other sections: ignored
//! } }
//! ```
//!
//! The table is **not** a clean map: the same `ecode` can appear more than once
//! with different text (observed in Studio's A1 mini cache — e.g. one AMS-HT
//! motor code worded both per-unit and per-slot). Rather than pick one
//! silently, a lookup reports every distinct text as [`Lookup::Ambiguous`].

use std::collections::BTreeMap;

use serde_json::Value;

use super::hms::HmsEntry;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HmsTableError {
    #[error("not JSON: {0}")]
    NotJson(String),
    #[error("no `data` object — not a Bambu HMS table")]
    NoData,
    #[error("no `{0}` entries in the table")]
    NoLanguage(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup<'a> {
    None,
    One(&'a str),
    /// The table words the same code several ways; kept in table order.
    Ambiguous(Vec<&'a str>),
}

impl<'a> Lookup<'a> {
    pub fn texts(&self) -> Vec<&'a str> {
        match self {
            Lookup::None => Vec::new(),
            Lookup::One(t) => vec![t],
            Lookup::Ambiguous(ts) => ts.clone(),
        }
    }
}

/// One language's entries of a table file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HmsTable {
    version: Option<String>,
    /// Keyed by `attr` and `code` as 16 upper-case hex digits.
    hms: BTreeMap<String, Vec<String>>,
    /// Keyed by `print_error` as 8 upper-case hex digits.
    errors: BTreeMap<String, Vec<String>>,
}

impl HmsTable {
    /// Keeps only the entries for `lang` (e.g. `"en"`).
    pub fn parse(json: &str, lang: &str) -> Result<Self, HmsTableError> {
        let root: Value =
            serde_json::from_str(json).map_err(|e| HmsTableError::NotJson(e.to_string()))?;
        let data = root.get("data").ok_or(HmsTableError::NoData)?;
        let hms = section(data, "device_hms", lang);
        let errors = section(data, "device_error", lang);
        let (Some(hms), Some(errors)) = (hms, errors) else {
            return Err(HmsTableError::NoLanguage(lang.to_string()));
        };
        let version = match root.get("ver") {
            Some(Value::String(s)) => Some(s.clone()),
            Some(Value::Number(n)) => Some(n.to_string()),
            _ => None,
        };
        Ok(HmsTable {
            version,
            hms,
            errors,
        })
    }

    /// The file's `ver` stamp, to say which table a description came from.
    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }

    pub fn hms(&self, entry: &HmsEntry) -> Lookup<'_> {
        let key = format!("{:08X}{:08X}", entry.attr, entry.code);
        lookup(&self.hms, &key)
    }

    pub fn device_error(&self, code: u32) -> Lookup<'_> {
        lookup(&self.errors, &format!("{code:08X}"))
    }
}

fn section(data: &Value, name: &str, lang: &str) -> Option<BTreeMap<String, Vec<String>>> {
    let rows = data.get(name)?.get(lang)?.as_array()?;
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in rows {
        let (Some(ecode), Some(intro)) = (
            row.get("ecode").and_then(Value::as_str),
            row.get("intro").and_then(Value::as_str),
        ) else {
            continue;
        };
        let intro = intro.trim();
        if intro.is_empty() {
            continue;
        }
        let texts = map.entry(ecode.trim().to_ascii_uppercase()).or_default();
        if !texts.iter().any(|t| t == intro) {
            texts.push(intro.to_string());
        }
    }
    Some(map)
}

fn lookup<'a>(map: &'a BTreeMap<String, Vec<String>>, key: &str) -> Lookup<'a> {
    match map.get(key).map(Vec::as_slice) {
        None | Some([]) => Lookup::None,
        Some([one]) => Lookup::One(one),
        Some(many) => Lookup::Ambiguous(many.iter().map(String::as_str).collect()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Synthetic text in the real file's shape — never Bambu's own wording.
    const TABLE: &str = r#"{
        "ver": 202601010000,
        "result": 0,
        "data": {
            "": { "en": [ { "ecode": "0500050000010031", "intro": "unrelated section" } ] },
            "device_hms": { "en": [
                { "ecode": "1200200000020006", "intro": "slot one could not feed" },
                { "ecode": "0300010000010007", "intro": "bed too hot" },
                { "ecode": "0300010000010007", "intro": "bed too hot" },
                { "ecode": "1800100000010003", "intro": "unit A motor stuck" },
                { "ecode": "1800100000010003", "intro": "unit A slot 1 motor stuck" },
                { "ecode": "0c00010000010001", "intro": "lower-case key" },
                { "ecode": "0700010000010001", "intro": "   " },
                { "intro": "row without a code" }
            ] },
            "device_error": { "en": [
                { "ecode": "12008016", "intro": "not extruding" }
            ] }
        }
    }"#;

    fn table() -> HmsTable {
        HmsTable::parse(TABLE, "en").unwrap()
    }

    #[test]
    fn hms_lookup_joins_attr_and_code() {
        // The alert seen on the A1 mini: attr 0x12002000, code 0x00020006.
        let e = HmsEntry::new(0x1200_2000, 0x0002_0006);
        assert_eq!(table().hms(&e), Lookup::One("slot one could not feed"));
    }

    #[test]
    fn identical_duplicates_collapse_to_one() {
        let e = HmsEntry::new(0x0300_0100, 0x0001_0007);
        assert_eq!(table().hms(&e), Lookup::One("bed too hot"));
    }

    #[test]
    fn conflicting_duplicates_are_reported_not_resolved() {
        let e = HmsEntry::new(0x1800_1000, 0x0001_0003);
        assert_eq!(
            table().hms(&e),
            Lookup::Ambiguous(vec!["unit A motor stuck", "unit A slot 1 motor stuck"])
        );
    }

    #[test]
    fn keys_are_matched_case_insensitively() {
        let e = HmsEntry::new(0x0C00_0100, 0x0001_0001);
        assert_eq!(table().hms(&e), Lookup::One("lower-case key"));
    }

    #[test]
    fn blank_text_and_codeless_rows_are_skipped() {
        let e = HmsEntry::new(0x0700_0100, 0x0001_0001);
        assert_eq!(table().hms(&e), Lookup::None);
    }

    #[test]
    fn unknown_codes_are_none() {
        assert_eq!(table().hms(&HmsEntry::new(1, 1)), Lookup::None);
        assert_eq!(table().device_error(0x0500_C010), Lookup::None);
    }

    #[test]
    fn device_errors_use_the_8_digit_key() {
        assert_eq!(
            table().device_error(0x1200_8016),
            Lookup::One("not extruding")
        );
    }

    #[test]
    fn version_is_kept_for_provenance() {
        assert_eq!(table().version(), Some("202601010000"));
    }

    #[test]
    fn a_missing_language_is_an_error() {
        assert_eq!(
            HmsTable::parse(TABLE, "ja"),
            Err(HmsTableError::NoLanguage("ja".into()))
        );
    }

    #[test]
    fn non_tables_are_rejected() {
        assert!(matches!(
            HmsTable::parse("not json", "en"),
            Err(HmsTableError::NotJson(_))
        ));
        assert_eq!(HmsTable::parse("{}", "en"), Err(HmsTableError::NoData));
    }

    #[test]
    fn texts_lists_every_candidate() {
        assert!(Lookup::None.texts().is_empty());
        assert_eq!(Lookup::One("a").texts(), vec!["a"]);
        assert_eq!(Lookup::Ambiguous(vec!["a", "b"]).texts(), vec!["a", "b"]);
    }
}
