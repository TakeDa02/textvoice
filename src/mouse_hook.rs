use std::{
    collections::HashSet,
    sync::{Mutex, OnceLock, mpsc},
    thread,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetForegroundWindow, GetMessageW,
        GetWindowThreadProcessId, MSG, MSLLHOOKSTRUCT, PostThreadMessageW, SetWindowsHookExW,
        TranslateMessage, UnhookWindowsHookEx, WH_MOUSE_LL, WM_LBUTTONDOWN, WM_MBUTTONDOWN,
        WM_QUIT, WM_RBUTTONDOWN, WM_XBUTTONDOWN, WM_XBUTTONUP,
    },
};

const HC_ACTION: i32 = 0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseAction {
    CaptureStart,
    CaptureEnd,
    Send,
    Captured(u16),
}

#[derive(Default)]
struct HookConfig {
    allowed_processes: HashSet<String>,
    send_button: Option<u16>,
    capture_button: Option<u16>,
    binding_capture: bool,
    held_capture_button: Option<u16>,
}

struct SharedHookState {
    config: Mutex<HookConfig>,
    sender: mpsc::Sender<MouseAction>,
}

static SHARED: OnceLock<SharedHookState> = OnceLock::new();

pub struct MouseHook {
    thread_id: u32,
}

impl MouseHook {
    pub fn start() -> Result<(Self, mpsc::Receiver<MouseAction>), String> {
        let (action_tx, action_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32, String>>(1);
        SHARED
            .set(SharedHookState {
                config: Mutex::new(HookConfig::default()),
                sender: action_tx,
            })
            .map_err(|_| "Mouse hook уже запущен".to_string())?;

        thread::Builder::new()
            .name("textvoice-mouse-hook".into())
            .spawn(move || unsafe {
                let thread_id = windows_sys::Win32::System::Threading::GetCurrentThreadId();
                let hook =
                    SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), std::ptr::null_mut(), 0);
                if hook.is_null() {
                    let _ = ready_tx.send(Err(format!(
                        "Не удалось установить mouse hook (код {})",
                        windows_sys::Win32::Foundation::GetLastError()
                    )));
                    return;
                }
                let _ = ready_tx.send(Ok(thread_id));
                let mut message: MSG = std::mem::zeroed();
                while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
                UnhookWindowsHookEx(hook);
            })
            .map_err(|e| format!("Не удалось запустить поток mouse hook: {e}"))?;

        let thread_id = ready_rx
            .recv_timeout(Duration::from_secs(3))
            .map_err(|_| "Превышено время установки mouse hook".to_string())??;
        Ok((Self { thread_id }, action_rx))
    }

    pub fn update_config(
        &self,
        processes: HashSet<String>,
        send_button: Option<u16>,
        capture_button: Option<u16>,
        binding_capture: bool,
    ) {
        if let Some(shared) = SHARED.get() {
            if let Ok(mut config) = shared.config.lock() {
                *config = HookConfig {
                    allowed_processes: processes.into_iter().map(|s| s.to_lowercase()).collect(),
                    send_button,
                    capture_button,
                    binding_capture,
                    held_capture_button: config.held_capture_button,
                };
            }
        }
    }
}

impl Drop for MouseHook {
    fn drop(&mut self) {
        unsafe {
            PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0);
        }
    }
}

fn mouse_button(wparam: u32, mouse_data: u32) -> Option<u16> {
    match wparam {
        WM_LBUTTONDOWN => Some(1),
        WM_RBUTTONDOWN => Some(2),
        WM_MBUTTONDOWN => Some(3),
        WM_XBUTTONDOWN | WM_XBUTTONUP => match (mouse_data >> 16) as u16 {
            1 => Some(4),
            2 => Some(5),
            _ => None,
        },
        _ => None,
    }
}

fn mouse_button_edge(wparam: u32) -> Option<bool> {
    match wparam {
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => Some(true),
        WM_XBUTTONUP => Some(false),
        _ => None,
    }
}

unsafe extern "system" fn mouse_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION {
        let data = unsafe { &*(lparam as *const MSLLHOOKSTRUCT) };
        if let Some(button) = mouse_button(wparam as u32, data.mouseData) {
            if let Some(shared) = SHARED.get() {
                let action = {
                    let Ok(mut config) = shared.config.lock() else {
                        return unsafe {
                            CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
                        };
                    };
                    let is_down = mouse_button_edge(wparam as u32);
                    if config.binding_capture {
                        if is_down == Some(true) {
                            let _ = shared.sender.send(MouseAction::Captured(button));
                        }
                        if is_down == Some(false) && config.held_capture_button == Some(button) {
                            config.held_capture_button = None;
                            let _ = shared.sender.send(MouseAction::CaptureEnd);
                        }
                        return unsafe {
                            CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
                        };
                    }
                    if is_down == Some(false) && config.held_capture_button == Some(button) {
                        config.held_capture_button = None;
                        Some(MouseAction::CaptureEnd)
                    } else {
                        let hwnd: HWND = unsafe { GetForegroundWindow() };
                        let mut pid = 0u32;
                        unsafe {
                            GetWindowThreadProcessId(hwnd, &mut pid);
                        }
                        let process = unsafe { crate::win::process_name_for_pid(pid) };
                        if config.allowed_processes.contains(&process) {
                            if is_down == Some(true)
                                && config.capture_button == Some(button)
                                && config.held_capture_button.is_none()
                            {
                                config.held_capture_button = Some(button);
                                Some(MouseAction::CaptureStart)
                            } else if is_down == Some(true) && config.send_button == Some(button) {
                                Some(MouseAction::Send)
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                };
                if let Some(action) = action {
                    let _ = shared.sender.send(action);
                    return 1;
                }
            }
        }
    }
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_supported_mouse_buttons() {
        assert_eq!(mouse_button(WM_LBUTTONDOWN, 0), Some(1));
        assert_eq!(mouse_button(WM_RBUTTONDOWN, 0), Some(2));
        assert_eq!(mouse_button(WM_MBUTTONDOWN, 0), Some(3));
        assert_eq!(mouse_button(WM_XBUTTONDOWN, 1 << 16), Some(4));
        assert_eq!(mouse_button(WM_XBUTTONUP, 1 << 16), Some(4));
        assert_eq!(mouse_button(WM_XBUTTONDOWN, 2 << 16), Some(5));
        assert_eq!(mouse_button_edge(WM_XBUTTONDOWN), Some(true));
        assert_eq!(mouse_button_edge(WM_XBUTTONUP), Some(false));
        assert_eq!(mouse_button(WM_XBUTTONDOWN, 3 << 16), None);
        assert_eq!(mouse_button(0x0202, 0), None);
    }
}
