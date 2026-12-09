//! Things that take a while. One runs at a time, shows how far it is and can be cancelled.

use serde::Serialize;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::ipc::Channel;
use tauri::{AppHandle, Manager};
use vidlib_fileops::stay_awake;

#[derive(Clone, Default, Serialize)]
pub struct Progress {
    pub label: &'static str,
    pub done: u64,
    /// 0 if it isn't known yet.
    pub total: u64,
    /// The numbers are bytes.
    pub bytes: bool,
    /// What it is working on.
    pub path: String,
}

#[derive(Clone)]
struct Running {
    cancel: Arc<AtomicBool>,
    /// It changes files, so the window can't just close.
    moves: bool,
    close_afterwards: bool,
}

#[derive(Default)]
pub struct Tasks(Mutex<Option<Running>>);

impl Tasks {
    pub fn cancel(&self) {
        if let Some(running) = &*self.0.lock().unwrap() {
            running.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// The window wants to close. Returns whether it has to wait until the current step is done.
    pub fn close(&self) -> bool {
        self.cancel();
        match &mut *self.0.lock().unwrap() {
            Some(running) if running.moves => {
                running.close_afterwards = true;
                true
            }
            _ => false,
        }
    }
}

pub struct Task {
    pub cancel: Arc<AtomicBool>,
    channel: Channel<Progress>,
    last: Mutex<(Instant, &'static str)>,
}

impl Task {
    /// Tell the window how far it is, but not more often than anyone can read.
    pub fn report(&self, progress: Progress) {
        let mut last = self.last.lock().unwrap();
        let is_new = last.1 != progress.label;
        if is_new || last.0.elapsed() > Duration::from_millis(60) {
            *last = (Instant::now(), progress.label);
            let _ = self.channel.send(progress);
        }
    }
}

/// Run something in the background. `moves` says whether it changes files.
pub async fn run<T: Send + 'static>(
    app: AppHandle,
    moves: bool,
    channel: Channel<Progress>,
    work: impl FnOnce(&Task) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let tasks = app.state::<Tasks>();
        let mut running = tasks.0.lock().unwrap();
        if running.is_some() {
            return Err("Something else is still running.".into());
        }
        *running = Some(Running {
            cancel: cancel.clone(),
            moves,
            close_afterwards: false,
        });
    }
    let task = Task {
        cancel,
        channel,
        last: Mutex::new((Instant::now(), "")),
    };
    let result = tauri::async_runtime::spawn_blocking(move || {
        stay_awake(true);
        let result = catch_unwind(AssertUnwindSafe(|| work(&task)));
        stay_awake(false);
        result.unwrap_or_else(|_| Err("This stopped because of a mistake in the app.".into()))
    })
    .await;
    let finished = app.state::<Tasks>().0.lock().unwrap().take();
    if finished.is_some_and(|running| running.close_afterwards) {
        app.exit(0);
    }
    result.map_err(|error| error.to_string())?
}
