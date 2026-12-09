use std::fs::{self, File, FileTimes};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};
use tempfile::{tempdir, TempDir};
use vidlib_engine::{scan, Phase, ScanMode, ScanResult};

/// A folder with these files in it.
fn library(files: &[(&str, &[u8])]) -> TempDir {
    let dir = tempdir().unwrap();
    for (name, content) in files {
        let path = dir.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    dir
}

fn run(roots: &[&Path], mode: ScanMode) -> ScanResult {
    let roots: Vec<String> = roots
        .iter()
        .map(|root| root.to_str().unwrap().into())
        .collect();
    scan(&roots, mode, &AtomicBool::new(false), |_| {})
}

/// The names in each group.
fn names(result: &ScanResult) -> Vec<Vec<&str>> {
    let groups = result.groups.iter();
    groups
        .map(|group| group.files.iter().map(|file| file.name.as_str()).collect())
        .collect()
}

#[test]
fn finds_identical_videos_in_all_subfolders() {
    let dir = library(&[
        ("first.MP4", b"abc"),
        ("nested/deeper/second.mkv", b"abc"),
        ("nested/same size.mp4", b"xyz"),
        ("alone.mov", b"a size of its own"),
        ("notes.txt", b"abc"),
        ("empty.mp4", b""),
        ("also empty.mp4", b""),
    ]);
    for mode in [ScanMode::Quick, ScanMode::Full] {
        let result = run(&[dir.path()], mode);
        assert_eq!(names(&result), [["first.MP4", "second.mkv"]]);
        assert_eq!((result.files_scanned, result.bytes_scanned), (4, 26));
        assert!(result.issues.is_empty() && !result.cancelled);
        assert!(!result.groups[0].files[0].path.starts_with(r"\\?\"));
    }
}

#[test]
fn only_a_full_scan_sees_differences_between_the_samples() {
    let mut other = vec![7; 3_000_000];
    other[100_000] = 8;
    let dir = library(&[("a.mp4", &[7; 3_000_000]), ("b.mp4", &other)]);
    assert_eq!(run(&[dir.path()], ScanMode::Quick).groups.len(), 1);
    assert_eq!(run(&[dir.path()], ScanMode::Full).groups.len(), 0);
}

#[test]
fn quick_looks_at_the_very_end() {
    let mut other = vec![7; 3_000_000];
    other[2_999_999] = 8;
    let dir = library(&[("a.mp4", &[7; 3_000_000]), ("b.mp4", &other)]);
    assert_eq!(run(&[dir.path()], ScanMode::Quick).groups.len(), 0);
}

#[test]
fn biggest_first_and_folders_in_the_order_given() {
    let dir = library(&[
        ("a/1.mp4", b"ab"),
        ("b/2.mp4", b"ab"),
        ("a/3.mp4", b"abc"),
        ("b/4.mp4", b"abc"),
    ]);
    let (a, b) = (dir.path().join("a"), dir.path().join("b"));
    let result = run(&[&b, &a], ScanMode::Quick);
    assert_eq!(names(&result), [["4.mp4", "3.mp4"], ["2.mp4", "1.mp4"]]);
}

#[test]
fn overlapping_folders_are_searched_once() {
    let dir = library(&[("a.mp4", b"same"), ("nested/b.mp4", b"same")]);
    let nested = dir.path().join("nested");
    let result = run(&[&nested, dir.path(), &nested.join("..")], ScanMode::Quick);
    assert_eq!(result.files_scanned, 2);
    assert_eq!(names(&result), [["b.mp4", "a.mp4"]]); // nested was given first
}

#[test]
fn trash_discs_and_mac_files_are_left_out() {
    let dir = library(&[
        ("a/film.mkv", b"abc"),
        ("#Recycle/film.mkv", b"abc"),
        ("@Recycle/film.mkv", b"abc"),
        (".Trash-1000/files/film.mkv", b"abc"),
        ("disc/VIDEO_TS/VTS_01_1.VOB", b"abc"),
        ("rip/video_ts.ifo", b"abc"),
        ("rip/VTS_01_1.VOB", b"abc"),
        ("a/._film.mkv", b"abc"),
    ]);
    let result = run(&[dir.path()], ScanMode::Quick);
    assert_eq!((result.files_scanned, result.groups.len()), (1, 0));
    // Discs are named, so that you know why their videos aren't there.
    let mut discs = result.discs.clone();
    discs.sort();
    let path = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    assert_eq!(discs, [path(r"disc\VIDEO_TS"), path("rip")]);
    assert!(result.issues.is_empty());
}

#[test]
fn copies_of_a_camcorder_card_are_found() {
    // A recording, not TypeScript: its packets of 192 bytes start with the same byte.
    let mut clip = vec![0; 4 * 192];
    for packet in 0..4 {
        clip[4 + packet * 192] = 0x47;
    }
    let dir = library(&[
        (r"card\PRIVATE\AVCHD\BDMV\STREAM\00001.MTS", &clip),
        (r"card copy\PRIVATE\AVCHD\BDMV\STREAM\00001.MTS", &clip),
    ]);
    let result = run(&[dir.path()], ScanMode::Quick);
    assert_eq!(names(&result), [["00001.MTS", "00001.MTS"]]);
    assert!(result.issues.is_empty() && result.discs.is_empty());
}

#[test]
fn a_missing_folder_is_reported_and_the_rest_still_searched() {
    let dir = library(&[("a.mp4", b"abc"), ("b.mp4", b"abc")]);
    let (missing, file) = (dir.path().join("missing"), dir.path().join("a.mp4"));
    let result = run(&[&missing, &file, dir.path()], ScanMode::Quick);
    assert_eq!(result.issues.len(), 2);
    assert_eq!(result.groups.len(), 1);
}

#[test]
fn the_same_file_under_two_names_is_no_duplicate() {
    let dir = library(&[("a.mp4", b"abc")]);
    fs::hard_link(dir.path().join("a.mp4"), dir.path().join("b.mp4")).unwrap();
    assert!(run(&[dir.path()], ScanMode::Full).groups.is_empty());
    fs::write(dir.path().join("c.mp4"), b"abc").unwrap();
    assert_eq!(
        names(&run(&[dir.path()], ScanMode::Full)),
        [["a.mp4", "c.mp4"]]
    );
}

#[test]
fn deleted_files_and_links_are_left_out() {
    let dir = library(&[
        ("lib/a.mp4", b"abc"),
        ("lib/$RECYCLE.BIN/b.mp4", b"abc"),
        ("c.mp4", b"abc"),
    ]);
    let lib = dir.path().join("lib");
    let bin = Command::new("attrib")
        .args(["+h", "+s"])
        .arg(lib.join("$RECYCLE.BIN"))
        .status();
    assert!(bin.unwrap().success());
    let link = Command::new("cmd")
        .args(["/c", "mklink", "/j"])
        .args([lib.join("link"), dir.path().to_owned()])
        .output();
    assert!(link.unwrap().status.success());
    let result = run(&[&lib], ScanMode::Quick);
    fs::remove_dir(lib.join("link")).unwrap();
    assert_eq!((result.files_scanned, result.groups.len()), (1, 0));
}

#[test]
fn typescript_is_no_recording() {
    let packet = |fill: u8| {
        let mut packet = [fill; 188];
        packet[0] = 0x47;
        packet
    };
    let recording = packet(1).repeat(20);
    let dir = library(&[
        ("a.ts", b"export const a = 1;"),
        ("b.ts", b"export const a = 1;"),
        ("tv.ts", &recording),
        ("copy of tv.ts", &recording),
    ]);
    let result = run(&[dir.path()], ScanMode::Quick);
    assert_eq!(names(&result), [["copy of tv.ts", "tv.ts"]]);
    assert_eq!(result.files_scanned, 2);
}

#[test]
fn can_be_cancelled_at_any_point() {
    let big = vec![1; 5_000_000];
    let dir = library(&[
        ("1.mp4", &big),
        ("2.mp4", &big),
        ("3.mp4", b"a"),
        ("4.mp4", b"a"),
    ]);
    let roots = [dir.path().to_str().unwrap().to_owned()];
    for phase in [Phase::Looking, Phase::Sampling, Phase::Comparing] {
        let cancel = AtomicBool::new(false);
        let mut after = 0;
        let result = scan(&roots, ScanMode::Full, &cancel, |progress| {
            after += usize::from(cancel.load(Ordering::Relaxed));
            cancel.fetch_or(progress.phase == phase, Ordering::Relaxed);
        });
        assert!(result.cancelled && result.groups.is_empty());
        assert_eq!(after, 0, "went on after {phase:?}");
    }
    // What was compared until then is kept.
    let cancel = AtomicBool::new(false);
    let result = scan(&roots, ScanMode::Full, &cancel, |progress| {
        let on_small_ones = progress.phase == Phase::Comparing && progress.files == 2;
        cancel.fetch_or(on_small_ones, Ordering::Relaxed);
    });
    assert_eq!(
        names(&result),
        [["1.mp4", "2.mp4"], ["3.mp4", "4.mp4"]][..1]
    );
}

#[test]
fn files_that_change_meanwhile_are_reported() {
    let dir = library(&[("a.mp4", b"abc"), ("b.mp4", b"abc"), ("c.mp4", b"abc")]);
    let roots = [dir.path().to_str().unwrap().to_owned()];
    let result = scan(
        &roots,
        ScanMode::Quick,
        &AtomicBool::new(false),
        |progress| {
            if progress.phase == Phase::Sampling && progress.path.ends_with("b.mp4") {
                let file = File::options().write(true).open(progress.path).unwrap();
                let date = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
                file.set_times(FileTimes::new().set_modified(date)).unwrap();
            }
        },
    );
    assert_eq!(names(&result), [["a.mp4", "c.mp4"]]);
    assert_eq!(result.issues.len(), 1);
}
