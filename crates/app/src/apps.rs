//! Tamil mode per app: it is on only in the apps the user turned it on in.
//! Kept in memory only, until Ezhuthu quits.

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
    /// The mode set while no app was in front, for the next one.
    next: Option<bool>,
}

impl Apps {
    /// `app` came to the front. Returns its mode: the one last set in it,
    /// off if it was never set.
    pub fn switch_to(&mut self, app: String) -> bool {
        if let Some(on) = self.next.take() {
            self.modes.insert(app.clone(), on);
        }
        let on = self.modes.get(&app).copied().unwrap_or(false);
        self.current = Some(app);
        on
    }

    /// The user turned Tamil mode on or off.
    pub fn set(&mut self, on: bool) {
        match &self.current {
            Some(app) => {
                self.modes.insert(app.clone(), on);
            }
            None => self.next = Some(on),
        }
    }

    /// One of our own windows was in front: what is set now is for the app
    /// the user goes to next.
    pub fn leave(&mut self) {
        self.current = None;
    }

    /// The setting was turned off.
    pub fn forget(&mut self) {
        self.modes.clear();
        self.next = None;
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
        assert!(!apps.switch_to("word".into()));
        apps.set(true);
        assert!(!apps.switch_to("code".into()), "off where it was never on");
        assert!(apps.switch_to("word".into()));
        apps.set(false);
        assert!(!apps.switch_to("code".into()));
        assert!(!apps.switch_to("word".into()));
        apps.set(true);
        apps.forget();
        assert!(!apps.switch_to("word".into()));
    }

    #[test]
    fn a_mode_set_outside_any_app_is_for_the_next_one() {
        let mut apps = Apps::default();
        apps.set(true); // from the tray, before any app was in front
        assert!(apps.switch_to("word".into()));
        assert!(!apps.switch_to("code".into()), "only the next one");
        apps.leave(); // "Start typing" in the welcome tour
        apps.set(true);
        assert!(apps.switch_to("notepad".into()));
        assert!(!apps.switch_to("code".into()));
    }

    #[test]
    fn windows_that_are_not_apps_are_left_out() {
        // SAFETY: plain query.
        let desktop = unsafe { windows::Win32::UI::WindowsAndMessaging::GetShellWindow() };
        assert_eq!(app_of(desktop), None);
        assert_eq!(app_of(HWND::default()), None);
    }
}
