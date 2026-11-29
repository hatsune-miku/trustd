//! The machine PATH, edited the way installers do: in the registry, keeping
//! the value's type, then announced to running programs.
use std::{
    io,
    iter::once,
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR},
    System::{
        Environment::ExpandEnvironmentStringsW,
        Registry::{
            HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_EXPAND_SZ, REG_SZ,
            REG_VALUE_TYPE, RegCloseKey, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
        },
    },
    UI::WindowsAndMessaging::{
        HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
    },
};

const ENVIRONMENT: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment";

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(once(0)).collect()
}

fn check(status: WIN32_ERROR) -> io::Result<()> {
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(status as i32))
    }
}

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the handle came from RegOpenKeyExW and is closed once.
        unsafe { RegCloseKey(self.0) };
    }
}

impl Key {
    fn environment() -> io::Result<Self> {
        let name = wide(ENVIRONMENT);
        let mut key = null_mut();
        // SAFETY: the subkey name is NUL-terminated and the output is writable.
        check(unsafe {
            RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                name.as_ptr(),
                0,
                KEY_QUERY_VALUE | KEY_SET_VALUE,
                &mut key,
            )
        })?;
        Ok(Self(key))
    }

    /// The raw value, with `%VAR%` references left unexpanded.
    fn read(&self, name: &str) -> io::Result<(REG_VALUE_TYPE, String)> {
        let name = wide(name);
        let mut kind = 0;
        let mut size = 0u32;
        // SAFETY: a null data pointer asks only for the type and byte size.
        let status = unsafe {
            RegQueryValueExW(
                self.0,
                name.as_ptr(),
                null(),
                &mut kind,
                null_mut(),
                &mut size,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok((REG_EXPAND_SZ, String::new()));
        }
        check(status)?;
        if kind != REG_SZ && kind != REG_EXPAND_SZ {
            return Err(io::Error::other("the machine PATH is not a string value"));
        }
        let mut buffer = vec![0u16; (size as usize).div_ceil(2) + 1];
        let mut bytes = (buffer.len() * 2) as u32;
        // SAFETY: the buffer holds `bytes` writable bytes.
        check(unsafe {
            RegQueryValueExW(
                self.0,
                name.as_ptr(),
                null(),
                &mut kind,
                buffer.as_mut_ptr().cast(),
                &mut bytes,
            )
        })?;
        buffer.truncate(bytes as usize / 2);
        while buffer.last() == Some(&0) {
            buffer.pop();
        }
        let value = String::from_utf16(&buffer)
            .map_err(|_| io::Error::other("the machine PATH is not UTF-16"))?;
        Ok((kind, value))
    }

    fn write(&self, name: &str, kind: REG_VALUE_TYPE, value: &str) -> io::Result<()> {
        let name = wide(name);
        let data = wide(value);
        // SAFETY: both buffers are NUL-terminated; the size counts the NUL.
        check(unsafe {
            RegSetValueExW(
                self.0,
                name.as_ptr(),
                0,
                kind,
                data.as_ptr().cast(),
                (data.len() * 2) as u32,
            )
        })
    }
}

fn expand(value: &str) -> String {
    let source = wide(value);
    let mut buffer = vec![0u16; 32768];
    // SAFETY: the source is NUL-terminated; the size is in UTF-16 units.
    let length = unsafe {
        ExpandEnvironmentStringsW(source.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32)
    } as usize;
    if length == 0 || length > buffer.len() {
        return value.to_owned();
    }
    String::from_utf16_lossy(&buffer[..length - 1])
}

/// Appends `directory` to the machine PATH unless an entry already names it,
/// then tells running programs so that new terminals pick it up. Requires
/// Administrator. Returns whether the value changed.
pub fn add_to_machine_path(directory: &Path) -> io::Result<bool> {
    let directory = directory
        .to_str()
        .ok_or_else(|| io::Error::other("the directory is not valid Unicode"))?;
    let key = Key::environment()?;
    let (kind, current) = key.read("Path")?;
    let Some(updated) = crate::path_list::with_directory(&current, directory, expand) else {
        return Ok(false);
    };
    key.write("Path", kind, &updated)?;
    drop(key);
    let environment = wide("Environment");
    let mut result = 0;
    // SAFETY: the message parameter is a NUL-terminated string that outlives
    // the call; hung windows are skipped after the timeout.
    unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            environment.as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            5000,
            &mut result,
        )
    };
    Ok(true)
}
