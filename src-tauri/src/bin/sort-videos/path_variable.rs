//! Lets `sort-videos` be started from any terminal, by adding the folder it is in to the PATH of
//! this Windows user. The installer can't do that itself: it would cut off a long PATH.

use std::os::windows::ffi::OsStrExt;
use std::{env, io, ptr};
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
    KEY_QUERY_VALUE, KEY_SET_VALUE, REG_EXPAND_SZ, REG_SZ,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE,
};

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn check(code: u32) -> io::Result<()> {
    match code {
        ERROR_SUCCESS => Ok(()),
        code => Err(io::Error::from_raw_os_error(code as i32)),
    }
}

/// The PATH with or without a folder. None if it is fine already.
fn changed(path: &str, folder: &str, add: bool) -> Option<String> {
    let same = |entry: &&str| entry.trim_end_matches('\\').eq_ignore_ascii_case(folder);
    let is_in = path.split(';').any(|entry| same(&entry));
    if is_in == add {
        return None;
    }
    if add {
        // In front, so that no older copy somewhere else is started instead.
        let separator = if path.is_empty() { "" } else { ";" };
        return Some(format!("{folder}{separator}{path}"));
    }
    let others: Vec<&str> = path.split(';').filter(|entry| !same(entry)).collect();
    Some(others.join(";"))
}

pub fn change(add: bool) -> io::Result<()> {
    let program = env::current_exe()?;
    let folder = program.parent().unwrap_or(&program).as_os_str();
    let folder: Vec<u16> = folder.encode_wide().collect();
    let unreadable = |_| io::Error::other("The name of this folder can't be read.");
    let folder = String::from_utf16(&folder).map_err(unreadable)?;
    if change_in("Environment", &folder, add)? {
        // Tells Explorer, so that newly opened terminals know about it.
        let environment = wide("Environment");
        unsafe {
            let text = environment.as_ptr() as isize;
            let how = SMTO_ABORTIFHUNG;
            let answer = ptr::null_mut();
            SendMessageTimeoutW(HWND_BROADCAST, WM_SETTINGCHANGE, 0, text, how, 1000, answer);
        }
    }
    Ok(())
}

/// Change the PATH in this key of the registry. Returns whether that was necessary.
fn change_in(key_name: &str, folder: &str, add: bool) -> io::Result<bool> {
    let access = KEY_QUERY_VALUE | KEY_SET_VALUE;
    let mut key: HKEY = ptr::null_mut();
    check(unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            wide(key_name).as_ptr(),
            0,
            access,
            &mut key,
        )
    })?;
    let result = change_value(key, folder, add);
    unsafe { RegCloseKey(key) };
    result
}

fn change_value(key: HKEY, folder: &str, add: bool) -> io::Result<bool> {
    let name = wide("Path");
    let (mut kind, mut data, mut bytes) = (REG_EXPAND_SZ, vec![0u16; 65536], 131_072);
    let found = unsafe {
        let data = data.as_mut_ptr().cast();
        RegQueryValueExW(key, name.as_ptr(), ptr::null(), &mut kind, data, &mut bytes)
    };
    if found == ERROR_FILE_NOT_FOUND {
        (kind, bytes) = (REG_EXPAND_SZ, 0);
    } else {
        check(found)?;
    }
    if kind != REG_SZ && kind != REG_EXPAND_SZ {
        return Err(io::Error::other("The PATH isn't a text."));
    }
    data.truncate(bytes as usize / 2);
    while data.last() == Some(&0) {
        data.pop();
    }
    let unreadable = |_| io::Error::other("The PATH can't be read.");
    let path = String::from_utf16(&data).map_err(unreadable)?;
    let Some(path) = changed(&path, folder, add) else {
        return Ok(false);
    };
    let data = wide(&path);
    let bytes = data.len() as u32 * 2;
    check(unsafe { RegSetValueExW(key, name.as_ptr(), 0, kind, data.as_ptr().cast(), bytes) })?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Registry::{RegCreateKeyW, RegDeleteKeyW};

    #[test]
    fn only_the_own_entry_changes() {
        let path = r"C:\A;%USERPROFILE%\bin;;D:\B b\";
        let with = format!(r"C:\App;{path}");
        assert_eq!(changed(path, r"C:\App", true), Some(with.clone()));
        assert_eq!(changed(&with, r"C:\App", true), None);
        assert_eq!(changed(&with, r"c:\app", false).as_deref(), Some(path));
        assert_eq!(changed(path, r"C:\App", false), None);
        assert_eq!(
            changed(r"C:\App\;C:\A", r"C:\App", false).as_deref(),
            Some(r"C:\A")
        );
        assert_eq!(changed("", r"C:\App", true).as_deref(), Some(r"C:\App"));
        assert_eq!(
            changed(r"C:\A;", r"C:\App", true).as_deref(),
            Some(r"C:\App;C:\A;")
        );
    }

    #[test]
    fn registry() {
        let name = format!(r"Software\VidLibOrganizer-test-{}", std::process::id());
        let mut key = ptr::null_mut();
        unsafe { RegCreateKeyW(HKEY_CURRENT_USER, wide(&name).as_ptr(), &mut key) };
        let long = format!(
            r"{};C:\Müller",
            r"C:\some folder;".repeat(700).trim_end_matches(';')
        );
        assert!(change_value(key, &long, true).unwrap());
        assert!(change_value(key, r"C:\App", true).unwrap());
        assert!(!change_value(key, r"C:\App", true).unwrap());
        assert!(!change_value(key, r"C:\Müller", true).unwrap());
        assert!(change_value(key, r"C:\App", false).unwrap());
        assert!(!change_value(key, r"C:\App", false).unwrap());
        unsafe {
            RegCloseKey(key);
            RegDeleteKeyW(HKEY_CURRENT_USER, wide(&name).as_ptr());
        }
    }
}
