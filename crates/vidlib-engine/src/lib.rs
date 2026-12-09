//! Finds identical video files across folders and drives. Nothing is changed here.
//!
//! Files of the same size are compared by samples from all over them. A full scan then compares
//! the rest of them as well, by MD5.

use same_file::Handle;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, UNIX_EPOCH};
use walkdir::{DirEntry, WalkDir};

const VIDEO_EXTENSIONS: &[&str] = &[
    "360", "3g2", "3gp", "3gpp", "amv", "asf", "avi", "braw", "divx", "dv", "dvr-ms", "f4v", "flv",
    "h264", "h265", "hevc", "insv", "ivf", "m1v", "m2p", "m2t", "m2ts", "m2v", "m4v", "mkv", "mov",
    "mp4", "mpe", "mpeg", "mpg", "mts", "mxf", "nsv", "ogm", "ogv", "qt", "r3d", "rm", "rmvb",
    "tod", "trp", "ts", "vob", "webm", "wmv", "wtv", "y4m",
];

const BUFFER: usize = 1024 * 1024;
const SAMPLE: u64 = 64 * 1024;
/// How many samples are taken from a file, all over it.
const SAMPLES: u64 = 16;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ScanMode {
    /// Same size and the same samples.
    Quick,
    /// Every byte is the same.
    Full,
}

#[derive(Clone, Debug, Serialize)]
pub struct VideoFile {
    pub path: String,
    pub name: String,
    pub size: u64,
    pub modified_ms: u64,
}

/// Files with the same content.
#[derive(Clone, Debug, Serialize)]
pub struct DuplicateGroup {
    pub id: String,
    /// The size of each file.
    pub size: u64,
    /// Sorted by folder, in the order the folders were given.
    pub files: Vec<VideoFile>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ScanIssue {
    pub path: String,
    pub message: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct ScanResult {
    pub mode: ScanMode,
    pub groups: Vec<DuplicateGroup>,
    pub issues: Vec<ScanIssue>,
    /// DVD and Blu-ray folders that were left out, because their files only work together.
    pub discs: Vec<String>,
    pub files_scanned: usize,
    pub bytes_scanned: u64,
    pub elapsed_ms: u64,
    /// Then this is what was found until then.
    pub cancelled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Looking,
    Sampling,
    Comparing,
}

/// How far a scan is. While looking for videos, the totals aren't known yet.
#[derive(Clone, Copy, Debug)]
pub struct Progress<'a> {
    pub phase: Phase,
    pub files: usize,
    pub files_total: usize,
    pub bytes: u64,
    pub bytes_total: u64,
    pub path: &'a str,
}

/// Whether the name is that of a video.
pub fn is_video_name(path: &Path) -> bool {
    let extension = path.extension().unwrap_or_default();
    VIDEO_EXTENSIONS
        .iter()
        .any(|known| extension.eq_ignore_ascii_case(known))
}

/// .ts and .mts are recordings, but also TypeScript. Recordings have the same byte at the start
/// of each of their packets.
pub fn is_code(path: &Path) -> bool {
    let extension = path.extension().unwrap_or_default();
    if !["ts", "mts"]
        .iter()
        .any(|code| extension.eq_ignore_ascii_case(code))
    {
        return false;
    }
    let mut start = Vec::new();
    let read = File::open(path).and_then(|file| file.take(4096).read_to_end(&mut start));
    let is_recording = |packet: usize| {
        (0..packet).any(|first| (0..4).all(|n| start.get(first + n * packet) == Some(&0x47)))
    };
    read.is_ok() && !is_recording(188) && !is_recording(192)
}

/// Whether the file would have to be downloaded first, from OneDrive for example.
pub fn is_in_cloud(metadata: &Metadata) -> bool {
    const RECALL_ON_OPEN: u32 = 0x40000;
    const RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;
    metadata.file_attributes() & (RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS) != 0
}

/// Whether a folder belongs to a DVD or Blu-ray, whose files only work together.
pub fn is_disc(folder: &Path) -> bool {
    let is = |names: &[&str]| {
        let name = folder.file_name().unwrap_or_default();
        names.iter().any(|known| name.eq_ignore_ascii_case(known))
    };
    is(&["VIDEO_TS", "AUDIO_TS", "BDMV"])
        || is(&["CERTIFICATE", "AACS"]) && folder.with_file_name("BDMV").is_dir()
        || folder.join("VIDEO_TS.IFO").is_file()
        || folder.join("index.bdmv").is_file()
}

/// A camcorder's card (AVCHD) is laid out like a Blu-ray, but its clips are also watched one by
/// one.
pub fn is_camcorder_card(folder: &Path) -> bool {
    let parent = folder.parent().and_then(Path::file_name);
    parent.is_some_and(|name| name.eq_ignore_ascii_case("AVCHD"))
        || folder.join("INDEX.BDM").is_file() && !folder.join("index.bdmv").is_file()
}

/// What to call the disc a folder belongs to, if it is_disc(). None for the folders that only come
/// along with another one, so that each disc is named once.
pub fn disc_name(folder: &Path) -> Option<&'static str> {
    let name = folder.file_name().unwrap_or_default();
    let along = ["AUDIO_TS", "CERTIFICATE", "AACS"];
    if along.iter().any(|known| name.eq_ignore_ascii_case(known)) {
        return None;
    }
    Some(match is_camcorder_card(folder) {
        true => "a camcorder card",
        false => "a DVD or Blu-ray",
    })
}

/// Macs put such a file next to every other one on foreign drives.
pub fn is_mac_shadow(name: &OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b"._")
}

/// Links could lead anywhere. And trash folders are to be emptied, so what is in there is no copy
/// that stays. A DVD or Blu-ray only works with all of its files, so those go into `discs`
/// instead.
fn is_wanted(entry: &DirEntry, discs: &mut Vec<PathBuf>) -> bool {
    const HIDDEN_OR_SYSTEM: u32 = 2 | 4;
    let hidden = |file: Metadata| file.file_attributes() & HIDDEN_OR_SYSTEM != 0;
    if entry.path_is_symlink() || entry.metadata().is_ok_and(hidden) {
        return false;
    }
    let name = entry.file_name();
    if !entry.file_type().is_dir() {
        return !is_mac_shadow(name);
    }
    let trash = ["#recycle", "@recycle", "$recycle.bin"];
    if trash.iter().any(|known| name.eq_ignore_ascii_case(known))
        || name.as_encoded_bytes().starts_with(b".")
    {
        return false;
    }
    let path = entry.path();
    if is_disc(path) && !is_camcorder_card(path) {
        if disc_name(path).is_some() {
            discs.push(path.to_owned());
        }
        return false;
    }
    true
}

/// What Windows says about an error, without its number.
pub fn error_text(error: &io::Error) -> String {
    let text = error.to_string();
    match text.rfind(" (os error") {
        Some(end) => text[..end].trim_end_matches('.').to_owned(),
        None => text,
    }
}

pub fn modified_ms(metadata: &Metadata) -> u64 {
    let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
    modified
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Whether the file is the same as when it was scanned, as far as its size and date tell.
pub fn is_unchanged(file: &VideoFile) -> bool {
    fs::symlink_metadata(&file.path).is_ok_and(|metadata| {
        metadata.is_file()
            && metadata.len() == file.size
            && modified_ms(&metadata) == file.modified_ms
    })
}

struct Scan<'a, F> {
    result: ScanResult,
    cancel: &'a AtomicBool,
    on_progress: F,
}

/// Find identical videos in these folders and everything below them. Progress comes after each
/// file and each megabyte that was read.
pub fn scan(
    roots: &[String],
    mode: ScanMode,
    cancel: &AtomicBool,
    on_progress: impl FnMut(Progress),
) -> ScanResult {
    let started = Instant::now();
    let mut scan = Scan {
        result: ScanResult {
            mode,
            groups: Vec::new(),
            issues: Vec::new(),
            discs: Vec::new(),
            files_scanned: 0,
            bytes_scanned: 0,
            elapsed_ms: 0,
            cancelled: false,
        },
        cancel,
        on_progress,
    };
    let folders = scan.real_folders(roots);
    let groups = scan.find_same_size(&folders);
    let mut groups = scan.split(groups, Phase::Sampling);
    if mode == ScanMode::Full {
        groups = scan.split(groups, Phase::Comparing);
    }
    let mut result = scan.result;
    for mut files in groups {
        // Those in the folder that was given first come first.
        files.sort_by_key(|file| {
            let path = Path::new(&file.path);
            folders.iter().position(|folder| path.starts_with(folder))
        });
        drop_second_names(&mut files);
        if files.len() > 1 {
            result.groups.push(DuplicateGroup {
                id: result.groups.len().to_string(),
                size: files[0].size,
                files,
            });
        }
    }
    result.cancelled = cancel.load(Ordering::Relaxed);
    result.elapsed_ms = started.elapsed().as_millis() as u64;
    result
}

type Files = Vec<VideoFile>;

/// The same file can be found twice, through a hard link or a network share. Deleting one of
/// them would free no space, or delete both.
fn drop_second_names(files: &mut Files) {
    let mut seen = HashSet::new();
    files.retain(|file| Handle::from_path(&file.path).is_ok_and(|handle| seen.insert(handle)));
}

impl<F: FnMut(Progress)> Scan<'_, F> {
    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn issue(&mut self, path: &Path, message: impl ToString) {
        self.result.issues.push(ScanIssue {
            path: path.to_string_lossy().into_owned(),
            message: message.to_string(),
        });
    }

    /// The folders with their real names, in the order given.
    fn real_folders(&mut self, roots: &[String]) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for root in roots {
            let path = Path::new(root);
            match fs::canonicalize(path) {
                Ok(real) if real.is_dir() => found.push(plain(&real)),
                Ok(_) => self.issue(path, "This is not a folder."),
                Err(error) => self.issue(path, error_text(&error)),
            }
        }
        found
    }

    /// Groups of files with the same size, biggest first.
    fn find_same_size(&mut self, folders: &[PathBuf]) -> Vec<Files> {
        let is_inside_another = |index: usize, root: &PathBuf| {
            let mut others = folders.iter().enumerate();
            others.any(|(other, folder)| {
                root.starts_with(folder) && (root != folder || other < index)
            })
        };
        let mut by_size: BTreeMap<u64, Files> = BTreeMap::new();
        for (index, root) in folders.iter().enumerate() {
            if is_inside_another(index, root) {
                continue;
            }
            let (mut in_cloud, mut discs) = (0, Vec::new());
            let walk = WalkDir::new(root).sort_by_file_name().into_iter();
            let walk = walk.filter_entry(|entry| entry.depth() == 0 || is_wanted(entry, &mut discs));
            for entry in walk {
                if self.is_cancelled() {
                    return Vec::new();
                }
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        let path = error.path().unwrap_or(root).to_owned();
                        let message = error.io_error().map(error_text);
                        self.issue(&path, message.unwrap_or_default());
                        continue;
                    }
                };
                let path = entry.path();
                if !entry.file_type().is_file() || !is_video_name(path) {
                    continue;
                }
                let metadata = match entry.metadata() {
                    Ok(metadata) => metadata,
                    Err(error) => {
                        self.issue(path, error);
                        continue;
                    }
                };
                if is_in_cloud(&metadata) {
                    in_cloud += 1;
                    continue;
                }
                if metadata.len() == 0 || is_code(path) {
                    continue;
                }
                let file = VideoFile {
                    path: path.to_string_lossy().into_owned(),
                    name: entry.file_name().to_string_lossy().into_owned(),
                    size: metadata.len(),
                    modified_ms: modified_ms(&metadata),
                };
                self.result.files_scanned += 1;
                self.result.bytes_scanned += file.size;
                (self.on_progress)(Progress {
                    phase: Phase::Looking,
                    files: self.result.files_scanned,
                    files_total: 0,
                    bytes: self.result.bytes_scanned,
                    bytes_total: 0,
                    path: &file.path,
                });
                by_size.entry(file.size).or_default().push(file);
            }
            if in_cloud > 0 {
                let what = "left out, because they are only in the cloud";
                self.issue(root, format!("{in_cloud} videos {what}."));
            }
            let discs = discs.iter().map(|disc| disc.to_string_lossy().into_owned());
            self.result.discs.extend(discs);
        }
        let groups = by_size.into_values().rev();
        groups.filter(|files| files.len() > 1).collect()
    }

    /// Split groups of files that may be the same by what is in them.
    fn split(&mut self, groups: Vec<Files>, phase: Phase) -> Vec<Files> {
        let size = |file: &VideoFile| match phase {
            Phase::Comparing => file.size,
            _ => file.size.min(SAMPLES * SAMPLE),
        };
        let mut progress = Progress {
            phase,
            files: 0,
            files_total: groups.iter().map(Vec::len).sum(),
            bytes: 0,
            bytes_total: groups.iter().flatten().map(size).sum(),
            path: "",
        };
        let mut split = Vec::new();
        for files in groups {
            let mut same: BTreeMap<[u8; 16], Files> = BTreeMap::new();
            for mut file in files {
                match self.hash(&mut file, &mut progress) {
                    Ok(Some(hash)) => same.entry(hash).or_default().push(file),
                    Ok(None) => break, // cancelled
                    Err(error) => self.issue(Path::new(&file.path), error_text(&error)),
                }
                progress.files += 1;
            }
            split.extend(same.into_values().filter(|files| files.len() > 1));
            if self.is_cancelled() {
                break;
            }
        }
        split
    }

    /// The MD5 of the samples or of everything. None if cancelled.
    fn hash(
        &mut self,
        file: &mut VideoFile,
        progress: &mut Progress,
    ) -> io::Result<Option<[u8; 16]>> {
        let changed = || io::Error::other("The file is being changed right now.");
        let mut opened = File::open(&file.path)?;
        let before = opened.metadata()?;
        if before.len() != file.size {
            return Err(changed());
        }
        file.modified_ms = modified_ms(&before); // folder listings can be out of date
        let parts = match progress.phase {
            Phase::Comparing => vec![(0, file.size)],
            _ if file.size <= SAMPLES * SAMPLE => vec![(0, file.size)],
            _ => (0..SAMPLES)
                .map(|n| ((file.size - SAMPLE) * n / (SAMPLES - 1), SAMPLE)) // the last one ends at the end
                .collect(),
        };
        let mut md5 = md5::Context::new();
        let mut buffer = vec![0; BUFFER];
        for (start, mut left) in parts {
            opened.seek(SeekFrom::Start(start))?;
            while left > 0 {
                if self.is_cancelled() {
                    return Ok(None);
                }
                let wanted = left.min(BUFFER as u64) as usize;
                let count = opened.read(&mut buffer[..wanted])?;
                if count == 0 {
                    return Err(changed());
                }
                md5.consume(&buffer[..count]);
                left -= count as u64;
                progress.bytes += count as u64;
                (self.on_progress)(Progress {
                    path: &file.path,
                    ..*progress
                });
            }
        }
        if !is_unchanged(file) {
            return Err(changed());
        }
        Ok(Some(md5.finalize().0))
    }
}

/// `D:\Videos` instead of `\\?\D:\Videos`, which not everything in Windows understands.
fn plain(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\UNC\") {
        Some(share) => PathBuf::from(format!(r"\\{share}")),
        None => PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text)),
    }
}
