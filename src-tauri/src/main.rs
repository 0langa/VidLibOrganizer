#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod finder;
mod preferences;
mod sorting;
mod task;

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use tauri::{Emitter, Manager, State, WebviewWindow};
use vidlib_engine::{error_text, is_video_name};

/// The file that the folders of the duplicate finder are saved in.
struct Preferences(PathBuf);

#[tauri::command]
fn load_libraries(preferences: State<'_, Preferences>) -> Result<Vec<String>, String> {
    preferences::load(&preferences.0)
}

#[tauri::command]
fn save_libraries(paths: Vec<String>, preferences: State<'_, Preferences>) -> Result<(), String> {
    preferences::save(&preferences.0, paths)
}

#[tauri::command]
async fn pick_folder(
    title: String,
    start: Option<String>,
    window: WebviewWindow,
) -> Option<String> {
    let dialog = rfd::AsyncFileDialog::new();
    let mut dialog = dialog.set_parent(&window).set_title(title);
    if let Some(start) = start.filter(|start| Path::new(start).is_dir()) {
        dialog = dialog.set_directory(start);
    }
    let folder = dialog.pick_folder().await?;
    Some(folder.path().to_string_lossy().into_owned())
}

#[tauri::command]
fn cancel(tasks: State<'_, task::Tasks>) {
    tasks.cancel();
}

fn explorer(arguments: String) -> Result<(), String> {
    let started = Command::new("explorer.exe").raw_arg(arguments).spawn();
    started.map(drop).map_err(|error| error_text(&error))
}

/// Show a video in its folder.
#[tauri::command]
fn reveal_file(path: PathBuf) -> Result<(), String> {
    if !path.exists() {
        return Err("This file isn't there any more.".into());
    }
    explorer(format!("/select,\"{}\"", path.display()))
}

/// Play a video.
#[tauri::command]
fn play_video(path: PathBuf) -> Result<(), String> {
    if !is_video_name(&path) || !path.is_file() {
        return Err("This video isn't there any more.".into());
    }
    explorer(format!("\"{}\"", path.display()))
}

fn main() {
    tauri::Builder::default()
        .manage(task::Tasks::default())
        .manage(finder::Found::default())
        .manage(sorting::Sorting::default())
        .setup(|app| {
            let file = app.path().app_config_dir()?.join("libraries.json");
            app.manage(Preferences(file));
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if window.state::<task::Tasks>().close() {
                    api.prevent_close();
                    let _ = window.emit("closing", ());
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            load_libraries,
            save_libraries,
            pick_folder,
            cancel,
            reveal_file,
            play_video,
            finder::find_duplicates,
            finder::delete_warning,
            finder::remove_copies,
            finder::export_report,
            sorting::sort_info,
            sorting::sort_check,
            sorting::sort_preview,
            sorting::sort_picture,
            sorting::sort_start,
            sorting::sort_undo,
        ])
        .run(tauri::generate_context!())
        .expect("Could not start VidLibOrganizer");
}
