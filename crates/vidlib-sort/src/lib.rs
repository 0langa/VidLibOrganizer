//! Sorts the videos in a folder and everything below it. Each one is renamed to
//! `<its folder's name><number>`, longest first, and every folder is numbered on its own.
//! Everything that isn't a video goes into "other-files", short videos into
//! "short-videos-<folder>". Videos that look the same are duplicates. They are deleted, or set
//! aside in "duplicate-videos-<folder>" for checking.

mod duplicates;
mod files;
mod history;
mod names;
mod plan;
mod video;

pub use duplicates::{Pair, Set};
pub use history::{last_run, last_seconds, look_around, missing_folders, undo, LastRun};
pub use names::{is_duplicate_dir, natural, true_name, DUPLICATE_PREFIX, OTHER_DIR, SHORT_PREFIX};
pub use plan::{check, Group, Summary, HIDDEN};
pub use video::{film_strip, Cache, Step, Video, Watch};

use duplicates::Duplicates;
use history::Entry;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{env, fmt, io};
use vidlib_engine::error_text;
use vidlib_fileops::{bin_warning, recycle, NOT_DELETED};

/// What counts as short until you type another number.
pub const SHORT_SECONDS: f64 = 30.0;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    Cancelled,
    File(PathBuf, io::Error),
    /// It can't go on until you have done something about this.
    Stop(String),
}

impl Error {
    pub fn at(path: &Path, error: io::Error) -> Self {
        Self::File(path.to_owned(), error)
    }

    /// Another file already has the name.
    fn is_taken(&self) -> bool {
        matches!(self, Self::File(_, error) if error.kind() == io::ErrorKind::AlreadyExists)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("Stopped."),
            Self::File(path, error) => write!(f, "{}: {}", error_text(error), path.display()),
            Self::Stop(message) => f.write_str(message),
        }
    }
}

/// Everything found in a folder, and what is known about it.
pub struct Library {
    pub root: PathBuf,
    pub short_seconds: f64,
    pub videos: Vec<Video>,
    /// A folder -> its videos, including those in its subfolders made by this app.
    homes: Vec<(PathBuf, Vec<usize>)>,
    others: Vec<PathBuf>,
    duplicates: Duplicates,
    /// What didn't work, for you to read.
    pub problems: Vec<String>,
    /// What was left alone on purpose, for you to read.
    pub notes: Vec<String>,
}

/// The time now, which tells runs apart.
pub fn now() -> f64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.unwrap_or_default().as_secs_f64()
}

/// Why this folder can't be sorted, or None if it can.
pub fn refusal(root: &Path) -> Option<&'static str> {
    let all = |names: &[&str]| -> Vec<PathBuf> {
        let values = names.iter().filter_map(env::var_os);
        values.map(PathBuf::from).collect()
    };
    let system = [
        "SystemRoot",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramData",
    ];
    let personal = ["USERPROFILE", "APPDATA", "LOCALAPPDATA"];
    let (system, personal) = (all(&system), all(&personal));
    let holds_one = |folder: &PathBuf| names::is_inside(folder, root);
    if system.iter().chain(&personal).any(holds_one)
        || system.iter().any(|folder| names::is_inside(root, folder))
    {
        return Some("Not in this folder: it holds Windows, program or user profile files.");
    }
    if is_duplicate_dir(root) {
        return Some("This folder holds duplicates to check. Go to the folder above it first.");
    }
    if !(video::is_installed("ffprobe") && video::is_installed("ffmpeg")) {
        return Some(
            "ffmpeg not found. Install it with this command, then start the app again: \
             winget install Gyan.FFmpeg",
        );
    }
    None
}

impl Library {
    fn relative(&self, path: &Path) -> String {
        let path = path.strip_prefix(&self.root).unwrap_or(path);
        path.to_string_lossy().into_owned()
    }

    /// Delete the first one of each pair, if it and the second one, a copy of it, are still what
    /// they were when they were checked. Returns the videos that are still there, and why.
    fn delete(&mut self, run: f64, pairs: &[Pair]) -> Result<Vec<(usize, &'static str)>> {
        let unchanged = |v: usize| self.videos[v].is_unchanged();
        let (extras, changed): (Vec<Pair>, Vec<Pair>) = pairs
            .iter()
            .partition(|&&(goes, stays)| unchanged(goes) && unchanged(stays));
        let has_changed = "Not deleted. It or its copy has changed since the check.";
        let mut left: Vec<_> = changed.into_iter().map(|(v, _)| (v, has_changed)).collect();
        if extras.is_empty() {
            return Ok(left);
        }
        let paths = extras.iter().map(|&(v, _)| self.videos[v].path.clone());
        let paths: Vec<PathBuf> = paths.collect();
        // Written down first, or else it couldn't be undone if that doesn't work.
        let entry = Entry {
            run,
            deleted: paths.iter().map(|path| self.relative(path)).collect(),
            ..Entry::default()
        };
        history::add(&self.root, Some(&entry))?;
        recycle(&paths);
        for (v, _) in extras {
            match files::is_there(&self.videos[v].path) {
                Ok(false) => self.videos[v].gone = true,
                _ => left.push((v, NOT_DELETED)),
            }
        }
        let folders = paths.iter().map(|path| names::parent_of(path).to_owned());
        files::tidy(&self.root, folders);
        self.update_waiting();
        Ok(left)
    }

    /// What to say before deleting these, if they are too many for the Recycle Bin.
    pub fn delete_warning(&self, videos: impl Iterator<Item = usize>) -> Option<String> {
        let videos = videos.map(|v| &self.videos[v]);
        bin_warning(videos.map(|video| (video.path.as_path(), video.size)))
    }

    /// The plan if these were deleted and those kept, with duplicates sorted like all others.
    pub fn preview(&mut self, delete: &[usize], keep: &[usize]) -> Vec<Group> {
        self.mark(delete, keep, true);
        let groups = self.plan(false);
        self.mark(delete, keep, false);
        groups
    }

    fn mark(&mut self, gone: &[usize], kept: &[usize], value: bool) {
        for &v in gone {
            self.videos[v].gone = value;
        }
        for &v in kept {
            self.videos[v].kept = value;
        }
        self.update_waiting();
    }

    /// Remember that you looked at these and want to keep all of them.
    pub fn keep(&mut self, run: f64, sets: &[Vec<usize>]) -> Result<()> {
        self.mark(&[], &sets.concat(), true);
        let several = sets.iter().filter(|set| set.len() > 1);
        let ids = |set: &Vec<usize>| set.iter().map(|&v| self.videos[v].id).collect();
        let ids: Vec<_> = several.map(ids).collect();
        if ids.is_empty() {
            return Ok(());
        }
        let entry = Entry {
            run,
            ..Entry::default()
        };
        history::add(&self.root, Some(&entry.with_sets(&ids)))
    }

    /// Delete what is to be deleted, then move and rename everything else. `delete` has pairs of
    /// a video to delete and a copy of it that stays. Can be cancelled after each folder. Returns
    /// whether duplicates were set aside.
    pub fn sort(
        &mut self,
        run: f64,
        delete: &[Pair],
        set_aside: bool,
        watch: &Watch,
    ) -> Result<bool> {
        // This fails if the folder is read-only, before anything has changed.
        history::add(&self.root, None)?;
        let left = match delete.is_empty() {
            true => Vec::new(),
            false => self.delete(run, delete)?,
        };
        let mut moved = HashMap::new();
        let result = self.move_groups(run, set_aside, watch, &mut moved);
        // With the names that they have now.
        for reason in left.iter().map(|(_, why)| *why).collect::<BTreeSet<_>>() {
            self.problems.push(reason.into());
            for (v, _) in left.iter().filter(|(_, why)| *why == reason) {
                let path = &self.videos[*v].path;
                let path = moved.get(path).unwrap_or(path);
                self.problems.push(format!("    {}", path.display()));
            }
        }
        result
    }

    /// Adds the old and new path of each file to `moved`.
    fn move_groups(
        &mut self,
        run: f64,
        set_aside: bool,
        watch: &Watch,
        moved: &mut HashMap<PathBuf, PathBuf>,
    ) -> Result<bool> {
        watch.check()?;
        let groups = self.plan(set_aside);
        for (index, group) in groups.iter().enumerate() {
            let pairs = group.moves.iter();
            let pairs = pairs.map(|(old, new)| (self.relative(old), self.relative(new)));
            let entry = Entry {
                run,
                pairs: pairs.collect(),
                short: Some(self.short_seconds),
                ..Entry::default()
            };
            let entry = entry.with_sets(&group.sets);
            let record = || history::add(&self.root, Some(&entry));
            match files::move_all(&self.root, &group.moves, &mut self.problems, record) {
                Ok(()) => {
                    moved.extend(group.moves.iter().cloned());
                    let folders = group.moves.iter();
                    let folders = folders.map(|(old, _)| names::parent_of(old).to_owned());
                    files::tidy(&self.root, folders);
                }
                Err(error @ Error::Stop(_)) => return Err(error),
                Err(error) => {
                    let (old, new) = &group.moves[0];
                    let what = if names::same(names::parent_of(new), &self.root.join(OTHER_DIR)) {
                        old.display().to_string()
                    } else {
                        format!("{} (whole folder)", names::parent_of(old).display())
                    };
                    self.problems
                        .push(format!("Left as it was: {what}\n    {error}"));
                }
            }
            watch.report(Step::Sorting, index + 1, groups.len());
            watch.check()?;
        }
        // The ones you emptied by hand.
        let folders = self
            .homes
            .iter()
            .map(|(home, _)| names::duplicate_dir(home));
        files::tidy(&self.root, folders);
        Ok(groups.iter().any(|group| !group.sets.is_empty()))
    }
}
