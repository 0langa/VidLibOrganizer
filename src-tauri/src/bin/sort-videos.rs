//! The terminal app: a prompt in a folder and a few commands.

use std::io::{self, IsTerminal, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use std::{env, fs, mem, ptr, thread};
use vidlib_fileops::stay_awake;
use vidlib_sort::{
    true_name, Cache, Error, Group, Library, Step, Watch, DUPLICATE_PREFIX, SHORT_PREFIX,
};
use windows_sys::Win32::Foundation::{
    GetLastError, SetLastError, ERROR_OPERATION_ABORTED, FILETIME, SYSTEMTIME,
};
use windows_sys::Win32::System::Console::{
    GetStdHandle, ReadConsoleW, SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_C_EVENT,
    STD_INPUT_HANDLE,
};
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

#[path = "sort-videos/path_variable.rs"]
mod path_variable;

const HELP: &str = r#"Sorts the videos in a folder and everything below it. Each one is renamed to
<its folder's name><number>, longest first, and every folder is numbered on its
own. Everything that isn't a video goes into "other-files".

Short videos go into a "short-videos-<folder>" subfolder. You type how many
seconds count as short. Enter takes the number from last time, 30 to begin with.

Videos that look the same are duplicates. You choose what happens to them:
  Delete  Keeps the best copy, the rest go to the Recycle Bin. Ones it isn't
          sure about are moved instead.
  Move    Puts them into a "duplicate-videos-<folder>" subfolder, named
          <set>-<copy>, best copy first: 1-1, 1-2, 2-1, 2-2. Delete the ones you
          don't want. When one of a set is left, the next run puts it back.

Needs ffmpeg.

    sort-videos            opens a menu in the folder you're in
    sort-videos <folder>   opens it in that folder

These start right away in the folder you're in and don't ask anything:
    sort-videos --quick    sorts and renames
    sort-videos -y         also moves duplicates
    sort-videos --delete   also deletes duplicates
    sort-videos --undo     puts everything from the last run back
"#;

const MENU: &str = "
In this folder and everything below it:
  1  Sort and rename
  2  Sort, rename and look for duplicates (takes longer)
  3  Undo the last run started here

Getting around:
  ls           Show the folders here
  cd <folder>  Go into one, the first letters are enough. cd .. goes up.
  Ctrl+C       Cancel what's running
  Enter        Show this again
  q            Quit";

/// Ctrl+C was pressed.
static CANCEL: AtomicBool = AtomicBool::new(false);
/// Files are being moved right now.
static MOVING: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Ask,
    Move,
    Delete,
}

enum Stop {
    Cancelled,
    EndOfInput,
    Failed(Error),
}

impl From<Error> for Stop {
    fn from(error: Error) -> Self {
        match error {
            Error::Cancelled => Self::Cancelled,
            error => Self::Failed(error),
        }
    }
}

type Result<T> = std::result::Result<T, Stop>;

// --- typing -----------------------------------------------------------------

unsafe extern "system" fn on_ctrl(event: u32) -> i32 {
    CANCEL.store(true, Ordering::Relaxed);
    if event == CTRL_C_EVENT || event == CTRL_BREAK_EVENT {
        return 1;
    }
    // The window is being closed. Windows waits 5 seconds, enough to finish this folder.
    for _ in 0..90 {
        if !MOVING.load(Ordering::Relaxed) {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    0
}

fn read_line(question: &str) -> Result<String> {
    print!("{question}");
    let _ = io::stdout().flush();
    if io::stdin().is_terminal() {
        return read_from_terminal();
    }
    let mut line = String::new();
    match io::stdin().read_line(&mut line) {
        Ok(count) if count > 0 => Ok(line.trim().to_owned()),
        _ => Err(Stop::EndOfInput),
    }
}

/// Rust's own way to read a line goes on reading after Ctrl+C.
fn read_from_terminal() -> Result<String> {
    const CTRL_Z: u16 = 26;
    let mut text: Vec<u16> = Vec::new();
    while text.last() != Some(&u16::from(b'\n')) {
        let mut buffer = [0u16; 4096];
        let mut count = 0;
        let (worked, error) = unsafe {
            SetLastError(0);
            let input = GetStdHandle(STD_INPUT_HANDLE);
            let start = buffer.as_mut_ptr().cast();
            let worked = ReadConsoleW(input, start, buffer.len() as u32, &mut count, ptr::null());
            (worked != 0, GetLastError())
        };
        if error == ERROR_OPERATION_ABORTED {
            // Wait for on_ctrl, or it would cancel what comes next.
            for _ in 0..200 {
                if CANCEL.load(Ordering::Relaxed) {
                    break;
                }
                thread::sleep(Duration::from_millis(1));
            }
            return Err(Stop::Cancelled);
        }
        if !worked || count == 0 || text.is_empty() && buffer[0] == CTRL_Z {
            return Err(Stop::EndOfInput);
        }
        text.extend(&buffer[..count as usize]);
    }
    Ok(String::from_utf16_lossy(&text).trim().to_owned())
}

fn ask(question: &str, answers: &[&str]) -> Result<String> {
    loop {
        let answer = read_line(question)?.to_lowercase();
        if answers.contains(&answer.as_str()) {
            return Ok(answer);
        }
    }
}

fn ask_seconds(default: f64) -> Result<f64> {
    let question = format!("Short videos: under how many seconds? [Enter = {default}, 0 = none] ");
    loop {
        let answer = read_line(&question)?.replace(',', ".");
        if answer.is_empty() {
            return Ok(default);
        }
        let is_number = answer.starts_with(|c: char| c.is_ascii_digit())
            && answer.ends_with(|c: char| c.is_ascii_digit())
            && answer.bytes().all(|b| b.is_ascii_digit() || b == b'.');
        if let (true, Ok(seconds)) = (is_number, answer.parse()) {
            return Ok(seconds);
        }
    }
}

// --- running ----------------------------------------------------------------

fn show_progress(step: Step, done: usize, total: usize) {
    let label = match step {
        Step::Reading => "Reading lengths",
        Step::Comparing => "Comparing videos of similar length",
        Step::DoubleChecking => "Double-checking likely duplicates",
        Step::MakingSure => "Making sure",
        Step::Undoing => "Putting everything back",
        Step::Sorting => return,
    };
    print!("\r{label} {done}/{total}");
    if done == total {
        print!("\r{:60}\r", "");
    }
    let _ = io::stdout().flush();
}

/// Do something that takes a while, without the PC going to sleep.
fn awake<T>(work: impl FnOnce() -> T) -> T {
    stay_awake(true);
    let result = work();
    stay_awake(false);
    result
}

/// Do something that moves files.
fn moving<T>(work: impl FnOnce() -> T) -> T {
    MOVING.store(true, Ordering::Relaxed);
    let result = awake(work);
    MOVING.store(false, Ordering::Relaxed);
    result
}

#[derive(Default)]
struct App {
    cache: Cache,
    problems: Vec<String>,
    /// What was left alone on purpose. Unlike a problem, that is no failure.
    notes: Vec<String>,
}

impl App {
    fn show_problems(&mut self) {
        let all = [mem::take(&mut self.notes), mem::take(&mut self.problems)].concat();
        if !all.is_empty() {
            println!("\n{}", all.join("\n"));
        }
    }

    /// Take over what the library has to say.
    fn hear(&mut self, library: &mut Library) {
        self.notes.append(&mut library.notes);
        self.problems.append(&mut library.problems);
    }

    /// Sort everything once. Returns whether there are duplicates waiting to be checked.
    fn run(
        &mut self,
        root: &Path,
        mut mode: Mode,
        run: f64,
        short_seconds: f64,
        compare: bool,
    ) -> Result<bool> {
        let watch = Watch::new(&CANCEL, &show_progress);
        let check = || vidlib_sort::check(root, short_seconds, compare, &self.cache, &watch);
        let mut library = awake(check)?;
        if library.videos.is_empty() {
            // Probably the wrong folder, so leave its other files alone.
            println!("No videos here.");
            self.hear(&mut library);
            return Ok(false);
        }
        let extras = match mode {
            Mode::Move => Vec::new(),
            _ => {
                awake(|| library.make_sure(&watch))?;
                library.extras()
            }
        };
        let asked = mode == Mode::Ask;
        if asked {
            let groups = library.plan(true);
            if groups.is_empty() && extras.is_empty() {
                let waiting = library.any_waiting();
                if !(waiting && compare) {
                    println!("Nothing to do.");
                }
                self.hear(&mut library);
                return Ok(waiting);
            }
            let extras: Vec<usize> = extras.iter().map(|pair| pair.0).collect();
            match ask_mode(&library, &groups, &extras)? {
                Some(chosen) => mode = chosen,
                None => return Ok(false),
            }
        }
        if mode == Mode::Delete && !asked {
            let extras = extras.iter().map(|pair| pair.0);
            if let Some(warning) = library.delete_warning(extras) {
                println!("{warning}");
            }
        }
        let extras = if mode == Mode::Delete {
            &extras[..]
        } else {
            &[]
        };
        let sorted = moving(|| library.sort(run, extras, true, &watch));
        self.hear(&mut library);
        Ok(sorted? || library.any_waiting())
    }

    fn sort_here(&mut self, root: &Path, short_seconds: f64, compare: bool) -> Result<()> {
        let run = vidlib_sort::now();
        if self.run(root, Mode::Ask, run, short_seconds, compare)? && compare {
            self.show_problems();
            read_line(&format!(
                "\nNow check the {DUPLICATE_PREFIX}... folders and delete the copies you don't want.\n\
                 Then press Enter here: the last one of each set goes back and everything is renumbered.\n\
                 Not now? Press Enter anyway. The rest stays there until you pick 1 or 2 again.\n"
            ))?;
            self.run(root, Mode::Move, run, short_seconds, true)?;
        }
        Ok(())
    }

    fn undo(&mut self, root: &Path, ask_first: bool) -> Result<()> {
        let last = vidlib_sort::look_around(root, &mut self.problems);
        self.show_problems();
        let Some(last) = last? else {
            println!("Nothing to undo here.");
            return Ok(());
        };
        let started_in = last.started_in.display();
        if last.started_in != root {
            println!("The last run that changed something here was started in {started_in}. Undo it there.");
            return Ok(());
        }
        let missing = vidlib_sort::missing_folders(root, last.run);
        if !missing.is_empty() {
            println!("These folders aren't there any more:");
            for folder in missing {
                println!("    {}", folder.display());
            }
            println!(
                "If you moved or renamed them, put them back first, or the old names are lost."
            );
            if !ask_first {
                let how =
                    "Nothing was undone. To undo the rest anyway, start sort-videos and type 3.";
                return Err(Error::Stop(how.into()).into());
            }
        }
        let question = format!(
            "Put everything back the way it was before the run on {}? [y/n] ",
            local_time(last.run)
        );
        if ask_first && ask(&question, &["y", "n"])? == "n" {
            return Ok(());
        }
        let watch = Watch::new(&CANCEL, &show_progress);
        self.problems = moving(|| vidlib_sort::undo(root, last.run, &watch))?;
        Ok(())
    }
}

/// Show what would happen. Returns what to do, or None to cancel.
fn ask_mode(library: &Library, groups: &[Group], extras: &[usize]) -> Result<Option<Mode>> {
    let all = library.summary(groups);
    let aside = if all.aside > 0 {
        let (videos, sets) = (all.aside, all.sets);
        format!("Move {videos} videos ({sets} sets) into {DUPLICATE_PREFIX}... folders")
    } else {
        format!("Leave them in the {DUPLICATE_PREFIX}... folders")
    };
    println!("{:6} videos get a new name", all.renamed);
    if library.short_seconds > 0.0 {
        let seconds = library.short_seconds;
        println!(
            "{:6} of them go into {SHORT_PREFIX}... folders (under {seconds} seconds)",
            all.to_short
        );
    }
    if all.out_of_short > 0 {
        println!(
            "{:6} of them come back out of {SHORT_PREFIX}... folders",
            all.out_of_short
        );
    }
    if all.out_of_duplicates > 0 {
        let back = all.out_of_duplicates;
        println!("{back:6} of them come back from {DUPLICATE_PREFIX}... folders, as the last of their set");
    }
    println!(
        "{:6} other files go into {}",
        all.other,
        vidlib_sort::OTHER_DIR
    );
    if extras.is_empty() {
        if all.aside > 0 {
            println!("Duplicates: {aside}, so you can check them");
        }
        let go = ask("Go? [y/n] ", &["y", "n"])? == "y";
        return Ok(go.then_some(Mode::Move));
    }
    let bytes: u64 = extras.iter().map(|&v| library.videos[v].size).sum();
    println!(
        "\nWhat about the duplicates?\n  \
           1  Delete {} extra copies ({:.1} GB, to the Recycle Bin) and keep the best ones.\n     \
              Any it isn't sure about are moved instead, so you can check them.\n  \
           2  {aside}, so you can check them.\n  \
           n  Cancel, change nothing.",
        extras.len(),
        bytes as f64 / 1e9
    );
    if let Some(warning) = library.delete_warning(extras.iter().copied()) {
        println!("{warning}");
    }
    Ok(
        match ask("Your choice? [1/2/n] ", &["1", "2", "n"])?.as_str() {
            "1" => Some(Mode::Delete),
            "2" => Some(Mode::Move),
            _ => None,
        },
    )
}

/// "08.12. at 23:10"
fn local_time(seconds: f64) -> String {
    let ticks = (seconds * 1e7) as u64 + 116_444_736_000_000_000;
    let time = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let (mut utc, mut local): (SYSTEMTIME, SYSTEMTIME) = unsafe { mem::zeroed() };
    unsafe {
        FileTimeToSystemTime(&time, &mut utc);
        SystemTimeToTzSpecificLocalTime(ptr::null(), &utc, &mut local);
    }
    let (day, month, hour, minute) = (local.wDay, local.wMonth, local.wHour, local.wMinute);
    format!("{day:02}.{month:02}. at {hour:02}:{minute:02}")
}

// --- getting around ---------------------------------------------------------

/// The names of the folders in here, and the number of videos.
fn list_folder(here: &Path) -> Result<(Vec<String>, usize)> {
    use std::os::windows::fs::MetadataExt;
    let entries = fs::read_dir(here).map_err(|error| Error::at(here, error))?;
    let (mut folders, mut videos) = (Vec::new(), 0);
    for entry in entries.flatten() {
        let hidden = |metadata: fs::Metadata| metadata.file_attributes() & vidlib_sort::HIDDEN != 0;
        if entry.metadata().map_or(true, hidden) {
            continue;
        }
        if entry.path().is_dir() {
            folders.push(entry.file_name().to_string_lossy().into_owned());
        } else {
            videos += usize::from(vidlib_engine::is_video_name(&entry.path()));
        }
    }
    folders.sort_by_cached_key(|name| vidlib_sort::natural(name));
    Ok((folders, videos))
}

/// What a typed name or path means when you are here.
fn full_path(here: &Path, text: &str) -> PathBuf {
    // A folder dragged into the window comes in quotes.
    let mut text = text.trim_matches([' ', '"', '\'']).to_owned();
    if text.len() == 2 && text.ends_with(':') {
        text.push('\\');
    }
    let home = env::var("USERPROFILE").unwrap_or_default();
    let below_home = text
        .strip_prefix('~')
        .filter(|rest| rest.is_empty() || rest.starts_with(['\\', '/']));
    if let Some(rest) = below_home {
        text = home + rest;
    }
    let path = std::path::absolute(here.join(text)).unwrap_or(here.to_owned());
    path.components().collect()
}

fn change_folder(here: &Path, text: &str) -> Result<PathBuf> {
    let path = full_path(here, text);
    if path.is_dir() {
        return Ok(true_name(path));
    }
    let above = path.parent().unwrap_or(here);
    let start = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();
    let (folders, _) = list_folder(above)?;
    let find = |fits: &dyn Fn(&str) -> bool| -> Vec<String> {
        let fitting = folders.iter().filter(|name| fits(&name.to_lowercase()));
        fitting.cloned().collect()
    };
    let mut names = find(&|name| name.starts_with(&start));
    if names.is_empty() {
        names = find(&|name| name.contains(&start));
    }
    match &names[..] {
        [name] => return Ok(above.join(name)),
        [] => println!("No such folder: {text}"),
        _ => println!("Which one? {}", names.join(", ")),
    }
    Ok(here.to_owned())
}

/// The folder in "cd folder", "cd..", "CD /d D:\folder" and the like.
fn after_cd(line: &str) -> Option<&str> {
    let is_cd = line.get(..2)?.eq_ignore_ascii_case("cd");
    let rest = line.get(2..).filter(|_| is_cd)?;
    let trimmed = rest.trim_start_matches(' ');
    let drive = trimmed
        .get(..2)
        .is_some_and(|start| start.eq_ignore_ascii_case("/d"));
    let rest = if drive && trimmed.len() < rest.len() {
        &trimmed[2..]
    } else {
        rest
    };
    let ends_here = !rest.starts_with(|c: char| c.is_ascii_alphanumeric());
    ends_here.then_some(rest.trim_start())
}

impl App {
    /// Do what was typed. Returns the folder to go on in, or None to quit.
    fn command(
        &mut self,
        here: &Path,
        line: &str,
        short_seconds: &mut f64,
    ) -> Result<Option<PathBuf>> {
        let mut next = here.to_owned();
        match line.to_lowercase().as_str() {
            "" => println!("{MENU}"),
            "q" | "quit" | "exit" => return Ok(None),
            "ls" | "dir" => {
                let (folders, videos) = list_folder(here)?;
                for name in folders {
                    println!("  {name}\\");
                }
                println!("  {videos} video{}", if videos == 1 { "" } else { "s" });
            }
            "3" => self.undo(here, true)?,
            choice @ ("1" | "2") => match vidlib_sort::refusal(here) {
                Some(reason) => println!("{reason}"),
                None => {
                    let last = vidlib_sort::last_seconds(here).unwrap_or(*short_seconds);
                    *short_seconds = ask_seconds(last)?;
                    self.sort_here(here, *short_seconds, choice == "2")?;
                }
            },
            _ => {
                if let Some(folder) = after_cd(line) {
                    next = change_folder(here, folder)?;
                } else if full_path(here, line).is_dir() {
                    // Typed without cd, or dragged into the window.
                    next = change_folder(here, line)?;
                } else {
                    println!(
                        "No such command or folder: {line}\nPress Enter to see what there is."
                    );
                }
            }
        }
        Ok(Some(next))
    }

    fn console(&mut self, mut here: PathBuf) {
        let mut short_seconds = vidlib_sort::SHORT_SECONDS;
        println!("{MENU}");
        loop {
            CANCEL.store(false, Ordering::Relaxed);
            let line = match read_line(&format!("\n{}> ", here.display())) {
                Ok(line) => line,
                Err(Stop::Cancelled) => continue,
                Err(_) => return,
            };
            // After a mistake in this program, the window should stay open as well.
            let work = || self.command(&here, &line, &mut short_seconds);
            match catch_unwind(AssertUnwindSafe(work)) {
                Ok(Ok(Some(next))) => here = next,
                Ok(Ok(None)) => return,
                Ok(Err(Stop::Failed(error))) => println!("{error}"),
                Ok(Err(_)) => println!("\nStopped."),
                Err(_) => MOVING.store(false, Ordering::Relaxed),
            }
            self.show_problems();
        }
    }

    /// Run with options, without asking anything.
    fn run_once(&mut self, here: &Path, args: &[&str]) -> std::result::Result<(), String> {
        let known = ["-y", "--quick", "--delete", "--undo"];
        let has = |arg: &str| args.contains(&arg);
        if !args.iter().all(|arg| known.contains(arg)) || has("--quick") && has("--delete") {
            return Err(HELP.to_owned());
        }
        let result = if has("--undo") {
            self.undo(here, false)
        } else if let Some(reason) = vidlib_sort::refusal(here) {
            return Err(reason.to_owned());
        } else {
            let mode = if has("--delete") {
                Mode::Delete
            } else {
                Mode::Move
            };
            let last = vidlib_sort::last_seconds(here).unwrap_or(vidlib_sort::SHORT_SECONDS);
            let run = vidlib_sort::now();
            self.run(here, mode, run, last, !has("--quick")).map(|_| ())
        };
        let worked = self.problems.is_empty();
        self.show_problems();
        match result {
            Ok(()) if worked => Ok(()),
            Ok(()) => Err(String::new()),
            Err(Stop::Failed(error)) => Err(error.to_string()),
            Err(_) => Err("\nStopped.".to_owned()),
        }
    }
}

fn main() -> ExitCode {
    unsafe { SetConsoleCtrlHandler(Some(on_ctrl), 1) };
    let here = true_name(env::current_dir().unwrap_or_default());
    let args: Vec<String> = env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut app = App::default();
    let result = match args[..] {
        [] => {
            app.console(here);
            Ok(())
        }
        ["--help" | "-h" | "/?"] => {
            print!("{HELP}");
            Ok(())
        }
        // For the installer.
        ["--add-to-path"] => path_variable::change(true).map_err(|error| error.to_string()),
        ["--remove-from-path"] => path_variable::change(false).map_err(|error| error.to_string()),
        [folder] if full_path(&here, folder).is_dir() => {
            app.console(true_name(full_path(&here, folder)));
            Ok(())
        }
        _ => app.run_once(&here, &args),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            if !message.is_empty() {
                eprintln!("{message}");
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ways_to_type_cd() {
        for (line, want) in [
            ("cd", Some("")),
            ("cd ..", Some("..")),
            ("cd..", Some("..")),
            ("cd\\", Some("\\")),
            ("CD  My Party", Some("My Party")),
            ("cd /d D:\\x", Some("D:\\x")),
            ("cd /D", Some("")),
            ("cdrom", None),
            ("c", None),
            ("ü", None),
        ] {
            assert_eq!(after_cd(line), want, "{line}");
        }
    }
}
