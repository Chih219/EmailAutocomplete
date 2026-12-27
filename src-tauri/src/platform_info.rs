use std::{ffi::c_void, mem::size_of, path::Path};

use windows::{
    core::PWSTR,
    Win32::{
        Foundation::{CloseHandle, HANDLE},
        Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
                TH32CS_SNAPPROCESS,
            },
            Threading::{
                GetCurrentProcess, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW,
                PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
            },
        },
        UI::WindowsAndMessaging::{
            GetClassNameW, GetForegroundWindow, GetWindowThreadProcessId,
        },
    },
};

#[derive(Debug, Clone)]
pub struct ForegroundAppInfo {
    pub hwnd: isize,
    pub class_name: String,
    pub process_name: String,
    pub process_id: u32,
    pub is_wechat: bool,
}

pub fn inspect_foreground_app() -> Option<ForegroundAppInfo> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        return None;
    }

    let mut process_id = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut process_id as *mut u32));
    }

    let mut class_buffer = [0u16; 256];
    let class_length = unsafe { GetClassNameW(hwnd, &mut class_buffer) }.max(0) as usize;
    let class_name = String::from_utf16_lossy(&class_buffer[..class_length]);
    let process_name = process_name_for_pid(process_id).unwrap_or_else(|| "<unknown>".to_string());

    Some(ForegroundAppInfo {
        hwnd: hwnd.0 as isize,
        is_wechat: is_wechat_identity(&class_name, &process_name),
        class_name,
        process_name,
        process_id,
    })
}

pub fn is_wechat_identity(class_name: &str, process_name: &str) -> bool {
    let class_lower = class_name.to_ascii_lowercase();
    let process_lower = process_name.to_ascii_lowercase();

    matches!(
        process_lower.as_str(),
        "weixin.exe" | "wechat.exe" | "wechatapp.exe"
    ) || class_lower.contains("weixin")
        || class_lower.contains("wechat")
        || class_lower.contains("mmui")
}

pub fn current_process_is_elevated() -> Option<bool> {
    let process = unsafe { GetCurrentProcess() };
    process_is_elevated_handle(process)
}

pub fn process_is_elevated(process_id: u32) -> Option<bool> {
    let process = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            process_id,
        )
    }
    .ok()?;
    let elevated = process_is_elevated_handle(process);
    let _ = unsafe { CloseHandle(process) };
    elevated
}

pub fn elevated_wechat_processes() -> Vec<(u32, String)> {
    let mut result = Vec::new();
    let snapshot = match unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) } {
        Ok(snapshot) => snapshot,
        Err(_) => return result,
    };

    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };

    if unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok() {
        loop {
            let process_name = wide_array_to_string(&entry.szExeFile);
            let process_lower = process_name.to_ascii_lowercase();
            let is_wechat = matches!(
                process_lower.as_str(),
                "weixin.exe" | "wechat.exe" | "wechatapp.exe"
            );

            if is_wechat && process_is_elevated(entry.th32ProcessID) == Some(true) {
                result.push((entry.th32ProcessID, process_name));
            }

            if unsafe { Process32NextW(snapshot, &mut entry) }.is_err() {
                break;
            }
        }
    }

    let _ = unsafe { CloseHandle(snapshot) };
    result
}

fn process_is_elevated_handle(process: HANDLE) -> Option<bool> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }.ok()?;

    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned_length = 0u32;
    let result = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut TOKEN_ELEVATION as *mut c_void),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned_length,
        )
    };
    let _ = unsafe { CloseHandle(token) };

    result.ok().map(|_| elevation.TokenIsElevated != 0)
}

fn process_name_for_pid(process_id: u32) -> Option<String> {
    let process = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            process_id,
        )
    }
    .ok()?;

    let mut buffer = [0u16; 32768];
    let mut length = buffer.len() as u32;
    let result = unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buffer.as_mut_ptr()),
            &mut length,
        )
    };
    let _ = unsafe { CloseHandle(process) };

    if result.is_err() || length == 0 {
        return None;
    }

    let path = String::from_utf16_lossy(&buffer[..length as usize]);
    Path::new(&path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

fn wide_array_to_string(buffer: &[u16]) -> String {
    let length = buffer
        .iter()
        .position(|value| *value == 0)
        .unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..length])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_wechat_processes_and_window_classes() {
        assert!(is_wechat_identity("Qt51514QWindowIcon", "Weixin.exe"));
        assert!(is_wechat_identity("MMUIWindow", "Unknown.exe"));
        assert!(is_wechat_identity("SomeClass", "WeChat.exe"));
        assert!(!is_wechat_identity("Chrome_WidgetWin_1", "chrome.exe"));
        assert!(!is_wechat_identity("Notepad", "notepad.exe"));
    }
}
