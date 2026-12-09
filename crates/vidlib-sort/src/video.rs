//! Reading videos with ffprobe and ffmpeg.

use crate::names::is_duplicate_dir;
use crate::{Error, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::Read;
use std::os::windows::fs::MetadataExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use std::{fs, io};

/// Stills are compared at 32x32 pixels, in grey.
const THUMB: usize = 32;
const WORKERS: usize = 8;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// One hour in the 100 ns ticks that Windows counts in.
const HOUR: u64 = 3600 * 10_000_000;

/// Size and creation date. This survives renaming and differs between copies. Only the time
/// within the hour counts, because on FAT32 drives all dates move by an hour when the clocks
/// change.
pub type Id = (u64, u64);

pub fn id_of(metadata: &fs::Metadata) -> Id {
    (
        metadata.file_size(),
        metadata.creation_time() % HOUR * 100, // nanoseconds
    )
}

/// How to follow and stop what is running.
pub struct Watch<'a> {
    cancel: &'a AtomicBool,
    progress: &'a (dyn Fn(Step, usize, usize) + Sync),
    children: Mutex<Vec<Child>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Reading,
    Comparing,
    DoubleChecking,
    MakingSure,
    Sorting,
    Undoing,
}

impl<'a> Watch<'a> {
    /// `progress` gets the number of things done and the number there are.
    pub fn new(cancel: &'a AtomicBool, progress: &'a (dyn Fn(Step, usize, usize) + Sync)) -> Self {
        Self {
            cancel,
            progress,
            children: Mutex::new(Vec::new()),
        }
    }

    pub fn check(&self) -> Result<()> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        Ok(())
    }

    pub fn report(&self, step: Step, done: usize, total: usize) {
        (self.progress)(step, done, total);
    }

    /// Do something for each item, several at a time. When cancelled, ffmpeg is cut off.
    pub fn in_parallel<T: Sync, R: Send>(
        &self,
        step: Step,
        items: &[T],
        work: impl Fn(&T) -> R + Sync,
    ) -> Result<Vec<R>> {
        let next = AtomicUsize::new(0);
        let nothing: Vec<Option<R>> = items.iter().map(|_| None).collect();
        let results = Mutex::new((nothing, 0));
        thread::scope(|scope| {
            let workers: Vec<_> = (0..WORKERS.min(items.len()))
                .map(|_| {
                    scope.spawn(|| {
                        while self.check().is_ok() {
                            let index = next.fetch_add(1, Ordering::Relaxed);
                            let Some(item) = items.get(index) else { break };
                            let result = work(item);
                            let mut results = results.lock().unwrap();
                            results.0[index] = Some(result);
                            results.1 += 1;
                            self.report(step, results.1, items.len());
                        }
                    })
                })
                .collect();
            while workers.iter().any(|worker| !worker.is_finished()) {
                if self.check().is_err() {
                    for child in self.children.lock().unwrap().iter_mut() {
                        let _ = child.kill();
                    }
                }
                thread::sleep(Duration::from_millis(5));
            }
        });
        self.check()?;
        let (results, _) = results.into_inner().unwrap();
        Ok(results.into_iter().flatten().collect())
    }

    fn output_of(&self, program: &str, args: &[&OsStr]) -> Vec<u8> {
        let child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW) // which also keeps Ctrl+C away from it
            .spawn();
        let Ok(mut child) = child else {
            return Vec::new();
        };
        let id = child.id();
        let mut stdout = child.stdout.take().unwrap();
        self.children.lock().unwrap().push(child);
        let mut output = Vec::new();
        let _ = stdout.read_to_end(&mut output);
        let mut children = self.children.lock().unwrap();
        let index = children.iter().position(|child| child.id() == id).unwrap();
        let mut child = children.swap_remove(index);
        drop(children);
        let _ = child.wait();
        output
    }

    fn ffprobe(&self, path: &Path, args: &[&str]) -> Vec<u8> {
        let mut all: Vec<&OsStr> = vec!["-v".as_ref(), "error".as_ref()];
        all.extend(args.iter().map(OsStr::new));
        all.push(path.as_os_str());
        self.output_of("ffprobe", &all)
    }
}

pub struct Still {
    pixels: Vec<u8>,
    brightness: f64,
    contrast: f64,
}

impl Still {
    pub fn new(pixels: Vec<u8>) -> Self {
        let count = pixels.len() as f64;
        let brightness = pixels.iter().map(|&p| f64::from(p)).sum::<f64>() / count;
        let contrast = pixels
            .iter()
            .map(|&p| (f64::from(p) - brightness).abs())
            .sum::<f64>()
            / count;
        Self {
            pixels,
            brightness,
            contrast,
        }
    }

    /// How far two stills are apart per pixel, from 0 to 255.
    pub fn difference(&self, other: &Still) -> f64 {
        let pairs = self.pixels.iter().zip(&other.pixels);
        pairs.map(|(a, b)| u32::from(a.abs_diff(*b))).sum::<u32>() as f64 / self.pixels.len() as f64
    }

    pub fn is_same(&self, other: &Still, slack: f64) -> bool {
        let limit = slack * (1.0 + 0.15 * self.contrast.min(other.contrast)).min(5.0);
        (self.brightness - other.brightness).abs() <= limit && self.difference(other) <= limit
    }
}

/// What ffprobe and ffmpeg found out about a video.
#[derive(Clone, Default)]
pub struct Found {
    pub has_video: bool,
    pub has_audio: bool,
    pub width: u64,
    pub height: u64,
    pub length: Option<f64>,
    /// The second it was taken at, as bits -> the still.
    stills: Arc<Mutex<HashMap<u64, Arc<Still>>>>,
}

/// Remembers what was read, so a second pass is quick. Cameras can give several videos the same
/// size and creation date, so here the last change counts, too.
#[derive(Default)]
pub struct Cache(Mutex<HashMap<(u64, u64, u64), Found>>);

pub struct Video {
    pub path: PathBuf,
    pub size: u64,
    pub id: Id,
    pub found: Found,
    /// Stills are taken at every multiple of this many seconds. It is a power of two, so two
    /// videos of nearly the same length always have stills from the same moments.
    pub step: f64,
    /// The folder it belongs to, which isn't the one it is in if it was set aside.
    pub folder: PathBuf,
    /// It is in a duplicate-videos folder.
    pub aside: bool,
    /// In a duplicate-videos folder, the name says which set a video belongs to.
    pub set: Option<(PathBuf, String)>,
    /// Still to be checked by you.
    pub waiting: bool,
    /// You looked at it and want to keep it.
    pub kept: bool,
    pub is_short: bool,
    pub gone: bool,
}

impl Video {
    pub fn read(path: &Path, cache: &Cache, watch: &Watch) -> io::Result<Self> {
        let metadata = fs::metadata(path)?;
        let id = id_of(&metadata);
        let dates = (metadata.creation_time(), metadata.last_write_time());
        let key = (metadata.file_size(), dates.0, dates.1);
        let known = cache.0.lock().unwrap().get(&key).cloned();
        let found = known.unwrap_or_else(|| {
            let found = probe(path, watch);
            // If the length was unreadable, try again next time.
            if found.length.is_some() && watch.check().is_ok() {
                cache.0.lock().unwrap().insert(key, found.clone());
            }
            found
        });
        let parent = path.parent().unwrap_or(path);
        let aside = is_duplicate_dir(parent);
        let folder = match parent.parent() {
            Some(home) if aside => home,
            _ => parent,
        };
        Ok(Self {
            path: path.to_owned(),
            size: metadata.file_size(),
            id,
            step: match found.length {
                Some(length) if length > 0.0 => 2f64.powi((length / 5.0).log2().floor() as i32),
                _ => 0.0,
            },
            found,
            folder: folder.to_owned(),
            aside,
            set: set_number(path)
                .filter(|_| aside)
                .map(|number| (parent.to_owned(), number)),
            waiting: aside,
            kept: false,
            is_short: false,
            gone: false,
        })
    }

    /// Whether the same file is still there.
    pub fn is_unchanged(&self) -> bool {
        fs::metadata(&self.path).is_ok_and(|metadata| id_of(&metadata) == self.id)
    }

    /// The length in seconds, or 0 if it couldn't be read.
    pub fn length(&self) -> f64 {
        self.found.length.unwrap_or(0.0)
    }

    pub fn resolution(&self) -> u64 {
        self.found.width * self.found.height
    }

    pub fn still(&self, second: f64) -> Option<Arc<Still>> {
        let stills = self.found.stills.lock().unwrap();
        stills.get(&second.to_bits()).cloned()
    }

    /// How loud the sound is in each tenth of a second, for six seconds from this moment, on a
    /// logarithmic scale.
    pub fn loudness(&self, second: f64, watch: &Watch) -> Option<Vec<f64>> {
        let second = second.to_string();
        let mut args: Vec<&OsStr> = ["-v", "error", "-ss", &second, "-t", "6", "-i"]
            .map(OsStr::new)
            .to_vec();
        args.push(self.path.as_os_str());
        args.extend(
            [
                "-map", "0:a:0", "-ac", "1", "-ar", "8000", "-f", "s16le", "-",
            ]
            .map(OsStr::new),
        );
        let sound = watch.output_of("ffmpeg", &args);
        let samples: Vec<f64> = sound
            .as_chunks()
            .0
            .iter()
            .map(|bytes| f64::from(i16::from_le_bytes(*bytes)))
            .collect();
        let tenths = samples.as_chunks::<800>().0.iter();
        let level = |tenth: &[f64]| (tenth.iter().map(|s| s * s).sum::<f64>() / 800.0).sqrt();
        let levels: Vec<f64> = tenths.map(|tenth| level(tenth).max(1.0).ln()).collect();
        (levels.len() >= 30).then_some(levels)
    }

    pub fn grab_still(&self, second: f64, watch: &Watch) {
        if self.still(second).is_some() {
            return;
        }
        let second_text = second.to_string();
        let scale = format!("scale={THUMB}:{THUMB}:flags=area,format=gray");
        let mut args: Vec<&OsStr> = ["-v", "error", "-threads", "2", "-ss", &second_text, "-i"]
            .map(OsStr::new)
            .to_vec();
        args.push(self.path.as_os_str());
        args.extend(["-map", "0:V:0", "-frames:v", "1", "-vf", &scale].map(OsStr::new));
        args.extend(["-f", "rawvideo", "-"].map(OsStr::new));
        let pixels = watch.output_of("ffmpeg", &args);
        if pixels.len() == THUMB * THUMB {
            let mut stills = self.found.stills.lock().unwrap();
            stills.insert(second.to_bits(), Arc::new(Still::new(pixels)));
        }
    }
}

/// The 12 in "duplicate-videos-party12-1.mp4".
fn set_number(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    let (start, copy) = stem.rsplit_once('-')?;
    let digits = start.bytes().rev().take_while(u8::is_ascii_digit).count();
    let is_set = digits > 0 && !copy.is_empty() && copy.bytes().all(|b| b.is_ascii_digit());
    is_set.then(|| start[start.len() - digits..].to_owned())
}

fn probe(path: &Path, watch: &Watch) -> Found {
    let entries = "format=duration:stream=codec_type,width,height:stream_disposition=attached_pic";
    let output = watch.ffprobe(path, &["-show_entries", entries, "-of", "json"]);
    let info: Value = serde_json::from_slice(&output).unwrap_or_default();
    let no_streams = Vec::new();
    let streams = info["streams"].as_array().unwrap_or(&no_streams);
    let has = |kind: &str| streams.iter().any(|stream| stream["codec_type"] == kind);
    // A cover picture is a video stream as well, but no picture of the video.
    let is_picture = |stream: &&Value| stream["disposition"]["attached_pic"] == 1;
    let sizes = streams
        .iter()
        .filter(|stream| !is_picture(stream))
        .map(|stream| {
            let side = |name: &str| stream[name].as_u64().unwrap_or(0);
            (side("width"), side("height"))
        });
    let (width, height) = sizes.max_by_key(|(w, h)| w * h).unwrap_or_default();
    let mut length = info["format"]["duration"]
        .as_str()
        .and_then(|text| text.parse().ok());
    if length.is_none() && has("video") {
        // Some recordings don't store their length: use the last frame's timestamp.
        let packets = ["-select_streams", "v:0", "-show_entries", "packet=pts_time"];
        let stamps = watch.ffprobe(path, &[&packets[..], &["-of", "csv=p=0"]].concat());
        length = String::from_utf8_lossy(&stamps)
            .lines()
            .filter_map(|line| line.split(',').next()?.trim().parse::<f64>().ok())
            .filter(|second| *second >= 0.0)
            .max_by(f64::total_cmp);
    }
    Found {
        has_video: has("video"),
        has_audio: has("audio"),
        width,
        height,
        length,
        stills: Arc::default(),
    }
}

/// A picture with the video at several moments side by side, as JPEG. Empty if that didn't work.
pub fn film_strip(path: &Path, seconds: &[f64], height: u32, cancel: &AtomicBool) -> Vec<u8> {
    let watch = Watch::new(cancel, &|_, _, _| {});
    let seconds: Vec<String> = seconds.iter().map(f64::to_string).collect();
    let mut args: Vec<&OsStr> = ["-v", "error", "-threads", "2"].map(OsStr::new).to_vec();
    let mut filter = String::new();
    for (index, second) in seconds.iter().enumerate() {
        args.extend(["-ss", second.as_str(), "-i"].map(OsStr::new));
        args.push(path.as_os_str());
        filter += &format!("[{index}:V:0]scale=-2:{height},setsar=1,format=yuvj420p[s{index}];");
    }
    for index in 0..seconds.len() {
        filter += &format!("[s{index}]");
    }
    filter += &match seconds.len() {
        1 => "null".to_owned(),
        count => format!("hstack=inputs={count}"),
    };
    args.extend(["-filter_complex", &filter, "-frames:v", "1"].map(OsStr::new));
    args.extend(["-q:v", "4", "-f", "mjpeg", "-"].map(OsStr::new));
    let grab = |_: &()| watch.output_of("ffmpeg", &args);
    let pictures = watch.in_parallel(Step::Reading, &[()], grab);
    pictures.unwrap_or_default().pop().unwrap_or_default()
}

/// Whether a program can be started from anywhere.
pub fn is_installed(program: &str) -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).any(|dir| dir.join(format!("{program}.exe")).is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_numbers() {
        let number = |name: &str| set_number(Path::new(name));
        assert_eq!(number("duplicate-videos-a12-1.mp4").as_deref(), Some("12"));
        assert_eq!(
            number("duplicate-videos-2019-7-2.mp4").as_deref(),
            Some("7")
        );
        assert_eq!(number("holiday.mp4"), None);
        assert_eq!(number("a-1.mp4"), None);
        assert_eq!(number("a1-b.mp4"), None);
    }

    #[test]
    fn stills() {
        let still = |pixel: u8| Still::new(vec![pixel; THUMB * THUMB]);
        assert_eq!(still(10).difference(&still(13)), 3.0);
        assert!(still(10).is_same(&still(11), 1.0));
        assert!(!still(10).is_same(&still(12), 1.0));
        assert!(still(10).is_same(&still(12), 2.0));
    }
}
