use crate::{AppRule, AppWindow, Settings};
use std::{ffi::OsString, os::windows::ffi::OsStringExt};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HWND, LPARAM},
    System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    },
    UI::WindowsAndMessaging::{
        EnumWindows, GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId,
        IsWindowVisible,
    },
};

#[derive(Clone)]
struct WindowRecord {
    title: String,
    process: String,
}

pub fn list_windows() -> Vec<AppWindow> {
    unsafe {
        let mut records: Vec<WindowRecord> = Vec::new();
        EnumWindows(Some(enum_window), &mut records as *mut _ as LPARAM);
        records
            .into_iter()
            .map(|w| AppWindow {
                title: w.title,
                process: w.process,
            })
            .collect()
    }
}

unsafe extern "system" fn enum_window(hwnd: HWND, lparam: LPARAM) -> i32 {
    unsafe {
        if IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        let mut title_buf = [0u16; 512];
        let len = GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32);
        if len <= 0 {
            return 1;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 {
            return 1;
        }
        let process = process_name(pid);
        if process.is_empty() {
            return 1;
        }
        let title = OsString::from_wide(&title_buf[..len as usize])
            .to_string_lossy()
            .into_owned();
        let records = &mut *(lparam as *mut Vec<WindowRecord>);
        if !records
            .iter()
            .any(|r| r.process.eq_ignore_ascii_case(&process) && r.title == title)
        {
            records.push(WindowRecord { title, process });
        }
        1
    }
}

pub(crate) unsafe fn process_name_for_pid(pid: u32) -> String {
    unsafe { process_name(pid) }
}

unsafe fn process_name(pid: u32) -> String {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return String::new();
        }
        let mut buf = [0u16; 1024];
        let mut size = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut size);
        CloseHandle(handle);
        if ok == 0 {
            return String::new();
        }
        let full = OsString::from_wide(&buf[..size as usize])
            .to_string_lossy()
            .into_owned();
        std::path::Path::new(&full)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase()
    }
}

pub fn send_to_foreground(settings: &Settings, phrase: &str) -> Result<(), String> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_null() {
        return Err("Нет активного окна".into());
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    let process = unsafe { process_name(pid) };
    let rule: &AppRule = settings.rules.get(&process.to_lowercase())
        .ok_or_else(|| "Активное приложение не включено в список разрешённых".to_string())?;
    if !rule.enabled {
        return Err("Активное приложение отключено в списке разрешённых".into());
    }
    if rule.auto_open_chat && rule.focus_key.trim().is_empty() {
        return Err("Задайте клавишу открытия чата для этого приложения".into());
    }
    send_text_seamless(hwnd, phrase, rule)
}

pub fn send_text_seamless(hwnd: HWND, text: &str, rule: &AppRule) -> Result<(), String> {
    use crate::InputMethod;
    match rule.input_method {
        InputMethod::SendInputUnicode => send_input_text(text, rule),
        InputMethod::PostMessageChar => send_post_message(hwnd, text, rule),
        InputMethod::Clipboard => send_clipboard_paste(text, rule),
        InputMethod::Auto => {
            let mut errors = Vec::new();
            for method in [InputMethod::SendInputUnicode, InputMethod::PostMessageChar, InputMethod::Clipboard] {
                let result = match method {
                    InputMethod::SendInputUnicode => send_input_text(text, rule),
                    InputMethod::PostMessageChar => send_post_message(hwnd, text, rule),
                    InputMethod::Clipboard => send_clipboard_paste(text, rule),
                    InputMethod::Auto => unreachable!(),
                };
                match result {
                    Ok(()) => return Ok(()),
                    Err(error) => errors.push(format!("{}: {error}", method.label())),
                }
            }
            Err(format!("Не удалось отправить текст ни одним методом: {}", errors.join("; ")))
        }
    }
}

fn send_input_text(text: &str, rule: &AppRule) -> Result<(), String> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT;
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut events: Vec<INPUT> = Vec::with_capacity(units.len() * 2 + 4);
    append_open_and_close_keys(&mut events, rule)?;
    for unit in units {
        events.push(unicode_event(unit, false));
        events.push(unicode_event(unit, true));
    }
    if events.is_empty() { return Ok(()); }
    send_input_batch(&events)
}

fn append_open_and_close_keys(events: &mut Vec<windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT>, rule: &AppRule) -> Result<(), String> {
    if rule.auto_open_chat {
        let vk = virtual_key(&rule.focus_key)?;
        events.push(virtual_key_event(vk, false));
        events.push(virtual_key_event(vk, true));
    }
    if rule.auto_send_enter {
        events.push(virtual_key_event(0x0D, false));
        events.push(virtual_key_event(0x0D, true));
    }
    Ok(())
}

fn send_post_message(hwnd: HWND, text: &str, rule: &AppRule) -> Result<(), String> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CHAR};
    if rule.auto_open_chat {
        let mut events = Vec::new();
        let vk = virtual_key(&rule.focus_key)?;
        events.push(virtual_key_event(vk, false));
        events.push(virtual_key_event(vk, true));
        send_input_batch(&events)?;
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    for unit in text.encode_utf16() {
        let ok = unsafe { PostMessageW(hwnd, WM_CHAR, unit as usize, 1) };
        if ok == 0 { return Err("PostMessage(WM_CHAR) завершился ошибкой".into()); }
    }
    if rule.auto_send_enter {
        let mut events = Vec::new();
        events.push(virtual_key_event(0x0D, false));
        events.push(virtual_key_event(0x0D, true));
        send_input_batch(&events)?;
    }
    Ok(())
}

fn send_clipboard_paste(text: &str, rule: &AppRule) -> Result<(), String> {
    use std::ptr;
    use windows_sys::Win32::{
        Foundation::HANDLE,
        System::{DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData}, Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE}},
    };
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    let size = wide.len() * std::mem::size_of::<u16>();
    let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, size) };
    if memory.is_null() { return Err("Не удалось выделить память для буфера обмена".into()); }
    let ptr = unsafe { GlobalLock(memory) } as *mut u16;
    if ptr.is_null() { return Err("Не удалось заблокировать память буфера обмена".into()); }
    unsafe { ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len()); GlobalUnlock(memory); }
    if unsafe { OpenClipboard(ptr::null_mut()) } == 0 { return Err("Не удалось открыть буфер обмена".into()); }
    let ok = unsafe { EmptyClipboard() != 0 && !SetClipboardData(13, memory as HANDLE).is_null() };
    unsafe { CloseClipboard(); }
    if !ok { return Err("Не удалось записать текст в буфер обмена".into()); }
    if rule.auto_open_chat {
        let vk = virtual_key(&rule.focus_key)?;
        let open_events = [virtual_key_event(vk, false), virtual_key_event(vk, true)];
        send_input_batch(&open_events)?;
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    let paste_events = [
        virtual_key_event(0x11, false),
        virtual_key_event(b'V' as u16, false),
        virtual_key_event(b'V' as u16, true),
        virtual_key_event(0x11, true),
    ];
    send_input_batch(&paste_events)?;
    if rule.auto_send_enter {
        std::thread::sleep(std::time::Duration::from_millis(30));
        let events = [virtual_key_event(0x0D, false), virtual_key_event(0x0D, true)];
        send_input_batch(&events)?;
    }
    Ok(())
}

pub fn virtual_key(name: &str) -> Result<u16, String> {
    match name.trim().to_ascii_uppercase().as_str() {
        "ENTER" => Ok(0x0D),
        "TAB" => Ok(0x09),
        "SPACE" => Ok(0x20),
        "T" => Ok(b'T' as u16),
        "F1" => Ok(0x70), "F2" => Ok(0x71), "F3" => Ok(0x72), "F4" => Ok(0x73),
        "F5" => Ok(0x74), "F6" => Ok(0x75), "F7" => Ok(0x76), "F8" => Ok(0x77),
        "F9" => Ok(0x78), "F10" => Ok(0x79), "F11" => Ok(0x7A), "F12" => Ok(0x7B),
        other if other.len() == 1 && other.as_bytes()[0].is_ascii_alphanumeric() => Ok(other.as_bytes()[0] as u16),
        _ => Err("Клавиша фокуса не распознана; используйте A-Z, 0-9, Enter, Tab или F1-F12".into()),
    }
}

pub fn virtual_key_event(vk: u16, key_up: bool) -> windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::KEYEVENTF_KEYUP;
    input_event(vk, 0, if key_up { KEYEVENTF_KEYUP } else { 0 })
}

pub fn unicode_event(unit: u16, key_up: bool) -> windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{KEYEVENTF_KEYUP, KEYEVENTF_UNICODE};
    input_event(0, unit, KEYEVENTF_UNICODE | if key_up { KEYEVENTF_KEYUP } else { 0 })
}

fn input_event(vk: u16, scan: u16, flags: u32) -> windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT};
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    }
}

pub fn send_input_batch(events: &[windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT]) -> Result<(), String> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::SendInput;
    let sent = unsafe { SendInput(events.len() as u32, events.as_ptr(), std::mem::size_of::<windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT>() as i32) };
    if sent != events.len() as u32 {
        return Err(format!("Windows приняла только {sent} из {} событий клавиатуры", events.len()));
    }
    Ok(())
}
