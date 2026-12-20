//! Typed, local display aliases and optional operator-assigned nicknames.
//!
//! Aliases are derived from full 64-character lowercase hexadecimal digests.
//! They are display helpers only and never identity keys. Nicknames are read
//! from the optional private `aliases.json` file inside a local state
//! directory using [`crate::changes::read`]; edits commit only through
//! [`crate::changes::commit`], and previews never write. Reads fail closed when
//! the file is missing, malformed or unsafe.

use std::collections::HashSet;
use std::fmt;
use std::io;
use std::path::Path;

use ratatui::text::Span;
use serde::Deserialize;
use serde::de::{self, MapAccess, Visitor};

const ID_LEN: usize = 64;
const MIN_PREFIX: usize = 6;
const MAX_LABEL_CELLS: usize = 16;
const MAX_LABEL_CHARS: usize = 64;
const MAX_ALIASES_BYTES: usize = 1_048_576;

fn valid_id(value: &str) -> bool {
    value.len() == ID_LEN
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn normalized_kind(kind: char) -> Option<char> {
    let upper = kind.to_ascii_uppercase();
    matches!(upper, 'S' | 'T' | 'W' | 'P' | 'B').then_some(upper)
}

fn unavailable(kind: char) -> String {
    match normalized_kind(kind) {
        Some(kind) => format!("{kind}-unknown"),
        None => "?-unknown".to_string(),
    }
}

/// Build a short typed display alias such as `S-abcdef` for a digest.
///
/// The prefix starts at six hexadecimal characters and extends until it is
/// distinct from every peer digest. Exact self entries in `peers` are ignored
/// so callers may pass the complete known-id set. Invalid identifiers, invalid
/// peers or a collision that would require returning the complete digest fail
/// closed without echoing any part of the raw identifier.
pub(crate) fn short(kind: char, id: &str, peers: &[&str]) -> String {
    let Some(typed) = normalized_kind(kind) else {
        return unavailable(kind);
    };
    if !valid_id(id) || !peers.iter().all(|peer| valid_id(peer)) {
        return unavailable(typed);
    }

    let bytes = id.as_bytes();
    for length in MIN_PREFIX..ID_LEN {
        let prefix = &bytes[..length];
        let collides = peers
            .iter()
            .any(|peer| *peer != id && &peer.as_bytes()[..length] == prefix);
        if !collides {
            return format!("{typed}-{}", &id[..length]);
        }
    }
    unavailable(typed)
}

fn valid_alias_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    bytes.len() == ID_LEN + 2
        && matches!(bytes[0], b'S' | b'T' | b'W' | b'P' | b'B')
        && bytes[1] == b'-'
        && bytes[2..]
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_format_char(ch: char) -> bool {
    let code = ch as u32;
    matches!(
        code,
        0x00AD
            | 0x0600..=0x0605
            | 0x061C
            | 0x06DD
            | 0x070F
            | 0x0890..=0x0891
            | 0x08E2
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0x110BD
            | 0x110CD
            | 0x13430..=0x1343F
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0001
            | 0xE0020..=0xE007F
    )
}

pub(crate) fn label_shape_is_safe(raw: &str) -> bool {
    if raw.is_empty() || raw.starts_with(' ') || raw.ends_with(' ') {
        return false;
    }
    if raw.contains('/') || raw.contains('\\') || raw.starts_with('~') {
        return false;
    }
    if matches!(raw, "." | "..") {
        return false;
    }
    !raw.chars()
        .any(|ch| ch.is_control() || is_format_char(ch) || (ch.is_whitespace() && ch != ' '))
}

fn sanitized_label(raw: &str) -> Option<String> {
    if !label_shape_is_safe(raw) {
        return None;
    }

    let mut label = String::new();
    for (count, ch) in raw.chars().enumerate() {
        if count >= MAX_LABEL_CHARS {
            break;
        }
        label.push(ch);
        if Span::raw(label.as_str()).width() > MAX_LABEL_CELLS {
            let _ = label.pop();
            break;
        }
    }
    (!label.is_empty()).then_some(label)
}

fn valid_label(raw: &str) -> bool {
    raw.chars().count() <= MAX_LABEL_CHARS
        && label_shape_is_safe(raw)
        && (1..=MAX_LABEL_CELLS).contains(&Span::raw(raw).width())
}

struct AliasEntries(Vec<(String, String)>);

impl<'de> Deserialize<'de> for AliasEntries {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct EntriesVisitor;

        impl<'de> Visitor<'de> for EntriesVisitor {
            type Value = AliasEntries;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object mapping typed aliases to labels")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut seen = HashSet::new();
                let mut entries = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(de::Error::custom("duplicate alias key"));
                    }
                    let value = map.next_value::<String>()?;
                    entries.push((key, value));
                }
                Ok(AliasEntries(entries))
            }
        }

        deserializer.deserialize_map(EntriesVisitor)
    }
}

/// Preview or apply one local nickname change in `<dir>/aliases.json`.
///
/// `kind` must be one of `S`, `T`, `W`, `P` or `B`, and `id` must be a full
/// 64-character lowercase hexadecimal digest. `Some(label)` assigns or replaces
/// the nickname; `None` removes it. Labels are validated without truncation and
/// must fit in 16 terminal cells. The existing file is read through
/// [`crate::changes::read`] and any write commits its exact preimage through
/// [`crate::changes::commit`]. Returns `true` exactly when a change is needed,
/// including read-only previews with `apply` false. Malformed files, duplicate
/// or invalid keys, unsafe labels, symlinks and unsafe permissions fail closed.
pub(crate) fn edit(
    dir: &Path,
    kind: char,
    id: &str,
    label: Option<&str>,
    apply: bool,
) -> io::Result<bool> {
    use crate::changes::{self, Change, Node};
    use std::{collections::BTreeMap, io::ErrorKind, os::unix::fs::MetadataExt};
    let key = format!("{kind}-{id}");
    if !valid_alias_key(&key) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "invalid alias reference",
        ));
    }
    if label.is_some_and(|s| !valid_label(s)) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "use a local nickname of 1–16 cells without paths or control characters",
        ));
    }

    // Lock the directory rather than the file we atomically replace.
    let lock = std::fs::File::open(dir)
        .map_err(|e| io::Error::new(e.kind(), "cannot open alias directory"))?;
    if apply {
        lock.try_lock().map_err(io::Error::from)?;
    }
    let path = dir.join("aliases.json");
    let before = changes::read(&path)
        .map_err(|e| io::Error::new(e.kind(), "cannot read private aliases file"))?;
    let malformed = || io::Error::new(ErrorKind::InvalidData, "invalid private aliases file");
    let private = || {
        io::Error::new(
            ErrorKind::PermissionDenied,
            "aliases file must be a regular private file",
        )
    };
    let mut entries = BTreeMap::new();
    match &before {
        Node::Missing => (),
        Node::Link(_) => return Err(private()),
        Node::File(bytes) => {
            let metadata = std::fs::symlink_metadata(&path).map_err(|_| private())?;
            if !metadata.is_file() || metadata.mode() & 0o077 != 0 {
                return Err(private());
            }
            if bytes.len() > MAX_ALIASES_BYTES {
                return Err(malformed());
            }
            let AliasEntries(parsed) = serde_json::from_slice(bytes).map_err(|_| malformed())?;
            for (k, v) in parsed {
                if !valid_alias_key(&k) || !valid_label(&v) {
                    return Err(malformed());
                }
                entries.insert(k, v);
            }
        }
    }
    if entries.get(&key).map(String::as_str) == label {
        return Ok(false);
    }
    if let Some(value) = label {
        entries.insert(key, value.to_owned());
    } else {
        entries.remove(&key);
    }
    let encoded = serde_json::to_vec(&entries).map_err(|_| malformed())?;
    if encoded.len() > MAX_ALIASES_BYTES {
        return Err(malformed());
    }
    if apply {
        changes::commit(&[Change {
            path,
            before,
            after: Node::File(encoded),
        }])
        .map_err(|e| io::Error::new(e.kind(), "cannot update private aliases file"))?;
    }
    Ok(true)
}

/// Look up an optional local nickname for a typed digest.
///
/// Reads `<dir>/aliases.json` through [`crate::changes::read`]. The file must
/// be a regular private file containing a JSON object whose keys are
/// `"<KIND>-<64 lowercase hex>"` and whose values are safe labels. Missing
/// files, symlinks, malformed JSON, duplicate keys, invalid entries and unsafe
/// labels all return `None`. Labels are capped at 16 display cells measured by
/// [`Span::width`]. The raw identifier is never returned.
pub(crate) fn nickname(dir: &Path, kind: char, id: &str) -> Option<String> {
    let kind = normalized_kind(kind)?;
    if !valid_id(id) {
        return None;
    }
    let target_key = format!("{kind}-{id}");

    nicknames(dir)?.remove(&target_key)
}

pub(crate) fn nicknames(dir: &Path) -> Option<std::collections::BTreeMap<String, String>> {
    let path = dir.join("aliases.json");
    if path.symlink_metadata().ok()?.len() > MAX_ALIASES_BYTES as u64 {
        return None;
    }
    let node = crate::changes::read(&path).ok()?;
    let crate::changes::Node::File(bytes) = node else {
        return None;
    };
    if bytes.len() > MAX_ALIASES_BYTES {
        return None;
    }
    let AliasEntries(entries) = serde_json::from_slice::<AliasEntries>(&bytes).ok()?;

    let mut labels = std::collections::BTreeMap::new();
    for (key, value) in entries {
        if !valid_alias_key(&key) {
            return None;
        }
        let label = sanitized_label(&value)?;
        if !value.contains(&key[2..]) && !label.contains(&key[2..]) {
            labels.insert(key, label);
        }
    }
    Some(labels)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::Path;

    use ratatui::text::Span;
    use tempfile::tempdir;

    use super::*;

    fn make_id(prefix: &str, fill: char) -> String {
        format!("{prefix}{}", fill.to_string().repeat(ID_LEN - prefix.len()))
    }

    fn write_map(dir: &Path, entries: &[(&str, &str)]) {
        let mut map = serde_json::Map::new();
        for (key, value) in entries {
            map.insert(
                key.to_string(),
                serde_json::Value::String(value.to_string()),
            );
        }
        let encoded = serde_json::to_vec(&map).unwrap();
        fs::write(dir.join("aliases.json"), encoded).unwrap();
    }

    #[test]
    fn short_extends_colliding_prefixes_and_is_typed() {
        let base = "abcdef";
        let a = format!("{base}{}", "0".repeat(ID_LEN - base.len()));
        let b = format!("{base}{}", "1".repeat(ID_LEN - base.len()));
        let c = format!("{base}{}", "2".repeat(ID_LEN - base.len()));

        assert_eq!(short('S', &a, &[]), format!("S-{base}"));
        assert_eq!(short('T', &a, &[b.as_str()]), format!("T-{base}0"));
        assert_eq!(
            short('W', &a, &[b.as_str(), c.as_str()]),
            format!("W-{base}0")
        );
        assert_eq!(short('s', &a, &[b.as_str()]), format!("S-{base}0"));
        // An exact self entry in the peer list is not a distinct peer.
        assert_eq!(
            short('S', &a, &[a.as_str(), b.as_str()]),
            format!("S-{base}0")
        );

        let first = format!("{base}0000{}", "0".repeat(ID_LEN - base.len() - 4));
        let second = format!("{base}0001{}", "1".repeat(ID_LEN - base.len() - 4));
        assert_eq!(
            short('S', &first, &[second.as_str()]),
            format!("S-{}", &first[..10])
        );
    }

    #[test]
    fn short_never_returns_raw_or_invalid_ids() {
        let prefix = "a".repeat(ID_LEN - 1);
        let near_a = format!("{prefix}0");
        let near_b = format!("{prefix}1");
        assert_eq!(short('S', &near_a, &[near_b.as_str()]), "S-unknown");
        assert!(!short('S', &near_a, &[near_b.as_str()]).contains(&near_a));

        let valid = make_id("", 'b');
        let uppercase_peer = "A".repeat(ID_LEN);
        let invalid_ids = [
            String::new(),
            "abc".to_string(),
            "A".repeat(ID_LEN),
            "g".repeat(ID_LEN),
        ];
        for invalid in &invalid_ids {
            let alias = short('S', invalid.as_str(), &[]);
            assert_eq!(alias, "S-unknown");
            if !invalid.is_empty() {
                assert!(!alias.contains(invalid.as_str()));
            }
        }
        assert_eq!(short('S', &valid, &["short"]), "S-unknown");
        assert_eq!(short('S', &valid, &[uppercase_peer.as_str()]), "S-unknown");

        let escaped = short('\u{1b}', &valid, &[]);
        assert_eq!(escaped, "?-unknown");
        assert!(!escaped.contains('\u{1b}'));
    }

    #[test]
    fn nickname_reads_safe_unicode_labels_and_caps_display_cells() {
        let dir = tempdir().unwrap();
        let id = make_id("", 'a');
        let key = format!("S-{id}");

        write_map(dir.path(), &[(key.as_str(), "Café 東京")]);
        let label = nickname(dir.path(), 'S', &id).unwrap();
        assert_eq!(label, "Café 東京");
        assert!(Span::raw(label.as_str()).width() <= MAX_LABEL_CELLS);

        // Lowercase kinds normalize to the typed uppercase key.
        assert_eq!(
            nickname(dir.path(), 's', &id),
            Some("Café 東京".to_string())
        );

        let long_cjk = "東京".repeat(12);
        write_map(dir.path(), &[(key.as_str(), long_cjk.as_str())]);
        let label = nickname(dir.path(), 'S', &id).unwrap();
        assert_eq!(label, "東京東京東京東京");
        assert_eq!(Span::raw(label.as_str()).width(), MAX_LABEL_CELLS);

        let long_emoji = "😀".repeat(20);
        write_map(dir.path(), &[(key.as_str(), long_emoji.as_str())]);
        let label = nickname(dir.path(), 'S', &id).unwrap();
        assert!(!label.is_empty());
        assert!(Span::raw(label.as_str()).width() <= MAX_LABEL_CELLS);

        write_map(dir.path(), &[(key.as_str(), "work-1_é☕")]);
        assert_eq!(
            nickname(dir.path(), 'S', &id),
            Some("work-1_é☕".to_string())
        );
    }

    #[test]
    fn nickname_rejects_missing_malformed_and_unsafe_labels() {
        let dir = tempdir().unwrap();
        let id = make_id("", 'a');
        let key = format!("S-{id}");

        assert_eq!(nickname(dir.path(), 'S', &id), None);
        assert!(!dir.path().join("aliases.json").exists());

        fs::write(dir.path().join("aliases.json"), b"{not json").unwrap();
        assert_eq!(nickname(dir.path(), 'S', &id), None);
        fs::write(dir.path().join("aliases.json"), b"[]").unwrap();
        assert_eq!(nickname(dir.path(), 'S', &id), None);
        fs::write(
            dir.path().join("aliases.json"),
            format!("{{\"{key}\": 42}}").as_bytes(),
        )
        .unwrap();
        assert_eq!(nickname(dir.path(), 'S', &id), None);
        fs::write(
            dir.path().join("aliases.json"),
            format!("{{\"{key}\":\"one\",\"{key}\":\"two\"}}").as_bytes(),
        )
        .unwrap();
        assert_eq!(nickname(dir.path(), 'S', &id), None);

        let bad_keys = [
            format!("s-{id}"),
            format!("S-{}", id.to_uppercase()),
            format!("S-{}", &id[..ID_LEN - 1]),
            format!("S-{}0", id),
            id.clone(),
        ];
        for bad_key in &bad_keys {
            write_map(dir.path(), &[(bad_key.as_str(), "good")]);
            assert_eq!(nickname(dir.path(), 'S', &id), None, "key {bad_key}");
        }
        write_map(dir.path(), &[(key.as_str(), "good"), ("S-short", "other")]);
        assert_eq!(nickname(dir.path(), 'S', &id), None);

        let bad_labels = [
            "",
            "   ",
            " leading",
            "trailing ",
            "line\nbreak",
            "tab\tlabel",
            "\u{1b}[31mred",
            "right\u{202e}left",
            "zero\u{200d}join",
            "bom\u{feff}mark",
            "line\u{2028}sep",
            "a/b",
            "a\\b",
            "/etc/passwd",
            "../secret",
            "..",
            ".",
            "~",
            "~/secret",
            "\u{0000}",
        ];
        for bad in bad_labels {
            write_map(dir.path(), &[(key.as_str(), bad)]);
            assert_eq!(nickname(dir.path(), 'S', &id), None, "label {bad:?}");
        }

        write_map(dir.path(), &[(key.as_str(), id.as_str())]);
        assert_eq!(nickname(dir.path(), 'S', &id), None);
        let other_key = format!("T-{}", make_id("", 'b'));
        write_map(
            dir.path(),
            &[(key.as_str(), "good"), (other_key.as_str(), "bad/label")],
        );
        assert_eq!(nickname(dir.path(), 'S', &id), None);

        write_map(dir.path(), &[(key.as_str(), "good")]);
        assert_eq!(nickname(dir.path(), 'S', "short"), None);
        assert_eq!(nickname(dir.path(), 'S', &id.to_uppercase()), None);
        assert_eq!(nickname(dir.path(), '\u{1b}', &id), None);
    }

    #[test]
    fn nickname_fails_closed_on_symlinks_and_writable_directories() {
        let id = make_id("", 'a');
        let key = format!("S-{id}");

        let outside = tempdir().unwrap();
        write_map(outside.path(), &[(key.as_str(), "outside")]);

        let dir = tempdir().unwrap();
        symlink(
            outside.path().join("aliases.json"),
            dir.path().join("aliases.json"),
        )
        .unwrap();
        assert_eq!(nickname(dir.path(), 'S', &id), None);

        let broken = tempdir().unwrap();
        symlink("missing-target", broken.path().join("aliases.json")).unwrap();
        assert_eq!(nickname(broken.path(), 'S', &id), None);

        let link_parent = tempdir().unwrap();
        symlink(outside.path(), link_parent.path().join("profile")).unwrap();
        assert_eq!(
            nickname(&link_parent.path().join("profile"), 'S', &id),
            None
        );

        let writable = tempdir().unwrap();
        write_map(writable.path(), &[(key.as_str(), "writable")]);
        fs::set_permissions(writable.path(), fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(nickname(writable.path(), 'S', &id), None);
        fs::set_permissions(writable.path(), fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn nickname_does_not_modify_the_file() {
        let dir = tempdir().unwrap();
        let id = make_id("", 'a');
        let key = format!("S-{id}");
        write_map(dir.path(), &[(key.as_str(), "stable")]);
        let path = dir.path().join("aliases.json");
        let before = fs::read(&path).unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();

        assert_eq!(nickname(dir.path(), 'S', &id), Some("stable".to_string()));
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);
    }

    fn write_private_bytes(dir: &Path, bytes: &[u8], mode: u32) {
        let path = dir.join("aliases.json");
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn write_private_map(dir: &Path, entries: &[(&str, &str)]) {
        let mut map = serde_json::Map::new();
        for (key, value) in entries {
            map.insert(
                key.to_string(),
                serde_json::Value::String(value.to_string()),
            );
        }
        write_private_bytes(dir, &serde_json::to_vec(&map).unwrap(), 0o600);
    }

    fn assert_error_hides(error: &io::Error, canaries: &[&str]) {
        let text = error.to_string();
        for canary in canaries {
            if canary.is_empty() {
                continue;
            }
            assert!(!text.contains(canary), "error leaked {canary:?}: {text}");
        }
    }

    #[test]
    fn edits_cannot_replace_a_concurrent_writers_snapshot() {
        let dir = tempdir().unwrap();
        let lock = fs::File::open(dir.path()).unwrap();
        lock.try_lock().unwrap();
        let id = make_id("", 'a');
        assert!(edit(dir.path(), 'W', &id, Some("One"), true).is_err());
        assert!(!dir.path().join("aliases.json").exists());
        drop(lock);
        assert!(edit(dir.path(), 'W', &id, Some("Two"), true).unwrap());
    }

    #[test]
    fn edit_validates_strict_references_and_labels_without_truncating() {
        let dir = tempdir().unwrap();
        let id = make_id("", 'a');
        let canary_dir = tempdir().unwrap();
        let dir_name = canary_dir.path().to_string_lossy().to_string();

        for kind in ['S', 'T', 'W', 'P', 'B'] {
            assert!(edit(dir.path(), kind, &id, Some("MintCanary"), false).unwrap());
            assert!(!dir.path().join("aliases.json").exists());
        }
        for kind in ['s', 'X', '?', '\u{1b}'] {
            let error = edit(dir.path(), kind, &id, Some("MintCanary"), false).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert_error_hides(&error, &[&id, "MintCanary", &dir_name]);
        }

        let invalid_ids = [
            String::new(),
            "short".to_string(),
            "a".repeat(ID_LEN - 1),
            "a".repeat(ID_LEN + 1),
            "A".repeat(ID_LEN),
            "g".repeat(ID_LEN),
            format!("{}/../{}", "a".repeat(60), "b".repeat(10)),
        ];
        for invalid in &invalid_ids {
            let error = edit(dir.path(), 'S', invalid, Some("MintCanary"), false).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert_error_hides(&error, &[invalid, "MintCanary", &dir_name]);
        }

        let oversized = [
            "a".repeat(MAX_LABEL_CELLS + 1),
            "東京".repeat(9),
            "😀".repeat(9),
            "\u{0301}".repeat(MAX_LABEL_CHARS + 1),
        ];
        let mut bad_labels: Vec<String> = vec![
            String::new(),
            " leading".to_string(),
            "trailing ".to_string(),
            "line\nbreak".to_string(),
            "tab\tlabel".to_string(),
            "\u{1b}[31mred".to_string(),
            "right\u{202e}left".to_string(),
            "zero\u{200d}join".to_string(),
            "bom\u{feff}mark".to_string(),
            "line\u{2028}sep".to_string(),
            "a/b".to_string(),
            "a\\b".to_string(),
            "..".to_string(),
            ".".to_string(),
            "~".to_string(),
            "~/secret".to_string(),
        ];
        bad_labels.extend(oversized);
        for invalid in &bad_labels {
            let error = edit(dir.path(), 'S', &id, Some(invalid), false).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert_error_hides(&error, &[&id, invalid, &dir_name]);
        }
        assert!(!dir.path().join("aliases.json").exists());

        // Exactly 16 cells is accepted without alteration.
        assert!(edit(dir.path(), 'S', &id, Some("東京東京東京東京"), false).unwrap());
        assert!(!dir.path().join("aliases.json").exists());
    }

    #[test]
    fn edit_previews_applies_updates_removes_and_preserves_other_entries() {
        let dir = tempdir().unwrap();
        let first = make_id("", '1');
        let second = make_id("", '2');
        let path = dir.path().join("aliases.json");

        assert!(!edit(dir.path(), 'S', &first, None, false).unwrap());
        assert!(!edit(dir.path(), 'S', &first, None, true).unwrap());
        assert!(!path.exists());

        assert!(edit(dir.path(), 'S', &first, Some("Alpha"), false).unwrap());
        assert!(!path.exists());
        assert!(edit(dir.path(), 'S', &first, Some("Alpha"), true).unwrap());
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(nickname(dir.path(), 'S', &first), Some("Alpha".to_string()));

        let before = fs::read(&path).unwrap();
        assert!(!edit(dir.path(), 'S', &first, Some("Alpha"), true).unwrap());
        assert_eq!(fs::read(&path).unwrap(), before);

        assert!(edit(dir.path(), 'T', &second, Some("Beta"), true).unwrap());
        assert!(edit(dir.path(), 'S', &first, Some("Alpha 2"), true).unwrap());
        assert_eq!(
            nickname(dir.path(), 'S', &first),
            Some("Alpha 2".to_string())
        );
        assert_eq!(nickname(dir.path(), 'T', &second), Some("Beta".to_string()));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let before = fs::read(&path).unwrap();
        assert!(edit(dir.path(), 'S', &first, None, false).unwrap());
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(edit(dir.path(), 'S', &first, None, true).unwrap());
        assert_eq!(nickname(dir.path(), 'S', &first), None);
        assert_eq!(nickname(dir.path(), 'T', &second), Some("Beta".to_string()));

        assert!(edit(dir.path(), 'T', &second, None, true).unwrap());
        assert_eq!(nickname(dir.path(), 'T', &second), None);
        let empty: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(empty, serde_json::json!({}));
        assert!(!edit(dir.path(), 'T', &second, None, true).unwrap());
    }

    #[test]
    fn edit_rejects_malformed_duplicate_and_invalid_existing_files() {
        let dir = tempdir().unwrap();
        let id = make_id("", 'a');
        let other = make_id("", 'b');
        let key = format!("S-{id}");
        let other_key = format!("T-{other}");
        let canary = "private-canary";
        let cases = [
            format!("{{\"{key}\":\"{canary}\""),
            format!("[\"{canary}\"]"),
            format!("{{\"{key}\":42}}"),
            format!("{{\"{key}\":\"one\",\"{key}\":\"two\"}}"),
            format!("{{\"s-{id}\":\"{canary}\"}}"),
            format!("{{\"X-{id}\":\"{canary}\"}}"),
            format!("{{\"S-short\":\"{canary}\"}}"),
            format!("{{\"S-{}\":\"{canary}\"}}", id.to_uppercase()),
            format!("{{\"{other_key}\":\"bad/label\"}}"),
            format!(
                "{{\"{other_key}\":\"{}\"}}",
                "a".repeat(MAX_LABEL_CELLS + 1)
            ),
        ];
        for contents in &cases {
            write_private_bytes(dir.path(), contents.as_bytes(), 0o600);
            let before = fs::read_to_string(dir.path().join("aliases.json")).unwrap();
            let error = edit(dir.path(), 'S', &id, Some("Fresh"), true).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_error_hides(
                &error,
                &[
                    canary,
                    &id,
                    &other,
                    &key,
                    &dir.path().to_string_lossy(),
                    "Fresh",
                ],
            );
            assert_eq!(
                fs::read_to_string(dir.path().join("aliases.json")).unwrap(),
                before
            );
        }
        assert!(edit(dir.path(), 'S', &id, Some("Fresh"), false).is_err());

        // A valid duplicate-free file with distinct entries is accepted.
        write_private_map(
            dir.path(),
            &[(key.as_str(), "Alpha"), (other_key.as_str(), "Beta")],
        );
        assert!(edit(dir.path(), 'S', &id, Some("Updated"), true).unwrap());
        let stored: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.path().join("aliases.json")).unwrap()).unwrap();
        assert_eq!(stored[&key], "Updated");
        assert_eq!(stored[&other_key], "Beta");
    }

    #[test]
    fn edit_rejects_symlinks_unsafe_permissions_and_keeps_private_mode() {
        let id = make_id("", 'a');
        let key = format!("S-{id}");
        let outside = tempdir().unwrap();
        write_private_map(outside.path(), &[(key.as_str(), "Outside")]);
        let outside_path = outside.path().join("aliases.json");
        let outside_before = fs::read(&outside_path).unwrap();

        let dir = tempdir().unwrap();
        let path = dir.path().join("aliases.json");

        // Group- or world-readable files are refused without modification.
        write_private_bytes(
            dir.path(),
            format!("{{\"{key}\":\"Old\"}}").as_bytes(),
            0o640,
        );
        let before = fs::read(&path).unwrap();
        let error = edit(dir.path(), 'S', &id, Some("New"), true).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_error_hides(&error, &[&id, "Old", "New", &dir.path().to_string_lossy()]);
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );

        // Owner-only modes remain private and are preserved by the transaction.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
        assert!(edit(dir.path(), 'S', &id, Some("New"), true).unwrap());
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o400
        );
        assert_eq!(nickname(dir.path(), 'S', &id), Some("New".to_string()));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::remove_file(&path).unwrap();

        symlink(&outside_path, &path).unwrap();
        let error = edit(dir.path(), 'S', &id, Some("Link"), true).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_error_hides(&error, &[&id, "Link", &outside_path.to_string_lossy()]);
        assert_eq!(fs::read(&outside_path).unwrap(), outside_before);
        fs::remove_file(&path).unwrap();

        symlink("missing-target", &path).unwrap();
        assert!(edit(dir.path(), 'S', &id, Some("Broken"), true).is_err());
        assert!(
            fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        fs::remove_file(&path).unwrap();

        let link_parent = tempdir().unwrap();
        symlink(outside.path(), link_parent.path().join("profile")).unwrap();
        assert!(
            edit(
                &link_parent.path().join("profile"),
                'S',
                &id,
                Some("Linked"),
                false
            )
            .is_err()
        );
        assert_eq!(fs::read(&outside_path).unwrap(), outside_before);

        write_private_bytes(
            dir.path(),
            format!("{{\"{key}\":\"Old\"}}").as_bytes(),
            0o600,
        );
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o777)).unwrap();
        let error = edit(dir.path(), 'S', &id, Some("Writable"), true).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_error_hides(&error, &[&id, "Writable", &dir.path().to_string_lossy()]);
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(nickname(dir.path(), 'S', &id), Some("Old".to_string()));
    }
}
