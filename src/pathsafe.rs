//! The path boundary. Paths travel between devices as relative, `/`-separated UTF-8 strings. Every path
//! that comes from a peer passes `validate` before it is joined to a folder root, so a peer can never
//! name a file outside the shared folder, inside the transfer directory, on another drive, in an NTFS
//! alternate data stream, or under a Windows device name.

use std::path::{Component, Path, PathBuf};

/// Directory inside each shared folder that holds partial downloads. Never synced.
pub const TEMP_DIR: &str = ".rmesh-tmp";
/// Longest accepted relative path, in bytes.
pub const MAX_PATH_BYTES: usize = 1024;
/// Longest accepted path component, in bytes.
pub const MAX_COMPONENT_BYTES: usize = 255;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PathError {
    #[error("empty path")]
    Empty,
    #[error("path longer than {MAX_PATH_BYTES} bytes")]
    TooLong,
    #[error("absolute paths are refused")]
    Absolute,
    #[error("backslash in path")]
    Backslash,
    #[error("colon in path (drive letter or alternate data stream)")]
    Colon,
    #[error("empty, '.' or '..' component")]
    BadComponent,
    #[error("control character in path")]
    Control,
    #[error("direction-changing character in path (it can make a name look like another)")]
    Bidi,
    #[error("character not allowed in file names: {0:?}")]
    Reserved(char),
    #[error("name ends with a dot or a space")]
    TrailingDotOrSpace,
    #[error("Windows device name: {0}")]
    DeviceName(String),
    #[error("the transfer directory is reserved")]
    TempDir,
    #[error("a symbolic link or junction is in the path; nothing is written through it")]
    Link,
}

const DEVICE_NAMES: [&str; 4] = ["CON", "PRN", "AUX", "NUL"];

fn is_device_name(component: &str) -> bool {
    let base = component
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    if DEVICE_NAMES.contains(&base.as_str()) {
        return true;
    }
    let b = base.as_bytes();
    // COM0-COM9 and LPT0-LPT9, plus the superscript digits Windows also treats as devices.
    if base.len() >= 4 && (base.starts_with("COM") || base.starts_with("LPT")) {
        let rest = &base[3..];
        return (rest.len() == 1 && b[3].is_ascii_digit()) || matches!(rest, "¹" | "²" | "³");
    }
    false
}

/// Checks a relative path received from a peer (or produced by a scan).
pub fn validate(rel: &str) -> Result<(), PathError> {
    if rel.is_empty() {
        return Err(PathError::Empty);
    }
    if rel.len() > MAX_PATH_BYTES {
        return Err(PathError::TooLong);
    }
    if rel.starts_with('/') {
        return Err(PathError::Absolute);
    }
    if rel.contains('\\') {
        return Err(PathError::Backslash);
    }
    if rel.contains(':') {
        return Err(PathError::Colon);
    }
    for (i, comp) in rel.split('/').enumerate() {
        if comp.is_empty() || comp == "." || comp == ".." || comp.len() > MAX_COMPONENT_BYTES {
            return Err(PathError::BadComponent);
        }
        // C0, DEL and the C1 range (U+0080-U+009F, where U+009B is an 8-bit CSI to some terminals):
        // these names end up in `ronin-mesh history` and `status` output.
        if comp.chars().any(char::is_control) {
            return Err(PathError::Control);
        }
        // Embeddings, overrides and isolates (U+202A-U+202E, U+2066-U+2069): with them a paired
        // device could make `invoice\u{202E}fdp.exe` display as `invoiceexe.pdf`. Names in
        // right-to-left scripts do not need them and are accepted.
        if comp.chars().any(is_bidi_control) {
            return Err(PathError::Bidi);
        }
        if let Some(c) = comp.chars().find(|c| matches!(c, '<' | '>' | '"' | '|' | '?' | '*')) {
            return Err(PathError::Reserved(c));
        }
        if comp.ends_with('.') || comp.ends_with(' ') {
            return Err(PathError::TrailingDotOrSpace);
        }
        if is_device_name(comp) {
            return Err(PathError::DeviceName(comp.to_string()));
        }
        if i == 0 && comp.eq_ignore_ascii_case(TEMP_DIR) {
            return Err(PathError::TempDir);
        }
    }
    Ok(())
}

/// Direction-changing embeddings, overrides and isolates, refused in names since 0.2.0.
fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// True when `rel` is refused only for characters that earlier versions accepted: C1 control
/// characters (refused since 0.1.1) and direction-changing characters (since 0.2.0). An honest device
/// running such a version can still announce the name, so a receiver skips the entry instead of
/// treating the device as hostile. Every other refusal (an escape from the folder, a reserved name, a
/// C0 control) was refused by 0.1.0 already, which never indexes such a name. Each of those characters
/// is checked again in a stand-in of the same UTF-8 length, so the length limits apply as before.
pub fn refused_only_by_newer_rules(rel: &str) -> bool {
    if validate(rel).is_ok() {
        return false;
    }
    let stand_in: String = rel
        .chars()
        .map(|c| match c {
            '\u{80}'..='\u{9F}' => 'é',
            c if is_bidi_control(c) => '€',
            c => c,
        })
        .collect();
    stand_in != rel && validate(&stand_in).is_ok()
}

/// Joins a validated relative path below `root`.
pub fn to_local(root: &Path, rel: &str) -> Result<PathBuf, PathError> {
    validate(rel)?;
    let mut out = root.to_path_buf();
    for comp in rel.split('/') {
        out.push(comp);
    }
    Ok(out)
}

/// Refuses a relative path that passes through a symbolic link or a junction below `root`.
///
/// The scanner never indexes anything behind a link, but a person can have one inside a shared folder
/// (for example `docs -> C:\Users\me`). Without this check a paired device could name `docs/new.txt`
/// and the download would be written through the link, outside the shared folder. Components that do
/// not exist yet are fine: they are created as ordinary directories. A link made by a local program
/// between this check and the write is not caught.
pub fn check_no_links(root: &Path, rel: &str) -> Result<(), PathError> {
    validate(rel)?;
    let mut at = root.to_path_buf();
    for comp in rel.split('/') {
        at.push(comp);
        match std::fs::symlink_metadata(&at) {
            // On Windows `is_symlink` is true for symbolic links and for junctions (mount points).
            Ok(m) if m.file_type().is_symlink() => return Err(PathError::Link),
            Ok(_) => {}
            Err(_) => break,
        }
    }
    Ok(())
}

/// Where a path received from a peer runs into a name on disk that the file system treats as the same
/// but that is spelt differently: letters in another case on Windows and macOS (`A.txt` and `a.txt`),
/// or an 8.3 short name standing for a long one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaseClash {
    /// Index of the first component that differs (0 is the first folder or the file at the top).
    pub component: usize,
    /// The path on disk up to and including that component, spelt as the file system stores it.
    pub on_disk: String,
}

impl CaseClash {
    /// True when the file name clashes, false when a folder above it does.
    pub fn is_file(&self, rel: &str) -> bool {
        self.component + 1 == rel.split('/').count()
    }
}

/// Finds a [`CaseClash`] for `rel` below `root`: the deepest part of the path that exists is asked
/// for its real name (`canonicalize`, which on Windows returns each component as stored), and every
/// component is compared byte for byte with what the peer sent. `None` when the path does not exist
/// at all or exists with exactly this spelling. On a case-sensitive file system it is always `None`.
/// Call it after [`check_no_links`]: a link would show its target's names.
pub fn case_clash(root: &Path, rel: &str) -> Option<CaseClash> {
    let comps: Vec<&str> = rel.split('/').collect();
    let mut prefix = root.to_path_buf();
    let mut existing = 0;
    for c in &comps {
        prefix.push(c);
        if std::fs::symlink_metadata(&prefix).is_err() {
            prefix.pop();
            break;
        }
        existing += 1;
    }
    if existing == 0 {
        return None;
    }
    let real = std::fs::canonicalize(&prefix).ok()?;
    let mut names: Vec<String> = Vec::with_capacity(existing);
    for c in real.components().rev().take(existing) {
        match c {
            Component::Normal(s) => names.push(s.to_str()?.to_string()),
            _ => return None,
        }
    }
    names.reverse();
    let at = comps.iter().zip(&names).position(|(want, got)| *want != got.as_str())?;
    Some(CaseClash {
        component: at,
        on_disk: names[..=at].join("/"),
    })
}

/// The relative form of a file found by the scanner, or `None` when it cannot be synced (outside the
/// root, not UTF-8, or not a valid name for other devices).
pub fn from_local(root: &Path, full: &Path) -> Option<String> {
    let joined = relative(root, full)?;
    validate(&joined).ok()?;
    Some(joined)
}

/// The `/`-separated relative form of a path below `root`, valid or not; `None` outside the root or
/// when it is not UTF-8. Used to recognise index entries of names that are no longer accepted.
pub fn relative(root: &Path, full: &Path) -> Option<String> {
    let rel = full.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(s) => parts.push(s.to_str()?.to_string()),
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_ordinary_paths() {
        for ok in [
            "a.txt",
            "docs/report 2026.pdf",
            "ünïcode/файл.md",
            "a/b/c/d.e.f",
            ".hidden",
            "COMPANY.txt",
            "com10",
        ] {
            assert_eq!(validate(ok), Ok(()), "{ok}");
        }
    }

    #[test]
    fn refuses_escapes_and_reserved_names() {
        let cases: &[(&str, PathError)] = &[
            ("", PathError::Empty),
            ("/etc/passwd", PathError::Absolute),
            ("..\\x", PathError::Backslash),
            ("C:/Windows/x", PathError::Colon),
            ("file.txt:stream", PathError::Colon),
            ("a/../../b", PathError::BadComponent),
            ("..", PathError::BadComponent),
            ("./a", PathError::BadComponent),
            ("a//b", PathError::BadComponent),
            ("a/", PathError::BadComponent),
            ("bell\u{7}", PathError::Control),
            ("new\nline", PathError::Control),
            ("csi\u{9b}31m.txt", PathError::Control),
            ("next\u{85}line", PathError::Control),
            ("what?", PathError::Reserved('?')),
            ("x/a*b", PathError::Reserved('*')),
            ("trailing.", PathError::TrailingDotOrSpace),
            ("trailing ", PathError::TrailingDotOrSpace),
            ("nul", PathError::DeviceName("nul".into())),
            ("dir/CON.txt", PathError::DeviceName("CON.txt".into())),
            ("LPT1", PathError::DeviceName("LPT1".into())),
            ("com²", PathError::DeviceName("com²".into())),
            (".rmesh-tmp/x.part", PathError::TempDir),
            (".RMESH-TMP", PathError::TempDir),
        ];
        for (input, expected) in cases {
            assert_eq!(validate(input).as_ref(), Err(expected), "{input:?}");
        }
        assert_eq!(validate(&"a/".repeat(600)), Err(PathError::TooLong));
        assert_eq!(validate(&"x".repeat(256)), Err(PathError::BadComponent));
    }

    #[test]
    fn refuses_direction_changing_characters() {
        for bad in ["invoice\u{202E}fdp.exe", "a\u{202A}b", "dir\u{2066}/x", "x/\u{2069}y"] {
            assert_eq!(validate(bad), Err(PathError::Bidi), "{bad:?}");
        }
        for ok in ["שלום.txt", "ملف/تقرير.pdf", "mixed עברית and English.md"] {
            assert_eq!(validate(ok), Ok(()), "{ok:?}");
        }
    }

    /// Names an earlier version accepted are told apart from names no version ever accepted: a
    /// receiver skips the first kind and drops the connection for the second.
    #[test]
    fn names_refused_only_since_an_earlier_version_are_recognised() {
        for older in [
            "invoice\u{202E}fdp.exe",
            "dir\u{2066}/x.txt",
            "csi\u{9b}31m.txt",
            "a\u{85}b/c\u{202A}d",
        ] {
            assert!(validate(older).is_err(), "{older:?}");
            assert!(refused_only_by_newer_rules(older), "{older:?}");
        }
        for never in [
            "ok.txt",
            "../escape\u{202E}.txt",
            "bell\u{7}\u{202E}",
            "CON",
            "what?\u{9b}",
            "trailing\u{202E}.",
            "",
        ] {
            assert!(!refused_only_by_newer_rules(never), "{never:?}");
        }
        // The length limits count the real characters: 85 three-byte characters are 255 bytes.
        let at_limit = "\u{202E}".repeat(85);
        assert!(refused_only_by_newer_rules(&at_limit));
        let over = format!("{at_limit}x");
        assert_eq!(validate(&over.replace('\u{202E}', "€")), Err(PathError::BadComponent));
        assert!(!refused_only_by_newer_rules(&over));
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".scratch")
            .join("unit")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn names_that_differ_only_in_case_are_found() {
        let root = scratch("case-clash");
        std::fs::create_dir_all(root.join("Docs")).unwrap();
        std::fs::write(root.join("Docs").join("Plan.md"), b"x").unwrap();
        std::fs::write(root.join("A.txt"), b"x").unwrap();
        // Exact spellings and paths that do not exist never clash.
        for rel in [
            "Docs/Plan.md",
            "A.txt",
            "Docs",
            "new.txt",
            "Docs/new.txt",
            "Other/x.txt",
        ] {
            assert_eq!(case_clash(&root, rel), None, "{rel}");
        }
        let insensitive = root.join("a.txt").exists();
        let expect = |rel: &str, component: usize, on_disk: &str| {
            let got = case_clash(&root, rel);
            if insensitive {
                assert_eq!(
                    got,
                    Some(CaseClash {
                        component,
                        on_disk: on_disk.into()
                    }),
                    "{rel}"
                );
            } else {
                assert_eq!(got, None, "{rel} on a case-sensitive file system");
            }
        };
        expect("a.txt", 0, "A.txt");
        expect("docs/Plan.md", 0, "Docs");
        expect("docs/new.txt", 0, "Docs");
        expect("Docs/plan.md", 1, "Docs/Plan.md");
        assert!(
            case_clash(&root, "a.txt").is_none_or(|c| c.is_file("a.txt")),
            "a file-level clash"
        );
        assert!(case_clash(&root, "docs/new.txt").is_none_or(|c| !c.is_file("docs/new.txt")));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn local_mapping_round_trips_and_stays_below_root() {
        let root = Path::new("root");
        let p = to_local(root, "a/b.txt").unwrap();
        assert!(p.starts_with(root));
        assert_eq!(from_local(root, &p).as_deref(), Some("a/b.txt"));
        assert!(to_local(root, "../x").is_err());
        assert_eq!(from_local(root, Path::new("elsewhere/x")), None);
        assert_eq!(from_local(root, &root.join(TEMP_DIR).join("x.part")), None);
    }
}
