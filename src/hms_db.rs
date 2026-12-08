//! Finding and loading a code table for [`crate::core::hms_table`].
//!
//! Nothing is bundled, so the table comes from a file the user already has:
//! a path they name, or the copy Bambu Studio keeps in its config directory as
//! `hms/hms_<lang>_<device>.json`. `<device>` is a device-type key; on the
//! A1 mini it is the first three characters of the serial (`030…` →
//! `hms_en_030.json`). A Studio that has seen several models holds one file per
//! model, so the file is picked by that key and never by recency — another
//! model's table would describe codes wrongly.

use std::path::{Path, PathBuf};

use crate::core::hms_table::{HmsTable, HmsTableError};

#[derive(Debug, thiserror::Error)]
pub enum HmsDbError {
    #[error("cannot read HMS table {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("cannot use HMS table {path}: {source}")]
    Parse {
        path: PathBuf,
        source: HmsTableError,
    },
}

#[derive(Debug, Clone)]
pub struct LoadedTable {
    pub table: HmsTable,
    pub path: PathBuf,
}

pub fn load(path: &Path, lang: &str) -> Result<LoadedTable, HmsDbError> {
    let text = std::fs::read_to_string(path).map_err(|source| HmsDbError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    let table = HmsTable::parse(&text, lang).map_err(|source| HmsDbError::Parse {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(LoadedTable {
        table,
        path: path.to_path_buf(),
    })
}

/// `None` for a serial too short to carry the device key.
pub fn studio_file_name(lang: &str, serial: &str) -> Option<String> {
    let key = serial.get(..3)?;
    // Bambu Studio's HMSQuery::get_hms_file uses the serial's first three
    // characters as they are (`hms_en_01P.json` for a P1S).
    Some(format!("hms_{lang}_{key}.json"))
}

/// Where Studio's cache would be, for each config root, in order.
pub fn studio_candidates(roots: &[PathBuf], lang: &str, serial: &str) -> Vec<PathBuf> {
    let Some(name) = studio_file_name(lang, serial) else {
        return Vec::new();
    };
    roots
        .iter()
        .map(|r| r.join("BambuStudio").join("hms").join(&name))
        .collect()
}

/// The per-platform directories Studio keeps its config under.
pub fn studio_config_roots() -> Vec<PathBuf> {
    let env = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let home = env("HOME");
    let mut roots = Vec::new();
    match env("XDG_CONFIG_HOME") {
        Some(x) => roots.push(x),
        None => roots.extend(home.as_ref().map(|h| h.join(".config"))),
    }
    roots.extend(home.map(|h| h.join("Library").join("Application Support")));
    roots.extend(env("APPDATA"));
    roots
}

/// The first Studio cache file that exists for this printer.
pub fn find_studio_cache(roots: &[PathBuf], lang: &str, serial: &str) -> Option<PathBuf> {
    studio_candidates(roots, lang, serial)
        .into_iter()
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABLE: &str = r#"{ "ver": 3, "data": {
        "device_hms": { "en": [ { "ecode": "1200200000020006", "intro": "feed failed" } ] },
        "device_error": { "en": [] }
    } }"#;

    #[test]
    fn the_file_is_keyed_by_the_serial_prefix() {
        assert_eq!(
            studio_file_name("en", "030ABC0000000"),
            Some("hms_en_030.json".into())
        );
        assert_eq!(studio_file_name("en", "03"), None);
        // Studio keeps the key's case (P1S serials start `01P`), and the
        // cache directory may be on a case-sensitive filesystem.
        assert_eq!(
            studio_file_name("en", "01P00A000000000"),
            Some("hms_en_01P.json".into())
        );
    }

    #[test]
    fn candidates_follow_the_root_order() {
        let roots = vec![PathBuf::from("/a"), PathBuf::from("/b")];
        assert_eq!(
            studio_candidates(&roots, "en", "030X"),
            vec![
                PathBuf::from("/a/BambuStudio/hms/hms_en_030.json"),
                PathBuf::from("/b/BambuStudio/hms/hms_en_030.json"),
            ]
        );
    }

    #[test]
    fn another_models_table_is_not_picked() {
        let dir = tempfile::tempdir().unwrap();
        let hms = dir.path().join("BambuStudio").join("hms");
        std::fs::create_dir_all(&hms).unwrap();
        std::fs::write(hms.join("hms_en_094.json"), TABLE).unwrap();
        let roots = vec![dir.path().to_path_buf()];
        assert_eq!(find_studio_cache(&roots, "en", "030ABC"), None);

        std::fs::write(hms.join("hms_en_030.json"), TABLE).unwrap();
        assert_eq!(
            find_studio_cache(&roots, "en", "030ABC"),
            Some(hms.join("hms_en_030.json"))
        );
    }

    #[test]
    fn load_reports_which_file_failed() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("bad.json");
        std::fs::write(&bad, "{}").unwrap();
        let err = load(&bad, "en").unwrap_err();
        assert!(matches!(err, HmsDbError::Parse { ref path, .. } if path == &bad));
        assert!(matches!(
            load(&dir.path().join("missing.json"), "en"),
            Err(HmsDbError::Read { .. })
        ));
    }

    #[test]
    fn load_parses_a_table() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("t.json");
        std::fs::write(&good, TABLE).unwrap();
        let loaded = load(&good, "en").unwrap();
        assert_eq!(loaded.table.version(), Some("3"));
        assert_eq!(loaded.path, good);
    }
}
