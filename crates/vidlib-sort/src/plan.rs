//! Looking at a folder and planning what goes where.

use crate::duplicates::{find_matches, Duplicates};
use crate::files::{recover, JOURNAL_NAME};
use crate::history;
use crate::names::*;
use crate::video::{Cache, Id, Step, Video, Watch};
use crate::{error_text, Error, Library, Result};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Hidden or system.
pub const HIDDEN: u32 = 0x2 | 0x4;
/// These also are TypeScript, so they must really contain video.
const MAYBE_CODE: [&str; 2] = [".ts", ".mts"];
/// This app's own files stay where they are.
const OWN_NAMES: [&str; 3] = [history::LOG_NAME, "sort-videos.bat", "sort-videos.exe"];

/// Moves that belong together: all of them are made, or none.
pub struct Group {
    /// (old, new)
    pub moves: Vec<(PathBuf, PathBuf)>,
    /// The duplicates in it that are set aside for checking.
    pub sets: Vec<Vec<Id>>,
}

/// How much a plan would change.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Summary {
    /// Videos that get a new name. The next three are part of them.
    pub renamed: usize,
    pub to_short: usize,
    pub out_of_short: usize,
    pub out_of_duplicates: usize,
    pub other: usize,
    /// Duplicates that are set aside for checking.
    pub aside: usize,
    pub sets: usize,
}

/// What is in a folder and everything below it.
#[derive(Default)]
struct Scan {
    videos: Vec<PathBuf>,
    /// All other files, without what is in other-files.
    others: Vec<PathBuf>,
    /// The folders in which a run was cut off.
    cut_off: Vec<PathBuf>,
    problems: Vec<String>,
    notes: Vec<String>,
}

fn scan(root: &Path, watch: &Watch) -> Result<Scan> {
    let mut found = Scan::default();
    let (mut in_cloud, mut without_folder) = (0, 0);
    let mut folders = vec![root.to_owned()];
    while let Some(here) = folders.pop() {
        watch.check()?;
        let shown = here.display();
        // A camcorder card has more than its clips, like the thumbnails in AVCHDTN.
        let is_card = name_of(&here).eq_ignore_ascii_case("AVCHD") && here.join("BDMV").is_dir();
        if is_card || vidlib_engine::is_disc(&here) {
            let disc = match is_card {
                true => Some("a camcorder card"),
                false => vidlib_engine::disc_name(&here),
            };
            if let Some(disc) = disc {
                found.notes.push(format!("Left alone, it belongs to {disc}: {shown}"));
            }
            continue;
        }
        let aside = is_duplicate_dir(&here);
        let entries = match fs::read_dir(&here) {
            Ok(entries) => entries,
            Err(error) => {
                let error = error_text(&error);
                let problem = format!("Skipped, can't open: {shown} ({error})");
                found.problems.push(problem);
                continue;
            }
        };
        let mut below = Vec::new();
        for entry in entries.flatten() {
            let (path, name) = (entry.path(), entry.file_name());
            if name == JOURNAL_NAME {
                found.cut_off.push(here.clone());
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            // Links could lead anywhere, even back up.
            if metadata.file_attributes() & HIDDEN != 0 || metadata.is_symlink() {
                continue;
            }
            if path.to_str().is_none() {
                let problem = format!("Skipped, has a broken name: {}", path.display());
                found.problems.push(problem);
            } else if metadata.is_dir() {
                if !aside && !(same(&here, root) && is_other_dir(&path)) {
                    below.push(path);
                }
            } else if OWN_NAMES.contains(&name_of(&path).to_lowercase().as_str())
                || vidlib_engine::is_mac_shadow(&name)
            {
                continue;
            } else if !vidlib_engine::is_video_name(&path) {
                if !aside {
                    found.others.push(path);
                }
            } else if name_of(&here).is_empty() {
                without_folder += 1; // a drive like D:\ has no name to give
            } else {
                in_cloud += usize::from(vidlib_engine::is_in_cloud(&metadata));
                found.videos.push(path);
            }
        }
        folders.extend(below.into_iter().rev());
    }
    if in_cloud > 0 {
        return Err(Error::Stop(format!(
            "{in_cloud} videos here are only in the cloud, and checking them would download all \
             of them. If you want that, right-click the folder in Explorer, choose \"Always keep \
             on this device\" and wait until they are there."
        )));
    }
    if without_folder > 0 {
        let root = root.display();
        found.notes.push(format!(
            "Left alone: {without_folder} videos directly on {root}. Videos are named after their \
             folder, so put them into one."
        ));
    }
    Ok(found)
}

/// Look at a folder and everything below it, without changing anything.
pub fn check(
    root: &Path,
    short_seconds: f64,
    compare: bool,
    cache: &Cache,
    watch: &Watch,
) -> Result<Library> {
    let mut library = Library {
        root: root.to_owned(),
        short_seconds,
        videos: Vec::new(),
        homes: Vec::new(),
        others: Vec::new(),
        duplicates: Duplicates::default(),
        problems: Vec::new(),
        notes: Vec::new(),
    };
    let problems = &mut library.problems;
    for folder in root.ancestors() {
        recover(folder, problems)?;
    }
    let mut found = scan(root, watch)?;
    if !found.cut_off.is_empty() {
        for folder in &found.cut_off {
            recover(folder, problems)?;
        }
        found = scan(root, watch)?;
    }
    problems.append(&mut found.problems);
    library.notes = found.notes;
    library.others = found.others;
    let paths = found.videos;
    let videos = watch.in_parallel(Step::Reading, &paths, |path| {
        Video::read(path, cache, watch)
    })?;
    let mut home_of: HashMap<String, usize> = HashMap::new();
    for (path, video) in paths.into_iter().zip(videos) {
        let mut video = match video {
            Ok(video) => video,
            Err(error) => {
                let error = error_text(&error);
                problems.push(format!("Skipped, can't read: {} ({error})", path.display()));
                continue;
            }
        };
        let suffix = suffix_of(&path).to_lowercase();
        let maybe_code = MAYBE_CODE.contains(&suffix.as_str()) && !video.found.has_video;
        if maybe_code && vidlib_engine::is_code(&path) {
            if !video.aside {
                library.others.push(path);
            }
            continue;
        }
        if video.found.length.is_none() {
            problems.push(format!("Length unreadable: {}", path.display()));
        }
        video.is_short = video
            .found
            .length
            .is_some_and(|length| length < short_seconds);
        // What is in a folder's short-videos folder belongs to that folder.
        if !same(&video.folder, root) {
            let above = parent_of(&video.folder).to_owned();
            if same(&video.folder, &short_dir(&above)) {
                video.folder = above;
            }
        }
        let home = *home_of.entry(key(&video.folder)).or_insert_with(|| {
            library.homes.push((video.folder.clone(), Vec::new()));
            library.homes.len() - 1
        });
        library.homes[home].1.push(library.videos.len());
        library.videos.push(video);
    }

    let mut decided = Duplicates::default();
    let homes = library.homes.iter().map(|(folder, _)| folder.as_path());
    for entry in history::of(homes) {
        for set in entry.ids() {
            for &id in &set {
                let others: HashSet<Id> = set.iter().copied().filter(|&o| o != id).collect();
                decided.partners.entry(id).or_default().extend(&others);
                decided.last_set.insert(id, others);
            }
        }
    }
    if compare {
        let pools: Vec<_> = library
            .homes
            .iter()
            .map(|(_, videos)| videos.clone())
            .collect();
        decided.matches = find_matches(&library.videos, &pools, watch)?;
    }
    library.duplicates = decided;
    library.update_waiting();
    Ok(library)
}

impl Library {
    fn longest_first(&self, v: usize) -> impl Ord {
        let video = &self.videos[v];
        let length = (video.length() * 1e6).round() as i64;
        (
            -length,
            video.found.length.is_none(),
            natural(&name_of(&video.path)),
        )
    }

    /// The moves for one folder and its subfolders made by this app.
    fn plan_home(
        &self,
        home: &Path,
        videos: &[usize],
        sets: &[Vec<usize>],
    ) -> Vec<(PathBuf, PathBuf)> {
        let mut moves = Vec::new();
        if !sets.is_empty() {
            // Sets from earlier runs keep their numbers, so a half-finished check isn't shuffled.
            let target = duplicate_dir(home);
            let start = name_of(&target);
            let used = |name: String| -> Option<u64> {
                let rest = name.to_lowercase();
                let rest = rest.strip_prefix(&start.to_lowercase())?;
                rest.split_once('-')?.0.parse().ok()
            };
            let names = fs::read_dir(&target).into_iter().flatten().flatten();
            let last = names.filter_map(|entry| used(name_of(&entry.path()))).max();
            for (number, copies) in (last.unwrap_or(0) + 1..).zip(sets) {
                for (copy, &v) in (1..).zip(copies) {
                    let old = &self.videos[v].path;
                    let name = format!("{start}{number}-{copy}{}", suffix_of(old));
                    moves.push((old.clone(), target.join(name)));
                }
            }
        }

        let set_aside: HashSet<usize> = sets.iter().flatten().copied().collect();
        let stays = |v: &usize| {
            let video = &self.videos[*v];
            !set_aside.contains(v) && !video.waiting && !video.gone
        };
        let staying: Vec<usize> = videos.iter().copied().filter(stays).collect();
        let is_short = |v: &usize| self.videos[*v].is_short;
        let short_home = short_dir(home);
        let wanted = if same(&short_home, home) {
            vec![(home, staying)]
        } else {
            let (short, normal) = staying.into_iter().partition(is_short);
            vec![(home, normal), (&short_home, short)]
        };
        for (folder, mut videos) in wanted {
            videos.sort_by_cached_key(|&v| self.longest_first(v));
            for (number, v) in (1..).zip(videos) {
                let old = &self.videos[v].path;
                let name = format!("{}{number}{}", name_of(folder), suffix_of(old));
                if !same(parent_of(old), folder) || name_of(old) != name {
                    moves.push((old.clone(), folder.join(name)));
                }
            }
        }
        moves
    }

    /// What has to be moved and renamed. With `set_aside`, duplicates go into duplicate-videos
    /// folders. Without it, they are sorted like all others.
    pub fn plan(&self, set_aside: bool) -> Vec<Group> {
        let other_dir = self.root.join(OTHER_DIR);
        let names = fs::read_dir(&other_dir).into_iter().flatten().flatten();
        let mut taken: HashSet<String> = names.map(|e| name_of(&e.path()).to_lowercase()).collect();
        let mut groups = Vec::new();
        let mut numbers: HashMap<String, usize> = HashMap::new(); // the next one for each name
        for path in &self.others {
            let mut name = name_of(path);
            let number = numbers.entry(name.to_lowercase()).or_insert(2);
            while !taken.insert(name.to_lowercase()) {
                let stem = path.file_stem().unwrap_or_default().to_string_lossy();
                name = format!("{stem} ({number}){}", suffix_of(path));
                *number += 1;
            }
            groups.push(Group {
                moves: vec![(path.clone(), other_dir.join(name))],
                sets: Vec::new(),
            });
        }

        let mut sets_in: HashMap<&Path, Vec<Vec<usize>>> = HashMap::new();
        if set_aside {
            for set in self.sets_to_move() {
                let home = self.videos[set[0]].folder.as_path();
                sets_in.entry(home).or_default().push(set);
            }
        }
        for (home, videos) in &self.homes {
            let mut sets = sets_in.remove(home.as_path()).unwrap_or_default();
            sets.sort_by_cached_key(|set| set.iter().map(|&v| self.longest_first(v)).min());
            let moves = self.plan_home(home, videos, &sets);
            if !moves.is_empty() {
                let ids = |set: &Vec<usize>| set.iter().map(|&v| self.videos[v].id).collect();
                groups.push(Group {
                    moves,
                    sets: sets.iter().map(ids).collect(),
                });
            }
        }
        groups
    }

    pub fn summary(&self, groups: &[Group]) -> Summary {
        let mut summary = Summary::default();
        let other_dir = self.root.join(OTHER_DIR);
        for group in groups {
            summary.aside += group.sets.iter().map(Vec::len).sum::<usize>();
            summary.sets += group.sets.len();
            for (old, new) in &group.moves {
                let (old, new) = (parent_of(old), parent_of(new));
                let short = short_dir(new);
                summary.renamed += 1;
                summary.other += usize::from(same(new, &other_dir));
                summary.to_short += usize::from(!same(old, new) && is_short_dir(new));
                summary.out_of_short += usize::from(same(old, &short) && !same(&short, new));
                summary.out_of_duplicates += usize::from(is_duplicate_dir(old));
            }
        }
        summary.renamed -= summary.other + summary.aside;
        summary
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discs_and_camcorder_cards_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let names = [
            r"Trip\PRIVATE\AVCHD\BDMV\STREAM\00001.MTS",
            r"Trip\PRIVATE\AVCHD\AVCHDTN\THUMB.TDT",
            r"Trip\clip.mp4",
            r"Film\VIDEO_TS\VTS_01_1.VOB",
            r"Film\AUDIO_TS\empty",
        ];
        for name in names {
            let path = dir.path().join(name);
            fs::create_dir_all(parent_of(&path)).unwrap();
            fs::write(path, "x").unwrap();
        }
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let found = scan(dir.path(), &Watch::new(&cancel, &|_, _, _| {})).unwrap();
        assert_eq!(found.videos, [dir.path().join(r"Trip\clip.mp4")]);
        assert!(found.others.is_empty() && found.problems.is_empty());
        let notes = found.notes.join("\n");
        assert_eq!(found.notes.len(), 2, "{notes}");
        assert!(notes.contains(r"a camcorder card: ") && notes.contains(r"PRIVATE\AVCHD"));
    }
}
