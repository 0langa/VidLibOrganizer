//! The duplicate finder: identical files across folders and drives.

use crate::task::{run, Progress};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tauri::ipc::Channel;
use tauri::{AppHandle, Manager, State, WebviewWindow};
use vidlib_engine::{error_text, scan, Phase, ScanMode, ScanResult};
use vidlib_fileops::{apply_actions, bin_warning, recycle, Action, ActionReport};

/// What the last scan found, without what was moved or deleted since.
#[derive(Default)]
pub struct Found(Mutex<Option<ScanResult>>);

#[tauri::command]
pub async fn find_duplicates(
    roots: Vec<String>,
    mode: ScanMode,
    progress: Channel<Progress>,
    app: AppHandle,
) -> Result<ScanResult, String> {
    let result = run(app.clone(), false, progress, move |task| {
        Ok(scan(&roots, mode, &task.cancel, |now| {
            let (label, done, total, bytes) = match now.phase {
                Phase::Looking => ("Looking for videos", now.files as u64, 0, false),
                Phase::Sampling => (
                    "Comparing samples",
                    now.files as u64,
                    now.files_total as u64,
                    false,
                ),
                Phase::Comparing => ("Comparing every byte", now.bytes, now.bytes_total, true),
            };
            task.report(Progress {
                label,
                done,
                total,
                bytes,
                path: now.path.to_owned(),
            });
        }))
    })
    .await?;
    *app.state::<Found>().0.lock().unwrap() = Some(result.clone());
    Ok(result)
}

/// What to say before deleting these, if they are too many for a Recycle Bin.
#[tauri::command]
pub fn delete_warning(paths: HashSet<String>, found: State<'_, Found>) -> Option<String> {
    let found = found.0.lock().unwrap();
    let files = found.iter().flat_map(|found| &found.groups);
    let files = files.flat_map(|group| &group.files);
    let files = files.filter(|file| paths.contains(&file.path));
    bin_warning(files.map(|file| (Path::new(&file.path), file.size)))
}

/// Delete copies, or move them to another folder.
#[tauri::command]
pub async fn remove_copies(
    paths: Vec<String>,
    destination: Option<PathBuf>,
    progress: Channel<Progress>,
    app: AppHandle,
) -> Result<ActionReport, String> {
    let found = app.state::<Found>().0.lock().unwrap().clone();
    let found = found.ok_or("Scan again first.")?;
    let report = run(app.clone(), true, progress, move |task| {
        let (label, action) = match &destination {
            Some(folder) => ("Moving", Action::MoveTo(folder)),
            None => ("Deleting", Action::Delete(&recycle)),
        };
        apply_actions(&found, &paths, action, &task.cancel, |done, total| {
            task.report(Progress {
                label,
                done,
                total,
                bytes: true,
                path: String::new(),
            });
        })
    })
    .await?;
    let done: HashSet<&String> = report.completed.iter().collect();
    if let Some(found) = &mut *app.state::<Found>().0.lock().unwrap() {
        for group in &mut found.groups {
            let files = &mut group.files;
            files.retain(|file| !done.contains(&file.path));
        }
        found.groups.retain(|group| group.files.len() > 1);
    }
    Ok(report)
}

#[tauri::command]
pub async fn export_report(
    window: WebviewWindow,
    found: State<'_, Found>,
) -> Result<Option<String>, String> {
    let json = match &*found.0.lock().unwrap() {
        Some(result) => serde_json::to_vec_pretty(result).map_err(|error| error.to_string())?,
        None => return Ok(None),
    };
    let file = rfd::AsyncFileDialog::new()
        .set_parent(&window)
        .set_title("Save the list of duplicates")
        .set_file_name("duplicates.json")
        .add_filter("JSON", &["json"])
        .save_file()
        .await;
    let Some(file) = file else {
        return Ok(None);
    };
    let path: &Path = file.path();
    std::fs::write(path, json).map_err(|error| error_text(&error))?;
    Ok(Some(path.to_string_lossy().into_owned()))
}
