//! Path-joining helpers that layer task-specific rules on top of
//! `std::path`: right-to-left absolute-path override, recognition of the
//! special `.ROOT_DIR`/`.TASKFILE_DIR`/`.USER_WORKING_DIR` markers as
//! absolute, and small classification helpers.
//!
//! Windows paths accept `/` and `\`. Cleaning preserves the drive or
//! UNC share and writes `\`. The `windows` flag lets tests exercise both
//! sets of rules on any host.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

const WINDOWS: bool = cfg!(windows);

/// Directory placeholders that always denote an absolute location even
/// though they are not syntactically absolute paths.
const KNOWN_ABS_DIRS: [&str; 3] = [".ROOT_DIR", ".TASKFILE_DIR", ".USER_WORKING_DIR"];

/// Joins directory components, scanning right-to-left for the rightmost
/// absolute path and joining from there forward. Later (more specific)
/// absolute paths override earlier ones. Returns an empty path when given
/// no components.
pub fn join_dirs<S: AsRef<str>>(dirs: &[S]) -> PathBuf {
    PathBuf::from(join_dirs_with(dirs, WINDOWS))
}

fn join_dirs_with<S: AsRef<str>>(dirs: &[S], windows: bool) -> String {
    let mut i = dirs.len();
    while i > 0 {
        i = i.wrapping_sub(1);
        let is_first = i == 0;
        let component = dirs.get(i).map(AsRef::as_ref).unwrap_or_default();
        if is_first || is_abs_path(component, windows) {
            let mut out = String::new();
            for part in dirs.get(i..).unwrap_or_default() {
                out = join_with(&out, part.as_ref(), windows);
            }
            return out;
        }
    }
    String::new()
}

/// Ports Go's `filepath.Join`: concatenates the non-empty elements and
/// cleans the result, with `\` on Windows and `/` elsewhere. Unlike
/// [`join_dirs`], a later absolute element does not discard the earlier
/// ones — Go simply joins. Returns an empty string when every element is
/// empty.
pub fn join_path<S: AsRef<str>>(elems: &[S]) -> String {
    join_path_with(elems, WINDOWS)
}

fn join_path_with<S: AsRef<str>>(elems: &[S], windows: bool) -> String {
    let mut elems = elems.iter().map(AsRef::as_ref).filter(|e| !e.is_empty());
    let Some(first) = elems.next() else {
        return String::new();
    };
    let joined = if windows {
        elems.fold(first.to_string(), |acc, e| join_windows(&acc, e))
    } else {
        std::iter::once(first)
            .chain(elems)
            .collect::<Vec<_>>()
            .join("/")
    };
    clean_with(&joined, windows)
}

/// Joins `a` and `b`, but only if `b` is not already an absolute path.
pub fn smart_join(a: &str, b: &str) -> PathBuf {
    PathBuf::from(smart_join_with(a, b, WINDOWS))
}

fn smart_join_with(a: &str, b: &str, windows: bool) -> String {
    if is_abs_with(b, windows) {
        return b.to_string();
    }
    join_with(a, b, windows)
}

/// Like [`smart_join`], with `/` separators for the glob walk.
/// A trailing separator restricts matches to directories and must survive
/// cleaning. Outside Windows, a trailing `\` belongs to the name.
///
/// On Windows, `.` and `..` directly below the root of an absolute pattern
/// are dropped, as Windows resolves them, and a drive-relative pattern
/// (`C:x`) is left unjoined for the walk to reject ([`unsupported`]).
pub fn join_glob(dir: &str, pattern: &str) -> String {
    join_glob_with(dir, pattern, WINDOWS)
}

fn join_glob_with(dir: &str, pattern: &str, windows: bool) -> String {
    let absolute = is_abs_with(pattern, windows);
    let joined = if absolute || unsupported_with(pattern, windows).is_some() {
        pattern.to_string()
    } else {
        join_with(dir, pattern, windows)
    };
    let mut joined = to_slash_with(&joined, windows).into_owned();
    if windows && absolute {
        joined = drop_root_parents(&joined);
    }
    if pattern.ends_with(|c| is_sep(c, windows)) && !joined.ends_with('/') {
        joined.push('/');
    }
    joined
}

/// Converts Windows separators to `/` for the glob walk. Verbatim paths
/// require `\`, so strip the prefix from drives and UNC shares first, and
/// write the drive letter in upper case so that one file has one spelling.
/// Device paths stay as they are, for the walk to reject. Other platforms
/// keep the original spelling.
pub fn to_slash(path: &str) -> Cow<'_, str> {
    to_slash_with(path, WINDOWS)
}

fn to_slash_with(path: &str, windows: bool) -> Cow<'_, str> {
    if !windows {
        return Cow::Borrowed(path);
    }
    let path = strip_verbatim(path);
    match lead(&path) {
        Lead::Device => path,
        Lead::Drive if path.starts_with(|c: char| c.is_ascii_lowercase()) => {
            let mut upper = path.replace('\\', "/");
            if let Some(letter) = upper.get_mut(..1) {
                letter.make_ascii_uppercase();
            }
            Cow::Owned(upper)
        }
        _ if !path.contains('\\') => path,
        _ => Cow::Owned(path.replace('\\', "/")),
    }
}

/// `path` without the verbatim prefix `std::fs::canonicalize` puts on a
/// Windows drive or share (`\\?\C:\x` is `C:\x`), so that a canonical
/// directory and the paths built from it share one spelling. Elsewhere
/// `path` itself.
pub fn simplify(path: &str) -> Cow<'_, str> {
    if WINDOWS {
        strip_verbatim(path)
    } else {
        Cow::Borrowed(path)
    }
}

/// `path` below `dir`, as [`Path::strip_prefix`] finds it once both are
/// spelled as [`to_slash`] spells them on Windows: a canonical `\\?\D:\p`
/// root then holds the listed `D:/p/out`.
pub fn strip_dir(path: &Path, dir: &Path) -> Option<PathBuf> {
    strip_dir_with(path, dir, WINDOWS)
}

fn strip_dir_with(path: &Path, dir: &Path, windows: bool) -> Option<PathBuf> {
    if !windows {
        return path.strip_prefix(dir).ok().map(Path::to_path_buf);
    }
    let path = to_slash_with(&path.to_string_lossy(), true).into_owned();
    let dir = to_slash_with(&dir.to_string_lossy(), true).into_owned();
    Path::new(&path)
        .strip_prefix(Path::new(&dir))
        .ok()
        .map(Path::to_path_buf)
}

/// The part of a pattern that may hold wildcards: on Windows, the path past
/// a verbatim `\\?\` prefix, whose `?` is no wildcard.
pub fn past_verbatim(pattern: &str) -> &str {
    if WINDOWS {
        pattern.strip_prefix(r"\\?\").unwrap_or(pattern)
    } else {
        pattern
    }
}

/// Reports whether `path` is absolute, treating the special directory
/// markers as absolute.
pub fn is_abs(path: &str) -> bool {
    is_abs_with(path, WINDOWS)
}

/// Besides directory markers, accept a rooted drive (`C:\x`), a UNC share
/// or a device path on Windows, and a leading `/` elsewhere.
fn is_abs_with(path: &str, windows: bool) -> bool {
    is_special_dir(path) || is_abs_path(path, windows)
}

/// [`is_abs_with`] without the directory markers.
fn is_abs_path(path: &str, windows: bool) -> bool {
    if !windows {
        return path.starts_with('/');
    }
    let path = strip_verbatim(path);
    match lead(&path) {
        Lead::None => false,
        Lead::Drive => path.get(2..).is_some_and(|r| r.starts_with(['/', '\\'])),
        Lead::Share(_) | Lead::MalformedShare | Lead::Device => true,
    }
}

fn is_special_dir(dir: &str) -> bool {
    KNOWN_ABS_DIRS.iter().any(|d| dir.contains(d))
}

/// A Windows path the glob walk cannot root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unsupported {
    /// `C:x`: relative to the drive's current directory.
    DriveRelative,
    /// Two leading separators without both a server and a share.
    MalformedShare,
    /// `\\.\x`, or `\\?\x` other than a drive or a UNC share.
    Device,
}

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Unsupported::DriveRelative => {
                r"drive-relative paths are not supported: write C:\… or a path relative to the task directory"
            }
            Unsupported::MalformedShare => r"a network share path needs \\server\share",
            Unsupported::Device => {
                "device paths are not supported: use a drive or a network share path"
            }
        })
    }
}

/// Why the glob walk rejects `path` on Windows, if it does. Never outside
/// Windows, where `\` and `:` belong to names.
pub fn unsupported(path: &str) -> Option<Unsupported> {
    unsupported_with(path, WINDOWS)
}

fn unsupported_with(path: &str, windows: bool) -> Option<Unsupported> {
    if !windows || is_special_dir(path) {
        return None;
    }
    let path = strip_verbatim(path);
    match lead(&path) {
        Lead::Drive if !is_abs_path(&path, true) => Some(Unsupported::DriveRelative),
        Lead::MalformedShare => Some(Unsupported::MalformedShare),
        Lead::Device => Some(Unsupported::Device),
        _ => None,
    }
}

/// The Windows volume leading `path`: `C:` or `\\server\share`, either
/// separator. `None` outside Windows.
pub(crate) fn volume(path: &str, windows: bool) -> Option<&str> {
    path.get(..volume_len_with(path, windows))
        .filter(|v| !v.is_empty())
}

/// Tries to convert an absolute path to one relative to the process
/// working directory. Falls back to the input on any failure.
pub fn try_abs_to_rel(abs: &str) -> PathBuf {
    let Ok(wd) = std::env::current_dir() else {
        return PathBuf::from(abs);
    };
    match rel(&wd, Path::new(abs)) {
        Some(r) => r,
        None => PathBuf::from(abs),
    }
}

/// Computes `path` relative to `base`, mirroring `filepath.Rel`. Returns
/// `None` when the relationship cannot be expressed.
pub fn rel_str(base: &str, path: &str) -> Option<String> {
    rel_with(base, path, WINDOWS)
}

/// Reports whether `path` points to a file with no name but with an
/// extension, e.g. `.yaml`.
pub fn is_ext_only(path: &str) -> bool {
    let p = Path::new(path);
    let base = p.file_name().map(|s| s.to_string_lossy().into_owned());
    let ext = go_ext(path);
    match base {
        Some(b) => b == ext,
        None => ext.is_empty(),
    }
}

/// Joins a base path with an appended component using Go's `filepath.Join`
/// semantics: the result is cleaned, and an empty base yields the cleaned
/// component alone.
fn join_with(base: &str, component: &str, windows: bool) -> String {
    if component.is_empty() {
        return clean_with(base, windows);
    }
    if base.is_empty() {
        return clean_with(component, windows);
    }
    if windows {
        return clean_with(&join_windows(base, component), true);
    }
    clean_with(&format!("{base}/{component}"), false)
}

/// Go's Windows join of two elements: no separator after a colon (`C:` and
/// `x` make `C:x`), and no leading separators after a separator, which
/// would make a UNC share of `\` and `server`.
fn join_windows(base: &str, component: &str) -> String {
    if base.ends_with(['/', '\\']) {
        format!("{base}{}", component.trim_start_matches(['/', '\\']))
    } else if base.ends_with(':') {
        format!("{base}{component}")
    } else {
        format!(r"{base}\{component}")
    }
}

/// Computes `path` relative to `base`, mirroring `filepath.Rel`. Returns
/// `None` when the relationship cannot be expressed (e.g. one path is
/// absolute and the other is not).
fn rel(base: &Path, path: &Path) -> Option<PathBuf> {
    rel_with(&base.to_string_lossy(), &path.to_string_lossy(), WINDOWS).map(PathBuf::from)
}

/// Relative paths use `/`. On Windows, compare volumes and components
/// ignoring case ([`eq_ignore_case`]), as `filepath.Rel` does.
fn rel_with(base: &str, path: &str, windows: bool) -> Option<String> {
    let base = clean_with(base, windows);
    let target = clean_with(path, windows);
    if base == target {
        return Some(".".to_string());
    }
    let (base_vol, base_rest) = base.split_at(volume_len_with(&base, windows));
    let (target_vol, target_rest) = target.split_at(volume_len_with(&target, windows));
    let rooted = |rest: &str| rest.starts_with(|c| is_sep(c, windows));
    if !same_name(base_vol, target_vol, windows) || rooted(base_rest) != rooted(target_rest) {
        return None;
    }

    let base_parts: Vec<&str> = split_clean(base_rest, windows);
    let target_parts: Vec<&str> = split_clean(target_rest, windows);

    let mut common = 0usize;
    loop {
        let b = base_parts.get(common);
        let t = target_parts.get(common);
        match (b, t) {
            (Some(b), Some(t)) if same_name(b, t, windows) => common = common.saturating_add(1),
            _ => break,
        }
    }

    // Any remaining base component that is ".." cannot be undone.
    if base_parts.get(common..).is_some_and(|s| s.contains(&"..")) {
        return None;
    }

    let up = base_parts.len().saturating_sub(common);
    let mut out_parts: Vec<&str> = std::iter::repeat_n("..", up).collect();
    if let Some(rest) = target_parts.get(common..) {
        out_parts.extend_from_slice(rest);
    }
    if out_parts.is_empty() {
        return Some(".".to_string());
    }
    Some(out_parts.join("/"))
}

fn same_name(a: &str, b: &str, windows: bool) -> bool {
    a == b || (windows && eq_ignore_case(a, b))
}

/// Whether `a` and `b` are equal ignoring case as Windows compares file and
/// environment names: one UTF-16 unit at a time, by its simple upper case,
/// so `ß` is not `SS`.
pub(crate) fn eq_ignore_case(a: &str, b: &str) -> bool {
    a.chars().map(upper_unit).eq(b.chars().map(upper_unit))
}

/// `name` in the upper case [`eq_ignore_case`] compares.
pub(crate) fn upper_case(name: &str) -> String {
    name.chars().map(upper_unit).collect()
}

fn upper_unit(c: char) -> char {
    if u32::from(c) > 0xFFFF {
        return c;
    }
    let mut upper = c.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(u), None) if u32::from(u) <= 0xFFFF => u,
        _ => c,
    }
}

/// The caller has already removed the volume. Skip the root and `.`.
fn split_clean(p: &str, windows: bool) -> Vec<&str> {
    p.split(|c| is_sep(c, windows))
        .filter(|s| !s.is_empty() && *s != ".")
        .collect()
}

fn is_sep(c: char, windows: bool) -> bool {
    c == '/' || (windows && c == '\\')
}

fn volume_len_with(path: &str, windows: bool) -> usize {
    if windows { volume_len(path) } else { 0 }
}

/// Byte length of the Windows drive (`C:`) or UNC share (`\\server\share`).
/// Both separators count.
fn volume_len(path: &str) -> usize {
    match lead(path) {
        Lead::Drive => 2,
        Lead::Share(len) => len,
        Lead::None | Lead::MalformedShare | Lead::Device => 0,
    }
}

/// What leads a Windows path, after [`strip_verbatim`]. Every Windows rule
/// here, and the glob walk's root, reads the root through it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lead {
    /// No volume: a relative path, or one rooted on the current drive (`\x`).
    None,
    /// A drive, `C:`, with or without a root after it.
    Drive,
    /// A UNC share, `\\server\share`, of this many bytes.
    Share(usize),
    /// Two leading separators without both a server and a share.
    MalformedShare,
    /// `\\.\x` or `\\?\x`.
    Device,
}

fn lead(path: &str) -> Lead {
    let sep = |c: &u8| matches!(c, b'/' | b'\\');
    match path.as_bytes() {
        [d, b':', ..] if d.is_ascii_alphabetic() => Lead::Drive,
        [s1, s2, rest @ ..] if sep(s1) && sep(s2) => {
            if let [b'.' | b'?', after @ ..] = rest
                && after.first().is_none_or(sep)
            {
                return Lead::Device;
            }
            // A UNC root requires both a server and a share.
            let server = rest.iter().position(sep).unwrap_or(rest.len());
            let after = rest.get(server.saturating_add(1)..).unwrap_or_default();
            let share = after.iter().position(sep).unwrap_or(after.len());
            if server == 0 || server == rest.len() || share == 0 {
                return Lead::MalformedShare;
            }
            Lead::Share(
                2usize
                    .saturating_add(server)
                    .saturating_add(1)
                    .saturating_add(share),
            )
        }
        _ => Lead::None,
    }
}

/// Converts canonical Windows paths such as `\\?\C:\x` and
/// `\\?\UNC\server\share\x` to `C:\x` and `\\server\share\x`.
/// Other device paths keep their prefix.
fn strip_verbatim(path: &str) -> Cow<'_, str> {
    let Some(rest) = path.strip_prefix(r"\\?\") else {
        return Cow::Borrowed(path);
    };
    if let Some(share) = rest
        .get(..4)
        .filter(|p| p.eq_ignore_ascii_case(r"UNC\"))
        .and_then(|_| rest.get(4..))
    {
        return Cow::Owned(format!(r"\\{share}"));
    }
    match rest.as_bytes() {
        [d, b':'] | [d, b':', b'\\', ..] if d.is_ascii_alphabetic() => Cow::Borrowed(rest),
        _ => Cow::Borrowed(path),
    }
}

/// `path`, an absolute `/`-separated Windows pattern, without the `.` and
/// `..` segments directly below its root: Windows resolves them to the
/// root, and the walk would otherwise spell them in every match.
fn drop_root_parents(path: &str) -> String {
    let root = match lead(path) {
        Lead::Drive => 3,
        Lead::Share(len) if path.as_bytes().get(len) == Some(&b'/') => len.saturating_add(1),
        _ => return path.to_string(),
    };
    let (head, mut rest) = path.split_at(root.min(path.len()));
    loop {
        let trimmed = rest.trim_start_matches('/');
        match trimmed.split_once('/') {
            Some((".." | ".", tail)) => rest = tail,
            None if matches!(trimmed, ".." | ".") => rest = "",
            _ => break,
        }
    }
    format!("{head}{rest}")
}

/// Collapses separators and resolves `.` and `..` without crossing a root.
/// After [`strip_verbatim`], leave other `\\?\` and `\\.\` paths, and
/// malformed shares, alone. A UNC share is rooted even without a trailing
/// separator.
fn clean_with(path: &str, windows: bool) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    if !windows {
        return clean_parts("", path, false, "/");
    }
    let path = strip_verbatim(path);
    let (volume, rest) = match lead(&path) {
        Lead::Device | Lead::MalformedShare => return path.into_owned(),
        Lead::Share(len) => {
            let (volume, rest) = path.split_at(len);
            (volume.replace('/', "\\"), rest)
        }
        Lead::Drive => {
            let (volume, rest) = path.split_at(2);
            (volume.to_string(), rest)
        }
        Lead::None => (String::new(), path.as_ref()),
    };
    let unc = volume.len() > 2;
    clean_parts(&volume, rest, unc, "\\")
}

/// `rooted` supplies an implicit root after the volume, as in `\\server\share`.
fn clean_parts(volume: &str, rest: &str, rooted: bool, sep: &str) -> String {
    let windows = sep == "\\";
    let rooted = rooted || rest.starts_with(|c| is_sep(c, windows));
    let mut out: Vec<&str> = Vec::new();
    for part in rest.split(|c| is_sep(c, windows)) {
        match part {
            "" | "." => {}
            ".." => match out.last() {
                Some(&"..") => out.push(".."),
                Some(_) => {
                    out.pop();
                }
                None => {
                    if !rooted {
                        out.push("..");
                    }
                }
            },
            other => out.push(other),
        }
    }
    let body = out.join(sep);
    if rooted {
        format!("{volume}{sep}{body}")
    } else if body.is_empty() {
        format!("{volume}.")
    } else {
        format!("{volume}{body}")
    }
}

/// Reimplements Go's `filepath.Ext`: the suffix beginning at the final `.`
/// in the last path element, or an empty string if there is none.
fn go_ext(path: &str) -> String {
    let base = path.rsplit(|c| is_sep(c, WINDOWS)).next().unwrap_or(path);
    match base.rfind('.') {
        Some(idx) => base.get(idx..).unwrap_or_default().to_string(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An absolute path under this platform's rules: below `C:\` on Windows.
    fn abs(rest: &str) -> String {
        if WINDOWS {
            format!(r"C:\{}", rest.replace('/', r"\"))
        } else {
            format!("/{rest}")
        }
    }

    /// [`abs`] as the glob walk spells it.
    fn slashed(rest: &str) -> String {
        if WINDOWS {
            format!("C:/{rest}")
        } else {
            format!("/{rest}")
        }
    }

    #[test]
    fn smart_join_relative() {
        assert_eq!(
            smart_join(&abs("a/b"), "c/d"),
            PathBuf::from(abs("a/b/c/d"))
        );
    }

    #[test]
    fn smart_join_absolute_second() {
        assert_eq!(
            smart_join(&abs("a/b"), &abs("c/d")),
            PathBuf::from(abs("c/d"))
        );
    }

    #[test]
    fn join_glob_keeps_a_trailing_slash() {
        let a = abs("a");
        assert_eq!(join_glob(&a, "b/"), slashed("a/b/"));
        assert_eq!(join_glob(&a, "b//"), slashed("a/b/"));
        assert_eq!(join_glob(&a, &format!("{}/", abs("c/d"))), slashed("c/d/"));
        assert_eq!(join_glob(&a, "b/*"), slashed("a/b/*"));
        assert_eq!(join_glob(&a, "./"), slashed("a/"));
    }

    #[test]
    fn smart_join_special_dir() {
        assert_eq!(
            smart_join(&abs("a/b"), ".ROOT_DIR/x"),
            PathBuf::from(".ROOT_DIR/x")
        );
    }

    #[test]
    fn join_dirs_rightmost_absolute_wins() {
        let dirs = [abs("base"), "sub".into(), abs("override"), "leaf".into()];
        assert_eq!(join_dirs(&dirs), PathBuf::from(abs("override/leaf")));
    }

    #[test]
    fn join_dirs_all_relative_joins_from_first() {
        let dirs = ["base", "sub", "leaf"];
        let want = if WINDOWS {
            r"base\sub\leaf"
        } else {
            "base/sub/leaf"
        };
        assert_eq!(join_dirs(&dirs), PathBuf::from(want));
    }

    #[test]
    fn join_dirs_empty() {
        let dirs: [&str; 0] = [];
        assert_eq!(join_dirs(&dirs), PathBuf::new());
    }

    #[test]
    fn is_abs_special_and_plain() {
        assert!(is_abs(&abs("etc")));
        assert!(is_abs("foo/.TASKFILE_DIR/bar"));
        assert!(!is_abs("relative/path"));
    }

    #[test]
    fn is_ext_only_cases() {
        assert!(is_ext_only(".yaml"));
        assert!(is_ext_only(&abs("some/dir/.gitignore")));
        assert!(!is_ext_only("file.yaml"));
        assert!(!is_ext_only("noext"));
    }

    #[test]
    fn ext_matches_go() {
        assert_eq!(go_ext("a/b.txt"), ".txt");
        assert_eq!(go_ext("a/b"), "");
        assert_eq!(go_ext(".hidden"), ".hidden");
    }

    #[test]
    fn unix_rules() {
        assert_eq!(clean_with("a/b/../c", false), "a/c");
        assert_eq!(clean_with("/a//b/./c", false), "/a/b/c");
        assert_eq!(clean_with("", false), ".");
        assert_eq!(smart_join_with("/a/b", "c/d", false), "/a/b/c/d");
        assert_eq!(smart_join_with("/a/b", "/c/d", false), "/c/d");
        assert_eq!(join_glob_with("/a", "/c/d/", false), "/c/d/");
        assert_eq!(join_glob_with("/a", "/../c", false), "/../c");
        assert_eq!(
            join_dirs_with(&["/base", "sub", "/override", "leaf"], false),
            "/override/leaf"
        );
        assert!(is_abs_with("/etc", false));
        assert_eq!(join_path_with(&["/opt", "", "bin"], false), "/opt/bin");
        assert_eq!(join_path_with(&["/", "src/a"], false), "/src/a");
        assert_eq!(join_path_with(&["C:", "foo"], false), "C:/foo");
    }

    #[test]
    fn unix_rules_keep_backslashes_in_names() {
        assert_eq!(clean_with(r"D:\a\b/../c", false), r"c");
        assert_eq!(clean_with(r"a\b/c", false), r"a\b/c");
        assert!(!is_abs_with(r"C:\a", false));
        assert!(!is_abs_with(r"\\server\share", false));
        assert_eq!(to_slash_with(r"a\b", false), r"a\b");
        assert_eq!(to_slash_with(r"d:\a", false), r"d:\a");
        assert_eq!(join_glob_with("/a", r"b\", false), r"/a/b\");
        assert_eq!(join_glob_with("/a", "C:foo", false), "/a/C:foo");
        assert_eq!(unsupported_with("C:foo", false), None);
        assert_eq!(unsupported_with("//server", false), None);
    }

    /// `/x` is rooted on the current drive, not absolute: it joins.
    #[test]
    fn windows_rules_root_only_at_a_volume() {
        assert!(!is_abs_with("/etc", true));
        assert_eq!(smart_join_with(r"C:\a", "/c/d", true), r"C:\a\c\d");
        assert_eq!(join_glob_with("C:/a", "/c/d/", true), "C:/a/c/d/");
        assert_eq!(
            join_dirs_with(&[r"C:\base", "sub", "/override", "leaf"], true),
            r"C:\base\sub\override\leaf"
        );
        assert_eq!(
            join_dirs_with(&[r"C:\base", "sub", "D:/override", "leaf"], true),
            r"D:\override\leaf"
        );
    }

    #[test]
    fn windows_join_path_follows_go() {
        let j = |e: &[&str]| join_path_with(e, true);
        assert_eq!(j(&[r"C:\opt", "bin"]), r"C:\opt\bin");
        assert_eq!(j(&["C:/opt", "../lib/x"]), r"C:\lib\x");
        assert_eq!(j(&["C:", "foo"]), "C:foo");
        assert_eq!(j(&["C:", r"\foo"]), r"C:\foo");
        // Joining never makes a UNC share of separate elements.
        assert_eq!(j(&["/", "src/a"]), r"\src\a");
        assert_eq!(j(&[r"\", r"\\src\a"]), r"\src\a");
        assert_eq!(j(&["a/", r"\b"]), r"a\b");
        assert_eq!(j(&[r"C:\a\", "//b"]), r"C:\a\b");
        assert_eq!(join_with("/", "src/a", true), r"\src\a");
    }

    #[test]
    fn windows_clean_keeps_the_volume() {
        let c = |p| clean_with(p, true);
        assert_eq!(
            c(r"D:\a\_temp\tdbg/Taskfile.yml"),
            r"D:\a\_temp\tdbg\Taskfile.yml"
        );
        assert_eq!(c(r"D:\a\b/../c"), r"D:\a\c");
        assert_eq!(c(r"D:\.."), r"D:\");
        assert_eq!(c("D:/a//b/"), r"D:\a\b");
        assert_eq!(c("C:a/../.."), r"C:..");
        assert_eq!(c("C:"), "C:.");
        assert_eq!(c(r"\\server\share\a\..\b"), r"\\server\share\b");
        assert_eq!(c("//server/share/.."), r"\\server\share\");
        assert_eq!(c(r"\a/b"), r"\a\b");
        assert_eq!(c(r"a\b\..\..\.."), "..");
    }

    #[test]
    fn windows_clean_leaves_devices_and_malformed_shares() {
        let c = |p| clean_with(p, true);
        assert_eq!(c(r"\\?\D:\a\tdbg/Taskfile.yml"), r"D:\a\tdbg\Taskfile.yml");
        assert_eq!(c(r"\\?\UNC\server\share\a/b"), r"\\server\share\a\b");
        assert_eq!(c(r"\\?\unc\server\share"), r"\\server\share\");
        assert_eq!(c(r"\\?\Volume{0}\a\..\b"), r"\\?\Volume{0}\a\..\b");
        assert_eq!(c(r"\\.\pipe\x"), r"\\.\pipe\x");
        assert_eq!(c("//server//share/x"), "//server//share/x");
        assert_eq!(c(r"\\server"), r"\\server");
    }

    #[test]
    fn windows_absolute_paths() {
        let a = |p| is_abs_with(p, true);
        assert!(a(r"D:\a"));
        assert!(a("D:/a"));
        assert!(a(r"\\server\share\a"));
        assert!(a("//server/share"));
        assert!(a(r"\\?\D:\a"));
        assert!(a("//server//share"));
        assert!(a(r"\\.\pipe\x"));
        assert!(!a("D:"));
        assert!(!a("D:a"));
        assert!(!a(r"\a"));
        assert!(!a("a/b"));
        assert!(a(".TASKFILE_DIR/a"));
    }

    #[test]
    fn windows_unsupported_paths() {
        let u = |p| unsupported_with(p, true);
        assert_eq!(u("C:foo"), Some(Unsupported::DriveRelative));
        assert_eq!(u("C:"), Some(Unsupported::DriveRelative));
        assert_eq!(u("//server//share/x"), Some(Unsupported::MalformedShare));
        assert_eq!(u(r"\\server"), Some(Unsupported::MalformedShare));
        assert_eq!(u(r"\\.\pipe\x"), Some(Unsupported::Device));
        assert_eq!(u(r"\\?\Volume{0}\x"), Some(Unsupported::Device));
        assert_eq!(u("//?/C:/x"), Some(Unsupported::Device));
        for ok in [
            r"C:\foo",
            "C:/foo",
            r"\\?\C:\x",
            r"\\?\UNC\s\sh\x",
            "a/b",
            r"\x",
        ] {
            assert_eq!(u(ok), None, "{ok}");
        }
    }

    #[test]
    fn windows_join_resolves_parents_past_backslashes() {
        assert_eq!(join_with(r"D:\a\b", "../c", true), r"D:\a\c");
        assert_eq!(join_with(r"\\?\D:\a\b", r"sub\x", true), r"D:\a\b\sub\x");
        assert_eq!(join_with("", r"a\b", true), r"a\b");
    }

    #[test]
    fn windows_to_slash() {
        let s = |p| to_slash_with(p, true).into_owned();
        assert_eq!(s(r"D:\a\b"), "D:/a/b");
        assert_eq!(s(r"d:\a\b"), "D:/a/b");
        assert_eq!(s("d:"), "D:");
        assert_eq!(s(r"\\?\D:\a"), "D:/a");
        assert_eq!(s(r"\\?\UNC\server\share\a"), "//server/share/a");
        assert_eq!(s(r"\\server\share\a"), "//server/share/a");
        assert_eq!(s("a/b"), "a/b");
        assert_eq!(s(r"\\.\pipe\x"), r"\\.\pipe\x");
        assert_eq!(s(r"\\?\Volume{0}\x"), r"\\?\Volume{0}\x");
    }

    #[test]
    fn windows_join_glob() {
        let j = |d, p| join_glob_with(d, p, true);
        assert_eq!(
            j(r"D:\a\_temp\tdbg", "Taskfile.yml"),
            "D:/a/_temp/tdbg/Taskfile.yml"
        );
        assert_eq!(j(r"\\?\D:\a", "src/**/*.rs"), "D:/a/src/**/*.rs");
        assert_eq!(j(r"\\server\share\x", r"b\*"), "//server/share/x/b/*");
        assert_eq!(j(r"D:\a", r"b\"), "D:/a/b/");
        assert_eq!(j(r"D:\a", "b/"), "D:/a/b/");
        assert_eq!(j(r"D:\a", r"E:\c\*.txt"), "E:/c/*.txt");
        assert_eq!(j(r"D:\a", r"\\?\E:\c"), "E:/c");
        assert_eq!(j(r"d:\a", "b"), "D:/a/b");
        // Left unjoined for the walk to reject.
        assert_eq!(j(r"D:\a", "C:foo"), "C:foo");
        assert_eq!(j(r"D:\a", r"\\.\pipe\x"), r"\\.\pipe\x");
    }

    /// Windows resolves `..` at a root to the root, so the walk must not
    /// list it; deeper `..` may follow a wildcard or a link, and stays.
    #[test]
    fn windows_join_glob_drops_parents_at_the_root() {
        let j = |d, p| join_glob_with(d, p, true);
        assert_eq!(j(r"D:\a", r"E:\..\src\*.rs"), "E:/src/*.rs");
        assert_eq!(j(r"D:\a", r"E:\.\..\x\..\y"), "E:/x/../y");
        assert_eq!(j(r"D:\a", "E:/../"), "E:/");
        assert_eq!(j(r"D:\a", "//server/share/../x/"), "//server/share/x/");
        assert_eq!(j(r"D:\a", "../../../x"), "D:/x");
        assert_eq!(j(r"\\s\sh\a", "../../x"), "//s/sh/x");
    }

    #[test]
    fn windows_rel() {
        let r = |b, p| rel_with(b, p, true);
        assert_eq!(
            r(r"D:\a\tdbg", "D:/a/tdbg/Taskfile.yml").as_deref(),
            Some("Taskfile.yml")
        );
        assert_eq!(r(r"D:\a\tdbg", r"d:\A\lib\x").as_deref(), Some("../lib/x"));
        assert_eq!(r(r"\\?\D:\a", r"D:\a\b\c").as_deref(), Some("b/c"));
        assert_eq!(
            r(r"\\server\share\a", "//server/share/a/b").as_deref(),
            Some("b")
        );
        assert_eq!(r(r"D:\é", r"D:\É\x").as_deref(), Some("x"));
        assert_eq!(
            r(r"D:\Straße", r"D:\STRASSE\x").as_deref(),
            Some("../STRASSE/x")
        );
        assert_eq!(r(r"D:\a", r"E:\a"), None);
        assert_eq!(r(r"D:\a", r"\a"), None);
        assert_eq!(r(r"D:\a", r"D:\a").as_deref(), Some("."));
        // Unix rules keep names case-sensitive.
        assert_eq!(rel_with("/a/B", "/a/b/x", false).as_deref(), Some("../b/x"));
    }

    #[test]
    fn windows_case_folding_is_ordinal() {
        assert!(eq_ignore_case("Path", "PATH"));
        assert!(eq_ignore_case("é", "É"));
        assert!(!eq_ignore_case("Straße", "STRASSE"));
        assert_eq!(upper_case("Straße"), "STRAßE");
    }

    #[test]
    fn windows_strip_dir_ignores_the_root_spelling() {
        let s = |p: &str, d: &str| strip_dir_with(Path::new(p), Path::new(d), true);
        assert_eq!(s("D:/p/out/x", r"\\?\D:\p"), Some(PathBuf::from("out/x")));
        assert_eq!(s(r"\\?\D:\p\out", "d:/p"), Some(PathBuf::from("out")));
        assert_eq!(s("D:/q/out", r"\\?\D:\p"), None);
        assert_eq!(
            strip_dir_with(Path::new("D:/p/out"), Path::new(r"\\?\D:\p"), false),
            None
        );
    }

    #[test]
    fn windows_volumes() {
        assert_eq!(volume_len("C:"), 2);
        assert_eq!(volume_len(r"C:\x"), 2);
        assert_eq!(volume_len(r"\\server\share\x"), r"\\server\share".len());
        assert_eq!(volume_len("//server/share"), "//server/share".len());
        assert_eq!(volume_len(r"\\server"), 0);
        assert_eq!(volume_len(r"\\server\"), 0);
        assert_eq!(volume_len("//server//share"), 0);
        assert_eq!(volume_len(r"\\.\pipe\x"), 0);
        assert_eq!(volume_len(r"\x"), 0);
        assert_eq!(volume_len("1:"), 0);
        assert_eq!(volume("C:/x", true), Some("C:"));
        assert_eq!(volume("//s/sh/x", true), Some("//s/sh"));
        assert_eq!(volume("/x", true), None);
        assert_eq!(volume("C:/x", false), None);
    }
}
