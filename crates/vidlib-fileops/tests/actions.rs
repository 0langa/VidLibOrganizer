use std::fs::{self, File, FileTimes};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};
use tempfile::{tempdir, TempDir};
use vidlib_engine::{scan, ScanMode, ScanResult};
use vidlib_fileops::{apply_actions, Action, ActionReport};

/// Tests shouldn't fill the Recycle Bin.
fn delete(paths: &[PathBuf]) {
    for path in paths {
        let _ = fs::remove_file(path);
    }
}

struct Library {
    dir: TempDir,
    result: ScanResult,
}

impl Library {
    /// Each of these is a video filled with the first letter of its name.
    fn new(names: &[&str]) -> Self {
        let dir = tempdir().unwrap();
        for name in names {
            let path = dir.path().join("lib").join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let letter = &name[name.rfind('/').map_or(0, |slash| slash + 1)..][..1];
            fs::write(path, letter.repeat(10)).unwrap();
        }
        let roots = [dir.path().join("lib").to_str().unwrap().to_owned()];
        let result = scan(&roots, ScanMode::Full, &AtomicBool::new(false), |_| {});
        Self { dir, result }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join("lib").join(name)
    }

    fn exists(&self, name: &str) -> bool {
        self.path(name).exists()
    }

    fn apply(&self, names: &[&str], action: Action) -> Result<ActionReport, String> {
        let known = self.result.groups.iter().flat_map(|group| &group.files);
        let find = |name: &&str| {
            let end = format!("\\{}", name.replace('/', "\\"));
            let file = known.clone().find(|file| file.path.ends_with(&end));
            file.map_or(name.to_string(), |file| file.path.clone())
        };
        let paths: Vec<String> = names.iter().map(find).collect();
        apply_actions(
            &self.result,
            &paths,
            action,
            &AtomicBool::new(false),
            |_, _| {},
        )
    }
}

/// Give a file the date of another one.
fn change_date_to(from: &Path, to: &Path) {
    let date = fs::metadata(from).unwrap().modified().unwrap();
    // Also works while the file is open for reading.
    let file = File::options().write(true).open(to).unwrap();
    file.set_times(FileTimes::new().set_modified(date)).unwrap();
}

fn change_date(path: &Path) {
    let file = File::options().write(true).open(path).unwrap();
    let date = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    file.set_times(FileTimes::new().set_modified(date)).unwrap();
}

#[test]
fn deletes_what_was_picked_and_nothing_else() {
    let library = Library::new(&["a1.mp4", "a2.mp4", "a3.mp4", "b1.mp4", "b2.mp4"]);
    let report = library
        .apply(&["a2.mp4", "b1.mp4"], Action::Delete(&delete))
        .unwrap();
    assert_eq!((report.completed.len(), report.issues.len()), (2, 0));
    let left: Vec<_> = ["a1", "a2", "a3", "b1", "b2"]
        .map(|name| library.exists(&format!("{name}.mp4")))
        .into();
    assert_eq!(left, [true, false, true, false, true]);
}

#[test]
fn one_of_each_group_stays() {
    let library = Library::new(&["a1.mp4", "a2.mp4", "c.mp4"]);
    for names in [
        &["a1.mp4", "a2.mp4"][..],
        &["a1.mp4", "a1.mp4"],
        &["a1.mp4", "c.mp4"],
        &[],
    ] {
        assert!(
            library.apply(names, Action::Delete(&delete)).is_err(),
            "{names:?}"
        );
    }
    assert!(library.exists("a1.mp4") && library.exists("a2.mp4") && library.exists("c.mp4"));
}

#[test]
fn changed_files_are_left_alone_and_the_rest_is_done() {
    let library = Library::new(&["a1.mp4", "a2.mp4", "b1.mp4", "b2.mp4", "c1.mp4", "c2.mp4"]);
    change_date(&library.path("a2.mp4")); // the one to delete
    fs::remove_file(library.path("b1.mp4")).unwrap(); // the one that stays
    let picked = ["a2.mp4", "b2.mp4", "c2.mp4"];
    let report = library.apply(&picked, Action::Delete(&delete)).unwrap();
    assert_eq!((report.completed.len(), report.issues.len()), (1, 2));
    assert!(library.exists("a2.mp4") && library.exists("b2.mp4") && !library.exists("c2.mp4"));
}

#[test]
fn a_file_that_is_open_or_its_own_copy_stays() {
    let mut library = Library::new(&["a1.mp4", "a2.mp4", "b1.mp4", "b2.mp4"]);
    let open = File::open(library.path("a2.mp4")).unwrap();
    // As if b2 was b1 again, through another share. A hard link behaves the same way.
    fs::remove_file(library.path("b2.mp4")).unwrap();
    fs::hard_link(library.path("b1.mp4"), library.path("b2.mp4")).unwrap();
    for group in &mut library.result.groups {
        let modified = vidlib_engine::modified_ms(&fs::metadata(&group.files[0].path).unwrap());
        group
            .files
            .iter_mut()
            .for_each(|file| file.modified_ms = modified);
    }
    change_date_to(&library.path("a1.mp4"), &library.path("a2.mp4"));
    let report = library
        .apply(&["a2.mp4", "b2.mp4"], Action::Delete(&delete))
        .unwrap();
    drop(open);
    assert_eq!(
        (report.completed.len(), report.issues.len()),
        (0, 2),
        "{report:?}"
    );
    assert!(library.exists("a2.mp4") && library.exists("b2.mp4"));
}

#[test]
fn what_cannot_be_deleted_is_reported() {
    let library = Library::new(&["a1.mp4", "a2.mp4"]);
    let report = library.apply(&["a2.mp4"], Action::Delete(&|_| {})).unwrap();
    assert_eq!((report.completed.len(), report.issues.len()), (0, 1));
}

#[test]
fn moves_without_replacing_anything() {
    let library = Library::new(&["a0.mp4", "x/a.mp4", "y/a.mp4"]);
    let date = |path: &Path| fs::metadata(path).unwrap().modified().unwrap();
    let before = date(&library.path("x/a.mp4"));
    let target = library.dir.path().join("target");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("a.mp4"), "something else").unwrap();
    let report = library
        .apply(&["x/a.mp4", "y/a.mp4"], Action::MoveTo(&target))
        .unwrap();
    assert_eq!((report.completed.len(), report.issues.len()), (2, 0));
    assert_eq!(
        fs::read_to_string(target.join("a.mp4")).unwrap(),
        "something else"
    );
    for name in ["a (2).mp4", "a (3).mp4"] {
        assert_eq!(
            fs::read_to_string(target.join(name)).unwrap(),
            "a".repeat(10)
        );
    }
    assert_eq!(date(&target.join("a (2).mp4")), before);
    assert!(library.exists("a0.mp4") && !library.exists("x/a.mp4"));
}

#[test]
fn bad_targets() {
    let library = Library::new(&["a1.mp4", "a2.mp4"]);
    let missing = library.path("missing");
    assert!(library
        .apply(&["a1.mp4"], Action::MoveTo(&missing))
        .is_err());
    let here = fs::canonicalize(library.path(".")).unwrap();
    let here = PathBuf::from(here.to_str().unwrap().trim_start_matches(r"\\?\"));
    let report = library.apply(&["a1.mp4"], Action::MoveTo(&here)).unwrap();
    assert_eq!((report.completed.len(), report.issues.len()), (0, 1));
    assert!(library.exists("a1.mp4"));
}

#[test]
fn can_be_cancelled() {
    let names: Vec<String> = (0..130).map(|n| format!("a{n:03}.mp4")).collect();
    let library = Library::new(&names.iter().map(String::as_str).collect::<Vec<_>>());
    let files = &library.result.groups[0].files[1..];
    let paths: Vec<String> = files.iter().map(|file| file.path.clone()).collect();
    let cancel = AtomicBool::new(false);
    let mut seen = Vec::new();
    let report = apply_actions(
        &library.result,
        &paths,
        Action::Delete(&delete),
        &cancel,
        |done, total| {
            seen.push((done, total));
            cancel.store(done >= 1000, Ordering::Relaxed);
        },
    );
    let report = report.unwrap();
    assert!(report.cancelled);
    assert_eq!(report.completed.len(), 100);
    assert_eq!(seen, [(500, 1290), (1000, 1290)]);
}
