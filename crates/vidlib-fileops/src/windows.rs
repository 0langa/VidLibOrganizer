//! The few Windows calls the standard library doesn't offer.

use std::collections::{BTreeMap, HashMap};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::{fs, io, slice, thread};
use windows::core::{implement, w, Error, Ref, Result, HRESULT, HSTRING, PCWSTR};
use windows::Win32::Foundation::E_ABORT;
use windows::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetDriveTypeW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
    MoveFileExW, SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN, MOVE_FILE_FLAGS,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::UI::Shell::{
    FileOperation, IFileOperation, IFileOperationProgressSink, IFileOperationProgressSink_Impl,
    IShellItem, SHCreateItemFromParsingName, FOFX_RECYCLEONDELETE, FOF_NO_CONNECTED_ELEMENTS,
    FOF_NO_UI, TSF_DELETE_RECYCLE_IF_POSSIBLE,
};

const DRIVE_REMOVABLE: u32 = 2;
const DRIVE_REMOTE: u32 = 4;
const DRIVE_CDROM: u32 = 5;

/// The path the way Windows functions want it, also if it is longer than 260 characters.
fn wide(path: &Path) -> Vec<u16> {
    let text: Vec<u16> = path.as_os_str().encode_wide().collect();
    let backslash = u16::from(b'\\');
    let (prefix, rest) = if text.len() < 240 || text.starts_with(&[backslash, backslash, 63]) {
        ("", &text[..])
    } else if text.starts_with(&[backslash, backslash]) {
        (r"\\?\UNC", &text[1..])
    } else {
        (r"\\?\", &text[..])
    };
    let mut wide: Vec<u16> = prefix.encode_utf16().collect();
    wide.extend(rest);
    wide.push(0);
    wide
}

/// Rename a file, or move it to another folder on the same drive. Other than
/// `std::fs::rename`, this never replaces a file that is already there.
pub fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    let (from, to) = (wide(from), wide(to));
    let (from, to) = (PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr()));
    match unsafe { MoveFileExW(from, to, MOVE_FILE_FLAGS(0)) } {
        Ok(()) => Ok(()),
        Err(_) => Err(io::Error::last_os_error()),
    }
}

pub fn hide(path: &Path) {
    let path = wide(path);
    let _ = unsafe { SetFileAttributesW(PCWSTR(path.as_ptr()), FILE_ATTRIBUTE_HIDDEN) };
}

/// Move files to the Recycle Bin. One that can't go there stays where it is, because it is too
/// big or the drive has no Recycle Bin. Look at which files are gone to see what worked.
pub fn recycle(paths: &[PathBuf]) {
    // Windows doesn't count a file that is too big as one that can't go there.
    let mut limits: HashMap<PathBuf, u64> = HashMap::new();
    let mut fits = |path: &Path| {
        let folder = path.parent().unwrap_or(path);
        let limit = limits
            .entry(folder.to_owned())
            .or_insert_with(|| match bin_of(folder) {
                Bin::Holds(limit) => limit,
                _ => u64::MAX,
            });
        fs::metadata(path).is_ok_and(|file| file.len() <= *limit)
    };
    let paths: Vec<PathBuf> = paths.iter().filter(|path| fits(path)).cloned().collect();
    let work = || {
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        // One bad file stops them all, so then try one by one.
        let lost = Arc::new(AtomicBool::new(false));
        if recycle_at_once(&paths, lost.clone()).is_err() && paths.len() > 1 {
            for path in paths.iter().filter(|path| path.exists()) {
                if !lost.load(Ordering::Relaxed) {
                    let _ = recycle_at_once(slice::from_ref(path), lost.clone());
                }
            }
        }
        unsafe { CoUninitialize() };
    };
    // In a thread of its own, because this needs COM set up in a certain way.
    thread::scope(|scope| drop(scope.spawn(work).join()));
}

fn recycle_at_once(paths: &[PathBuf], lost: Arc<AtomicBool>) -> Result<()> {
    unsafe {
        let operation: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
        operation
            .SetOperationFlags(FOF_NO_UI | FOF_NO_CONNECTED_ELEMENTS | FOFX_RECYCLEONDELETE)?;
        let only_recycle: IFileOperationProgressSink = OnlyRecycle { lost }.into();
        for path in paths {
            let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
            let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(path.as_ptr()), None)?;
            operation.DeleteItem(&item, &only_recycle)?;
        }
        operation.PerformOperations()?;
        match operation.GetAnyOperationsAborted()?.as_bool() {
            true => Err(E_ABORT.into()),
            false => Ok(()),
        }
    }
}

enum Bin {
    /// USB sticks and network drives have none, and it can be switched off.
    Missing,
    /// The most bytes it can hold.
    Holds(u64),
    Unknown,
}

/// The Recycle Bin of the drive with this folder.
fn bin_of(folder: &Path) -> Bin {
    let folder = wide(folder);
    let (mut drive, mut volume) = (vec![0; folder.len().max(300)], [0; 64]);
    unsafe {
        if GetVolumePathNameW(PCWSTR(folder.as_ptr()), &mut drive).is_err() {
            return Bin::Unknown;
        }
        let drive = PCWSTR(drive.as_ptr());
        if matches!(
            GetDriveTypeW(drive),
            DRIVE_REMOVABLE | DRIVE_REMOTE | DRIVE_CDROM
        ) {
            return Bin::Missing;
        }
        if GetVolumeNameForVolumeMountPointW(drive, &mut volume).is_err() {
            return Bin::Unknown;
        }
        let volume = String::from_utf16_lossy(&volume);
        let (Some(start), Some(end)) = (volume.find('{'), volume.find('}')) else {
            return Bin::Unknown;
        };
        let setting = |name: PCWSTR| {
            let key = r"Software\Microsoft\Windows\CurrentVersion\Explorer\BitBucket\Volume";
            let key = HSTRING::from(format!(r"{key}\{}", &volume[start..=end]));
            let (mut value, mut size) = (0u32, 4);
            let target = Some((&raw mut value).cast());
            let only = RRF_RT_REG_DWORD;
            let found = RegGetValueW(
                HKEY_CURRENT_USER,
                &key,
                name,
                only,
                None,
                target,
                Some(&mut size),
            );
            found.is_ok().then_some(value)
        };
        if setting(w!("NukeOnDelete")) == Some(1) {
            return Bin::Missing;
        }
        if let Some(megabytes) = setting(w!("MaxCapacity")) {
            return Bin::Holds(u64::from(megabytes) << 20);
        }
        let mut total = 0;
        match GetDiskFreeSpaceExW(drive, None, Some(&mut total), None) {
            Ok(()) => Bin::Holds(default_limit(total)),
            Err(_) => Bin::Unknown,
        }
    }
}

/// What a Recycle Bin holds as long as nobody changed it: 10% of the first 40 GB of the drive and
/// 5% of the rest.
fn default_limit(drive: u64) -> u64 {
    let first = drive.min(40 << 30);
    first / 10 + (drive - first) / 20
}

/// What to say before deleting these, if not all of them can be brought back from the Recycle Bin
/// afterwards.
pub fn bin_warning<'a>(files: impl Iterator<Item = (&'a Path, u64)>) -> Option<String> {
    let mut drives: BTreeMap<&Path, Vec<u64>> = BTreeMap::new();
    for (path, size) in files {
        drives
            .entry(path.ancestors().last()?)
            .or_default()
            .push(size);
    }
    let warnings: Vec<String> = drives
        .into_iter()
        .filter_map(|(drive, sizes)| warning(&drive.display().to_string(), &bin_of(drive), &sizes))
        .collect();
    (!warnings.is_empty()).then(|| warnings.join(" "))
}

fn warning(drive: &str, bin: &Bin, sizes: &[u64]) -> Option<String> {
    let limit = match bin {
        Bin::Missing => {
            return Some(format!(
                "{drive} has no Recycle Bin, so nothing can be deleted there."
            ))
        }
        Bin::Holds(limit) => *limit,
        Bin::Unknown => return None,
    };
    let fitting: Vec<u64> = sizes
        .iter()
        .copied()
        .filter(|size| *size <= limit)
        .collect();
    let mut text = format!("The Recycle Bin of {drive} holds {}.", size_text(limit));
    if fitting.iter().sum::<u64>() > limit {
        text += " Windows throws out the oldest files when it is full, so not all of these could \
                 be brought back.";
    }
    match sizes.len() - fitting.len() {
        0 if fitting.iter().sum::<u64>() <= limit => return None,
        0 => {}
        1 => text += " One of these is bigger than that and isn't deleted.",
        count => {
            text += &format!(" {count} of these are bigger than that and aren't deleted.")
        }
    }
    Some(text)
}

/// A size the way the window shows sizes: "524 MB", "1.9 GB".
fn size_text(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KB", "MB", "GB", "TB"];
    let mut unit = 0;
    while unit + 1 < UNITS.len() && bytes >= 1000u64.pow(unit as u32 + 1) {
        unit += 1;
    }
    let value = bytes as f64 / 1000f64.powi(unit as i32);
    let digits = usize::from(unit > 2);
    let text = format!("{value:.digits$}");
    let text = text.strip_suffix(".0").unwrap_or(&text);
    format!("{text} {}", UNITS[unit])
}

/// Keep the PC from going to sleep while this thread is busy.
pub fn stay_awake(awake: bool) {
    let state = match awake {
        true => ES_CONTINUOUS | ES_SYSTEM_REQUIRED,
        false => ES_CONTINUOUS,
    };
    unsafe { SetThreadExecutionState(state) };
}

/// Windows deletes for good, without asking, what can't go to the Recycle Bin. This stops it.
#[implement(IFileOperationProgressSink)]
struct OnlyRecycle {
    /// One was deleted for good. That shouldn't happen, so don't go on.
    lost: Arc<AtomicBool>,
}

#[allow(non_snake_case)]
impl IFileOperationProgressSink_Impl for OnlyRecycle_Impl {
    fn PreDeleteItem(&self, flags: u32, _: Ref<IShellItem>) -> Result<()> {
        match flags & TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32 {
            0 => Err(Error::from(E_ABORT)),
            _ => Ok(()),
        }
    }

    fn StartOperations(&self) -> Result<()> {
        Ok(())
    }
    fn FinishOperations(&self, _: HRESULT) -> Result<()> {
        Ok(())
    }
    fn PreRenameItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> Result<()> {
        Ok(())
    }
    fn PostRenameItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Ref<IShellItem>,
    ) -> Result<()> {
        Ok(())
    }
    fn PreMoveItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
    ) -> Result<()> {
        Ok(())
    }
    fn PostMoveItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Ref<IShellItem>,
    ) -> Result<()> {
        Ok(())
    }
    fn PreCopyItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
    ) -> Result<()> {
        Ok(())
    }
    fn PostCopyItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Ref<IShellItem>,
    ) -> Result<()> {
        Ok(())
    }
    /// If it was deleted for good after all, at least stop there.
    fn PostDeleteItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        result: HRESULT,
        in_bin: Ref<IShellItem>,
    ) -> Result<()> {
        const NOT_HANDLED: HRESULT = HRESULT(0x0027_0003);
        if result.is_ok() && result != NOT_HANDLED && in_bin.is_none() {
            self.lost.store(true, Ordering::Relaxed);
            return Err(Error::from(E_ABORT));
        }
        Ok(())
    }
    fn PreNewItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> Result<()> {
        Ok(())
    }
    fn PostNewItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        _: &PCWSTR,
        _: u32,
        _: HRESULT,
        _: Ref<IShellItem>,
    ) -> Result<()> {
        Ok(())
    }
    fn UpdateProgress(&self, _: u32, _: u32) -> Result<()> {
        Ok(())
    }
    fn ResetTimer(&self) -> Result<()> {
        Ok(())
    }
    fn PauseTimer(&self) -> Result<()> {
        Ok(())
    }
    fn ResumeTimer(&self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    #[test]
    fn moving_never_replaces_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        fs::write(&a, "a").unwrap();
        fs::write(&b, "b").unwrap();
        let error = move_file(&a, &b).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&a).unwrap(), "a");
        assert_eq!(fs::read_to_string(&b).unwrap(), "b");
    }

    #[test]
    fn moving_works_with_very_long_paths() {
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("x".repeat(120)).join("y".repeat(120));
        fs::create_dir_all(&deep).unwrap();
        let (a, b) = (deep.join("a.mp4"), deep.join("b.mp4"));
        fs::write(&a, "a").unwrap();
        move_file(&a, &b).unwrap();
        assert_eq!(fs::read_to_string(&b).unwrap(), "a");
        assert!(!a.exists());
    }

    #[test]
    fn warnings() {
        const GB: u64 = 1_000_000_000;
        let text = |bin: Bin, sizes: &[u64]| warning(r"D:\", &bin, sizes).unwrap_or_default();
        assert_eq!(text(Bin::Holds(100 * GB), &[60 * GB, 40 * GB]), "");
        assert_eq!(text(Bin::Unknown, &[60 * GB]), "");
        assert!(text(Bin::Missing, &[1]).contains("nothing can be deleted there"));
        let too_many = text(Bin::Holds(100 * GB), &[60 * GB, 41 * GB]);
        assert!(
            too_many.contains("holds 100 GB. Windows throws out"),
            "{too_many}"
        );
        let too_big = text(Bin::Holds(10 * GB), &[11 * GB, 1, 2]);
        assert!(
            too_big
                .ends_with("holds 10 GB. One of these is bigger than that and isn't deleted."),
            "{too_big}"
        );
        let small = text(Bin::Holds(500 << 20), &[GB]);
        assert!(small.contains("holds 524 MB."), "{small}");
        assert_eq!(size_text(1_940_000_000), "1.9 GB");
        assert_eq!(size_text(999), "999 bytes");
        assert_eq!(bin_warning([(Path::new(r"C:\a.mp4"), 1)].into_iter()), None);
        assert_eq!(default_limit(2_000 << 30), (4 << 30) + (98 << 30));
    }

    /// Without the check in recycle(), Windows deletes such a file for good.
    #[test]
    #[ignore = "makes a sparse file that is bigger than the Recycle Bin"]
    fn a_file_that_is_too_big_stays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.mp4");
        fs::write(&path, "x").unwrap();
        let sparse = Command::new("fsutil")
            .args(["sparse", "setflag"])
            .arg(&path)
            .status();
        assert!(sparse.unwrap().success()); // or else it would take up the space
        let Bin::Holds(limit) = bin_of(dir.path()) else {
            return;
        };
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(limit + 1).unwrap();
        drop(file);
        recycle(slice::from_ref(&path));
        assert!(path.exists());
    }

    /// A drive letter made with subst has no Recycle Bin.
    #[test]
    fn nothing_is_deleted_for_good() {
        let dir = tempfile::tempdir().unwrap();
        let drive = ('G'..='Z')
            .rev()
            .map(|letter| format!("{letter}:"))
            .find(|drive| !Path::new(&format!(r"{drive}\")).exists())
            .unwrap();
        let subst = |what: &std::ffi::OsStr| {
            let done = Command::new("subst").arg(&drive).arg(what).status();
            assert!(done.unwrap().success());
        };
        fs::write(dir.path().join("a.mp4"), "a").unwrap();
        fs::write(dir.path().join("b.mp4"), "b").unwrap();
        subst(dir.path().as_os_str());
        let paths = ["a.mp4", "b.mp4"].map(|name| PathBuf::from(format!(r"{drive}\{name}")));
        recycle(&paths);
        subst("/d".as_ref());
        assert!(dir.path().join("a.mp4").exists() && dir.path().join("b.mp4").exists());
    }
}
