//! What was done so far. Each folder a run was started in has a hidden log with one JSON line
//! per group of moves.

use crate::files::{is_missing, is_there, move_all, recover, restore, tidy};
use crate::names::{is_below, is_duplicate_dir, is_inside, parent_of};
use crate::video::{Id, Step, Watch};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const LOG_NAME: &str = ".sort-videos-undo.jsonl";
/// One hour in nanoseconds.
const HOUR: i64 = 3600 * 1_000_000_000;

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct Entry {
    /// When the run started, in seconds since 1970.
    pub run: f64,
    /// (old, new), as seen from the folder the log is in.
    pub pairs: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub duplicates: Vec<Vec<(u64, i64)>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deleted: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short: Option<f64>,
}

impl Entry {
    pub fn with_sets(mut self, sets: &[Vec<Id>]) -> Self {
        let number = |&(size, born): &Id| (size, born as i64);
        self.duplicates = sets
            .iter()
            .map(|set| set.iter().map(number).collect())
            .collect();
        self
    }

    /// All names in it.
    pub fn names(&self) -> impl Iterator<Item = &String> {
        let moved = self.pairs.iter().flat_map(|(old, new)| [old, new]);
        moved.chain(&self.deleted)
    }

    /// The videos that were set aside together.
    pub fn ids(&self) -> impl Iterator<Item = Vec<Id>> + '_ {
        // Older logs have the whole creation date.
        let id = |&(size, born): &(u64, i64)| (size, born.rem_euclid(HOUR) as u64);
        self.duplicates
            .iter()
            .map(move |set| set.iter().map(id).collect())
    }
}

/// A line of a log. One that can't be understood has no entry.
struct Line {
    text: String,
    entry: Option<Entry>,
}

fn read(folder: &Path) -> io::Result<Vec<Line>> {
    let data = match fs::read(folder.join(LOG_NAME)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        data => data?,
    };
    let lines = data.split(|&byte| byte == b'\n').map(|line| {
        let text = String::from_utf8_lossy(line).trim().to_owned();
        let entry = serde_json::from_str(&text).ok();
        Line {
            entry: entry.filter(|entry: &Entry| entry.names().all(is_below)),
            text,
        }
    });
    Ok(lines.filter(|line| !line.text.is_empty()).collect())
}

fn entries(folder: &Path) -> impl Iterator<Item = Entry> {
    let lines = read(folder).unwrap_or_default().into_iter();
    lines.filter_map(|line| line.entry)
}

pub fn log_size(folder: &Path) -> Result<u64> {
    let path = folder.join(LOG_NAME);
    match fs::metadata(&path) {
        Ok(metadata) => Ok(metadata.len()),
        Err(error) if is_missing(&error) => Ok(0),
        Err(error) => Err(Error::at(&path, error)),
    }
}

/// Add to a folder's log. Without an entry, this only makes sure that it can be written.
pub fn add(folder: &Path, entry: Option<&Entry>) -> Result<()> {
    let path = folder.join(LOG_NAME);
    let write = || {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path);
        let mut file = file?;
        let Some(entry) = entry else {
            return Ok(());
        };
        let mut text = serde_json::to_string(entry)? + "\n";
        let size = file.seek(SeekFrom::End(0))?;
        if size > 0 {
            // After a power cut, the last line may be cut off.
            let mut last = [0];
            file.seek(SeekFrom::End(-1))?;
            file.read_exact(&mut last)?;
            if last != *b"\n" {
                text.insert(0, '\n');
            }
        }
        let mut written = file.write_all(text.as_bytes());
        if entry.pairs.len() != 1 {
            written = written.and_then(|()| file.sync_data()); // too slow for every single file
        }
        if written.is_err() {
            file.set_len(size)?;
        }
        written
    };
    write().map_err(|error| Error::at(&path, error))?;
    vidlib_fileops::hide(&path);
    Ok(())
}

/// Replace a folder's log, or delete it if nothing is left.
fn replace<'a>(folder: &Path, lines: impl Iterator<Item = &'a str>) -> Result<()> {
    let text: String = lines.flat_map(|line| [line, "\n"]).collect();
    let (path, new) = (
        folder.join(LOG_NAME),
        folder.join(format!("{LOG_NAME}.new")),
    );
    let write = || {
        if text.is_empty() {
            return fs::remove_file(&path);
        }
        let mut file = File::create(&new)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        vidlib_fileops::hide(&new);
        fs::rename(&new, &path)
    };
    write().map_err(|error| Error::at(&path, error))
}

/// What was done in these folders so far, oldest first, also by runs started further up.
pub fn of<'a>(folders: impl Iterator<Item = &'a Path>) -> Vec<Entry> {
    let folders: BTreeSet<&Path> = folders.flat_map(Path::ancestors).collect();
    let mut all: Vec<Entry> = folders.into_iter().flat_map(entries).collect();
    all.sort_by(|a, b| a.run.total_cmp(&b.run));
    all
}

/// How many seconds counted as short the last time.
pub fn last_seconds(root: &Path) -> Option<f64> {
    let history = of(std::iter::once(root));
    history.iter().rev().find_map(|entry| entry.short)
}

fn logs_below(folder: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            logs_below(&entry.path(), found);
        } else if entry.file_name() == LOG_NAME {
            found.push(folder.to_owned());
        }
    }
}

/// The folders whose runs may have changed something in this one: those further up, and if a run
/// was started here, those further down that have a log. Only those can have a journal, because a
/// run writes its log first.
fn nearby(root: &Path) -> Vec<PathBuf> {
    let mut folders: Vec<PathBuf> = root.ancestors().map(Path::to_owned).collect();
    if root.join(LOG_NAME).exists() {
        logs_below(root, &mut folders);
    }
    folders
}

/// Finish what runs that were cut off nearby left behind. Fails if that can't be done right now.
fn recover_in(folders: &[PathBuf], problems: &mut Vec<String>) -> Result<()> {
    for folder in folders {
        recover(folder, problems)?;
    }
    Ok(())
}

/// Finish what runs that were cut off nearby left behind, then find the last run that changed
/// something here. Undoing while another run is half done would mix up names, so this fails if
/// one of them can't be finished right now.
pub fn look_around(root: &Path, problems: &mut Vec<String>) -> Result<Option<LastRun>> {
    let folders = nearby(root);
    recover_in(&folders, problems)?;
    Ok(last_run_in(root, &folders))
}

pub struct LastRun {
    /// In seconds since 1970.
    pub run: f64,
    pub started_in: PathBuf,
}

/// The last run that changed something in this folder. It may have been started further up or
/// down, and undoing an older one first would mix up names.
pub fn last_run(root: &Path) -> Option<LastRun> {
    last_run_in(root, &nearby(root))
}

fn last_run_in(root: &Path, folders: &[PathBuf]) -> Option<LastRun> {
    let mut last: Option<LastRun> = None;
    for folder in folders {
        for entry in entries(folder) {
            let changed = |name: &String| is_inside(&folder.join(name), root);
            if last.as_ref().is_none_or(|last| entry.run > last.run) && entry.names().any(changed) {
                last = Some(LastRun {
                    run: entry.run,
                    started_in: folder.clone(),
                });
            }
        }
    }
    last
}

/// The folders that files of a run should be in now, but that aren't there. Duplicates are meant
/// to be deleted by hand, so their folders don't count.
pub fn missing_folders(root: &Path, run: f64) -> Vec<PathBuf> {
    let mut now = HashSet::new(); // where the files ended up
    for entry in entries(root).filter(|entry| entry.run == run) {
        for (old, _) in &entry.pairs {
            now.remove(old);
        }
        now.extend(entry.pairs.into_iter().map(|(_, new)| new));
    }
    let folders = now
        .iter()
        .map(|name| parent_of(&root.join(name)).to_owned());
    let mut folders: Vec<PathBuf> = folders.collect::<BTreeSet<_>>().into_iter().collect();
    folders.retain(|folder| {
        !is_duplicate_dir(folder) && is_there(folder).is_ok_and(|is_there| !is_there)
    });
    folders
}

/// The log during an undo. Each line goes as soon as it is undone, so this can be cut off.
struct Log<'a> {
    root: &'a Path,
    /// Those that were not looked at yet. The last one comes next.
    lines: Vec<Line>,
    /// Those behind them that stay, last one first.
    stay: Vec<Line>,
    has_blanks: bool,
}

impl<'a> Log<'a> {
    fn open(root: &'a Path) -> Result<Self> {
        let lines = read(root).map_err(|error| Error::at(&root.join(LOG_NAME), error))?;
        let log = Self {
            root,
            lines,
            stay: Vec::new(),
            has_blanks: false,
        };
        let size = log
            .lines
            .iter()
            .map(|line| line.text.len() as u64 + 1)
            .sum::<u64>();
        if size != log_size(root)? {
            log.write()?; // so that it is known where each line starts
        }
        Ok(log)
    }

    fn write(&self) -> Result<()> {
        let lines = self.lines.iter().chain(self.stay.iter().rev());
        replace(self.root, lines.map(|line| line.text.as_str()))
    }

    /// Take out the line that was just popped.
    fn remove(&self, line: &Line) -> Result<bool> {
        let start: usize = self.lines.iter().map(|line| line.text.len() + 1).sum();
        let moves = line.entry.as_ref().map_or(0, |entry| entry.pairs.len());
        if moves > 1 && !self.stay.is_empty() || start == 0 && self.stay.is_empty() {
            return self.write().map(|()| false); // has to change the size, see `Journal`
        }
        let path = self.root.join(LOG_NAME);
        let change = || {
            let mut file = OpenOptions::new().write(true).open(&path)?;
            if self.stay.is_empty() {
                return file.set_len(start as u64).map(|()| false);
            }
            // Writing everything again for each of thousands of lines would take hours.
            file.seek(SeekFrom::Start(start as u64))?;
            file.write_all(" ".repeat(line.text.len()).as_bytes())?;
            Ok(true)
        };
        change().map_err(|error| Error::at(&path, error))
    }
}

/// Put everything back the way it was before a run that was started in this folder. Returns
/// what didn't work. Can be cancelled after each line and goes on from there the next time.
pub fn undo(root: &Path, run: f64, watch: &Watch) -> Result<Vec<String>> {
    let mut problems = Vec::new();
    recover_in(&nearby(root), &mut problems)?;
    let mut log = Log::open(root)?;
    let is_this = |line: &&Line| line.entry.as_ref().is_some_and(|entry| entry.run == run);
    let (mut done, total) = (0, log.lines.iter().filter(is_this).count());
    if total == 0 {
        let root = root.display();
        return Err(Error::Stop(format!(
            "There is nothing to undo in {root} any more."
        )));
    }
    // Names in lines that couldn't be undone. An older line that has one of them would move the
    // wrong file.
    let mut taken: HashSet<String> = HashSet::new();
    while let Some(line) = log.lines.pop() {
        let Some(entry) = line.entry.as_ref().filter(|entry| entry.run == run) else {
            log.stay.push(line);
            continue;
        };
        if watch.check().is_err() {
            problems.push("Stopped. Undo again to go on.".into());
            log.lines.push(line);
            break;
        }
        let names: Vec<String> = entry.names().map(|name| name.to_lowercase()).collect();
        let result = if names.iter().any(|name| taken.contains(name)) {
            Ok(false)
        } else {
            undo_line(&mut log, &line, entry, &mut problems).map(|()| true)
        };
        let is_undone = matches!(result, Ok(true));
        match result {
            Ok(true) => {}
            Ok(false) if entry.deleted.is_empty() => {}
            Ok(false) => problems.push("Deleted videos come back when you undo again.".into()),
            Err(Error::Stop(message)) => {
                // recover() needs the log to stay exactly like this.
                problems.push(message);
                return Ok(problems);
            }
            Err(error) => {
                let what = entry
                    .names()
                    .next()
                    .map_or(root.to_owned(), |name| root.join(name));
                problems.push(format!("Couldn't restore: {}\n    {error}", what.display()));
            }
        }
        done += 1;
        watch.report(Step::Undoing, done, total);
        if !is_undone {
            taken.extend(names);
            log.stay.push(line);
        }
    }
    if log.has_blanks {
        log.write()?;
    }
    Ok(problems)
}

fn undo_line(log: &mut Log, line: &Line, entry: &Entry, problems: &mut Vec<String>) -> Result<()> {
    let root = log.root;
    let mut pairs = Vec::new();
    for (old, new) in &entry.pairs {
        let (now, old) = (root.join(new), root.join(old));
        if is_there(&now)? {
            pairs.push((now, old));
        } else {
            problems.push(format!("Not there any more: {}", now.display()));
        }
    }
    let deleted: Vec<_> = entry.deleted.iter().map(|name| root.join(name)).collect();
    restore(&deleted, problems)?;
    let mut is_blank = false;
    let moved = move_all(root, &pairs, problems, || {
        is_blank = log.remove(line)?;
        Ok(())
    });
    log.has_blanks |= is_blank;
    // After a stop, recover() needs the folders as they are.
    if !matches!(moved, Err(Error::Stop(_))) {
        let folders = entry
            .pairs
            .iter()
            .map(|(_, new)| parent_of(&root.join(new)).to_owned());
        tidy(root, folders.collect::<Vec<_>>().into_iter());
    }
    match moved {
        // A file alone has no journal, and it is where the undo wanted it already.
        Err(Error::Stop(_)) if pairs.len() == 1 => {
            let back = pairs[0].1.display();
            Err(Error::Stop(format!(
                "{back} is back, but that couldn't be written down. Once the drive works again, \
                 undo again to finish the run."
            )))
        }
        moved => moved,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logs_from_the_script_are_understood() {
        let dir = tempfile::tempdir().unwrap();
        let lines = [
            r#"{"run": 1765148400.1234567, "pairs": [["v\\clip 10.mp4", "v\\v5.mp4"]], "duplicates": [[[1234, 1765148311617023500], [99, 7]]], "short": 12.5}"#,
            r#"{"run": 1765148500.5, "pairs": [], "deleted": ["v\\Müller 🎉.mp4"]}"#,
            "not json",
        ];
        fs::write(dir.path().join(LOG_NAME), lines.join("\r\n")).unwrap();
        let found: Vec<Entry> = entries(dir.path()).collect();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].pairs[0].1, r"v\v5.mp4");
        let ids: Vec<_> = found[0].ids().collect();
        assert_eq!(
            ids,
            [vec![
                (1234, 1765148311617023500 % 3_600_000_000_000),
                (99, 7)
            ]]
        );
        assert_eq!(found[1].deleted, [r"v\Müller 🎉.mp4"]);
        assert_eq!(last_seconds(dir.path()), Some(12.5));
        let last = last_run(dir.path()).unwrap();
        assert_eq!(
            (last.run, last.started_in),
            (1765148500.5, dir.path().to_owned())
        );
        assert!(last_run(&dir.path().join("w")).is_none());
    }

    #[test]
    fn a_line_that_was_cut_off_stays_alone() {
        let dir = tempfile::tempdir().unwrap();
        let run = |run: f64| Entry {
            run,
            deleted: vec!["a.mp4".into()],
            ..Entry::default()
        };
        add(dir.path(), Some(&run(1.0))).unwrap();
        let path = dir.path().join(LOG_NAME);
        let file = OpenOptions::new().append(true).open(&path);
        file.unwrap()
            .write_all(b"{\"run\": 2, \"pairs\": [[\"M\xc3")
            .unwrap();
        add(dir.path(), Some(&run(3.0))).unwrap();
        let runs: Vec<f64> = entries(dir.path()).map(|entry| entry.run).collect();
        assert_eq!(runs, [1.0, 3.0]);
    }

    #[test]
    fn undo_keeps_the_lines_of_other_runs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (run, name) in [(1.0, "a"), (2.0, "b"), (1.5, "c"), (2.0, "d")] {
            fs::write(root.join(format!("new {name}")), name).unwrap();
            let entry = Entry {
                run,
                pairs: vec![(name.into(), format!("new {name}"))],
                ..Entry::default()
            };
            add(root, Some(&entry)).unwrap();
        }
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let watch = Watch::new(&cancel, &|_, _, _| {});
        let left = || entries(root).map(|entry| entry.run).collect::<Vec<_>>();
        let there = |name: &str| root.join(name).exists();
        assert!(undo(root, 2.0, &watch).unwrap().is_empty());
        assert_eq!(left(), [1.0, 1.5]);
        assert!(there("b") && there("d") && there("new a") && there("new c"));
        fs::write(root.join("c"), "in the way").unwrap();
        assert_eq!(undo(root, 1.5, &watch).unwrap().len(), 1);
        assert_eq!(left(), [1.0, 1.5]);
        fs::remove_file(root.join("c")).unwrap();
        assert!(undo(root, 1.5, &watch).unwrap().is_empty());
        assert!(undo(root, 1.0, &watch).unwrap().is_empty());
        assert!(there("a") && there("c") && !there(LOG_NAME));
    }

    /// A run with these lines, given as (old, new). Without a new name, it was deleted.
    fn log(root: &Path, lines: &[&[(&str, &str)]]) {
        for line in lines {
            let (deleted, pairs): (Vec<_>, Vec<_>) =
                line.iter().partition(|pair| pair.1.is_empty());
            let pairs = pairs
                .into_iter()
                .map(|(old, new)| (old.to_string(), new.to_string()));
            let entry = Entry {
                run: 1.0,
                pairs: pairs.collect(),
                deleted: deleted
                    .into_iter()
                    .map(|(name, _)| name.to_string())
                    .collect(),
                ..Entry::default()
            };
            add(root, Some(&entry)).unwrap();
        }
    }

    fn undo_now(root: &Path) -> Vec<String> {
        let cancel = std::sync::atomic::AtomicBool::new(false);
        undo(root, 1.0, &Watch::new(&cancel, &|_, _, _| {})).unwrap()
    }

    fn read_all(root: &Path, names: &[&str]) -> Vec<String> {
        let read = |name: &&str| fs::read_to_string(root.join(name)).unwrap_or_default();
        names.iter().map(read).collect()
    }

    /// Two passes of one run, and a video that is still open in a player.
    #[test]
    fn older_lines_wait_for_newer_ones() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("Trip2"), "b").unwrap();
        fs::write(root.join("Trip3"), "c").unwrap();
        fs::write(root.join("other"), "d").unwrap();
        let newer = [("dup", "Trip2"), ("Trip2", "Trip3")];
        log(
            root,
            &[
                &[("Trip3", "")],
                &[("d", "other")],
                &[("c", "Trip2")],
                &newer,
            ],
        );
        let player = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(root.join("Trip3"));
        let problems = undo_now(root);
        drop(player.unwrap());
        assert_eq!(problems.len(), 2, "{problems:?}"); // the open one, and what was deleted
        assert_eq!(
            read_all(root, &["Trip2", "Trip3", "c", "d"]),
            ["b", "c", "", "d"]
        );
        assert_eq!(entries(root).count(), 3);
        // It looks for the deleted Trip3 once its name is free again.
        let problems = undo_now(root);
        assert!(problems.len() == 1 && problems[0].starts_with("Not in the Recycle Bin"));
        assert_eq!(
            read_all(root, &["dup", "c", "Trip2", "Trip3"]),
            ["b", "c", "", ""]
        );
        assert!(!root.join(LOG_NAME).exists());
    }

    #[test]
    fn folders_that_were_deleted_come_back() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("other-files")).unwrap();
        fs::write(root.join(r"other-files\a.srt"), "a").unwrap();
        log(
            root,
            &[&[(r"Show\Subs\Episode 1\a.srt", r"other-files\a.srt")]],
        );
        assert!(missing_folders(root, 1.0).is_empty());
        assert!(undo_now(root).is_empty());
        assert_eq!(read_all(root, &[r"Show\Subs\Episode 1\a.srt"]), ["a"]);
    }

    #[test]
    fn says_which_folders_are_missing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("there")).unwrap();
        let first = [
            ("a", r"duplicate-videos-x\1"),
            ("b", r"there\b1"),
            ("c", r"duplicate-videos-x\2"),
        ];
        log(root, &[&first, &[(r"duplicate-videos-x\1", r"moved\a1")]]);
        assert_eq!(missing_folders(root, 1.0), [root.join("moved")]);
    }

    /// A run started further down or further up was cut off. It is finished before anything
    /// else, or undo would move files that are half way.
    #[test]
    fn runs_that_were_cut_off_nearby_are_finished_first() {
        let dir = tempfile::tempdir().unwrap();
        let (top, below) = (dir.path().join("p"), dir.path().join(r"p\c"));
        fs::create_dir_all(&below).unwrap();
        add(&top, None).unwrap();
        add(&below, None).unwrap(); // a run writes its log first
        let cut_off = |folder: &Path| {
            fs::write(folder.join("~1.mp4"), "v").unwrap();
            let file = r#"{"old":"v.mp4","temporary":"~1.mp4","new":"c1.mp4","size":1,"born":1}"#;
            let journal = format!(r#"{{"log":0,"files":[{file}]}}"#);
            fs::write(folder.join(crate::files::JOURNAL_NAME), journal).unwrap();
        };
        cut_off(&below);
        look_around(&top, &mut Vec::new()).unwrap();
        assert!(below.join("v.mp4").exists() && !below.join(crate::files::JOURNAL_NAME).exists());
        cut_off(&top);
        look_around(&below, &mut Vec::new()).unwrap();
        assert!(top.join("v.mp4").exists() && !top.join(crate::files::JOURNAL_NAME).exists());
    }

    /// Lines that stay behind the ones being undone must not slow it down or get lost.
    #[test]
    fn many_lines() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("other-files")).unwrap();
        let names: Vec<(String, String)> = (0..400)
            .map(|n| (format!("{n}.txt"), format!(r"other-files\{n}.txt")))
            .collect();
        for (old, new) in &names {
            fs::write(root.join(new), old).unwrap();
            log(root, &[&[(old, new)]]);
        }
        let later = Entry {
            run: 2.0,
            ..Entry::default()
        };
        add(root, Some(&later)).unwrap();
        assert!(undo_now(root).is_empty());
        assert!(names
            .iter()
            .all(|(old, _)| read_all(root, &[old]) == [old.as_str()]));
        assert_eq!(
            entries(root).map(|entry| entry.run).collect::<Vec<_>>(),
            [2.0]
        );
    }

    /// Another program takes one file while they are being put back, and another one on the way
    /// back from that. Then everything has to wait for recover().
    #[test]
    fn undo_stops_when_files_are_stuck() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for name in ["v1", "v2", "v3", "other"] {
            fs::write(root.join(name), name).unwrap();
        }
        let group = [("a", "v1"), ("b", "v2"), ("c", "v3")];
        log(root, &[&[("x", "other")], &group]);
        let later = Entry {
            run: 2.0,
            ..Entry::default()
        };
        add(root, Some(&later)).unwrap();
        let in_use = |name: &Path| {
            OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(name)
                .unwrap()
        };
        let third = in_use(&root.join("v3"));
        // As soon as the first one has its temporary name, it is opened as well.
        let folder = root.to_owned();
        let other_program = std::thread::spawn(move || loop {
            let files = fs::read_dir(&folder)
                .unwrap()
                .flatten()
                .map(|entry| entry.path());
            let temporary = files.filter(|path| path.to_string_lossy().contains(r"\~"));
            if let Some(file) = temporary
                .min()
                .and_then(|path| OpenOptions::new().read(true).share_mode(1).open(path).ok())
            {
                return file;
            }
        });
        let problems = undo_now(root);
        assert!(
            problems.last().unwrap().starts_with("Couldn't put back"),
            "{problems:?}"
        );
        assert!(root.join(crate::files::JOURNAL_NAME).exists());
        drop((third, other_program.join().unwrap()));
        assert_eq!(undo_now(root).len(), 1); // that a run was cut off
        assert_eq!(
            read_all(root, &["a", "b", "c", "x"]),
            ["v1", "v2", "v3", "other"]
        );
        assert_eq!(
            entries(root).map(|entry| entry.run).collect::<Vec<_>>(),
            [2.0]
        );
    }
}
