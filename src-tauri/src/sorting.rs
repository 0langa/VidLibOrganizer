//! The Sort & rename page.

use crate::task::{run, Progress, Task};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tauri::ipc::{Channel, Response};
use tauri::{AppHandle, Manager, State};
use vidlib_sort::{Cache, Error, Library, Pair, Set, Step, Summary, Watch};

const MOVES_PER_PAGE: usize = 200;

#[derive(Default)]
pub struct Sorting {
    cache: Arc<Cache>,
    /// What the last check found.
    checked: Mutex<Option<Checked>>,
    pictures: Arc<Pictures>,
}

/// ffmpeg keeps a video open while it makes a picture, so it can't be moved meanwhile.
#[derive(Default)]
struct Pictures {
    running: AtomicUsize,
    cancel: AtomicBool,
}

impl Pictures {
    fn stop(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        while self.running.load(Ordering::SeqCst) > 0 {
            thread::sleep(Duration::from_millis(5));
        }
        self.cancel.store(false, Ordering::SeqCst);
    }
}

struct Checked {
    library: Library,
    sets: Vec<Set>,
}

/// What is known about a folder before it is checked.
#[derive(Serialize)]
pub struct Info {
    folder: PathBuf,
    /// Why it can't be sorted.
    refusal: Option<String>,
    seconds: Option<f64>,
    undo: Option<Undo>,
    /// What happened because the last run was cut off.
    recovered: Vec<String>,
}

#[derive(Serialize)]
struct Undo {
    /// When the run started, in seconds since 1970.
    run: f64,
    started_in: PathBuf,
    here: bool,
    /// Folders that its files should be in, but that aren't there.
    missing: Vec<PathBuf>,
}

#[derive(Serialize)]
pub struct Check {
    videos: usize,
    sets: Vec<SetView>,
    problems: Vec<String>,
    /// What is left alone on purpose.
    notes: Vec<String>,
}

#[derive(Serialize)]
struct SetView {
    folder: String,
    videos: Vec<VideoView>,
}

#[derive(Serialize)]
struct VideoView {
    index: usize,
    /// As seen from the folder of the set.
    name: String,
    path: PathBuf,
    size: u64,
    length: f64,
    width: u64,
    height: u64,
    has_audio: bool,
    /// Safe to delete without looking.
    extra: bool,
}

/// What you chose for the duplicates, as indexes of videos.
#[derive(Deserialize)]
pub struct Choice {
    delete: Vec<usize>,
    /// Those that stay in each set you looked at.
    keep: Vec<Vec<usize>>,
}

#[derive(Serialize)]
pub struct Preview {
    summary: Summary,
    deleted: usize,
    deleted_bytes: u64,
    warning: Option<String>,
    /// The number of all moves, of which `moves` is a part.
    total: usize,
    moves: Vec<(String, String)>,
}

#[derive(Serialize)]
pub struct Sorted {
    cancelled: bool,
    /// It couldn't go on. Then the first problem says why.
    stopped: bool,
    problems: Vec<String>,
}

/// Run something with a watch that tells the window how far it is.
fn watched<T>(task: &Task, work: impl FnOnce(&Watch) -> T) -> T {
    let report = |step: Step, done: usize, total: usize| {
        task.report(Progress {
            label: match step {
                Step::Reading => "Reading lengths",
                Step::Comparing => "Comparing videos of similar length",
                Step::DoubleChecking => "Double-checking likely duplicates",
                Step::MakingSure => "Making sure",
                Step::Sorting => "Sorting",
                Step::Undoing => "Putting everything back",
            },
            done: done as u64,
            total: total as u64,
            ..Progress::default()
        });
    };
    work(&Watch::new(&task.cancel, &report))
}

fn view(library: &Library, set: &Set) -> SetView {
    let home = library.videos[set.videos[0]].folder.as_path();
    let video = |&index: &usize| {
        let video = &library.videos[index];
        let name = video.path.strip_prefix(home).unwrap_or(&video.path);
        VideoView {
            index,
            name: name.to_string_lossy().into_owned(),
            path: video.path.clone(),
            size: video.size,
            length: video.length(),
            width: video.found.width,
            height: video.found.height,
            has_audio: video.found.has_audio,
            extra: set.extras.contains(&index),
        }
    };
    let above = library.root.parent().unwrap_or(&library.root);
    let folder = home.strip_prefix(above).unwrap_or(home);
    SetView {
        folder: folder.to_string_lossy().into_owned(),
        videos: set.videos.iter().map(video).collect(),
    }
}

impl Checked {
    /// The videos to delete, each with the copy of it that stays.
    fn pairs(&self, delete: &[usize]) -> Result<Vec<Pair>, String> {
        let delete: HashSet<usize> = delete.iter().copied().collect();
        let mut pairs = Vec::new();
        for set in &self.sets {
            let stays = set.videos.iter().find(|v| !delete.contains(v));
            let goes = set.videos.iter().filter(|v| delete.contains(v));
            for &v in goes {
                let stays = stays.ok_or("One copy has to stay in every set.")?;
                pairs.push((v, *stays));
            }
        }
        if pairs.len() != delete.len() {
            return Err("Check the folder again first.".into());
        }
        Ok(pairs)
    }
}

#[tauri::command]
pub async fn sort_info(folder: String) -> Result<Info, String> {
    let info = move || {
        let folder = folder.trim().trim_matches('"');
        let path = std::path::absolute(folder).unwrap_or_default();
        if folder.is_empty() || !path.is_dir() {
            return Info {
                folder: folder.into(),
                refusal: (!folder.is_empty()).then(|| "There is no such folder.".into()),
                seconds: None,
                undo: None,
                recovered: Vec::new(),
            };
        }
        let folder = vidlib_sort::true_name(path.components().collect());
        let mut recovered = Vec::new();
        // Until that works, undoing would mix up names.
        let last = vidlib_sort::look_around(&folder, &mut recovered).unwrap_or_else(|error| {
            recovered.push(error.to_string());
            None
        });
        let undo = last.map(|last| Undo {
            run: last.run,
            here: last.started_in == folder,
            missing: vidlib_sort::missing_folders(&last.started_in, last.run),
            started_in: last.started_in,
        });
        Info {
            refusal: vidlib_sort::refusal(&folder).map(str::to_owned),
            seconds: vidlib_sort::last_seconds(&folder),
            undo,
            recovered,
            folder,
        }
    };
    let info = tauri::async_runtime::spawn_blocking(info).await;
    info.map_err(|error| error.to_string())
}

/// Look at a folder without changing anything. Returns None if cancelled.
#[tauri::command]
pub async fn sort_check(
    folder: PathBuf,
    seconds: f64,
    compare: bool,
    progress: Channel<Progress>,
    app: AppHandle,
) -> Result<Option<Check>, String> {
    let sorting = app.state::<Sorting>();
    *sorting.checked.lock().unwrap() = None;
    let cache = sorting.cache.clone();
    let checked = run(app.clone(), false, progress, move |task| {
        if let Some(reason) = vidlib_sort::refusal(&folder) {
            return Err(reason.into());
        }
        let library = watched(task, |watch| {
            let mut library = vidlib_sort::check(&folder, seconds, compare, &cache, watch)?;
            library.make_sure(watch)?;
            Ok(library)
        });
        match library {
            Ok(library) => Ok(Some(Checked {
                sets: if compare { library.sets() } else { Vec::new() },
                library,
            })),
            Err(Error::Cancelled) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    })
    .await?;
    let Some(mut checked) = checked else {
        return Ok(None);
    };
    let check = Check {
        videos: checked.library.videos.len(),
        sets: checked
            .sets
            .iter()
            .map(|set| view(&checked.library, set))
            .collect(),
        problems: std::mem::take(&mut checked.library.problems),
        notes: std::mem::take(&mut checked.library.notes),
    };
    *sorting.checked.lock().unwrap() = Some(checked);
    Ok(Some(check))
}

/// What would change with this choice, and a page of the new names.
#[tauri::command]
pub fn sort_preview(
    choice: Choice,
    start: usize,
    sorting: State<'_, Sorting>,
) -> Result<Preview, String> {
    let mut checked = sorting.checked.lock().unwrap();
    let checked = checked.as_mut().ok_or("Check the folder again first.")?;
    checked.pairs(&choice.delete)?;
    let library = &mut checked.library;
    let groups = library.preview(&choice.delete, &choice.keep.concat());
    let root = library.root.clone();
    let relative = |path: &Path| {
        let path = path.strip_prefix(&root).unwrap_or(path);
        path.to_string_lossy().into_owned()
    };
    let moves = groups.iter().flat_map(|group| &group.moves);
    Ok(Preview {
        summary: library.summary(&groups),
        deleted: choice.delete.len(),
        deleted_bytes: choice.delete.iter().map(|&v| library.videos[v].size).sum(),
        warning: library.delete_warning(choice.delete.iter().copied()),
        total: moves.clone().count(),
        moves: moves
            .skip(start)
            .take(MOVES_PER_PAGE)
            .map(|(old, new)| (relative(old), relative(new)))
            .collect(),
    })
}

/// A picture of a video at three moments, which are the same for all copies in its set.
#[tauri::command]
pub async fn sort_picture(video: usize, app: AppHandle) -> Result<Response, String> {
    let picture = move || {
        let sorting = app.state::<Sorting>();
        sorting.pictures.running.fetch_add(1, Ordering::SeqCst);
        let picture = sorting.picture(video).unwrap_or_default();
        sorting.pictures.running.fetch_sub(1, Ordering::SeqCst);
        picture
    };
    let picture = tauri::async_runtime::spawn_blocking(picture).await;
    Ok(Response::new(picture.map_err(|error| error.to_string())?))
}

impl Sorting {
    fn picture(&self, video: usize) -> Option<Vec<u8>> {
        let (path, moments) = {
            let checked = self.checked.lock().unwrap();
            let checked = checked.as_ref()?;
            let set = checked
                .sets
                .iter()
                .find(|set| set.videos.contains(&video))?;
            let moments = checked.library.moments(&set.videos, 3);
            (checked.library.videos[video].path.clone(), moments)
        };
        let cancel = &self.pictures.cancel;
        (!moments.is_empty()).then(|| vidlib_sort::film_strip(&path, &moments, 108, cancel))
    }
}

/// Delete, move and rename, the way the preview shows it.
#[tauri::command]
pub async fn sort_start(
    folder: PathBuf,
    choice: Choice,
    progress: Channel<Progress>,
    app: AppHandle,
) -> Result<Sorted, String> {
    let sorting = app.state::<Sorting>();
    let checked = sorting.checked.lock().unwrap().take();
    let checked = checked.filter(|checked| checked.library.root == folder);
    let mut checked = checked.ok_or("Check the folder again first.")?;
    let pictures = sorting.pictures.clone();
    run(app.clone(), true, progress, move |task| {
        pictures.stop();
        let delete = checked.pairs(&choice.delete)?;
        let (library, now) = (&mut checked.library, vidlib_sort::now());
        let sorted = watched(task, |watch| {
            library.keep(now, &choice.keep)?;
            library.sort(now, &delete, false, watch)
        });
        let mut problems = std::mem::take(&mut library.problems);
        let cancelled = matches!(sorted, Err(Error::Cancelled));
        let stopped = sorted.is_err() && !cancelled;
        if let (true, Err(error)) = (stopped, sorted) {
            problems.insert(0, error.to_string());
        }
        Ok(Sorted {
            cancelled,
            stopped,
            problems,
        })
    })
    .await
}

/// Put everything back the way it was before a run that was started in this folder.
#[tauri::command]
pub async fn sort_undo(
    folder: PathBuf,
    time: f64,
    progress: Channel<Progress>,
    app: AppHandle,
) -> Result<Vec<String>, String> {
    let sorting = app.state::<Sorting>();
    *sorting.checked.lock().unwrap() = None;
    let pictures = sorting.pictures.clone();
    run(app.clone(), true, progress, move |task| {
        pictures.stop();
        // It may have been sorted in a terminal since the window looked.
        let last = vidlib_sort::last_run(&folder);
        if !last.is_some_and(|last| last.run == time && last.started_in == folder) {
            return Err("Something was sorted here since then. Choose the folder again.".into());
        }
        let problems = watched(task, |watch| vidlib_sort::undo(&folder, time, watch));
        problems.map_err(|error| error.to_string())
    })
    .await
}
