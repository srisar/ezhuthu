//! Tamil mode per app: each app keeps the mode last set in it. Kept in
//! memory only, until Ezhuthu quits.

use std::collections::HashMap;

use windows::Win32::Foundation::{CloseHandle, HWND};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, GetWindowThreadProcessId};
use windows::core::PWSTR;

#[derive(Debug, Default)]
pub struct Apps {
    /// The app in front (its exe), not counting the taskbar and our windows.
    current: Option<String>,
    modes: HashMap<String, bool>,
}

impl Apps {
    /// `app` came to the front. Returns the mode last set in it, if any: an
    /// app Tamil mode was never turned on or off in goes on as it is.
    pub fn switch_to(&mut self, app: String) -> Option<bool> {
        let mode = self.modes.get(&app).copied();
        self.current = Some(app);
        mode
    }

    /// The user turned Tamil mode on or off.
    pub fn set(&mut self, on: bool) {
        if let Some(app) = &self.current {
            self.modes.insert(app.clone(), on);
        }
    }

    /// The setting was turned off.
    pub fn forget(&mut self) {
        self.modes.clear();
    }
}

/// The exe of the app `hwnd` belongs to. None for our own windows and the
/// taskbar, desktop and task switcher, which come to the front in passing
/// (e.g. to turn Tamil mode on from the tray).
pub fn app_of(hwnd: HWND) -> Option<String> {
    // SAFETY: plain queries; the process handle is closed, and `len` is the
    // buffer's size before the call and the text's length after it.
    let path = unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == GetCurrentProcessId() {
            return None;
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let named = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(process);
        named.ok()?;
        String::from_utf16_lossy(&buf[..len as usize]).to_lowercase()
    };
    if path.ends_with(r"\explorer.exe") && class_of(hwnd) != "CabinetWClass" {
        return None;
    }
    Some(path)
}

fn class_of(hwnd: HWND) -> String {
    let mut buf = [0u16; 64];
    // SAFETY: writes at most `buf.len()` units.
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apps_keep_the_mode_set_in_them() {
        let mut apps = Apps::default();
        apps.set(true); // no app seen yet: nothing to remember
        assert_eq!(apps.switch_to("word".into()), None);
        apps.set(true);
        assert_eq!(apps.switch_to("code".into()), None, "goes on as it is");
        apps.set(false);
        assert_eq!(apps.switch_to("word".into()), Some(true));
        assert_eq!(apps.switch_to("code".into()), Some(false));
        assert_eq!(apps.switch_to("notepad".into()), None);
        apps.forget();
        assert_eq!(apps.switch_to("word".into()), None);
    }

    #[test]
    fn windows_that_are_not_apps_are_left_out() {
        // SAFETY: plain query.
        let desktop = unsafe { windows::Win32::UI::WindowsAndMessaging::GetShellWindow() };
        assert_eq!(app_of(desktop), None);
        assert_eq!(app_of(HWND::default()), None);
    }
}
