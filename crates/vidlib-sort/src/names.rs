//! Names of files and folders. Windows doesn't care about capitals, so neither does this.

use std::fs;
use std::path::{Component, Path, PathBuf};

pub const OTHER_DIR: &str = "other-files";
pub const SHORT_PREFIX: &str = "short-videos-";
pub const DUPLICATE_PREFIX: &str = "duplicate-videos-";

pub fn name_of(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// The ".mp4" of a file, or nothing.
pub fn suffix_of(path: &Path) -> String {
    match path.extension() {
        Some(extension) => format!(".{}", extension.to_string_lossy()),
        None => String::new(),
    }
}

pub fn parent_of(path: &Path) -> &Path {
    path.parent().unwrap_or(path)
}

/// The same text for every spelling of a path.
pub fn key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

pub fn same(a: &Path, b: &Path) -> bool {
    key(a) == key(b)
}

/// Whether a path is this folder or something in it.
pub fn is_inside(path: &Path, folder: &Path) -> bool {
    Path::new(&key(path)).starts_with(key(folder))
}

pub fn is_other_dir(folder: &Path) -> bool {
    name_of(folder).to_lowercase() == OTHER_DIR
}

pub fn is_short_dir(folder: &Path) -> bool {
    name_of(folder).to_lowercase().starts_with(SHORT_PREFIX)
}

pub fn is_duplicate_dir(folder: &Path) -> bool {
    name_of(folder).to_lowercase().starts_with(DUPLICATE_PREFIX)
}

/// Where a folder's short videos belong. They stay put if it already is a short-videos folder.
pub fn short_dir(folder: &Path) -> PathBuf {
    if is_short_dir(folder) {
        return folder.to_owned();
    }
    folder.join(format!("{SHORT_PREFIX}{}", name_of(folder)))
}

pub fn duplicate_dir(folder: &Path) -> PathBuf {
    folder.join(format!("{DUPLICATE_PREFIX}{}", name_of(folder)))
}

/// Whether a name from a log stays inside the folder the log is in.
pub fn is_below(name: &String) -> bool {
    let mut parts = Path::new(name).components().peekable();
    parts.peek().is_some() && parts.all(|part| matches!(part, Component::Normal(_)))
}

/// The "D:\" or "\\server\share\" a path starts with.
pub fn drive_of(path: &Path) -> PathBuf {
    let start = path.components().take_while(|part| {
        matches!(part, Component::Prefix(_) | Component::RootDir) // and nothing after it
    });
    start.collect()
}

/// The folder with its real capitals, however you typed them, because videos are named after it.
pub fn true_name(path: PathBuf) -> PathBuf {
    let Ok(real) = fs::canonicalize(&path) else {
        return path;
    };
    let lower = |path: &Path| Some(path.file_name()?.to_string_lossy().to_lowercase());
    match real.file_name() {
        Some(name) if lower(&real) == lower(&path) => path.with_file_name(name),
        _ => path,
    }
}

/// Sorts the way people count: video2 comes before video10.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Natural(Vec<Part>);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Part {
    Text(String),
    /// The number of digits, then the digits, without leading zeros.
    Number(usize, String),
}

pub fn natural(name: &str) -> Natural {
    let name = name.to_lowercase().replace('ß', "ss");
    let mut parts = Vec::new();
    let mut rest = name.as_str();
    loop {
        let text = rest
            .find(|c: char| c.is_ascii_digit())
            .unwrap_or(rest.len());
        parts.push(Part::Text(rest[..text].to_owned()));
        rest = &rest[text..];
        if rest.is_empty() {
            return Natural(parts);
        }
        let number = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        let digits = rest[..number].trim_start_matches('0');
        parts.push(Part::Number(digits.len(), digits.to_owned()));
        rest = &rest[number..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn people_count_like_this() {
        let mut names = vec!["b", "a10", "A2", "a1b10", "a1b9", "a", "10", "9", "a002x"];
        names.sort_by_key(|name| natural(name));
        let want = ["9", "10", "a", "a1b9", "a1b10", "A2", "a002x", "a10", "b"];
        assert_eq!(names, want);
    }

    #[test]
    fn folders() {
        let party = Path::new(r"D:\My Party");
        let short = Path::new(r"D:\My Party\short-videos-My Party");
        assert_eq!(short_dir(party), short);
        assert_eq!(short_dir(short), short);
        assert!(is_duplicate_dir(&duplicate_dir(party)));
        assert!(is_inside(Path::new(r"d:\my party\x"), party));
        assert!(is_inside(party, party));
        assert!(!is_inside(Path::new(r"D:\My Party 2"), party));
        assert_eq!(drive_of(short), Path::new(r"D:\"));
        for (name, want) in [
            (r"a\b.mp4", true),
            ("a.mp4", true),
            ("", false),
            (r"..\a.mp4", false),
            (r"a\..\..\b.mp4", false),
            (r"C:\a.mp4", false),
            (r"\a.mp4", false),
            ("C:a.mp4", false),
        ] {
            assert_eq!(is_below(&name.to_owned()), want, "{name}");
        }
    }
}
