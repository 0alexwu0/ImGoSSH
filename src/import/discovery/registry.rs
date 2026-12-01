//! Read-only access to per-user vendor configuration. Strings are read as UTF-16.
use anyhow::{ensure, Result};
use std::ptr;
use windows_sys::Win32::{Foundation::ERROR_SUCCESS, System::Registry::*};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

pub(super) fn string(key: &str, value: &str) -> Option<String> {
    let (key, value) = (wide(key), wide(value));
    let mut buffer = vec![0u16; 32768];
    let mut bytes = (buffer.len() * 2) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
            ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    buffer.truncate(bytes as usize / 2);
    while buffer.last() == Some(&0) {
        buffer.pop();
    }
    String::from_utf16(&buffer).ok()
}

fn dword(key: &str, value: &str) -> Option<u32> {
    let (key, value) = (wide(key), wide(value));
    let mut number = 0u32;
    let mut bytes = 4u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            ptr::null_mut(),
            (&mut number as *mut u32).cast(),
            &mut bytes,
        )
    };
    (status == ERROR_SUCCESS).then_some(number)
}

const PUTTY: &str = r"Software\SimonTatham\PuTTY\Sessions";

pub(super) fn has_putty_sessions() -> bool {
    subkeys(PUTTY)
        .iter()
        .any(|name| name != "Default%20Settings" && name != "Default Settings")
}

fn subkeys(key: &str) -> Vec<String> {
    let mut handle = ptr::null_mut();
    if unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            wide(key).as_ptr(),
            0,
            KEY_ENUMERATE_SUB_KEYS,
            &mut handle,
        )
    } != ERROR_SUCCESS
    {
        return Vec::new();
    }
    let mut result = Vec::new();
    for index in 0..10000 {
        let mut name = [0u16; 256];
        let mut len = name.len() as u32;
        let status = unsafe {
            RegEnumKeyExW(
                handle,
                index,
                name.as_mut_ptr(),
                &mut len,
                ptr::null(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            break;
        }
        if let Ok(name) = String::from_utf16(&name[..len as usize]) {
            result.push(name);
        }
    }
    unsafe {
        RegCloseKey(handle);
    }
    result
}

/// Construct the subset consumed by the .reg parser, entirely in memory.
pub(super) fn putty_export() -> Result<String> {
    let names = subkeys(PUTTY);
    ensure!(
        !names.is_empty(),
        "No readable PuTTY sessions in the registry"
    );
    let mut text = String::new();
    for name in names {
        let key = format!("{PUTTY}\\{name}");
        text.push_str(&format!("[HKEY_CURRENT_USER\\{key}]\n"));
        for field in ["HostName", "UserName", "Protocol", "PublicKeyFile"] {
            if let Some(value) = string(&key, field) {
                let value = value
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace(['\r', '\n'], "");
                text.push_str(&format!("\"{field}\"=\"{value}\"\n"));
            }
        }
        for field in ["PortNumber", "TryAgent"] {
            if let Some(value) = dword(&key, field) {
                text.push_str(&format!("\"{field}\"=dword:{value:08x}\n"));
            }
        }
    }
    Ok(text)
}
