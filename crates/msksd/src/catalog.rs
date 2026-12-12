//! The published image catalog (`msks image pull`): a small JSON file next to
//! the image archives, e.g. the assets of a GitHub release.
//!
//! ```json
//! {"schema": 1, "images": [
//!   {"name": "alpine-base", "version": "3.22", "description": "…",
//!    "url": "workspace-alpine-base-3.22.tar.zst", "sha256": "…", "size": 53477376}
//! ]}
//! ```
//! A relative `url` is resolved against the catalog's own URL. The daemon
//! downloads both files (it has the TLS roots and the upstream proxy setting)
//! and checks the archive against the catalog's sha256.

use serde::{Deserialize, Serialize};

/// Where `pull` looks when nothing says otherwise (`MSKSD_IMAGE_CATALOG`
/// or the request's `catalog` override it).
pub const DEFAULT_CATALOG: &str =
    "https://github.com/marcpp97/msks_rs/releases/latest/download/images.json";

/// The image `pull` fetches when no name is given.
pub const DEFAULT_IMAGE: &str = "alpine-base";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
}

#[derive(Debug, Deserialize)]
struct Catalog {
    images: Vec<Entry>,
}

pub fn parse(text: &str) -> Result<Vec<Entry>, String> {
    let c: Catalog = serde_json::from_str(text).map_err(|e| format!("bad image catalog: {e}"))?;
    for e in &c.images {
        let hex = e.sha256.len() == 64 && e.sha256.bytes().all(|b| b.is_ascii_hexdigit());
        if e.name.is_empty() || e.version.is_empty() || !hex {
            return Err(format!(
                "bad image catalog: entry {:?} needs a name, a version and a 64-hex sha256",
                e.name
            ));
        }
    }
    Ok(c.images)
}

/// `alpine-base` (first match: list the newest first) or `alpine-base:3.22`.
pub fn find<'a>(entries: &'a [Entry], wanted: &str) -> Option<&'a Entry> {
    let (name, version) = match wanted.split_once(':') {
        Some((n, v)) => (n, Some(v)),
        None => (wanted, None),
    };
    entries
        .iter()
        .find(|e| e.name == name && version.is_none_or(|v| e.version == v))
}

/// The archive URL: absolute as given, else next to the catalog.
pub fn archive_url(catalog_url: &str, entry_url: &str) -> String {
    if entry_url.starts_with("http://") || entry_url.starts_with("https://") {
        return entry_url.to_string();
    }
    match catalog_url.rsplit_once('/') {
        Some((dir, _)) => format!("{dir}/{entry_url}"),
        None => entry_url.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEX: &str = "2d7f46af9b7e86ad64ebeba3fe9b75b62dd5b259e708afb2ab21268f627696e5";

    fn doc() -> String {
        format!(
            r#"{{"schema":1,"images":[
              {{"name":"alpine-base","version":"3.22","url":"a.tar.zst","sha256":"{HEX}","size":5}},
              {{"name":"alpine-base","version":"3.21","url":"https://x/y.tar.zst","sha256":"{HEX}"}},
              {{"name":"alpine-dev","version":"3.22","url":"d.tar.zst","sha256":"{HEX}"}}]}}"#
        )
    }

    #[test]
    fn parses_and_finds_first_match_or_exact_version() {
        let e = parse(&doc()).unwrap();
        assert_eq!(e.len(), 3);
        assert_eq!(find(&e, "alpine-base").unwrap().version, "3.22");
        assert_eq!(find(&e, "alpine-base:3.21").unwrap().url, "https://x/y.tar.zst");
        assert!(find(&e, "alpine-base:9").is_none());
        assert!(find(&e, "debian").is_none());
    }

    #[test]
    fn rejects_entries_without_a_real_sha256() {
        let bad = r#"{"images":[{"name":"a","version":"1","url":"u","sha256":"abc"}]}"#;
        assert!(parse(bad).unwrap_err().contains("sha256"));
        assert!(parse("nope").unwrap_err().contains("bad image catalog"));
    }

    #[test]
    fn relative_urls_sit_next_to_the_catalog() {
        let c = "https://github.com/o/r/releases/latest/download/images.json";
        assert_eq!(
            archive_url(c, "a.tar.zst"),
            "https://github.com/o/r/releases/latest/download/a.tar.zst"
        );
        assert_eq!(archive_url(c, "https://h/z"), "https://h/z");
    }
}
