//! Moving, deleting and bringing back files.

use crate::names::*;
use crate::{history, Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, FileTimes, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::{FileTimesExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use vidlib_fileops::move_file;

pub const JOURNAL_NAME: &str = ".sort-videos-moving.json";
/// How long to try to put a file back.
const PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 30 });

/// Windows' error when another program has a file open.
const IN_USE: i32 = 32;

/// Try again for a second if another program is using the file, like Explorer for a thumbnail.
fn patiently(mut work: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    for _ in 0..10 {
        match work() {
            Err(error) if error.raw_os_error() == Some(IN_USE) => {}
            result => return result,
        }
        thread::sleep(Duration::from_millis(100));
    }
    work()
}

/// Rename a file on the way back, where giving up is worse than waiting. A network drive can be
/// gone for a moment. The folder it goes back to may have been deleted meanwhile, even by hand.
fn rename_back(now: &Path, old: &Path) -> Result<()> {
    let start = Instant::now();
    loop {
        match rename(now, old) {
            Err(error) if !error.is_taken() && start.elapsed() < PATIENCE => {
                thread::sleep(Duration::from_millis(200));
                let _ = fs::create_dir_all(parent_of(old));
            }
            result => return result,
        }
    }
}

/// Whether there is something with this name. Other than exists(), this doesn't take an error for
/// a no.
pub fn is_there(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if is_missing(&error) => Ok(false),
        Err(error) => Err(Error::at(path, error)),
    }
}

/// The file or its folder isn't there. `ErrorKind::NotFound` also means unreachable drives.
pub fn is_missing(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(2 | 3))
}

/// When a file was created, in the 100 ns ticks since 1601 that Windows counts in.
fn born(metadata: &Metadata) -> u64 {
    metadata.creation_time()
}

fn set_born(path: &Path, ticks: u64) {
    if fs::symlink_metadata(path).is_ok_and(|now| born(&now) != ticks) {
        const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
        let year_1601 = UNIX_EPOCH - Duration::from_secs(11_644_473_600);
        let seconds = Duration::from_secs(ticks / 10_000_000);
        let date = year_1601 + seconds + Duration::from_nanos(ticks % 10_000_000 * 100);
        let file = OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .open(path);
        let _ = file.and_then(|file| file.set_times(FileTimes::new().set_created(date)));
    }
}

/// Rename a file and keep its creation date. When a file takes over a name that another one had
/// until a few seconds ago, Windows gives it the other one's date as well.
fn rename(old: &Path, new: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(old).map_err(|error| Error::at(old, error))?;
    patiently(|| move_file(old, new)).map_err(|error| {
        let taken = error.kind() == io::ErrorKind::AlreadyExists;
        Error::at(if taken { new } else { old }, error)
    })?;
    set_born(new, born(&metadata));
    Ok(())
}

/// A name that no file has.
fn temporary(path: &Path) -> PathBuf {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    let name = format!("~{:x}-{:x}-{count:x}", now.as_nanos(), std::process::id());
    path.with_file_name(name + &suffix_of(path)) // the suffix, so it is still seen as a video
}

/// What is being moved right now. If the app is cut off, this says where everything belongs.
#[derive(Deserialize, Serialize)]
struct Journal {
    /// The size of the log before. Another size means that all was moved and written down.
    log: u64,
    files: Vec<Moving>,
}

/// The names of a file, as seen from the folder the journal is in.
#[derive(Deserialize, Serialize)]
struct Moving {
    old: String,
    temporary: String,
    new: String,
    size: u64,
    born: u64,
}

impl Journal {
    /// Write it down. As long as the file is open, others know that the app is still running.
    fn write(root: &Path, pairs: &[(PathBuf, PathBuf)], temporary: &[PathBuf]) -> Result<File> {
        let name = |path: &Path| {
            let path = path.strip_prefix(root).unwrap_or(path);
            path.to_string_lossy().into_owned()
        };
        let mut files = Vec::new();
        for ((old, new), temporary) in pairs.iter().zip(temporary) {
            let metadata = fs::metadata(old).map_err(|error| Error::at(old, error))?;
            files.push(Moving {
                old: name(old),
                temporary: name(temporary),
                new: name(new),
                size: metadata.len(),
                born: born(&metadata),
            });
        }
        let journal = Journal {
            log: history::log_size(root)?,
            files,
        };
        const HIDDEN: u32 = 2;
        let path = root.join(JOURNAL_NAME);
        let _ = fs::remove_file(&path);
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .attributes(HIDDEN)
            .open(&path);
        let written = file.and_then(|mut file| {
            file.write_all(&serde_json::to_vec(&journal)?)?;
            file.sync_all()?;
            Ok(file)
        });
        written.map_err(|error| Error::at(&path, error))
    }
}

/// If the app was cut off while it moved files, put them back where they were. Fails if that isn't
/// possible right now. Until it is, nothing else should be moved here.
pub fn recover(root: &Path, problems: &mut Vec<String>) -> Result<()> {
    let path = root.join(JOURNAL_NAME);
    if fs::symlink_metadata(&path).is_err() {
        return Ok(()); // none there, and then there is nothing to wait for
    }
    // Two at once would move the same files.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    // Kept open meanwhile, so that to other apps, it looks as if this one was still running.
    let exclusive = || OpenOptions::new().read(true).share_mode(0).open(&path);
    let mut opened = exclusive();
    for _ in 0..10 {
        match &opened {
            Err(error) if error.raw_os_error() == Some(IN_USE) => {
                thread::sleep(Duration::from_millis(100));
            }
            _ => break,
        }
        opened = exclusive();
    }
    let mut journal_file = match opened {
        Ok(file) => file,
        Err(error) if is_missing(&error) => return Ok(()),
        // A run is still moving these files, in this app or in another one.
        Err(_) if File::open(&path).is_err() => return Ok(()),
        Err(error) => {
            let error = Error::at(&path, error);
            return Err(Error::Stop(format!(
                "{error}\nAnother program has this open, so the last run there can't be finished \
                 right now. Check the folder again in a moment."
            )));
        }
    };
    let mut text = Vec::new();
    journal_file
        .read_to_end(&mut text)
        .map_err(|error| Error::at(&path, error))?;
    let journal = serde_json::from_slice::<Journal>(&text).ok();
    // One that came with a download could lead anywhere.
    let is_safe = |file: &Moving| {
        [&file.old, &file.temporary, &file.new]
            .into_iter()
            .all(is_below)
    };
    if let Some(journal) = journal.filter(|journal| journal.files.iter().all(is_safe)) {
        if journal.log == history::log_size(root)? {
            let count = put_back(root, &journal.files, problems)?;
            if count > 0 {
                let root = root.display();
                problems.push(format!(
                    "The last run in {root} was cut off. {count} files got their old names back."
                ));
            }
        }
    }
    drop(journal_file);
    let _ = fs::remove_file(&path);
    Ok(())
}

/// Returns the number of files that are back. This goes through the steps of move_all() exactly
/// backwards and stops at the first one that doesn't work. So afterwards, it always looks as if
/// move_all() had been cut off earlier, and this can be started again.
fn put_back(root: &Path, files: &[Moving], problems: &mut Vec<String>) -> Result<usize> {
    let facts = |name: &str| match fs::metadata(root.join(name)) {
        Ok(file) => Ok(Some((file.len(), born(&file)))),
        Err(error) if is_missing(&error) => Ok(None),
        Err(error) => Err(Error::at(&root.join(name), error)),
    };
    let has_temporary = |file: &Moving| is_there(&root.join(&file.temporary));
    let mut temporary = Vec::new();
    for file in files {
        temporary.push(has_temporary(file)?);
    }
    // First all got their temporary names and then their new ones, always in the same order.
    let some_have_new = if temporary.contains(&true) {
        temporary.last() == Some(&true)
    } else {
        let mut moved = files
            .iter()
            .filter(|file| !same(file.old.as_ref(), file.new.as_ref()));
        match moved.next() {
            Some(file) => facts(&file.new)? == Some((file.size, file.born)),
            None => false,
        }
    };
    if some_have_new {
        // Only the date of the last one that was moved may be wrong.
        let mut is_last = true;
        for file in files.iter().rev() {
            if has_temporary(file)? {
                continue;
            }
            let exact = Some((file.size, file.born));
            let now = facts(&file.new)?;
            let is_it = now == exact || is_last && now.is_some_and(|(size, _)| size == file.size);
            is_last = false;
            if is_it && facts(&file.old)? != exact {
                let (new, old) = (root.join(&file.new), root.join(&file.old));
                rename_back(&new, &root.join(&file.temporary))
                    .map_err(|error| stuck(&old, &new, &error))?;
            }
        }
    }
    let mut count = 0;
    for file in files.iter().rev() {
        let (temporary, old) = (root.join(&file.temporary), root.join(&file.old));
        if has_temporary(file)? {
            match rename_back(&temporary, &old) {
                Ok(()) => count += 1,
                // By a file of yours, so that can't be helped.
                Err(error) if error.is_taken() => {
                    problems.push(could_not_put_back(&old, &temporary))
                }
                Err(error) => return Err(stuck(&old, &temporary, &error)),
            }
        }
        if facts(&file.old)?.is_some_and(|(size, _)| size == file.size) {
            set_born(&old, file.born);
        }
    }
    Ok(count)
}

fn could_not_put_back(old: &Path, now: &Path) -> String {
    let (old, now) = (old.display(), now.display());
    format!("Couldn't put back {old}, it is now {now}")
}

/// The files are between their old and new names. The next recover() goes on from there.
fn stuck(old: &Path, now: &Path, error: &Error) -> Error {
    let what = could_not_put_back(old, now);
    Error::Stop(format!(
        "{what}\n    {error}\nClose the programs that use these files and check the drive. Then \
         check the folder again, and the old names come back."
    ))
}

/// A single file is moved without a journal, so after this, nothing knows where it was.
fn lost(old: &Path, now: &Path, error: &Error) -> Error {
    let what = could_not_put_back(old, now);
    Error::Stop(format!(
        "{what}\n    {error}\nThis couldn't be written down either, so it stays like this unless \
         you move it back by hand once the drive works again."
    ))
}

/// Move every (old, new) pair and write that down with `record`, or leave everything as it was.
/// Never overwrites a file. `root` is the folder with the log. With `Error::Stop`, not everything
/// could be put back, and nothing else should be moved here.
pub fn move_all(
    root: &Path,
    pairs: &[(PathBuf, PathBuf)],
    problems: &mut Vec<String>,
    record: impl FnOnce() -> Result<()>,
) -> Result<()> {
    // Via temporary names, so video1 and video2 can swap places. One alone doesn't need that.
    let temporary: Vec<PathBuf> = pairs.iter().map(|(old, _)| temporary(old)).collect();
    let journal = match pairs.len() {
        0 | 1 => None,
        _ => Some(Journal::write(root, pairs, &temporary)?),
    };
    let mut done: Vec<(&Path, &Path)> = Vec::new();
    let mut created: Vec<PathBuf> = Vec::new(); // the deepest ones first
    let result = (|| {
        if journal.is_some() {
            for ((old, _), temporary) in pairs.iter().zip(&temporary) {
                rename(old, temporary)?;
                done.push((old, temporary));
            }
        }
        for ((old, new), temporary) in pairs.iter().zip(&temporary) {
            let folder = parent_of(new);
            if !folder.is_dir() {
                let missing = folder.ancestors().take_while(|folder| !folder.is_dir());
                created.splice(0..0, missing.map(Path::to_owned));
                fs::create_dir_all(folder).map_err(|error| Error::at(folder, error))?;
            }
            let now = if journal.is_some() { temporary } else { old };
            rename(now, new)?;
            done.push((now, new));
        }
        record()
    })();
    let is_open = journal.is_some();
    if result.is_err() {
        for (old, new) in done.into_iter().rev() {
            match rename_back(new, old) {
                Ok(()) => {}
                Err(error) if error.is_taken() => problems.push(could_not_put_back(old, new)),
                Err(error) if is_open => return Err(stuck(old, new, &error)), // the journal stays
                Err(error) => return Err(lost(old, new, &error)),
            }
        }
        for folder in created {
            let _ = fs::remove_dir(folder);
        }
    }
    drop(journal);
    if is_open {
        let _ = fs::remove_file(root.join(JOURNAL_NAME));
    }
    result
}

/// Remove those of these folders that are empty now and of a kind this app makes.
pub fn tidy(root: &Path, folders: impl Iterator<Item = PathBuf>) {
    for folder in folders.collect::<HashSet<_>>() {
        let made_here = is_other_dir(&folder)
            || is_duplicate_dir(&folder)
            || same(&folder, &short_dir(parent_of(&folder)));
        if made_here && !same(&folder, root) {
            let _ = fs::remove_dir(&folder); // fails if it isn't empty
        }
    }
}

/// Fetch deleted files back from the Recycle Bin. What is still there was never deleted. Fails if
/// one is in the Recycle Bin, but can't be moved back.
pub fn restore(paths: &[PathBuf], problems: &mut Vec<String>) -> Result<()> {
    let mut missing = Vec::new();
    for path in paths {
        if !is_there(path)? {
            missing.push(path);
        }
    }
    let Some(first) = missing.first() else {
        return Ok(());
    };
    // Every user has a folder in there, but not on FAT32 and exFAT drives.
    let bin = drive_of(first).join("$Recycle.Bin");
    let folders = fs::read_dir(&bin).into_iter().flatten().flatten();
    let mut found: HashMap<String, (u64, PathBuf)> = HashMap::new();
    for folder in folders.map(|folder| folder.path()).chain([bin]) {
        for info in fs::read_dir(folder).into_iter().flatten().flatten() {
            let info = info.path();
            if !name_of(&info).starts_with("$I") {
                continue;
            }
            if let Some((name, deleted_at)) = fs::read(&info).ok().and_then(|data| read_info(&data))
            {
                let newest = found.entry(without_drive(&name)).or_default();
                if deleted_at >= newest.0 {
                    *newest = (deleted_at, info);
                }
            }
        }
    }
    let mut result = Ok(());
    for path in missing {
        let Some((_, info)) = found.get(&without_drive(&path.to_string_lossy())) else {
            let path = path.display();
            problems.push(format!("Not in the Recycle Bin any more: {path}"));
            continue;
        };
        let content = info.with_file_name(name_of(info).replacen("$I", "$R", 1));
        let _ = fs::create_dir_all(parent_of(path));
        match rename(&content, path) {
            Ok(()) => drop(fs::remove_file(info)),
            Err(error) => result = Err(error),
        }
    }
    result
}

/// An external drive can have another letter than when the file was deleted.
fn without_drive(path: &str) -> String {
    let path = path.to_lowercase();
    match path.split_once(':') {
        Some((letter, rest)) if letter.len() == 1 => rest.to_owned(),
        _ => path,
    }
}

/// Where a file in the Recycle Bin came from, and when it was deleted.
fn read_info(data: &[u8]) -> Option<(String, u64)> {
    let deleted_at = u64::from_le_bytes(data.get(16..24)?.try_into().ok()?);
    let name = data.get(if data[0] == 2 { 28 } else { 24 }..)?;
    let name: Vec<u16> = name
        .as_chunks()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .take_while(|&letter| letter != 0)
        .collect();
    Some((String::from_utf16_lossy(&name), deleted_at))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(dir: &Path, pairs: &[(&str, &str)]) -> Vec<(PathBuf, PathBuf)> {
        let path = |name: &str| dir.join(name);
        pairs.iter().map(|(a, b)| (path(a), path(b))).collect()
    }

    fn read(dir: &Path) -> Vec<(String, String)> {
        let mut files: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_file())
            .map(|path| (name_of(&path), fs::read_to_string(path).unwrap()))
            .collect();
        files.sort();
        files
    }

    #[test]
    fn files_can_swap_names_and_keep_their_dates() {
        let dir = tempfile::tempdir().unwrap();
        let born = |name: &str| {
            fs::metadata(dir.path().join(name))
                .unwrap()
                .created()
                .unwrap()
        };
        fs::write(dir.path().join("a"), "a").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        fs::write(dir.path().join("b"), "b").unwrap();
        let (a, b) = (born("a"), born("b"));
        let swap = paths(dir.path(), &[("a", "b"), ("b", "a")]);
        move_all(dir.path(), &swap, &mut Vec::new(), || Ok(())).unwrap();
        assert_eq!(fs::read_to_string(dir.path().join("a")).unwrap(), "b");
        assert_eq!((born("b"), born("a")), (a, b));
    }

    #[test]
    fn waits_for_other_programs() {
        let dir = tempfile::tempdir().unwrap();
        let moves = paths(dir.path(), &[("a", "b")]);
        fs::write(&moves[0].0, "a").unwrap();
        let in_use = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&moves[0].0);
        let other = thread::spawn(move || {
            thread::sleep(Duration::from_millis(250));
            drop(in_use.unwrap());
        });
        move_all(dir.path(), &moves, &mut Vec::new(), || Ok(())).unwrap();
        other.join().unwrap();
        assert!(moves[0].1.exists());
    }

    #[test]
    fn all_or_none() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a", "b", "taken"] {
            fs::write(dir.path().join(name), name).unwrap();
        }
        let before = read(dir.path());
        let moves = paths(dir.path(), &[("a", "new/a"), ("b", "taken")]);
        let mut problems = Vec::new();
        let error = move_all(dir.path(), &moves, &mut problems, || Ok(())).unwrap_err();
        let error = error.to_string();
        assert!(error.ends_with("taken"), "{error}");
        assert!(problems.is_empty());
        assert_eq!(read(dir.path()), before);
        assert!(!dir.path().join("new").exists());
    }

    #[test]
    fn nothing_moves_that_cannot_be_written_down() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a", "b"] {
            fs::write(dir.path().join(name), name).unwrap();
        }
        let before = read(dir.path());
        for moves in [&[("a", "c")][..], &[("a", "b"), ("b", "a")]] {
            let moves = paths(dir.path(), moves);
            let full = || Err(Error::at(dir.path(), io::Error::other("disk full")));
            assert!(move_all(dir.path(), &moves, &mut Vec::new(), full).is_err());
            assert_eq!(read(dir.path()), before);
        }
    }

    /// Cut off after any number of steps: three files get temporary names, then their new ones.
    #[test]
    fn a_run_that_was_cut_off_is_put_back() {
        for steps in 0..=6 {
            for recorded in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let root = dir.path();
                for name in ["v1", "v2", "x"] {
                    fs::write(root.join(name), name).unwrap();
                    thread::sleep(Duration::from_millis(2));
                }
                history::add(root, None).unwrap();
                let before = read(root);
                let dates = || {
                    ["v1", "v2", "x"]
                        .map(|name| fs::metadata(root.join(name)).ok().map(|file| born(&file)))
                };
                let dates_before = dates();
                let pairs = paths(root, &[("v1", "v2"), ("v2", "v1"), ("x", "v3")]);
                let temporary: Vec<_> = pairs.iter().map(|(old, _)| temporary(old)).collect();
                let journal = Journal::write(root, &pairs, &temporary).unwrap();
                recover(root, &mut Vec::new()).unwrap(); // does nothing while the app is running
                let first = pairs.iter().zip(&temporary).map(|((old, _), t)| (old, t));
                let second = pairs.iter().zip(&temporary).map(|((_, new), t)| (t, new));
                // The last one is cut off before its date was corrected.
                for (step, (from, to)) in first.chain(second).take(steps).enumerate() {
                    if step + 1 < steps {
                        rename(from, to).unwrap();
                    } else {
                        move_file(from, to).unwrap();
                    }
                }
                if recorded && steps == 6 {
                    history::add(root, Some(&Default::default())).unwrap();
                }
                drop(journal);
                let now = read(root);
                let mut problems = Vec::new();
                recover(root, &mut problems).unwrap();
                let mut after = read(root);
                let log = |(name, _): &(String, String)| !name.starts_with('.');
                after.retain(log);
                let want = if recorded && steps == 6 {
                    &now
                } else {
                    &before
                };
                let want: Vec<_> = want.iter().filter(|file| log(file)).cloned().collect();
                assert_eq!(after, want, "{steps} steps, {recorded}, {problems:?}");
                assert!(!root.join(JOURNAL_NAME).exists());
                assert!(recorded && steps == 6 || dates() == dates_before);
            }
        }
    }

    /// While one of the files is in use, the journal has to stay.
    #[test]
    fn putting_back_can_be_tried_again() {
        for in_use in 0..3 {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            for name in ["v1", "v2", "x"] {
                fs::write(root.join(name), name).unwrap();
            }
            let before = read(root);
            let pairs = paths(root, &[("v1", "v2"), ("v2", "v1"), ("x", "v3")]);
            let temporary: Vec<_> = pairs.iter().map(|(old, _)| temporary(old)).collect();
            drop(Journal::write(root, &pairs, &temporary).unwrap());
            for ((old, _), temporary) in pairs.iter().zip(&temporary) {
                rename(old, temporary).unwrap();
            }
            rename(&temporary[0], &pairs[0].1).unwrap();
            let now = [&pairs[0].1, &temporary[1], &temporary[2]];
            let open = OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(now[in_use]);
            for _ in 0..2 {
                let result = recover(root, &mut Vec::new());
                assert!(matches!(result, Err(Error::Stop(_))), "{result:?}");
                assert!(root.join(JOURNAL_NAME).exists());
            }
            drop(open.unwrap());
            recover(root, &mut Vec::new()).unwrap();
            assert_eq!(read(root), before);
        }
    }

    /// Another program reads the journal, a virus scanner for example. That is no run of this
    /// app, so it must not look like one.
    #[test]
    fn a_journal_that_another_program_reads_waits() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for name in ["v1", "v2"] {
            fs::write(root.join(name), name).unwrap();
        }
        let before = read(root);
        let pairs = paths(root, &[("v1", "v2"), ("v2", "v1")]);
        let temporary: Vec<_> = pairs.iter().map(|(old, _)| temporary(old)).collect();
        drop(Journal::write(root, &pairs, &temporary).unwrap());
        for ((old, _), temporary) in pairs.iter().zip(&temporary) {
            rename(old, temporary).unwrap();
        }
        let scanner = File::open(root.join(JOURNAL_NAME)).unwrap();
        let result = recover(root, &mut Vec::new());
        assert!(matches!(result, Err(Error::Stop(_))), "{result:?}");
        drop(scanner);
        recover(root, &mut Vec::new()).unwrap();
        assert_eq!(read(root), before);
    }

    /// Until the next try, the folder they came from may have been emptied and deleted.
    #[test]
    fn files_go_back_into_a_folder_that_was_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let short = root.join("short-videos-x");
        fs::create_dir(&short).unwrap();
        for name in ["a", "b"] {
            fs::write(short.join(name), name).unwrap();
        }
        let before = read(&short);
        let pairs = paths(root, &[(r"short-videos-x\a", "a"), (r"short-videos-x\b", "b")]);
        let temporary: Vec<_> = pairs.iter().map(|(old, _)| temporary(old)).collect();
        drop(Journal::write(root, &pairs, &temporary).unwrap());
        for ((old, _), temporary) in pairs.iter().zip(&temporary) {
            rename(old, temporary).unwrap();
        }
        for ((_, new), temporary) in pairs.iter().zip(&temporary) {
            rename(temporary, new).unwrap();
        }
        fs::remove_dir(&short).unwrap();
        recover(root, &mut Vec::new()).unwrap();
        assert_eq!(read(&short), before);
        assert!(read(root).is_empty());
    }

    /// One file alone has no journal, so nothing could put it back later.
    #[test]
    fn a_file_that_cannot_go_back_is_not_promised_back() {
        let dir = tempfile::tempdir().unwrap();
        let moves = paths(dir.path(), &[("a", "b")]);
        fs::write(&moves[0].0, "a").unwrap();
        let mut held = None;
        let result = move_all(dir.path(), &moves, &mut Vec::new(), || {
            let open = OpenOptions::new().read(true).share_mode(0).open(&moves[0].1);
            held = Some(open.unwrap());
            Err(Error::at(dir.path(), io::Error::other("disk full")))
        });
        drop(held);
        let Err(Error::Stop(message)) = result else {
            panic!("{result:?}");
        };
        assert!(message.contains("by hand") && !message.contains("come back"), "{message}");
    }

    #[test]
    fn a_journal_from_elsewhere_moves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("download");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a"), "a").unwrap();
        let file = r#"{"old":"..\\b","temporary":"a","new":"c","size":1,"born":1}"#;
        let journal = format!(r#"{{"log":0,"files":[{file}]}}"#);
        fs::write(root.join(JOURNAL_NAME), journal).unwrap();
        recover(&root, &mut Vec::new()).unwrap();
        assert!(root.join("a").exists() && !dir.path().join("b").exists());
        assert!(!root.join(JOURNAL_NAME).exists());
    }
}
