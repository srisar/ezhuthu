//! Types into a real app through the keyboard hook and reads the text back.
//!
//! Open `tests/typing.html` in a browser window of its own (`--app=…`), then
//! run `cargo test -p ezhuthu types_into -- --ignored --nocapture` with
//! APPDATA set to an empty folder (or your own learned words change). Keys
//! are only sent while that page is in front; the test stops otherwise.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC, MapVirtualKeyW,
    SendInput, VIRTUAL_KEY, VK_BACK, VK_ESCAPE, VK_SPACE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetForegroundWindow, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId,
    IsWindowVisible, PostMessageW, SetForegroundWindow, WM_APP, WM_CLOSE,
};
use windows::core::{PCWSTR, w};

use crate::{app, apps, target};

const WM_APP_TOGGLE: u32 = WM_APP + 3;
/// Between keys, like a fast typist.
const KEY_GAP: Duration = Duration::from_millis(45);

/// This process's window of `class` (another Ezhuthu may be running).
fn ours(class: PCWSTR) -> Option<HWND> {
    let mut found = None;
    loop {
        // SAFETY: plain queries.
        unsafe {
            found = FindWindowExW(None, found, class, PCWSTR::null()).ok();
            let mut pid = 0;
            GetWindowThreadProcessId(found?, Some(&mut pid));
            if pid == GetCurrentProcessId() {
                return found;
            }
        }
    }
}

/// The page's text, which it shows in its title; None if it isn't in front.
fn text() -> Option<String> {
    let mut buf = [0u16; 400];
    // SAFETY: plain query.
    let n = unsafe { GetWindowTextW(GetForegroundWindow(), &mut buf) };
    let title = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
    let text = title.strip_prefix("ezhuthu-test [")?;
    Some(text[..text.rfind(']')?].to_string())
}

fn page_text() -> String {
    text().unwrap_or_else(|| {
        // SAFETY: plain query.
        let front = apps::app_of(unsafe { GetForegroundWindow() });
        panic!("the test page lost the focus to {front:?}")
    })
}

fn press(vk: VIRTUAL_KEY) {
    page_text();
    for flags in [Default::default(), KEYEVENTF_KEYUP] {
        // SAFETY: one well-formed keyboard event.
        unsafe {
            let ki = KEYBDINPUT {
                wVk: vk,
                wScan: MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC) as u16,
                dwFlags: flags,
                ..Default::default()
            };
            let input = INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 { ki },
            };
            SendInput(&[input], size_of::<INPUT>() as i32);
        }
    }
    std::thread::sleep(KEY_GAP);
}

/// Letters, digits and spaces; `<` is Backspace and `~` Esc.
fn type_keys(keys: &str) {
    for c in keys.chars() {
        press(match c {
            ' ' => VK_SPACE,
            '<' => VK_BACK,
            '~' => VK_ESCAPE,
            c => VIRTUAL_KEY(c.to_ascii_uppercase() as u16),
        });
    }
}

/// Waits for the page's text to settle and returns it.
fn settled() -> String {
    std::thread::sleep(Duration::from_millis(900));
    page_text()
}

fn popup() -> Option<RECT> {
    let hwnd = ours(w!("ezhuthu.popup"))?;
    let mut r = RECT::default();
    // SAFETY: plain queries on our own window.
    unsafe {
        GetWindowRect(hwnd, &mut r).ok()?;
        IsWindowVisible(hwnd).as_bool().then_some(r)
    }
}

fn scenario() {
    let start = Instant::now();
    while text().is_none() {
        assert!(start.elapsed().as_secs() < 15, "the test page isn't open");
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_millis(1500));
    let main = ours(w!("ezhuthu.main")).expect("main window");
    // SAFETY: COM for this thread; a message to our own window.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        PostMessageW(Some(main), WM_APP_TOGGLE, WPARAM(0), LPARAM(0)).unwrap();
    }
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(page_text(), "", "start with an empty page");

    // The popup is at the caret.
    // SAFETY: plain query.
    let caret = target::find_caret(unsafe { GetForegroundWindow() }, &mut None).expect("caret");
    type_keys("kadal");
    std::thread::sleep(Duration::from_millis(400));
    let at = popup().expect("popup shown");
    println!("caret {caret:?}, popup {at:?}");
    assert!((at.left - caret.x).abs() <= 12, "under the caret");
    assert!((0..60).contains(&(at.top - caret.below)) || at.bottom <= caret.above);
    type_keys(" ");
    let kadal = settled();
    println!("typed: {kadal:?}");
    assert_eq!(kadal, "கடல் ");

    // Backspace opens the word again; 2 picks another suggestion.
    type_keys("<");
    std::thread::sleep(Duration::from_millis(600));
    println!("open again, popup {:?}", popup().expect("open again"));
    type_keys("2");
    let second = settled();
    println!("second suggestion: {second:?}");
    assert!(second != kadal && second.ends_with(' ') && second.matches(' ').count() == 1);

    // Esc leaves it; the next Backspace then deletes as usual.
    type_keys("<~");
    assert_eq!(settled(), second, "Esc leaves the word");
    type_keys("<");
    assert_eq!(settled(), second.trim_end(), "a plain Backspace");
    type_keys(" ");

    // Fast: open again, delete every letter, type another word.
    type_keys("amma <<<<<appa ");
    let text = settled();
    println!("replaced letter by letter: {text:?}");
    assert_eq!(text, format!("{second}அப்பா "));

    // The word before decides: pick another word for "puli" after "uppu".
    let words = |t: &str| t.split(' ').map(str::to_string).collect::<Vec<_>>();
    type_keys("uppu puli2");
    let t = words(&settled());
    let after_salt = t[t.len() - 2].clone();
    type_keys("kaattu puli2");
    let t = words(&settled());
    let after_forest = t[t.len() - 2].clone();
    type_keys("uppu puli kaattu puli ");
    let t = words(&settled());
    println!("uppu puli: {after_salt}, kaattu puli: {after_forest}; then {t:?}");
    assert_ne!(after_salt, after_forest);
    assert_eq!(t[t.len() - 4], after_salt);
    assert_eq!(t[t.len() - 2], after_forest);

    // With the page open in a second browser: each keeps its own mode.
    // SAFETY: plain query.
    let first = unsafe { GetForegroundWindow() };
    let Some(second) = other_page(first) else {
        println!("no second browser: mode per app not tried");
        return;
    };
    let typed_in = |page: HWND, keys: &str| {
        // SAFETY: brings one of the two test pages to the front.
        let _ = unsafe { SetForegroundWindow(page) };
        std::thread::sleep(Duration::from_millis(700));
        let before = page_text();
        type_keys(keys);
        settled()[before.len()..].to_string()
    };
    assert_eq!(
        typed_in(second, "amma "),
        "amma ",
        "off where it was never on"
    );
    // SAFETY: a message to our own window.
    unsafe { PostMessageW(Some(main), WM_APP_TOGGLE, WPARAM(0), LPARAM(0)) }.unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(typed_in(second, "amma "), "அம்மா ", "on here now");
    // SAFETY: as above.
    unsafe { PostMessageW(Some(main), WM_APP_TOGGLE, WPARAM(0), LPARAM(0)) }.unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(typed_in(first, "amma "), "அம்மா ", "still on there");
    assert_eq!(typed_in(second, "amma "), "amma ", "still off here");
    println!("each browser kept its own mode");
}

/// A window showing the test page, other than `first`.
fn other_page(first: HWND) -> Option<HWND> {
    let mut found = None;
    loop {
        let mut buf = [0u16; 20];
        // SAFETY: plain queries.
        let n = unsafe {
            found = FindWindowExW(None, found, PCWSTR::null(), PCWSTR::null()).ok();
            GetWindowTextW(found?, &mut buf)
        };
        let title = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
        if found != Some(first) && title.starts_with("ezhuthu-test [") {
            return found;
        }
    }
}

/// Types nothing: turns Tamil mode on in the first page that comes to the
/// front, then expects it off in the second and on when the first is back.
/// Open the page in two different browsers, one after the other, then close
/// the second.
fn mode_follows_the_app() {
    let start = Instant::now();
    let on = || app::TAMIL_ON.load(std::sync::atomic::Ordering::SeqCst);
    let (mut seen, mut first): (Vec<Option<String>>, bool) = (Vec::new(), false);
    let mut shown = (None, false);
    while start.elapsed().as_secs() < 25 {
        std::thread::sleep(Duration::from_millis(50));
        // SAFETY: plain query.
        let front = apps::app_of(unsafe { GetForegroundWindow() });
        if shown != (front.clone(), on()) {
            shown = (front.clone(), on());
            let name = front.as_deref().and_then(|f| f.rsplit('\\').next());
            println!(
                "{:>5} ms: {name:?} Tamil {}",
                start.elapsed().as_millis(),
                on()
            );
        }
        if text().is_none() {
            continue;
        }
        std::thread::sleep(Duration::from_millis(700));
        if seen.len() == 1 && front != seen[0] {
            assert!(!on(), "off in an app it was never turned on in");
            seen.push(front);
        } else if seen.is_empty() {
            let main = ours(w!("ezhuthu.main")).expect("main window");
            // SAFETY: a message to our own window.
            unsafe { PostMessageW(Some(main), WM_APP_TOGGLE, WPARAM(0), LPARAM(0)) }.unwrap();
            println!("  toggled");
            seen.push(front);
        } else if seen.len() == 2 && front == seen[0] {
            first = true;
            break;
        }
    }
    assert!(first, "the first page never came back to the front");
    assert!(on(), "Tamil mode is on again in the first app");
}

#[test]
#[ignore]
fn types_into_the_test_page() {
    run(scenario);
}

#[test]
#[ignore]
fn mode_follows_the_app_in_front() {
    run(mode_follows_the_app);
}

fn run(scenario: fn()) {
    let typist = std::thread::spawn(move || {
        let result = std::panic::catch_unwind(scenario);
        if let Some(main) = ours(w!("ezhuthu.main")) {
            // SAFETY: asks our own window to quit, as the installer does.
            let _ = unsafe { PostMessageW(Some(main), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
        result
    });
    app::run().unwrap();
    assert!(typist.join().unwrap().is_ok(), "see the message above");
}
