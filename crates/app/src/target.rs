//! Asks the app being typed into about its text: where its caret is, when
//! Windows doesn't know (browsers, VS Code, most newer apps), and to select
//! the word just inserted, so it can be chosen again.
//!
//! Both are calls into another process that may be slow to answer, so they
//! run on a thread of their own, never on the UI thread that serves the
//! keyboard hook.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    AccessibleObjectFromWindow, CUIAutomation8, IAccessible, IUIAutomation2, IUIAutomationElement,
    IUIAutomationTextPattern, IUIAutomationTextPattern2, IUIAutomationTextRange,
    TextPatternRangeEndpoint_End, TextPatternRangeEndpoint_Start, TextUnit_Character,
    UIA_TextPattern2Id, UIA_TextPatternId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GUITHREADINFO, GetGUIThreadInfo, GetWindowRect, GetWindowThreadProcessId, OBJID_CARET,
    PostMessageW,
};
use windows::core::Interface;

use crate::caret::Anchor;
use crate::scintilla::Editor;

/// An app that doesn't answer in this time is given up on.
const ANSWER_TIMEOUT_MS: u32 = 300;
/// How long inserted text may take to appear in the app.
const SETTLE: Duration = Duration::from_millis(250);
/// How long an app may take to offer its text at all: browsers and the like
/// only prepare it when first asked.
const WARM_UP: Duration = Duration::from_millis(800);
const RETRY: Duration = Duration::from_millis(30);
/// How far up from the focused element to look for its text.
const MAX_PARENTS: usize = 30;

pub enum Question {
    /// Where is the caret?
    Caret,
    /// Select this text if it is right before the caret.
    Select(String),
}

pub enum Answer {
    Caret(Option<Anchor>),
    /// The text is selected, and where it is (if known).
    Selected(Option<Anchor>),
    NotSelected,
}

/// The thread; `answers` holds each answer with its question's number.
pub struct Target {
    questions: Sender<(u32, HwndValue, Question)>,
    pub answers: Receiver<(u32, Answer)>,
    /// The number of the latest question; older ones aren't wanted any more.
    latest: Arc<AtomicU32>,
}

/// HWND is a raw pointer (not Send); only its value is passed on.
type HwndValue = isize;

impl Target {
    /// Posts `msg` to `notify` after each answer.
    pub fn start(notify: HWND, msg: u32) -> Self {
        let (questions, queue) = mpsc::channel::<(u32, HwndValue, Question)>();
        let (results, answers) = mpsc::channel();
        let latest = Arc::new(AtomicU32::new(0));
        let newest = latest.clone();
        let notify = notify.0 as isize;
        std::thread::Builder::new()
            .name("ezhuthu-target".into())
            .spawn(move || {
                // SAFETY: COM is initialised for this thread only.
                let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                let mut automation = None;
                let mut silent = HashSet::new();
                while let Ok((id, hwnd, question)) = queue.recv() {
                    let wanted = || newest.load(Ordering::SeqCst) == id;
                    if !wanted() {
                        continue;
                    }
                    let hwnd = HWND(hwnd as *mut _);
                    let answer = match question {
                        Question::Caret => Answer::Caret(find_caret(hwnd, &mut automation)),
                        Question::Select(text) => {
                            select_before_caret(hwnd, &text, &mut automation, &mut silent, wanted)
                        }
                    };
                    if results.send((id, answer)).is_err() {
                        return;
                    }
                    // SAFETY: posting to a window of the UI thread; if it is
                    // gone the call just fails.
                    unsafe {
                        let main = HWND(notify as *mut _);
                        let _ = PostMessageW(Some(main), msg, WPARAM(0), LPARAM(0));
                    }
                }
            })
            .expect("spawning the target thread");
        Self {
            questions,
            answers,
            latest,
        }
    }

    /// Asks about `hwnd`, the window in front, and returns the question's
    /// number. Earlier questions are dropped.
    pub fn ask(&self, hwnd: HWND, question: Question) -> u32 {
        let id = self.latest.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.questions.send((id, hwnd.0 as isize, question));
        id
    }

    /// Drops the question being answered; in particular, nothing will be
    /// selected any more.
    pub fn cancel(&self) {
        self.latest.fetch_add(1, Ordering::SeqCst);
    }
}

/// UI Automation, started on first use and kept.
fn automation(kept: &mut Option<IUIAutomation2>) -> Option<&IUIAutomation2> {
    if kept.is_none() {
        // SAFETY: creating the system's own object on a COM thread.
        *kept = unsafe {
            CoCreateInstance::<_, IUIAutomation2>(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
                .and_then(|a| {
                    a.SetConnectionTimeout(ANSWER_TIMEOUT_MS)?;
                    a.SetTransactionTimeout(ANSWER_TIMEOUT_MS)?;
                    Ok(a)
                })
                .ok()
        };
    }
    kept.as_ref()
}

/// The caret of the focused control in `hwnd`. The older interface comes
/// first: browsers answer it cheaply, while UI Automation makes them keep a
/// description of the whole page.
pub fn find_caret(hwnd: HWND, kept: &mut Option<IUIAutomation2>) -> Option<Anchor> {
    let window = window_rect(hwnd)?;
    let usable = |r: &RECT| is_caret(r, &window);
    accessible_caret(hwnd)
        .filter(usable)
        .or_else(|| automation_caret(automation(kept)?).filter(usable))
        .map(anchor)
}

fn window_rect(hwnd: HWND) -> Option<RECT> {
    let mut window = RECT::default();
    // SAFETY: plain query.
    unsafe { GetWindowRect(hwnd, &mut window) }.ok()?;
    Some(window)
}

fn anchor(r: RECT) -> Anchor {
    Anchor {
        x: r.left,
        below: r.bottom,
        above: r.top,
    }
}

/// Whether `r` can be a caret in `window`: a line of text high and inside.
/// Apps without a caret may answer with an empty or made-up rectangle.
fn is_caret(r: &RECT, window: &RECT) -> bool {
    let height = r.bottom - r.top;
    (4..=400).contains(&height)
        && (window.left..=window.right).contains(&r.left)
        && r.top >= window.top
        && r.top < window.bottom
}

/// The control with the focus in `hwnd` (or itself, if it doesn't say).
fn focused(hwnd: HWND) -> Option<HWND> {
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: plain queries; `info` has its size set as the API requires.
    unsafe { GetGUIThreadInfo(GetWindowThreadProcessId(hwnd, None), &mut info) }.ok()?;
    Some(if info.hwndFocus.0.is_null() {
        hwnd
    } else {
        info.hwndFocus
    })
}

fn accessible_caret(hwnd: HWND) -> Option<RECT> {
    // SAFETY: standard MSAA calls; the interface pointer is taken over by
    // `acc`, which releases it.
    unsafe {
        let focus = focused(hwnd)?;
        let mut acc: Option<IAccessible> = None;
        AccessibleObjectFromWindow(
            focus,
            OBJID_CARET.0 as u32,
            &IAccessible::IID,
            &mut acc as *mut _ as *mut _,
        )
        .ok()?;
        let (mut x, mut y, mut w, mut h) = (0, 0, 0, 0);
        acc?.accLocation(&mut x, &mut y, &mut w, &mut h, &VARIANT::from(0i32))
            .ok()?;
        Some(RECT {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        })
    }
}

fn automation_caret(automation: &IUIAutomation2) -> Option<RECT> {
    // SAFETY: standard UI Automation calls on objects we hold.
    unsafe {
        let focus = automation.GetFocusedElement().ok()?;
        let caret = focus
            .GetCurrentPatternAs::<IUIAutomationTextPattern2>(UIA_TextPattern2Id)
            .and_then(|p| p.GetCaretRange(&mut Default::default()))
            .or_else(|_| {
                text_pattern(automation, focus)
                    .ok_or_else(windows::core::Error::empty)?
                    .GetSelection()?
                    .GetElement(0)
            })
            .ok()?;
        if let Some(r) = first_rect(automation, &caret) {
            return Some(r);
        }
        // An empty range often has no rectangle: take the character before
        // it (its right edge), else the one after.
        let near = caret.Clone().ok()?;
        let moved = near
            .MoveEndpointByUnit(TextPatternRangeEndpoint_Start, TextUnit_Character, -1)
            .ok()?;
        if moved != 0
            && let Some(r) = first_rect(automation, &near)
        {
            return Some(RECT { left: r.right, ..r });
        }
        caret.ExpandToEnclosingUnit(TextUnit_Character).ok()?;
        first_rect(automation, &caret)
    }
}

/// The text `focus` is in: its own or, for an editable part of a web page,
/// that of the page around it.
fn text_pattern(
    automation: &IUIAutomation2,
    focus: IUIAutomationElement,
) -> Option<IUIAutomationTextPattern> {
    // SAFETY: standard UI Automation calls on objects we hold.
    unsafe {
        let walker = automation.ControlViewWalker().ok()?;
        let mut element = focus;
        for _ in 0..MAX_PARENTS {
            if let Ok(p) = element.GetCurrentPatternAs(UIA_TextPatternId) {
                return Some(p);
            }
            element = walker.GetParentElement(&element).ok()?;
        }
        None
    }
}

fn first_rect(automation: &IUIAutomation2, range: &IUIAutomationTextRange) -> Option<RECT> {
    // SAFETY: both arrays are ours to free: the SAFEARRAY came from the call
    // above it, and the RECTs are allocated with CoTaskMemAlloc.
    unsafe {
        let array = range.GetBoundingRectangles().ok()?;
        if array.is_null() {
            return None;
        }
        let mut rects = std::ptr::null_mut();
        let count = automation.SafeArrayToRectNativeArray(array, &mut rects);
        let _ = windows::Win32::System::Ole::SafeArrayDestroy(array);
        // Browsers give an empty range an empty rectangle.
        let first = (count.is_ok_and(|n| n > 0) && !rects.is_null())
            .then(|| *rects)
            .filter(|r| r.bottom > r.top);
        windows::Win32::System::Com::CoTaskMemFree(Some(rects as *const _));
        first
    }
}

/// Selects `text` in the focused control, if it ends right at the caret and
/// nothing is selected. Waits a moment for text that was just typed.
fn select_before_caret(
    hwnd: HWND,
    text: &str,
    kept: &mut Option<IUIAutomation2>,
    silent: &mut HashSet<HwndValue>,
    wanted: impl Fn() -> bool,
) -> Answer {
    if let Some(editor) = focused(hwnd).and_then(Editor::at) {
        return select_in(&editor, text, wanted);
    }
    let Some(automation) = automation(kept) else {
        return Answer::NotSelected;
    };
    let start = Instant::now();
    let range = loop {
        let found = range_before_caret(automation, text);
        if !wanted() {
            return Answer::NotSelected;
        }
        // A window that never offered its text isn't waited for again.
        let patience = match found {
            Ok(range) => break range,
            Err(Missing::Text) => SETTLE,
            Err(Missing::Interface) if silent.contains(&(hwnd.0 as isize)) => Duration::ZERO,
            Err(Missing::Interface) => WARM_UP,
        };
        if start.elapsed() > patience {
            if matches!(found, Err(Missing::Interface)) {
                silent.insert(hwnd.0 as isize);
            }
            return Answer::NotSelected;
        }
        std::thread::sleep(RETRY);
    };
    silent.remove(&(hwnd.0 as isize));
    // What counts is the selection afterwards: browsers may select the text
    // and still report that they took too long.
    // SAFETY: a call on an object we hold.
    let _ = unsafe { range.Select() };
    let start = Instant::now();
    while !is_selected(automation, text) {
        if start.elapsed() > SETTLE {
            return Answer::NotSelected;
        }
        std::thread::sleep(RETRY);
    }
    let place = window_rect(hwnd).and_then(|window| {
        first_rect(automation, &range)
            .filter(|r| is_caret(r, &window))
            .map(anchor)
    });
    Answer::Selected(place)
}

/// As `select_before_caret`, in a Scintilla editor.
fn select_in(editor: &Editor, text: &str, wanted: impl Fn() -> bool) -> Answer {
    let asked = Instant::now();
    loop {
        let found = editor.before_caret(text);
        match found {
            _ if !wanted() => return Answer::NotSelected,
            Some(start) if editor.select(start, text.len()) => {
                return Answer::Selected(editor.place(start));
            }
            Some(_) => return Answer::NotSelected,
            None if asked.elapsed() > SETTLE => return Answer::NotSelected,
            None => std::thread::sleep(RETRY),
        }
    }
}

/// Why the text right before the caret can't be selected.
enum Missing {
    /// The app doesn't offer its text (yet).
    Interface,
    /// There is other text before the caret (or the word isn't there yet).
    Text,
}

/// The focused control's selection (empty at the caret when nothing is
/// selected), if it has just one.
fn selection(automation: &IUIAutomation2) -> Option<IUIAutomationTextRange> {
    // SAFETY: standard UI Automation calls on objects we hold.
    unsafe {
        let focus = automation.GetFocusedElement().ok()?;
        let all = text_pattern(automation, focus)?.GetSelection().ok()?;
        if all.Length().ok()? != 1 {
            return None;
        }
        all.GetElement(0).ok()
    }
}

/// The text in `range`. Web pages turn a space at the end into a no-break
/// space.
fn text_of(range: &IUIAutomationTextRange) -> Option<String> {
    // SAFETY: a call on an object we hold.
    let text = unsafe { range.GetText(-1) }.ok()?;
    Some(text.to_string().replace('\u{A0}', " "))
}

fn is_selected(automation: &IUIAutomation2, text: &str) -> bool {
    selection(automation).and_then(|r| text_of(&r)).as_deref() == Some(text)
}

fn range_before_caret(
    automation: &IUIAutomation2,
    text: &str,
) -> Result<IUIAutomationTextRange, Missing> {
    let range = selection(automation).ok_or(Missing::Interface)?;
    move_start_before(&range, text).ok_or(Missing::Text)?;
    Ok(range)
}

/// Extends `range`, empty at the caret, back over `text` if that is what is
/// there.
fn move_start_before(range: &IUIAutomationTextRange, text: &str) -> Option<()> {
    let (start, end) = (TextPatternRangeEndpoint_Start, TextPatternRangeEndpoint_End);
    // SAFETY: standard UI Automation calls on an object we hold.
    unsafe {
        if range.CompareEndpoints(start, range, end).ok()? != 0 {
            return None;
        }
        // A "character" may be a letter with its vowel sign, so this may go
        // back too far; then come forward until just `text` is left.
        let chars = text.chars().count() as i32;
        range
            .MoveEndpointByUnit(start, TextUnit_Character, -chars)
            .ok()?;
        for _ in 0..=chars {
            let got = text_of(range)?;
            if got == text {
                return Some(());
            }
            if !got.ends_with(text) {
                return None;
            }
            range
                .MoveEndpointByUnit(start, TextUnit_Character, 1)
                .ok()?;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowTextW};

    #[test]
    fn only_a_line_inside_the_window_is_a_caret() {
        let rect = |left, top, right, bottom| RECT {
            left,
            top,
            right,
            bottom,
        };
        let window = rect(100, 100, 900, 700);
        assert!(is_caret(&rect(200, 300, 201, 320), &window));
        assert!(!is_caret(&rect(0, 0, 0, 0), &window), "no caret");
        assert!(!is_caret(&rect(0, 0, 1, 20), &window), "elsewhere");
        assert!(
            !is_caret(&rect(100, 100, 900, 700), &window),
            "a whole page"
        );
    }

    /// Asks whatever window is in front once the title says it is ready, and
    /// prints the answers. Run with the text to select in EZHUTHU_TEXT:
    /// cargo test -p ezhuthu asks_the_window_in_front -- --ignored --nocapture
    #[test]
    #[ignore]
    fn asks_the_window_in_front() {
        let title = || {
            let mut buf = [0u16; 200];
            // SAFETY: plain queries.
            unsafe {
                let n = GetWindowTextW(GetForegroundWindow(), &mut buf);
                String::from_utf16_lossy(&buf[..n.max(0) as usize])
            }
        };
        let start = Instant::now();
        while !title().contains("ezhuthu-test") {
            assert!(start.elapsed().as_secs() < 15, "in front: {}", title());
            std::thread::sleep(Duration::from_millis(100));
        }
        std::thread::sleep(Duration::from_millis(700));
        // SAFETY: COM for this test's thread; plain query.
        let hwnd = unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            GetForegroundWindow()
        };
        let still_in_front = || {
            let t = title();
            assert!(t.contains("ezhuthu-test"), "lost the focus; try again");
            println!("window: {t}");
        };
        still_in_front();
        let mut kept = None;
        for _ in 0..2 {
            let t = Instant::now();
            println!(
                "MSAA caret {:?} in {:?}",
                accessible_caret(hwnd),
                t.elapsed()
            );
        }
        for _ in 0..2 {
            let t = Instant::now();
            let found = automation(&mut kept).and_then(automation_caret);
            println!("UIA caret {found:?} in {:?}", t.elapsed());
        }
        still_in_front();
        let text = std::env::var("EZHUTHU_TEXT").unwrap_or("அம்மா ".into());
        let t = Instant::now();
        let other = select_before_caret(hwnd, "வேறு ", &mut kept, &mut HashSet::new(), || true);
        let other = matches!(other, Answer::Selected(_));
        println!("selects other text: {other} in {:?}", t.elapsed());
        let t = Instant::now();
        let selected =
            match select_before_caret(hwnd, &text, &mut kept, &mut HashSet::new(), || true) {
                Answer::Selected(place) => format!("yes, at {place:?}"),
                _ => "no".into(),
            };
        println!("selects {text:?}: {selected} in {:?}", t.elapsed());
        std::thread::sleep(Duration::from_millis(400));
        still_in_front();
    }
}
