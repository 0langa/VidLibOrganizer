//! Moves and deletes the copies you picked from a scan. One of each group always stays.

mod windows;

pub use self::windows::{bin_warning, hide, move_file, recycle, stay_awake};

use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;
use vidlib_engine::{error_text, is_unchanged, DuplicateGroup, ScanIssue, ScanResult, VideoFile};

const BUFFER: usize = 1024 * 1024;
/// Why a file is still there after recycle().
pub const NOT_DELETED: &str = "Not deleted. It is open in another program, or it can't go to the \
     Recycle Bin (too big, USB stick or network drive).";
/// How many files go to the Recycle Bin at once.
const BATCH: usize = 50;

pub enum Action<'a> {
    /// With what deletes files. Which ones are gone afterwards shows what worked.
    Delete(&'a dyn Fn(&[PathBuf])),
    MoveTo(&'a Path),
}

#[derive(Debug, Default, Serialize)]
pub struct ActionReport {
    /// The files that are deleted or moved.
    pub completed: Vec<String>,
    pub issues: Vec<ScanIssue>,
    pub cancelled: bool,
}

struct Run<'a, F> {
    cancel: &'a AtomicBool,
    on_progress: F,
    done: u64,
    total: u64,
    report: ActionReport,
}

/// Delete or move the files at these paths. Each must be in a group of the scan that keeps at
/// least one other file. If a file or all of its copies that stay have changed since the scan,
/// it is left alone. Progress comes as bytes done and bytes in all.
pub fn apply_actions(
    result: &ScanResult,
    paths: &[String],
    action: Action,
    cancel: &AtomicBool,
    on_progress: impl FnMut(u64, u64),
) -> Result<ActionReport, String> {
    let selected: HashSet<&str> = paths.iter().map(String::as_str).collect();
    if paths.is_empty() || selected.len() != paths.len() {
        return Err("Select at least one copy, and each one only once.".into());
    }
    let files = result.groups.iter().flat_map(|group| {
        let files = group.files.iter();
        files.map(move |file| (file.path.as_str(), (group, file)))
    });
    let known: HashMap<&str, (&DuplicateGroup, &VideoFile)> = files.collect();
    let mut wanted = Vec::new();
    for path in paths {
        let Some(&(group, file)) = known.get(path.as_str()) else {
            return Err(format!("This file is not in the current results: {path}"));
        };
        let stays = |file: &&VideoFile| !selected.contains(file.path.as_str());
        let staying: Vec<&VideoFile> = group.files.iter().filter(stays).collect();
        if staying.is_empty() {
            return Err("One copy has to stay in every group.".into());
        }
        wanted.push((file, staying));
    }

    let mut run = Run {
        cancel,
        on_progress,
        done: 0,
        total: wanted.iter().map(|(file, _)| file.size).sum(),
        report: ActionReport::default(),
    };
    match action {
        Action::Delete(delete) => run.delete(&wanted, delete),
        Action::MoveTo(folder) if folder.is_dir() => run.move_to(&wanted, folder),
        Action::MoveTo(_) => return Err("Choose a folder that exists.".into()),
    }
    run.report.cancelled = cancel.load(Ordering::Relaxed);
    Ok(run.report)
}

type Wanted<'a> = (&'a VideoFile, Vec<&'a VideoFile>);

impl<F: FnMut(u64, u64)> Run<'_, F> {
    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn progress(&mut self, bytes: u64) {
        self.done += bytes;
        (self.on_progress)(self.done, self.total);
    }

    fn issue(&mut self, file: &VideoFile, message: impl Into<String>) {
        self.report.issues.push(ScanIssue {
            path: file.path.clone(),
            message: message.into(),
        });
    }

    /// Whether the file can go, because it and one that stays are as they were.
    fn can_go(&mut self, (file, staying): &Wanted) -> bool {
        if !is_unchanged(file) {
            self.issue(file, "Left alone: it has changed since the scan.");
            return false;
        }
        // One file can look like two, for example through two shares of a NAS. While it is locked
        // here, it can't be opened there either.
        let Some(locked) = lock(&file.path) else {
            self.issue(file, "Left alone: it is open in another program.");
            return false;
        };
        let can_stay = |copy: &&&VideoFile| is_unchanged(copy) && File::open(&copy.path).is_ok();
        let stays = staying.iter().find(can_stay).is_some();
        drop(locked);
        if !stays {
            let message =
                "Left alone: the copy that stays has changed, is gone or is the same file.";
            self.issue(file, message);
        }
        stays
    }

    fn delete(&mut self, wanted: &[Wanted], delete: &dyn Fn(&[PathBuf])) {
        for batch in wanted.chunks(BATCH) {
            if self.is_cancelled() {
                return;
            }
            let files: Vec<&VideoFile> = batch
                .iter()
                .filter(|wanted| self.can_go(wanted))
                .map(|(file, _)| *file)
                .collect();
            let paths: Vec<PathBuf> = files.iter().map(|file| PathBuf::from(&file.path)).collect();
            delete(&paths);
            for file in files {
                if Path::new(&file.path).exists() {
                    self.issue(file, NOT_DELETED);
                } else {
                    self.report.completed.push(file.path.clone());
                }
            }
            self.progress(batch.iter().map(|(file, _)| file.size).sum());
        }
    }

    fn move_to(&mut self, wanted: &[Wanted], folder: &Path) {
        for item in wanted {
            if self.is_cancelled() {
                return;
            }
            let (file, _) = item;
            let before = self.done;
            if self.can_go(item) {
                match self.move_one(file, folder) {
                    Ok(true) => self.report.completed.push(file.path.clone()),
                    Ok(false) => return, // cancelled
                    Err(error) => self.issue(file, error_text(&error)),
                }
            }
            self.done = before;
            self.progress(file.size);
        }
    }

    /// Move a file into the folder, under another name if its own is taken there.
    fn move_one(&mut self, file: &VideoFile, folder: &Path) -> io::Result<bool> {
        const OTHER_DRIVE: i32 = 17;
        let source = Path::new(&file.path);
        if source.parent() == Some(folder) {
            return Err(io::Error::other("It is in that folder already."));
        }
        for number in 1.. {
            let target = folder.join(numbered(source, number));
            let moved = match move_file(source, &target) {
                Err(error) if error.raw_os_error() == Some(OTHER_DRIVE) => {
                    self.copy_over(file, &target)
                }
                moved => moved.map(|()| true),
            };
            match moved {
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                moved => return moved,
            }
        }
        unreachable!()
    }

    /// Copy a file to another drive, check the copy, then delete the original.
    fn copy_over(&mut self, file: &VideoFile, target: &Path) -> io::Result<bool> {
        let mut source = File::open(&file.path)?;
        let modified = source.metadata()?.modified()?;
        let mut copy = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(target)?;
        let copied = (|| {
            let Some(original) = self.read_through(&mut source, Some(&mut copy))? else {
                return Ok(false);
            };
            copy.sync_all()?;
            copy.rewind()?;
            let Some(written) = self.read_through(&mut copy, None)? else {
                return Ok(false);
            };
            if original != written || copy.metadata()?.len() != file.size || !is_unchanged(file) {
                return Err(io::Error::other(
                    "The copy wasn't the same, so the original stays.",
                ));
            }
            copy.set_times(FileTimes::new().set_modified(modified))?;
            Ok(true)
        })();
        drop((source, copy));
        if !matches!(copied, Ok(true)) {
            fs::remove_file(target)?;
            return copied;
        }
        fs::remove_file(&file.path).map_err(|error| {
            let (target, error) = (target.display(), error_text(&error));
            io::Error::other(format!(
                "Copied to {target}, but the original is still there: {error}"
            ))
        })?;
        Ok(true)
    }

    /// The MD5 of everything in a file, which is also written somewhere else if wanted. None if
    /// cancelled.
    fn read_through(
        &mut self,
        from: &mut File,
        mut to: Option<&mut File>,
    ) -> io::Result<Option<[u8; 16]>> {
        let mut md5 = md5::Context::new();
        let mut buffer = vec![0; BUFFER];
        loop {
            if self.is_cancelled() {
                return Ok(None);
            }
            let count = from.read(&mut buffer)?;
            if count == 0 {
                return Ok(Some(md5.finalize().0));
            }
            md5.consume(&buffer[..count]);
            if let Some(to) = &mut to {
                to.write_all(&buffer[..count])?;
            }
            self.progress(count as u64 / 2); // everything is read twice
        }
    }
}

/// Open a file so that nobody else can. A virus scanner may look at it for a moment.
fn lock(path: &str) -> Option<File> {
    for _ in 0..5 {
        if let Ok(file) = OpenOptions::new().read(true).share_mode(0).open(path) {
            return Some(file);
        }
        thread::sleep(Duration::from_millis(100));
    }
    None
}

/// "party.mp4", then "party (2).mp4", "party (3).mp4" and so on.
fn numbered(path: &Path, number: u32) -> PathBuf {
    let name = path.file_name().unwrap_or_default();
    if number == 1 {
        return name.into();
    }
    let mut numbered = path.file_stem().unwrap_or_default().to_owned();
    numbered.push(format!(" ({number})"));
    if let Some(extension) = path.extension() {
        numbered.push(".");
        numbered.push(extension);
    }
    numbered.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Copy to another drive, or rather to another folder, until `stop` bytes are done.
    fn copy(stop: u64) -> (io::Result<bool>, bool, Option<Vec<u8>>, u64) {
        let dir = tempfile::tempdir().unwrap();
        let (source, target) = (dir.path().join("a.mp4"), dir.path().join("b.mp4"));
        let content: Vec<u8> = (0..3_500_000).map(|n| (n % 251) as u8).collect();
        fs::write(&source, &content).unwrap();
        let metadata = fs::metadata(&source).unwrap();
        let file = VideoFile {
            path: source.to_str().unwrap().into(),
            name: "a.mp4".into(),
            size: metadata.len(),
            modified_ms: vidlib_engine::modified_ms(&metadata),
        };
        let cancel = AtomicBool::new(false);
        let mut run = Run {
            cancel: &cancel,
            on_progress: |done, _| cancel.store(done >= stop, Ordering::Relaxed),
            done: 0,
            total: 0,
            report: ActionReport::default(),
        };
        let copied = run.copy_over(&file, &target);
        let same_date = fs::metadata(&target)
            .is_ok_and(|copy| vidlib_engine::modified_ms(&copy) == file.modified_ms);
        let copy = fs::read(&target).ok();
        assert!(copy.is_none() || same_date && copy.as_ref() == Some(&content));
        (copied, source.exists(), copy, run.done)
    }

    #[test]
    fn copying_to_another_drive() {
        let (copied, source_exists, copy, done) = copy(u64::MAX);
        assert!(copied.unwrap() && !source_exists && copy.is_some());
        assert!((3_499_990..=3_500_000).contains(&done), "{done}");
    }

    #[test]
    fn cancelled_while_copying_or_checking() {
        for stop in [600_000, 2_500_000] {
            let (copied, source_exists, copy, _) = copy(stop);
            assert!(!copied.unwrap() && source_exists && copy.is_none());
        }
    }
}
