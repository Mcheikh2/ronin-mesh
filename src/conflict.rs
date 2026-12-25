//! Conflict rules. Two versions of a file are in conflict when their version vectors are concurrent.
//! Every device applies the same deterministic rule, so they all keep the same version under the
//! original name and create the same conflict copy for the other one.

use std::cmp::Ordering;

use crate::ids::{ShortId, short_tag};

/// The facts about one version that the rule looks at.
#[derive(Clone, Debug)]
pub struct Side {
    pub deleted: bool,
    pub hash: Option<[u8; 32]>,
    pub modified_ms: i64,
    pub modified_by: ShortId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Same content, or both deleted: merge the version vectors, change nothing on disk.
    Merge,
    /// The local version keeps the name. `copy_remote`: keep the remote version as a conflict copy
    /// (false when the remote version is a deletion, which an edit always beats).
    LocalWins { copy_remote: bool },
    /// The remote version takes the name. `copy_local`: keep the local version as a conflict copy.
    RemoteWins { copy_local: bool },
}

/// Total order used to pick the winner: an edit beats a deletion, then the later modification time,
/// then the larger device id, then the larger content hash.
fn rank(a: &Side, b: &Side) -> Ordering {
    (!a.deleted, a.modified_ms, a.modified_by, a.hash).cmp(&(!b.deleted, b.modified_ms, b.modified_by, b.hash))
}

pub fn decide(local: &Side, remote: &Side) -> Outcome {
    if local.deleted && remote.deleted {
        return Outcome::Merge;
    }
    if !local.deleted && !remote.deleted && local.hash == remote.hash {
        return Outcome::Merge;
    }
    match rank(local, remote) {
        Ordering::Less => Outcome::RemoteWins {
            copy_local: !local.deleted,
        },
        _ => Outcome::LocalWins {
            copy_remote: !remote.deleted,
        },
    }
}

/// `dir/name.sync-conflict-YYYYMMDD-HHMMSS-DEVICE.ext`, using the time and device of the version that
/// lost (UTC), so every device derives the same name.
pub fn copy_name(rel_path: &str, modified_ms: i64, device: ShortId) -> String {
    use time::{OffsetDateTime, macros::format_description};
    let fmt = format_description!("[year][month][day]-[hour][minute][second]");
    let stamp = OffsetDateTime::from_unix_timestamp_nanos(modified_ms as i128 * 1_000_000)
        .ok()
        .and_then(|t| t.format(&fmt).ok())
        .unwrap_or_else(|| "00000000-000000".into());
    let (dir, file) = match rel_path.rfind('/') {
        Some(i) => (&rel_path[..=i], &rel_path[i + 1..]),
        None => ("", rel_path),
    };
    let (stem, ext) = match file.rfind('.') {
        Some(i) if i > 0 => (&file[..i], &file[i..]),
        _ => (file, ""),
    };
    format!("{dir}{stem}.sync-conflict-{stamp}-{}{ext}", short_tag(device))
}

/// True for names made by `copy_name`.
pub fn is_copy(rel_path: &str) -> bool {
    rel_path
        .rsplit('/')
        .next()
        .is_some_and(|f| f.contains(".sync-conflict-"))
}

/// For a name made by `copy_name` (possibly with a `-N` counter before the extension): the original
/// path and the tag of the device whose version the copy holds.
pub fn parse_copy(rel_path: &str) -> Option<(String, String)> {
    const MARK: &str = ".sync-conflict-";
    let (dir, file) = match rel_path.rfind('/') {
        Some(i) => (&rel_path[..=i], &rel_path[i + 1..]),
        None => ("", rel_path),
    };
    let at = file.rfind(MARK)?;
    let stem = &file[..at];
    let rest = &file.as_bytes()[at + MARK.len()..];
    let stamp_ok = rest.len() >= 23
        && rest[..8].iter().all(u8::is_ascii_digit)
        && rest[8] == b'-'
        && rest[9..15].iter().all(u8::is_ascii_digit)
        && rest[15] == b'-'
        && rest[16..23]
            .iter()
            .all(|c| c.is_ascii_uppercase() || (b'2'..=b'7').contains(c));
    if !stamp_ok || stem.is_empty() {
        return None;
    }
    let tag = String::from_utf8(rest[16..23].to_vec()).ok()?;
    let mut tail = &file[at + MARK.len() + 23..];
    if let Some(after) = tail.strip_prefix('-') {
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 {
            tail = &after[digits..];
        }
    }
    if !(tail.is_empty() || tail.starts_with('.')) {
        return None;
    }
    Some((format!("{dir}{stem}{tail}"), tag))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn side(deleted: bool, hash: u8, ms: i64, by: u64) -> Side {
        Side {
            deleted,
            hash: (!deleted).then_some([hash; 32]),
            modified_ms: ms,
            modified_by: by,
        }
    }

    #[test]
    fn identical_content_and_double_deletion_merge() {
        assert_eq!(decide(&side(false, 1, 10, 1), &side(false, 1, 99, 2)), Outcome::Merge);
        assert_eq!(decide(&side(true, 0, 10, 1), &side(true, 0, 20, 2)), Outcome::Merge);
    }

    #[test]
    fn later_edit_wins_and_both_devices_agree() {
        let a = side(false, 1, 1_000, 1);
        let b = side(false, 2, 2_000, 2);
        assert_eq!(decide(&a, &b), Outcome::RemoteWins { copy_local: true });
        assert_eq!(decide(&b, &a), Outcome::LocalWins { copy_remote: true });
    }

    #[test]
    fn ties_break_on_device_then_hash() {
        let a = side(false, 1, 5, 1);
        let b = side(false, 2, 5, 2);
        assert_eq!(decide(&a, &b), Outcome::RemoteWins { copy_local: true });
        assert_eq!(decide(&b, &a), Outcome::LocalWins { copy_remote: true });
        let c = side(false, 3, 5, 1);
        assert_eq!(decide(&a, &c), Outcome::RemoteWins { copy_local: true });
        assert_eq!(decide(&c, &a), Outcome::LocalWins { copy_remote: true });
    }

    #[test]
    fn an_edit_beats_a_newer_deletion() {
        let edit = side(false, 1, 1_000, 1);
        let delete = side(true, 0, 9_000, 2);
        assert_eq!(decide(&edit, &delete), Outcome::LocalWins { copy_remote: false });
        assert_eq!(decide(&delete, &edit), Outcome::RemoteWins { copy_local: false });
    }

    #[test]
    fn copy_names_keep_folder_and_extension() {
        let ms = 1_767_225_600_000; // 2026-01-01 00:00:00 UTC
        let tag = short_tag(77);
        assert_eq!(
            copy_name("notes.txt", ms, 77),
            format!("notes.sync-conflict-20260101-000000-{tag}.txt")
        );
        assert_eq!(
            copy_name("a/b/archive.tar.gz", ms, 77),
            format!("a/b/archive.tar.sync-conflict-20260101-000000-{tag}.gz")
        );
        assert_eq!(
            copy_name("Makefile", ms, 77),
            format!("Makefile.sync-conflict-20260101-000000-{tag}")
        );
        assert_eq!(
            copy_name("x/.bashrc", ms, 77),
            format!("x/.bashrc.sync-conflict-20260101-000000-{tag}")
        );
        for original in ["notes.txt", "a/b/archive.tar.gz", "Makefile", "x/.bashrc"] {
            let copy = copy_name(original, ms, 77);
            assert_eq!(parse_copy(&copy), Some((original.to_string(), tag.clone())), "{copy}");
        }
        assert_eq!(
            parse_copy(&format!("d/notes.sync-conflict-20260101-000000-{tag}-2.txt")),
            Some(("d/notes.txt".to_string(), tag.clone()))
        );
        assert_eq!(parse_copy("notes.sync-conflict-2026-oops.txt"), None);
        assert_eq!(parse_copy("plain.txt"), None);
        assert!(is_copy(&copy_name("x/y.txt", ms, 1)));
        assert!(!is_copy("x/y.txt"));
        assert!(crate::pathsafe::validate(&copy_name("a/b.txt", ms, u64::MAX)).is_ok());
    }
}
