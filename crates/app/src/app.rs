//! App state and the Win32 event handlers.
//!
//! Tamil mode is toggled with the global hotkey. While it is on, a
//! low-level keyboard hook watches every key:
//! - a letter starts (or extends) a word; the popup shows its candidates
//!   at the caret without taking focus;
//! - Space / Enter / a digit commit the word (Tamil text goes to the app);
//! - when no word is in progress, everything else passes through, so
//!   digits, punctuation, Enter, arrows and shortcuts work as usual;
//! - mid-word, any other key commits the word first, then does its job;
//! - Backspace right after a word opens it again (see `App::reopen_last`).
//!
//! Ordering: committed text is queued (`outbox`) and injected from the
//! message loop, tagged with `insert::MARK`. Until every tagged event has
//! come back through the hook, real keys that would pass are queued behind
//! it instead, so output can never overtake earlier text.
//!
//! State lives in a thread-local `RefCell`. Win32 calls back into our
//! procedures synchronously, so handlers borrow it briefly through
//! `with_app` and never hold it across calls that pump messages; a
//! re-entrant call finds it busy and falls back to a safe default.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use ezhuthu_xlit::Transliterator;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, InvalidateRect, PAINTSTRUCT};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, GetKeyboardLayout, HOT_KEY_MODIFIERS, MAPVK_VK_TO_VSC,
    MOD_NOREPEAT, MapVirtualKeyW, RegisterHotKey, ToUnicodeEx, UnregisterHotKey, VK_BACK,
    VK_CAPITAL, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_LCONTROL, VK_LEFT,
    VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_RCONTROL, VK_RETURN, VK_RIGHT, VK_RMENU, VK_RSHIFT,
    VK_RWIN, VK_SHIFT, VK_SNAPSHOT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    EVENT_SYSTEM_FOREGROUND, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, HHOOK,
    HWND_TOPMOST, IsDialogMessageW, KBDLLHOOKSTRUCT, KillTimer, LLKHF_EXTENDED, MA_NOACTIVATE, MSG,
    PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SW_HIDE,
    SWP_NOACTIVATE, SWP_NOZORDER, SWP_SHOWWINDOW, SetTimer, SetWindowPos, SetWindowsHookExW,
    ShowWindow, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WINEVENT_OUTOFCONTEXT,
    WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_HOTKEY,
    WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_PAINT, WM_RBUTTONUP,
    WM_SYSKEYDOWN, WM_TIMER, WM_USER, WNDCLASSEXW,
};
use windows::core::w;

use crate::apps::{self, Apps};
use crate::badge::Badge;
use crate::caret;
use crate::compose::Composer;
use crate::config::{Config, InsertMode};
use crate::context;
use crate::convert;
use crate::engine::{COMPLETE_FROM, Engine, Event, suggest};
use crate::focus;
use crate::history::History;
use crate::hotkey::{Hotkey, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN};
use crate::insert::{self, Delivered, Out, Paster, SavedClipboard};
use crate::learned::{self, Learned};
use crate::popup::{Popup, View};
use crate::settings;
use crate::target::{Answer, Question, Target};
use crate::tray::{self, Tray};
use crate::welcome;
use crate::win::{error_box, instance};

const WM_APP_TRAY: u32 = WM_APP + 1;
const WM_APP_ENGINE: u32 = WM_APP + 2;
const WM_APP_TOGGLE: u32 = WM_APP + 3;
const WM_APP_FLUSH: u32 = WM_APP + 4;
const WM_APP_FOREGROUND: u32 = WM_APP + 5;
/// Opens Settings; sent by a second launch of ezhuthu.exe (see main.rs).
pub const WM_APP_SETTINGS: u32 = WM_APP + 6;
/// Saves the learned words after a pick changed them.
const WM_APP_SAVE_LEARNED: u32 = WM_APP + 7;
/// The convert-selection shortcut, caught by the hook in Tamil mode.
const WM_APP_CONVERT: u32 = WM_APP + 8;
/// The paste thread finished a batch.
const WM_APP_PASTED: u32 = WM_APP + 9;
/// An app answered a question about its text (see `target`).
const WM_APP_TARGET: u32 = WM_APP + 10;
const CONVERT_HOTKEY_ID: i32 = 2;
/// Polls convert selection's waits (keys released, clipboard changed).
const CONVERT_TIMER: usize = 1;
const CONVERT_TICK_MS: u32 = 30;
/// Animates convert selection's progress badge (about 60 frames a second).
const BADGE_TIMER: usize = 2;
const BADGE_TICK_MS: u32 = 16;
/// The popup waits this long for an app to say where its caret is, then
/// shows by the mouse.
const CARET_TIMER: usize = 3;
const CARET_WAIT_MS: u32 = 150;
/// Backspace waits this long for an app to select the last word, then just
/// deletes a character.
const REOPEN_TIMER: usize = 4;
const REOPEN_WAIT_MS: u32 = 1300;
/// After Tab, the focus may be in a password field before we hear of it: for
/// this long, letters are passed on as they are.
const TAB_SETTLE: Duration = Duration::from_millis(80);
/// Give up on convert selection if the shortcut's keys are still held, or
/// nothing reaches the clipboard, after this long.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(3);
const COPY_TIMEOUT: Duration = Duration::from_millis(1500);
/// After Print Screen mid-word, the first window to take the focus within
/// this long is taken to be the screen capture tool (see `Capture`).
const CAPTURE_GRACE: Duration = Duration::from_secs(3);
const NIN_SELECT: u32 = WM_USER;
const HOTKEY_ID: i32 = 1;
/// Tamil candidates shown at most (the popup adds a row for English).
const MAX_ROWS: usize = 9;
/// Words kept in the candidate cache before it is cleared.
const MAX_CACHE: usize = 2000;
/// Give up waiting for our injected events after this long (e.g. UIPI
/// silently dropped them), so real keys are never held back for good.
const IN_FLIGHT_TIMEOUT: Duration = Duration::from_millis(500);
/// Added for each paste to get through first (it waits for the target).
const PASTE_TIMEOUT: Duration = Duration::from_millis(300);

enum Status {
    Loading,
    Ready,
    Failed(String),
}

/// Whether Tamil mode is on, for the live tests (`App` is another thread's).
#[cfg(test)]
pub static TAMIL_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

struct App {
    main: HWND,
    popup: Popup,
    tray: Tray,
    config: Config,
    config_path: PathBuf,
    hotkey: Option<Hotkey>,
    engine: Engine,
    xlit: Option<Arc<Transliterator>>,
    status: Status,
    cache: HashMap<String, Vec<String>>,
    /// Dictionary completions per word (cleared with `cache`).
    completions: HashMap<String, Option<String>>,
    pending: HashSet<String>,
    /// The word (cache key) whose candidates the popup shows; see `shown`.
    shown_key: Option<String>,
    /// Picks remembered across sessions, and their file (None: not saved).
    learned: Learned,
    learned_path: Option<PathBuf>,
    learned_dirty: bool,
    /// Words inserted, for predictions, and their file (None: not saved).
    history: History,
    history_path: Option<PathBuf>,
    history_dirty: bool,
    /// Picks that depend on the word before, and their file.
    context: context::Context,
    context_path: Option<PathBuf>,
    context_dirty: bool,
    /// The word just inserted, until another key is pressed.
    last: Option<Inserted>,
    /// The Tamil word right before the one being typed.
    previous: Option<String>,
    /// Backspace was pressed right after a word: waiting for its app to
    /// select it. Keys pressed meanwhile are held.
    reopening: Option<Reopening>,
    /// The word being typed is this one, opened again: it is selected in
    /// its app, so whatever is inserted replaces it.
    reopened: Option<Inserted>,
    /// Asks the app being typed into, off this thread.
    target: Target,
    /// When a Tab was last passed on to the app (see `TAB_SETTLE`).
    tabbed: Option<Instant>,
    /// The popup waits for the answer to this question (the caret).
    placing: Option<u32>,
    apps: Apps,
    /// Tamil mode: the keyboard hook is installed.
    on: bool,
    kb_hook: Option<HHOOK>,
    fg_hook: Option<HWINEVENTHOOK>,
    composer: Composer,
    visible: bool,
    /// Where the popup was placed (its caret) and its current size, so it can
    /// grow or shrink with the list.
    anchor: Option<caret::Anchor>,
    popup_size: (i32, i32),
    /// Keys whose key-down we swallowed; their key-up is swallowed too.
    swallowed: HashSet<u16>,
    /// Output waiting to be injected, in order.
    outbox: Vec<Out>,
    flush_posted: bool,
    /// Our injected events that haven't come back through the hook yet.
    in_flight: usize,
    in_flight_since: Instant,
    in_flight_timeout: Duration,
    /// Delivers pasted text off this thread, and its batches not done yet.
    paster: Paster,
    pasting: usize,
    /// One-off message shown in the hint line until the next key.
    flash: Option<String>,
    convert_hotkey: Option<Hotkey>,
    converting: Option<Converting>,
    capture: Option<Capture>,
    badge: Badge,
}

/// Print Screen was pressed mid-word: the word and popup stay while a screen
/// capture tool (e.g. the Snipping Tool overlay) has the focus, so they show
/// in the screenshot, and typing resumes when the focus returns to `target`.
struct Capture {
    target: HWND,
    since: Instant,
    /// The process of the first window that took the focus afterwards.
    tool: Option<u32>,
}

fn process_of(hwnd: HWND) -> u32 {
    let mut pid = 0;
    // SAFETY: plain query.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid
}

/// A word as it was inserted.
#[derive(Debug, Clone)]
struct Inserted {
    /// The window it was typed into.
    target: HWND,
    /// What was typed for it, and the text inserted.
    typed: String,
    text: String,
    /// The word itself, its letters (for the history), and the word before.
    word: String,
    key: Option<String>,
    previous: Option<String>,
}

struct Reopening {
    question: u32,
    word: Inserted,
    held: Vec<(KeyEvent, Pressed)>,
}

/// The popup's list: `tamil` suggestions, then the word as typed (English).
#[derive(Debug, Default)]
struct Options {
    words: Vec<String>,
    tamil: usize,
}

/// The whole word the current letters may complete to (shown dimmed, apart
/// from the suggestions; only Tab inserts it).
#[derive(Debug, Clone, PartialEq)]
struct Completion {
    word: String,
    /// The letters once typed for it (from the typing history), if known;
    /// dictionary completions have none.
    letters: Option<String>,
}

impl Options {
    fn len(&self) -> usize {
        self.words.len()
    }

    fn is_empty(&self) -> bool {
        self.words.is_empty()
    }
}

/// A convert selection in progress, in `target` (the window it started in;
/// if another window comes to the front it is cancelled).
struct Converting {
    target: HWND,
    stage: Stage,
}

enum Stage {
    /// Waiting for the user to let go of the shortcut's keys, so our Ctrl+C
    /// isn't read as Ctrl+Alt+C.
    Release { since: Instant },
    /// Ctrl+C sent; waiting for the selection to reach the clipboard.
    Copy {
        since: Instant,
        sequence: u32,
        saved: SavedClipboard,
    },
    /// Waiting for the engine to transliterate the words.
    Words { text: String, keys: Vec<String> },
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
}

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|cell| match cell.try_borrow_mut() {
        Ok(mut app) => app.as_mut().map(f),
        Err(_) => None,
    })
}

fn post(hwnd: HWND, msg: u32) {
    // SAFETY: posting to our own window.
    let _ = unsafe { PostMessageW(Some(hwnd), msg, WPARAM(0), LPARAM(0)) };
}

// ---------------------------------------------------------------- startup

pub fn run() -> Result<()> {
    let config_path = Config::path()?;
    let (config, config_error) = match Config::load_or_create(&config_path) {
        Ok(c) => (c, None),
        Err(e) => {
            // Saving settings replaces the file, so keep the user's. No tour
            // either: it isn't their first run, and closing it saves.
            let kept = match Config::keep_unreadable(&config_path) {
                Ok(copy) => format!("\nYour file is kept as {}.", copy.display()),
                Err(_) => String::new(),
            };
            let defaults = Config {
                welcome_shown: true,
                ..Config::default()
            };
            (defaults, Some(format!("{e:#}{kept}")))
        }
    };

    let main = create_main_window()?;
    let popup = Popup::create(Some(popup_proc), popup_rows(config.beam))?;
    let badge = Badge::create()?;
    let tray = Tray::add(main, WM_APP_TRAY, &tooltip(&config, false))?;
    // SAFETY: the string is a valid NUL-terminated literal.
    TASKBAR_CREATED.set(unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) });

    // An unreadable file is reported but not overwritten: picks are then
    // only kept for this session.
    let learned_path = Learned::path().ok();
    let learned = match learned_path.as_deref().map(Learned::load) {
        Some(Ok(l)) => Some(l),
        Some(Err(e)) => {
            eprintln!("learned words not loaded: {e:#}");
            None
        }
        None => None,
    };
    let learned_path = learned_path.filter(|_| learned.is_some());
    let learned = learned.unwrap_or_default();
    let history_path = History::path().ok();
    let history = match history_path.as_deref().map(History::load) {
        Some(Ok(h)) => Some(h),
        Some(Err(e)) => {
            eprintln!("typing history not loaded: {e:#}");
            None
        }
        None => None,
    };
    let history_path = history_path.filter(|_| history.is_some());
    let history = history.unwrap_or_default();
    let context_path = context::Context::path().ok();
    let context = match context_path.as_deref().map(context::Context::load) {
        Some(Ok(c)) => Some(c),
        Some(Err(e)) => {
            eprintln!("words in context not loaded: {e:#}");
            None
        }
        None => None,
    };
    let context_path = context_path.filter(|_| context.is_some());
    let context = context.unwrap_or_default();

    focus::start();
    let engine = Engine::start(config.assets_dir(), config.beam, main, WM_APP_ENGINE);
    let mut app = App {
        main,
        popup,
        tray,
        config,
        config_path,
        hotkey: None,
        engine,
        xlit: None,
        status: Status::Loading,
        cache: HashMap::new(),
        completions: HashMap::new(),
        pending: HashSet::new(),
        shown_key: None,
        learned,
        learned_path,
        learned_dirty: false,
        history,
        history_path,
        history_dirty: false,
        context,
        context_path,
        context_dirty: false,
        last: None,
        previous: None,
        reopening: None,
        reopened: None,
        target: Target::start(main, WM_APP_TARGET),
        tabbed: None,
        placing: None,
        apps: Apps::default(),
        on: false,
        kb_hook: None,
        fg_hook: None,
        composer: Composer::default(),
        visible: false,
        anchor: None,
        popup_size: (0, 0),
        swallowed: HashSet::new(),
        outbox: Vec::new(),
        flush_posted: false,
        in_flight: 0,
        in_flight_since: Instant::now(),
        in_flight_timeout: IN_FLIGHT_TIMEOUT,
        paster: Paster::start(main, WM_APP_PASTED),
        pasting: 0,
        flash: None,
        convert_hotkey: None,
        converting: None,
        capture: None,
        badge,
    };
    if let Some(e) = config_error {
        app.tray
            .notify("Settings file has an error (using defaults)", &e, true);
    }
    app.register_hotkeys();
    app.watch_foreground();
    let first_run = !app.config.welcome_shown;
    APP.with(|cell| *cell.borrow_mut() = Some(app));
    if first_run {
        open_welcome();
    }

    let mut msg = MSG::default();
    // SAFETY: standard message loop on the thread that owns our windows.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            // Tab, Enter and Esc in the Settings window behave like a dialog.
            if settings::hwnd().is_some_and(|h| IsDialogMessageW(h, &msg).as_bool()) {
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    APP.with(|cell| cell.borrow_mut().take());
    Ok(())
}

/// Popup rows for `beam` suggestions: the Tamil ones that fit, plus English.
fn popup_rows(beam: usize) -> usize {
    beam.min(MAX_ROWS) + 1
}

fn tooltip(config: &Config, on: bool) -> String {
    let state = if on {
        "Tamil mode ON"
    } else {
        "Tamil mode off"
    };
    format!("Ezhuthu: {state} ({} to toggle)", config.hotkey)
}

fn create_main_window() -> Result<HWND> {
    let class = w!("ezhuthu.main");
    // SAFETY: the class struct is fully initialised. The window is never
    // shown; it receives the hotkey, tray, engine and flush messages.
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(main_proc),
            hInstance: instance(),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        Ok(CreateWindowExW(
            Default::default(),
            class,
            w!("ezhuthu"),
            Default::default(),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance()),
            None,
        )?)
    }
}

// ---------------------------------------------------------------- app logic

/// What a key means with the modifiers held when it was pressed.
#[derive(Debug, Clone, Copy)]
struct Pressed {
    ctrl: bool,
    alt: bool,
    shift: bool,
    win: bool,
    /// The character it types, if any.
    ch: Option<char>,
}

impl Pressed {
    /// Whether the focus stays where it is when an app gets this key.
    fn stays(&self, vk: u16) -> bool {
        self.ch.is_some() || vk == VK_BACK.0 || vk == VK_DELETE.0
    }

    fn now(ev: &KeyEvent) -> Self {
        Self {
            ctrl: down(VK_CONTROL.0),
            alt: down(VK_MENU.0),
            shift: down(VK_SHIFT.0),
            win: down(VK_LWIN.0) || down(VK_RWIN.0),
            // Control characters (Tab, Esc, Enter…) count as "not text".
            ch: ev
                .down
                .then(|| key_char(ev.vk as u32, ev.scan))
                .flatten()
                .filter(|c| !c.is_control()),
        }
    }
}

/// A key event as seen by the low-level hook.
#[derive(Clone, Copy)]
struct KeyEvent {
    vk: u16,
    scan: u32,
    down: bool,
    extended: bool,
    ours: bool,
}

impl App {
    /// Registers both shortcuts: Tamil mode's and convert selection's.
    fn register_hotkeys(&mut self) {
        self.register_hotkey();
        self.register_convert_hotkey();
    }

    fn register_convert_hotkey(&mut self) {
        // SAFETY: unregistering an id that isn't registered is harmless.
        let _ = unsafe { UnregisterHotKey(Some(self.main), CONVERT_HOTKEY_ID) };
        self.convert_hotkey = None;
        if self.config.convert_hotkey.is_empty() {
            return;
        }
        let hotkey = match Hotkey::parse(&self.config.convert_hotkey) {
            Ok(h) => h,
            Err(e) => {
                self.tray.notify(
                    "Invalid convert shortcut in settings",
                    &format!("{e:#}"),
                    true,
                );
                return;
            }
        };
        let mods = HOT_KEY_MODIFIERS(hotkey.modifiers) | MOD_NOREPEAT;
        // SAFETY: plain registration for our window.
        let registered =
            unsafe { RegisterHotKey(Some(self.main), CONVERT_HOTKEY_ID, mods, hotkey.vk) };
        if registered.is_err() {
            self.tray.notify(
                "Convert shortcut unavailable",
                &format!(
                    "{} is used by another app. Change it in Settings.",
                    self.config.convert_hotkey
                ),
                true,
            );
        }
        self.convert_hotkey = Some(hotkey);
    }

    // ------------------------------------------------------ convert selection

    /// The convert shortcut was pressed: start copying the selection once
    /// its keys are released.
    fn start_convert(&mut self) {
        if self.converting.is_some() {
            return;
        }
        match &self.status {
            Status::Ready => {}
            Status::Loading => {
                self.tray.notify(
                    "Ezhuthu",
                    "The model is still loading; try again in a moment.",
                    false,
                );
                return;
            }
            Status::Failed(e) => {
                let e = e.clone();
                self.tray.notify("The model isn't loaded", &e, true);
                return;
            }
        }
        // SAFETY: plain query.
        let target = unsafe { GetForegroundWindow() };
        if target.0.is_null() || settings::hwnd() == Some(target) || focus::in_password_field() {
            return;
        }
        if insert::blocked_by_uipi(target) {
            self.tray.notify(
                "This window runs as administrator",
                "Windows blocks Ezhuthu from changing its text; other windows work.",
                true,
            );
            return;
        }
        self.discard();
        self.converting = Some(Converting {
            target,
            stage: Stage::Release {
                since: Instant::now(),
            },
        });
        self.badge.start(target);
        // SAFETY: timers on our own window; the convert timer is killed in
        // `end_convert_wait`, the badge timer once the badge has faded out.
        unsafe {
            SetTimer(Some(self.main), CONVERT_TIMER, CONVERT_TICK_MS, None);
            SetTimer(Some(self.main), BADGE_TIMER, BADGE_TICK_MS, None);
        }
    }

    fn end_convert_wait(&self) {
        // SAFETY: killing our own timer (harmless if it isn't running).
        let _ = unsafe { KillTimer(Some(self.main), CONVERT_TIMER) };
    }

    /// Stops convert selection, telling the user why (if `why` is given).
    fn cancel_convert(&mut self, why: Option<&str>) {
        self.end_convert_wait();
        if let Some(Converting {
            stage: Stage::Copy { saved, .. },
            ..
        }) = self.converting.take()
        {
            let _ = insert::restore_clipboard(&saved);
        }
        if let Some(why) = why {
            self.tray.notify("Convert selection", why, false);
        }
    }

    /// Timer tick: advances the waits of convert selection.
    fn convert_tick(&mut self) {
        let Some(job) = self.converting.take() else {
            self.end_convert_wait();
            return;
        };
        // SAFETY: plain query.
        if unsafe { GetForegroundWindow() } != job.target {
            self.converting = Some(job);
            self.cancel_convert(Some("Cancelled: another window came to the front."));
            return;
        }
        let target = job.target;
        match job.stage {
            Stage::Release { since } => {
                let held = [VK_CONTROL, VK_MENU, VK_SHIFT, VK_LWIN, VK_RWIN]
                    .iter()
                    .any(|k| down(k.0));
                // Nor while a paste still has its text on the clipboard.
                if held || self.pasting > 0 {
                    if since.elapsed() < RELEASE_TIMEOUT {
                        self.converting = Some(Converting {
                            target,
                            stage: Stage::Release { since },
                        });
                    } else {
                        self.end_convert_wait();
                    }
                    return;
                }
                let saved = match insert::save_clipboard() {
                    Ok(saved) => saved,
                    Err(e) => {
                        self.end_convert_wait();
                        self.tray
                            .notify("Convert selection", &format!("{e:#}"), true);
                        return;
                    }
                };
                let sequence = insert::clipboard_sequence();
                self.emit(Out::Copy);
                self.converting = Some(Converting {
                    target,
                    stage: Stage::Copy {
                        since: Instant::now(),
                        sequence,
                        saved,
                    },
                });
            }
            Stage::Copy {
                since,
                sequence,
                saved,
            } => {
                // Some apps empty the clipboard before writing to it, so wait
                // for text, not just for a change.
                let text = if insert::clipboard_sequence() != sequence {
                    insert::clipboard_text().ok().flatten()
                } else {
                    None
                };
                let Some(text) = text else {
                    self.converting = Some(Converting {
                        target,
                        stage: Stage::Copy {
                            since,
                            sequence,
                            saved,
                        },
                    });
                    if since.elapsed() > COPY_TIMEOUT {
                        self.cancel_convert(Some(
                            "Nothing was copied. Select some text first, then press the shortcut.",
                        ));
                    }
                    return;
                };
                self.end_convert_wait();
                if let Err(e) = insert::restore_clipboard(&saved) {
                    eprintln!("clipboard not restored: {e:#}");
                }
                self.convert_text(target, text);
            }
            // Driven by engine events, not the timer.
            stage @ Stage::Words { .. } => {
                self.end_convert_wait();
                self.converting = Some(Converting { target, stage });
            }
        }
    }

    /// The selection was copied: get its words transliterated.
    fn convert_text(&mut self, target: HWND, text: String) {
        let keys = convert::keys(&text);
        let why = if keys.is_empty() {
            Some("The selection has no English letters to convert.".to_string())
        } else if text.chars().count() > convert::MAX_CHARS {
            Some(format!(
                "Select less text: up to {} characters at a time.",
                convert::MAX_CHARS
            ))
        } else if keys.len() > convert::MAX_WORDS {
            Some(format!(
                "Select less text: up to {} different words at a time.",
                convert::MAX_WORDS
            ))
        } else {
            None
        };
        if let Some(why) = why {
            self.tray.notify("Convert selection", &why, false);
            return;
        }
        let missing = keys.iter().filter(|k| !self.cache.contains_key(*k)).count();
        if missing > 30 {
            self.tray.notify(
                "Convert selection",
                &format!("Converting {missing} words…"),
                false,
            );
        }
        self.converting = Some(Converting {
            target,
            stage: Stage::Words { text, keys },
        });
        self.convert_ready();
    }

    /// Pastes the converted text once every word is transliterated
    /// (re-requesting any the cache lost meanwhile).
    fn convert_ready(&mut self) {
        let Some(Converting {
            stage: Stage::Words { keys, .. },
            ..
        }) = &self.converting
        else {
            return;
        };
        let missing: Vec<String> = keys
            .iter()
            .filter(|k| !self.cache.contains_key(*k))
            .cloned()
            .collect();
        if !missing.is_empty() {
            for key in missing {
                self.request_key(key);
            }
            return;
        }
        let Some(Converting {
            target,
            stage: Stage::Words { text, .. },
        }) = self.converting.take()
        else {
            return;
        };
        // SAFETY: plain query.
        if unsafe { GetForegroundWindow() } != target {
            self.tray.notify(
                "Convert selection",
                "Cancelled: another window came to the front.",
                false,
            );
            return;
        }
        let tamil = convert::convert(&text, |key| {
            let mut list = self.cache.get(key)?.clone();
            if self.config.remember_picks {
                self.learned.apply(key, &mut list);
            }
            list.into_iter().next()
        });
        self.emit(Out::Paste(tamil));
        self.badge.done();
    }

    fn register_hotkey(&mut self) {
        // SAFETY: unregistering an id that isn't registered is harmless.
        let _ = unsafe { UnregisterHotKey(Some(self.main), HOTKEY_ID) };
        self.hotkey = None;
        let hotkey = match Hotkey::parse(&self.config.hotkey) {
            Ok(h) => h,
            Err(e) => {
                self.tray
                    .notify("Invalid hotkey in settings", &format!("{e:#}"), true);
                return;
            }
        };
        let mods = HOT_KEY_MODIFIERS(hotkey.modifiers) | MOD_NOREPEAT;
        // SAFETY: plain registration for our window.
        let registered = unsafe { RegisterHotKey(Some(self.main), HOTKEY_ID, mods, hotkey.vk) };
        eprintln!("hotkey {}: {:?}", self.config.hotkey, registered);
        if registered.is_err() {
            self.tray.notify(
                "Hotkey unavailable",
                &format!(
                    "{} is used by another app. Change it in the settings file.",
                    self.config.hotkey
                ),
                true,
            );
        }
        self.hotkey = Some(hotkey);
    }

    /// The user turned Tamil mode on or off.
    fn choose_mode(&mut self, on: bool) {
        // SAFETY: plain query.
        if let Some(app) = apps::app_of(unsafe { GetForegroundWindow() }) {
            self.apps.switch_to(app);
        }
        self.set_mode(on, true);
        if self.config.mode_per_app {
            self.apps.set(self.on);
        }
    }

    /// Hears of every window that comes to the front, while that matters: in
    /// Tamil mode (the word is dropped), or if each app has its own mode.
    fn watch_foreground(&mut self) {
        let wanted = self.on || self.config.mode_per_app;
        if wanted == self.fg_hook.is_some() {
            return;
        }
        // SAFETY: installing and removing our own hook; its callback runs
        // from this thread's message loop.
        unsafe {
            if let Some(hook) = self.fg_hook.take() {
                let _ = UnhookWinEvent(hook);
                return;
            }
            let hook = SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                None,
                Some(foreground_changed),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            );
            self.fg_hook = (!hook.0.is_null()).then_some(hook);
        }
    }

    /// Turns Tamil mode on or off; `tell` the user about problems (not when
    /// it only follows the app in front).
    fn set_mode(&mut self, on: bool, tell: bool) {
        if on == self.on {
            return;
        }
        self.on = on;
        // Events still on their way back would never be counted once the
        // hook is gone; start each mode change with a clean slate.
        self.in_flight = 0;
        if on {
            // SAFETY: installing our own hooks; removed in the `else` branch.
            unsafe {
                self.kb_hook =
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), Some(instance()), 0)
                        .ok();
            }
            if self.kb_hook.is_none() {
                self.on = false;
                self.tray.notify(
                    "Couldn't start Tamil mode",
                    "Windows refused the keyboard hook.",
                    true,
                );
            } else if tell && let Status::Failed(e) = &self.status {
                let e = e.clone();
                self.tray.notify("The model isn't loaded", &e, true);
            }
            // SAFETY: plain query.
            let fg = unsafe { GetForegroundWindow() };
            if tell && !fg.0.is_null() && insert::blocked_by_uipi(fg) {
                self.tray.notify(
                    "This window runs as administrator",
                    "Windows blocks Tamil typing into it; other windows work.",
                    true,
                );
            }
        } else {
            self.give_up_reopening();
            self.discard();
            self.last = None;
            if let Some(h) = self.kb_hook.take() {
                // SAFETY: unhooking our own hook.
                let _ = unsafe { UnhookWindowsHookEx(h) };
            }
            self.swallowed.clear();
            // Forget what was typed this session.
            self.cache.clear();
            self.completions.clear();
        }
        #[cfg(test)]
        TAMIL_ON.store(self.on, std::sync::atomic::Ordering::SeqCst);
        self.watch_foreground();
        let tip = tooltip(&self.config, self.on);
        self.tray.set_state(self.on, &tip);
    }

    /// Reloads the model with a new number of suggestions (beam size).
    fn restart_engine(&mut self, beam: usize) {
        self.discard();
        // Dropping the old engine ends its thread once its queue is empty.
        self.engine = Engine::start(self.config.assets_dir(), beam, self.main, WM_APP_ENGINE);
        self.xlit = None;
        self.status = Status::Loading;
        self.cache.clear();
        self.completions.clear();
        self.pending.clear();
        self.popup.set_rows(popup_rows(beam));
        self.cancel_convert(None);
    }

    /// The popup's options once the word's Tamil candidates are known: those
    /// that fit, then the word as typed, for English without leaving Tamil mode.
    fn candidates(&self) -> Options {
        self.options(self.composer.key().as_deref())
    }

    /// What the popup shows: the current options, or until they arrive the
    /// last ones shown for this word, so the rows don't blank out (flicker)
    /// on every letter.
    fn shown(&self) -> Options {
        match self.candidates() {
            list if list.is_empty() => self.options(self.shown_key.as_deref()),
            list => list,
        }
    }

    /// The Tamil candidates of `key` that fit, then the current word as typed.
    /// A completion is never among them: these are what the letters say.
    fn options(&self, key: Option<&str>) -> Options {
        let (Some(key), Some(tamil)) = (key, key.and_then(|k| self.cache.get(k))) else {
            return Options::default();
        };
        let mut words = tamil.clone();
        if self.config.remember_picks {
            self.learned.apply(key, &mut words);
            if let Some(word) = self.context_pick(key) {
                learned::to_front(word, &mut words);
            }
        }
        words.truncate(self.tamil_rows());
        let tamil = words.len();
        words.push(self.composer.core().to_string());
        Options { words, tamil }
    }

    /// The word chosen for `key` before, after the same previous word.
    fn context_pick(&self, key: &str) -> Option<&str> {
        self.context.get(self.previous.as_deref()?, key)
    }

    /// Records the word being inserted: a Tamil pick (not the English row)
    /// may be learned, and goes into the typing history (for completions).
    /// True if there is something to save.
    fn learn(&mut self, options: &Options) -> bool {
        let selected = self.composer.selected();
        let chosen = if selected < options.len() {
            selected
        } else {
            0
        };
        let Some(key) = self.composer.key() else {
            return false;
        };
        let Some(word) = options.words.get(chosen) else {
            return false;
        };
        let mut changed = false;
        if self.config.remember_picks && chosen < options.tamil {
            let model_top = self.cache.get(&key).and_then(|c| c.first());
            let model_top = model_top.map(String::as_str);
            // What was chosen for this context only says nothing about others.
            let in_context = self.context_pick(&key) == Some(word.as_str());
            let usual = self.learned.get(&key).or(model_top).map(str::to_string);
            if let Some(previous) = &self.previous
                && (self.context).record(previous, &key, word, usual.as_deref())
            {
                self.context_dirty = true;
                changed = true;
            }
            if !in_context && self.learned.record(&key, word, model_top) {
                self.learned_dirty = true;
                changed = true;
            }
        }
        if self.config.predict && chosen < options.tamil {
            self.history.record(&key, word);
            self.history_dirty = true;
            changed = true;
        }
        changed
    }

    /// Writes the learned words and the typing history if they changed
    /// (posted, so the file writes never happen inside the keyboard hook).
    fn save_learned(&mut self) {
        if let Err(e) = self.save_words() {
            eprintln!("{e:#}");
        }
    }

    /// As `save_learned`, reporting failure. What couldn't be written stays
    /// marked as changed, so the next save tries again.
    fn save_words(&mut self) -> Result<()> {
        if self.learned_dirty
            && let Some(path) = &self.learned_path
        {
            (self.learned.save(path)).context("the learned words weren't saved")?;
        }
        self.learned_dirty = false;
        if self.history_dirty
            && let Some(path) = &self.history_path
        {
            (self.history.save(path)).context("the typing history wasn't saved")?;
        }
        self.history_dirty = false;
        if self.context_dirty
            && let Some(path) = &self.context_path
        {
            (self.context.save(path)).context("the words in context weren't saved")?;
        }
        self.context_dirty = false;
        Ok(())
    }

    /// Once the current word's candidates are known, they are the ones on show.
    fn note_shown(&mut self) {
        if let Some(key) = self.composer.key()
            && self.cache.contains_key(&key)
        {
            self.shown_key = Some(key);
        }
    }

    /// Fills in the current word's candidates now if the engine hasn't yet
    /// (~40 ms), for a key that commits before it answers.
    fn ensure_candidates(&mut self) {
        if let (Some(key), Some(xlit)) = (self.composer.key(), &self.xlit)
            && !self.cache.contains_key(&key)
        {
            let (cands, completion) = suggest(xlit, &key);
            self.completions.insert(key.clone(), completion);
            self.cache.insert(key, cands);
        }
    }

    /// The whole word the letters typed may complete to (from `COMPLETE_FROM`
    /// letters on): the best word typed before for them, else a confident
    /// guess from the dictionary.
    fn completion(&self) -> Option<Completion> {
        if !self.config.predict {
            return None;
        }
        let key = self.composer.key()?;
        if key.len() < COMPLETE_FROM {
            return None;
        }
        if let Some((letters, word)) = self.history.complete(&key) {
            return Some(Completion {
                word: word.to_string(),
                letters: Some(letters.to_string()),
            });
        }
        let word = self.completions.get(&key)?.clone()?;
        Some(Completion {
            word,
            letters: None,
        })
    }

    /// The word being inserted as `text`, to remember until the next key.
    fn inserted(&self, typed: String, text: String, word: String, key: Option<String>) -> Inserted {
        Inserted {
            // SAFETY: plain query.
            target: unsafe { GetForegroundWindow() },
            typed,
            text,
            word,
            key,
            previous: self.previous.clone(),
        }
    }

    /// A word opened again is being replaced or deleted: it was a slip, so
    /// its use doesn't count.
    fn correct_history(&mut self) {
        if let Some(Inserted {
            key: Some(key),
            word,
            ..
        }) = &self.reopened
        {
            self.history.take_back(key, word);
            self.history_dirty = true;
        }
    }

    /// Tab: inserts the completion plus `suffix`, and remembers it.
    fn complete_word(&mut self, suffix: &str) {
        let Some(completion) = self.completion() else {
            return;
        };
        // A dictionary completion's full spelling isn't known, and its first
        // letters alone would look like a whole word in the history.
        if let Some(letters) = &completion.letters {
            self.history.record(letters, &completion.word);
            self.history_dirty = true;
        }
        self.correct_history();
        let text = self.composer.render_word(&completion.word) + suffix;
        let typed = match &completion.letters {
            Some(letters) => self.composer.render_word(letters),
            None => self.composer.text().to_string(),
        };
        let inserted = self.inserted(typed, text.clone(), completion.word, completion.letters);
        self.discard();
        self.last = Some(inserted);
        self.emit(Out::Text(text));
        post(self.main, WM_APP_SAVE_LEARNED);
    }

    /// Tamil suggestions shown per word (the beam, up to `MAX_ROWS`).
    fn tamil_rows(&self) -> usize {
        self.config.beam.min(MAX_ROWS)
    }

    /// Requests the current word from the engine unless cached or pending.
    fn request(&mut self) {
        if let Some(key) = self.composer.key() {
            self.request_key(key);
        }
    }

    fn request_key(&mut self, key: String) {
        if !self.cache.contains_key(&key) && self.pending.insert(key.clone()) {
            self.engine.request(key);
        }
    }

    fn after_edit(&mut self) {
        if self.composer.is_empty() {
            if self.reopened.is_some() {
                self.delete_reopened();
            }
            self.discard();
        } else {
            self.request();
            self.note_shown();
            self.invalidate();
        }
    }

    /// First letter of a word: open the popup at the caret.
    fn start_word(&mut self, c: char, last: Option<Inserted>) {
        // SAFETY: plain query.
        let fg = unsafe { GetForegroundWindow() };
        self.composer.clear();
        self.composer.push(c);
        self.shown_key = None;
        self.reopened = None;
        // Right after another word and a space: it may tell which one is meant.
        self.previous = last
            .filter(|l| l.target == fg && l.text == format!("{} ", l.word))
            .map(|l| l.word);
        self.request();
        self.note_shown();
        if let Some(anchor) = caret::of(fg) {
            self.show_popup(anchor);
            return;
        }
        self.placing = Some(self.target.ask(fg, Question::Caret));
        // SAFETY: a timer on our own window, killed when it fires.
        unsafe { SetTimer(Some(self.main), CARET_TIMER, CARET_WAIT_MS, None) };
    }

    /// Shows the popup for the current word at `anchor` (or moves it there).
    fn show_popup(&mut self, anchor: caret::Anchor) {
        // Read each time, so a change to Windows' light/dark mode shows at once.
        self.popup.set_dark(self.config.theme.is_dark());
        self.popup.set_dpi(caret::dpi_at(anchor));
        self.popup.set_list(self.tamil_rows() + 1);
        let (w, h) = self.popup.size();
        let (x, y) = caret::place(anchor, w, h, self.popup.gap());
        self.anchor = Some(anchor);
        self.popup_size = (w, h);
        self.visible = true;
        // SAFETY: our own window; SWP_NOACTIVATE keeps focus in the app.
        unsafe {
            let _ = SetWindowPos(
                self.popup.hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                w,
                h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
        self.invalidate();
    }

    /// No answer yet to where the caret is: show the popup by the mouse. It
    /// moves if the answer still comes.
    fn caret_timeout(&mut self) {
        // SAFETY: killing our own timer.
        let _ = unsafe { KillTimer(Some(self.main), CARET_TIMER) };
        if self.placing.is_some() && !self.visible {
            self.show_popup(caret::at_mouse());
        }
    }

    /// Answers from the app being typed into.
    fn on_target(&mut self) {
        while let Ok((question, answer)) = self.target.answers.try_recv() {
            let reopening = (self.reopening.as_ref()).is_some_and(|r| r.question == question);
            match answer {
                Answer::Caret(anchor) if self.placing == Some(question) => {
                    self.placing = None;
                    if anchor.is_some() || !self.visible {
                        self.show_popup(anchor.unwrap_or_else(caret::at_mouse));
                    }
                }
                Answer::Selected(anchor) if reopening => {
                    // SAFETY: plain query.
                    let fg = unsafe { GetForegroundWindow() };
                    let anchor = (anchor.or_else(|| caret::of(fg))).unwrap_or_else(caret::at_mouse);
                    self.finish_reopening(Some(anchor));
                }
                Answer::NotSelected if reopening => self.finish_reopening(None),
                _ => {}
            }
        }
    }

    // ------------------------------------------------------ the last word again

    /// Backspace right after inserting `word`: ask its app to select it. If
    /// it does, the word is open again, as it was typed, and the next one
    /// inserted replaces it; else Backspace deletes a character as usual.
    fn reopen_last(&mut self, word: Inserted) {
        let question = Question::Select(word.text.clone());
        self.reopening = Some(Reopening {
            question: self.target.ask(word.target, question),
            word,
            held: Vec::new(),
        });
        // SAFETY: a timer on our own window, killed in `finish_reopening`.
        unsafe { SetTimer(Some(self.main), REOPEN_TIMER, REOPEN_WAIT_MS, None) };
    }

    /// The app didn't answer in time, or the word isn't wanted any more.
    fn give_up_reopening(&mut self) {
        if self.reopening.is_some() {
            self.target.cancel();
            self.finish_reopening(None);
        }
    }

    /// Forgets about Backspace and the keys pressed after it.
    fn drop_reopening(&mut self) {
        if let Some(dropped) = self.reopening.take() {
            self.target.cancel();
            for (ev, _) in dropped.held {
                if !ev.down {
                    self.swallowed.remove(&ev.vk);
                }
            }
        }
    }

    /// The word is selected (shown at `anchor`) or can't be; then the keys
    /// pressed meanwhile have their turn.
    fn finish_reopening(&mut self, anchor: Option<caret::Anchor>) {
        let Some(Reopening { word, held, .. }) = self.reopening.take() else {
            return;
        };
        // SAFETY: killing our own timer.
        let _ = unsafe { KillTimer(Some(self.main), REOPEN_TIMER) };
        match anchor {
            Some(anchor) => {
                self.composer = Composer::resume(&word.typed);
                self.shown_key = None;
                self.previous = word.previous.clone();
                self.ensure_candidates();
                let row = self.candidates().words.iter().position(|w| *w == word.word);
                self.composer.select(row.unwrap_or(0));
                self.note_shown();
                self.reopened = Some(word);
                self.show_popup(anchor);
            }
            None => self.press(VK_BACK.0),
        }
        let mut held = held.into_iter();
        // After a held Tab, Enter or arrow the focus may be elsewhere, even
        // in a password field, which isn't known until the key arrives
        // there: what was typed after it is passed on as it is.
        let mut focus_known = true;
        while let Some((ev, pressed)) = held.next() {
            let ours = if focus_known || !ev.down {
                self.on_key(ev, pressed)
            } else {
                false
            };
            if !ours {
                self.emit_key(ev);
                focus_known &= !ev.down || pressed.stays(ev.vk);
            }
            // Another word was typed and is being opened again.
            if let Some(again) = &mut self.reopening {
                again.held.extend(held);
                return;
            }
        }
    }

    /// Deletes the word opened again, which is selected in its app.
    fn delete_reopened(&mut self) {
        self.correct_history();
        self.reopened = None;
        self.press(VK_BACK.0);
        post(self.main, WM_APP_SAVE_LEARNED);
    }

    /// Types `vk` (down and up) after any output still waiting.
    fn press(&mut self, vk: u16) {
        // SAFETY: plain query.
        let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
        for up in [false, true] {
            self.emit(Out::Key {
                vk,
                scan,
                up,
                extended: false,
            });
        }
    }

    fn emit_key(&mut self, ev: KeyEvent) {
        self.emit(Out::Key {
            vk: ev.vk,
            scan: ev.scan as u16,
            up: !ev.down,
            extended: ev.extended,
        });
    }

    fn hide_popup(&mut self) {
        if self.visible {
            self.visible = false;
            // SAFETY: hiding our own window.
            let _ = unsafe { ShowWindow(self.popup.hwnd, SW_HIDE) };
        }
    }

    fn invalidate(&mut self) {
        if self.visible {
            self.fit_popup();
            // SAFETY: our own window; painting happens later via WM_PAINT.
            let _ = unsafe { InvalidateRect(Some(self.popup.hwnd), None, false) };
        }
    }

    /// Grows or shrinks the popup to the list (predictions come and go),
    /// placed again by its caret so it stays on screen.
    fn fit_popup(&mut self) {
        let list = self.shown();
        let rows = if list.is_empty() {
            self.tamil_rows() + 1
        } else {
            list.len()
        };
        self.popup.set_list(rows);
        let (w, h) = self.popup.size();
        let Some(anchor) = self.anchor else {
            return;
        };
        if (w, h) == self.popup_size {
            return;
        }
        self.popup_size = (w, h);
        let (x, y) = caret::place(anchor, w, h, self.popup.gap());
        // SAFETY: our own window; SWP_NOACTIVATE keeps focus in the app.
        unsafe {
            let _ = SetWindowPos(
                self.popup.hwnd,
                None,
                x,
                y,
                w,
                h,
                SWP_NOACTIVATE | SWP_NOZORDER,
            );
        }
    }

    /// Another window came to the front: drop the word, unless it is the
    /// screen capture tool after Print Screen (see `Capture`) or the focus
    /// is back where the word is being typed.
    fn on_foreground(&mut self, fg: HWND) {
        if fg == self.popup.hwnd {
            return;
        }
        if let Some(capture) = &mut self.capture {
            if fg == capture.target {
                self.capture = None;
                return;
            }
            let pid = process_of(fg);
            match capture.tool {
                None if capture.since.elapsed() < CAPTURE_GRACE => {
                    capture.tool = Some(pid);
                    return;
                }
                Some(tool) if tool == pid => return,
                _ => {}
            }
        }
        // Backspace and the keys after it were meant for the other window.
        self.drop_reopening();
        self.discard();
        if self.config.mode_per_app
            && let Some(app) = apps::app_of(fg)
        {
            let on = self.apps.switch_to(app);
            self.set_mode(on, false);
        }
    }

    fn discard(&mut self) {
        self.composer.clear();
        self.reopened = None;
        self.placing = None;
        self.capture = None;
        self.shown_key = None;
        self.flash = None;
        self.hide_popup();
    }

    /// Commits the current word with its selected candidate plus `suffix`.
    fn commit(&mut self, suffix: &str) {
        if self.composer.is_empty() {
            return;
        }
        self.ensure_candidates();
        let options = self.candidates();
        self.correct_history();
        let changed = self.learn(&options) || self.history_dirty;
        let text = self.composer.render(Some(&options.words)) + suffix;
        let chosen = options.words.get(self.composer.selected());
        let word = chosen.or(options.words.first()).cloned();
        let key = self.composer.key().filter(|_| self.config.predict);
        let typed = self.composer.text().to_string();
        let inserted = word.map(|word| self.inserted(typed, text.clone(), word, key));
        self.discard();
        self.last = inserted;
        self.emit(Out::Text(text));
        // After the text, so it isn't kept waiting for the files.
        if changed {
            post(self.main, WM_APP_SAVE_LEARNED);
        }
    }

    fn pick(&mut self, index: usize) -> bool {
        self.ensure_candidates();
        if index >= self.candidates().len() {
            return false;
        }
        self.composer.select(index);
        self.commit(" ");
        true
    }

    fn emit(&mut self, out: Out) {
        self.outbox.push(out);
        if !self.flush_posted && !self.waiting() {
            self.flush_posted = true;
            post(self.main, WM_APP_FLUSH);
        }
    }

    /// True while injected events are still travelling back through the hook.
    fn waiting(&mut self) -> bool {
        if self.in_flight > 0 && self.in_flight_since.elapsed() > self.in_flight_timeout {
            self.in_flight = 0;
        }
        self.in_flight > 0
    }

    /// The hook's verdict for one key event: true = swallow it.
    fn on_hook(&mut self, ev: KeyEvent) -> bool {
        if ev.ours {
            self.in_flight = self.in_flight.saturating_sub(1);
            if self.in_flight == 0 && !self.outbox.is_empty() && !self.flush_posted {
                self.flush_posted = true;
                post(self.main, WM_APP_FLUSH);
            }
            if ev.vk == VK_TAB.0 {
                // A Tab that had to wait reaches the app now.
                self.tabbed = Some(Instant::now());
            }
            return false;
        }
        if !self.on || is_modifier(ev.vk) {
            return false;
        }
        // Keys for our own Settings window (e.g. a new hotkey) go straight to it.
        // SAFETY: plain query.
        let fg = unsafe { GetForegroundWindow() };
        if settings::hwnd() == Some(fg) || welcome::hwnd() == Some(fg) {
            return false;
        }
        // Print Screen mid-word: let the screenshot be taken with the popup
        // still showing, rather than inserting the word first.
        if ev.vk == VK_SNAPSHOT.0 {
            if !self.composer.is_empty() && self.capture.is_none() {
                self.capture = Some(Capture {
                    target: fg,
                    since: Instant::now(),
                    tool: None,
                });
            }
            return false;
        }
        // Keys for the screen capture tool (Esc to cancel, …) aren't typing.
        if self.capture.as_ref().is_some_and(|c| c.target != fg) {
            return false;
        }
        let pressed = Pressed::now(&ev);
        // A shortcut can't be held: its Ctrl, Alt or Win may be up by then.
        if ev.down && (pressed.ctrl || pressed.alt || pressed.win) {
            self.drop_reopening();
        }
        if let Some(reopening) = &mut self.reopening {
            reopening.held.push((ev, pressed));
            return true;
        }
        if self.on_key(ev, pressed) {
            return true;
        }
        // Passing through: keep it behind any output we haven't delivered.
        if !self.outbox.is_empty() || self.waiting() {
            self.emit_key(ev);
            return true;
        }
        false
    }

    /// Whether a Tab is still on its way, or only just arrived.
    fn focus_moving(&mut self) -> bool {
        let Some(at) = self.tabbed else {
            return false;
        };
        if !self.outbox.is_empty() || self.waiting() {
            // Not there yet: the wait starts when it is.
            self.tabbed = Some(Instant::now());
            return true;
        }
        let moving = at.elapsed() < TAB_SETTLE;
        if !moving {
            self.tabbed = None;
        }
        moving
    }

    /// Handles one key, pressed now or held: true if it is ours, false if
    /// the app should get it.
    fn on_key(&mut self, ev: KeyEvent, pressed: Pressed) -> bool {
        if !ev.down {
            return self.swallowed.remove(&ev.vk);
        }
        let ours = !self.focus_moving() && self.on_key_down(ev, pressed);
        if ev.vk == VK_TAB.0 && !ours {
            self.tabbed = Some(Instant::now());
        }
        if ours {
            self.swallowed.insert(ev.vk);
        } else {
            // The app's text changes: the last word isn't right before the
            // caret any more.
            self.last = None;
        }
        ours
    }

    fn on_key_down(&mut self, ev: KeyEvent, pressed: Pressed) -> bool {
        let Pressed {
            ctrl,
            alt,
            shift,
            win,
            ch,
        } = pressed;
        let last = self.last.take();
        if let Some(h) = self.hotkey {
            let mods = (ctrl as u32 * MOD_CONTROL)
                | (alt as u32 * MOD_ALT)
                | (shift as u32 * MOD_SHIFT)
                | (win as u32 * MOD_WIN);
            if ev.vk as u32 == h.vk && mods == h.modifiers {
                post(self.main, WM_APP_TOGGLE);
                return true;
            }
            if let Some(c) = self.convert_hotkey
                && ev.vk as u32 == c.vk
                && mods == c.modifiers
            {
                post(self.main, WM_APP_CONVERT);
                return true;
            }
        }
        if focus::in_password_field() {
            // Password field: never compose, show or cache; keys type as-is.
            self.discard();
            return false;
        }
        let composing = !self.composer.is_empty();
        self.flash = None;
        if alt || win {
            // Alt+Tab, Win+D and friends: drop the word, let the key through.
            self.discard();
            return false;
        }
        if ctrl {
            if !composing {
                return false;
            }
            match ev.vk {
                v if v == VK_BACK.0 => {
                    if self.reopened.is_some() {
                        self.delete_reopened();
                    }
                    self.discard();
                }
                // Ctrl+← / Ctrl+→: to the start or end of the word.
                v if v == VK_LEFT.0 || v == VK_RIGHT.0 => {
                    self.composer.cursor_to(v == VK_RIGHT.0);
                    self.invalidate();
                }
                v if v == b'R' as u16 => {
                    self.flash = Some("Refine (Ctrl+R) is not available yet".into());
                    self.invalidate();
                }
                // Ctrl+S, Ctrl+V…: insert the word, then let the shortcut act.
                _ => {
                    self.commit("");
                    return false;
                }
            }
            return true;
        }
        match ev.vk {
            v if v == VK_ESCAPE.0 && composing => {
                // A word opened again stays as it was: typed over itself,
                // which also ends the selection.
                let reopened = self.reopened.take();
                self.discard();
                if let Some(word) = reopened {
                    self.emit(Out::Text(word.text));
                }
            }
            v if v == VK_BACK.0 && !composing => {
                // Not while it is still on its way to the app.
                let arrived = self.outbox.is_empty() && !self.waiting() && self.pasting == 0;
                // SAFETY: plain query.
                let fg = unsafe { GetForegroundWindow() };
                match last.filter(|l| l.target == fg) {
                    Some(word) if self.config.reopen_words && !shift && arrived => {
                        self.reopen_last(word)
                    }
                    _ => return false,
                }
            }
            v if v == VK_RETURN.0 && composing => self.commit(""),
            v if v == VK_SPACE.0 && composing => self.commit(" "),
            v if v == VK_BACK.0 && composing => {
                self.composer.pop();
                self.after_edit();
            }
            // Editing mid-word: move the cursor, delete after it.
            v if (v == VK_LEFT.0 || v == VK_RIGHT.0) && composing => {
                self.composer
                    .move_cursor(if v == VK_LEFT.0 { -1 } else { 1 });
                self.invalidate();
            }
            v if (v == VK_HOME.0 || v == VK_END.0) && composing => {
                self.composer.cursor_to(v == VK_END.0);
                self.invalidate();
            }
            // Tab inserts the completion (when there is one; else it's just
            // another key, below).
            v if v == VK_TAB.0 && composing && self.completion().is_some() => {
                self.complete_word(" ");
            }
            v if v == VK_DELETE.0 && composing => {
                self.composer.delete();
                self.after_edit();
            }
            v if (v == VK_UP.0 || v == VK_DOWN.0) && composing => {
                let n = self.shown().len();
                self.composer
                    .move_selection(if v == VK_UP.0 { -1 } else { 1 }, n);
                self.invalidate();
            }
            _ => {
                match (composing, ch) {
                    (true, Some(c)) => {
                        // 1–9 pick rows 1–9, and 0 the tenth.
                        let picked = c
                            .to_digit(10)
                            .is_some_and(|d| self.pick((d as usize + 9) % 10));
                        if picked {
                            return true;
                        }
                        if self.composer.starts_new_word(c) {
                            // "amma-appa": insert "amma-", then go on with "a".
                            self.commit("");
                            self.start_word(c, None);
                        } else {
                            self.composer.push(c);
                            self.after_edit();
                        }
                    }
                    (false, Some(c)) if c.is_ascii_alphabetic() => self.start_word(c, last),
                    // Mid-word Tab, arrows, Delete…: insert the word, then the key.
                    (true, None) => {
                        self.commit("");
                        return false;
                    }
                    (false, _) => return false,
                }
            }
        }
        true
    }

    /// The row showing the current word's learned pick (among the Tamil
    /// suggestions), if picks are remembered.
    fn learned_row(&self, options: &Options) -> Option<usize> {
        if !self.config.remember_picks {
            return None;
        }
        let key = self.composer.key()?;
        let word = (self.context_pick(&key)).or_else(|| self.learned.get(&key))?;
        options.words[..options.tamil]
            .iter()
            .position(|o| o == word)
    }

    /// The rest of the letters once typed for `c`, to show dimmed after the
    /// caret: only when the caret is at the end of the word.
    fn ghost_letters(&self, c: &Completion) -> String {
        let (Some(letters), Some(key)) = (&c.letters, self.composer.key()) else {
            return String::new();
        };
        let text = self.composer.text();
        let at_end = self.composer.cursor() == text.chars().count();
        if at_end && text.ends_with(self.composer.core()) && letters.starts_with(&key) {
            letters[key.len()..].to_string()
        } else {
            String::new()
        }
    }

    fn view(&self) -> View {
        let candidates = self.shown();
        let completion = self.completion();
        let (hint, warn) = if let Some(f) = &self.flash {
            (f.clone(), true)
        } else {
            match &self.status {
                Status::Loading => ("Loading the model…".to_string(), false),
                Status::Failed(e) => (format!("Model failed to load: {e}"), true),
                // Empty: the popup shows its key tips.
                Status::Ready => (String::new(), false),
            }
        };
        View {
            input: self.composer.text().to_string(),
            cursor: self.composer.cursor(),
            preview: self.composer.render(Some(&candidates.words)),
            english: candidates.len().checked_sub(1),
            learned: self.learned_row(&candidates),
            ghost: completion
                .as_ref()
                .map(|c| self.ghost_letters(c))
                .unwrap_or_default(),
            completion: completion.map(|c| c.word),
            candidates: candidates.words,
            selected: self.composer.selected(),
            hint,
            warn,
        }
    }
}

// ---------------------------------------------------------------- handlers

fn toggle() {
    with_app(|a| {
        let on = !a.on;
        a.choose_mode(on);
    });
}

/// Injects queued output. Runs from the message loop, never inside the hook.
fn flush() {
    let job = with_app(|a| {
        a.flush_posted = false;
        if a.waiting() || a.outbox.is_empty() {
            return None;
        }
        let items = std::mem::take(&mut a.outbox);
        let mode = a.config.insert_mode;
        // SendInput runs our hook re-entrantly, before it returns, so the
        // events must be counted as in flight before they are sent. Without
        // the hook (Tamil mode off, e.g. convert selection) none come back.
        let expected = if a.kb_hook.is_some() {
            insert::event_count(&items, mode)
        } else {
            0
        };
        let pastes = insert::paste_count(&items, mode);
        a.in_flight += expected;
        a.in_flight_since = Instant::now();
        a.in_flight_timeout = IN_FLIGHT_TIMEOUT + PASTE_TIMEOUT * (pastes + a.pasting) as u32;
        if pastes > 0 {
            a.pasting += 1;
            a.paster.send(items, mode, expected);
            return None;
        }
        Some((items, mode, expected))
    })
    .flatten();
    let Some((items, mode, expected)) = job else {
        return;
    };
    let (injected, result) = insert::deliver(&items, mode);
    with_app(|a| {
        a.delivered(Delivered {
            expected,
            injected,
            result,
        })
    });
}

/// The paste thread finished some batches.
fn on_pasted() {
    with_app(|a| {
        while let Ok(batch) = a.paster.done.try_recv() {
            a.pasting = a.pasting.saturating_sub(1);
            a.delivered(batch);
        }
    });
}

impl App {
    /// A batch of output was sent: stop waiting for events that weren't, go
    /// on with the next batch and report an error.
    fn delivered(&mut self, batch: Delivered) {
        // Events that were never sent will never come back.
        let missing = batch.expected.saturating_sub(batch.injected);
        self.in_flight = self.in_flight.saturating_sub(missing);
        if self.in_flight == 0 && !self.outbox.is_empty() && !self.flush_posted {
            self.flush_posted = true;
            post(self.main, WM_APP_FLUSH);
        }
        if let Err(e) = batch.result {
            let hint = if self.config.insert_mode == InsertMode::Unicode {
                "\nIf this app mishandles typed text, set insert_mode = \"clipboard\" in the settings."
            } else {
                ""
            };
            self.tray
                .notify("Couldn't insert the text", &format!("{e:#}{hint}"), true);
        }
    }
}

fn on_engine_events() {
    let failed = with_app(|a| {
        let mut failed = None;
        while let Ok(ev) = a.engine.events.try_recv() {
            match ev {
                Event::Ready(x) => {
                    eprintln!(
                        "model loaded (word-frequency rescoring: {})",
                        x.has_word_freq()
                    );
                    a.xlit = Some(x);
                    a.status = Status::Ready;
                }
                Event::Failed(e) => {
                    eprintln!("model failed to load: {e}");
                    a.status = Status::Failed(e.clone());
                    a.cancel_convert(None);
                    failed = Some(e);
                }
                Event::Done {
                    key,
                    candidates,
                    completion,
                } => {
                    a.pending.remove(&key);
                    // Bounded: typed words should not pile up in memory.
                    if a.cache.len() >= MAX_CACHE {
                        a.cache.clear();
                        a.completions.clear();
                    }
                    a.completions.insert(key.clone(), completion);
                    a.cache.insert(key, candidates);
                }
            }
        }
        a.note_shown();
        a.invalidate();
        a.convert_ready();
        failed
    })
    .flatten();
    if let Some(e) = failed {
        with_app(|a| {
            a.tray.notify(
                "The transliteration model failed to load",
                &format!("{e}\nRun tools/fetch-assets.sh or set assets_dir in the settings file."),
                true,
            )
        });
    }
}

fn on_tray(event: u32) {
    if !matches!(
        event,
        WM_CONTEXTMENU | WM_RBUTTONUP | WM_LBUTTONUP | NIN_SELECT
    ) {
        return;
    }
    let Some((main, on, header)) = with_app(|a| (a.main, a.on, tooltip(&a.config, a.on))) else {
        return;
    };
    const TOGGLE: usize = 1;
    const SETTINGS: usize = 2;
    const QUIT: usize = 3;
    const WELCOME: usize = 4;
    let toggle_label = if on {
        "Turn Tamil mode off"
    } else {
        "Turn Tamil mode on"
    };
    let items = [
        (0, header.as_str()),
        (0, "-"),
        (TOGGLE, toggle_label),
        (SETTINGS, "Settings..."),
        (WELCOME, "Welcome tour"),
        (0, "-"),
        (QUIT, "Quit"),
    ];
    // Modal loop: the app state must not be borrowed meanwhile.
    match tray::menu(main, &items, &[]) {
        TOGGLE => toggle(),
        SETTINGS => open_settings(),
        WELCOME => open_welcome(),
        QUIT => quit(),
        _ => {}
    }
}

/// Opens the Settings window. While it is open the global hotkey is
/// unregistered (so pressing it records it in the hotkey box instead of
/// toggling Tamil mode) and the keyboard hook ignores keys meant for it.
fn open_settings() {
    if settings::hwnd().is_none() {
        with_app(|a| {
            // SAFETY: our registrations; re-registered in `settings_closed`.
            unsafe {
                let _ = UnregisterHotKey(Some(a.main), HOTKEY_ID);
                let _ = UnregisterHotKey(Some(a.main), CONVERT_HOTKEY_ID);
            }
            a.discard();
            a.cancel_convert(None);
        });
    }
    let actions = settings::Actions {
        apply: apply_settings,
        suggest: suggest_words,
        on_close: settings_closed,
    };
    settings::open(current_values(), actions);
}

fn current_values() -> settings::Values {
    let autostart = ezhuthu_install::autostart_enabled();
    let (config, learned, history) =
        with_app(|a| (a.config.clone(), a.learned.entries(), a.history.entries()))
            .unwrap_or_default();
    settings::Values {
        hotkey: config.hotkey,
        convert_hotkey: config.convert_hotkey,
        insert_mode: config.insert_mode,
        beam: config.beam,
        remember_picks: config.remember_picks,
        predict: config.predict,
        reopen_words: config.reopen_words,
        mode_per_app: config.mode_per_app,
        theme: config.theme,
        autostart,
        learned,
        learned_changes: Vec::new(),
        history,
        forget: Vec::new(),
    }
}

/// The model's suggestions for `key` (Settings > Words); none until it loads.
fn suggest_words(key: &str) -> Vec<String> {
    let Some(xlit) = with_app(|a| a.xlit.clone()).flatten() else {
        return Vec::new();
    };
    xlit.suggest(key)
        .map(|c| c.into_iter().map(|c| c.text).collect())
        .unwrap_or_default()
}

/// Opens the welcome tour, with the user's shortcuts and popup theme.
fn open_welcome() {
    let Some(info) = with_app(|a| welcome::Info {
        hotkey: a.config.hotkey.clone(),
        convert_hotkey: a.config.convert_hotkey.clone(),
        dark: a.config.theme.is_dark(),
    }) else {
        return;
    };
    welcome::open(info, welcome_closed);
}

/// The tour closed: it won't open by itself again; "Start typing" turns
/// Tamil mode on.
fn welcome_closed(start_typing: bool) {
    with_app(|a| {
        if !a.config.welcome_shown {
            a.config.welcome_shown = true;
            if let Err(e) = a.config.save(&a.config_path) {
                eprintln!("settings not saved: {e:#}");
            }
        }
        if start_typing {
            a.apps.leave();
            a.choose_mode(true);
        }
    });
}

fn settings_closed() {
    with_app(|a| a.register_hotkeys());
}

/// Settings window OK: validate, apply live and save.
fn apply_settings(v: &settings::Values) -> Result<(), String> {
    let hotkey = Hotkey::parse(&v.hotkey).map_err(|e| format!("{e:#}"))?;
    let convert = match v.convert_hotkey.as_str() {
        "" => None,
        keys => Some(Hotkey::parse(keys).map_err(|e| format!("{e:#}"))?),
    };
    if convert == Some(hotkey) {
        return Err("Tamil mode and convert selection need different shortcuts.".into());
    }
    let result = with_app(|a| {
        // Both shortcuts are unregistered while Settings is open, so a trial
        // registration tells whether another app holds a new one.
        let taken = |keys: &str, h: Hotkey| {
            let mods = HOT_KEY_MODIFIERS(h.modifiers) | MOD_NOREPEAT;
            // SAFETY: a trial registration, removed straight away.
            let free = unsafe { RegisterHotKey(Some(a.main), HOTKEY_ID, mods, h.vk) }.is_ok();
            let _ = unsafe { UnregisterHotKey(Some(a.main), HOTKEY_ID) };
            (!free).then(|| format!("{keys} is already used by another app. Choose another."))
        };
        if v.hotkey != a.config.hotkey
            && let Some(e) = taken(&v.hotkey, hotkey)
        {
            return Err(e);
        }
        if let Some(c) = convert
            && v.convert_hotkey != a.config.convert_hotkey
            && let Some(e) = taken(&v.convert_hotkey, c)
        {
            return Err(e);
        }
        let exe = std::env::current_exe().map_err(|e| format!("can't find ezhuthu.exe: {e}"))?;
        ezhuthu_install::set_autostart(v.autostart.then_some(exe.as_path()))
            .map_err(|e| format!("Couldn't change Start with Windows: {e:#}"))?;

        // Applied again if a save fails and OK is pressed again: harmless, and
        // whatever wasn't written is still marked as changed.
        a.learned_dirty |= a.learned.edit(&v.learned_changes);
        a.history_dirty |= a.history.forget(&v.forget);
        for (key, _) in &v.learned_changes {
            a.context_dirty |= a.context.forget_key(key);
        }
        for (key, word) in &v.forget {
            a.context_dirty |= a.context.forget_word(key, word);
        }
        // Removing all words of either list leaves no trace in context, also
        // of words that were in neither.
        let all_gone = (!v.forget.is_empty() && a.history.entries().is_empty())
            || (!v.learned_changes.is_empty() && a.learned.entries().is_empty());
        if all_gone {
            a.context_dirty |= a.context.clear();
        }
        a.save_words()
            .map_err(|e| format!("Couldn't save: {e:#}"))?;

        let mut new = a.config.clone();
        new.hotkey = v.hotkey.clone();
        new.convert_hotkey = v.convert_hotkey.clone();
        new.insert_mode = v.insert_mode;
        // A higher number set in config.toml stays unless another is chosen.
        if v.beam != settings::offered_beam(new.beam) {
            new.beam = v.beam;
        }
        new.remember_picks = v.remember_picks;
        new.predict = v.predict;
        new.reopen_words = v.reopen_words;
        new.mode_per_app = v.mode_per_app;
        new.theme = v.theme;
        new.save(&a.config_path)
            .map_err(|e| format!("Couldn't save the settings: {e:#}"))?;
        if new.beam != a.config.beam {
            a.restart_engine(new.beam);
        }
        let per_app_before = std::mem::replace(&mut a.config, new).mode_per_app;
        match (per_app_before, a.config.mode_per_app) {
            // The app Tamil mode is on in now keeps it.
            (false, true) => a.apps.set(a.on),
            (_, false) => a.apps.forget(),
            _ => {}
        }
        a.watch_foreground();
        let tip = tooltip(&a.config, a.on);
        a.tray.set_state(a.on, &tip);
        Ok(())
    });
    result.unwrap_or_else(|| Err("Ezhuthu is busy; try again".into()))
}

fn quit() {
    let main = with_app(|a| {
        a.set_mode(false, false);
        a.save_learned();
        a.cancel_convert(None);
        a.tray.remove();
        // SAFETY: our registrations.
        unsafe {
            let _ = UnregisterHotKey(Some(a.main), HOTKEY_ID);
            let _ = UnregisterHotKey(Some(a.main), CONVERT_HOTKEY_ID);
        }
        a.main
    });
    if let Some(main) = main {
        // SAFETY: our own window; WM_DESTROY posts the quit message.
        let _ = unsafe { DestroyWindow(main) };
    }
}

// ---------------------------------------------------------------- window procedures

unsafe extern "system" fn main_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_HOTKEY if wparam.0 as i32 == HOTKEY_ID => toggle(),
        WM_APP_TOGGLE => toggle(),
        WM_HOTKEY if wparam.0 as i32 == CONVERT_HOTKEY_ID => {
            with_app(|a| a.start_convert());
        }
        WM_APP_CONVERT => {
            with_app(|a| a.start_convert());
        }
        WM_TIMER if wparam.0 == CONVERT_TIMER => {
            with_app(|a| a.convert_tick());
        }
        WM_TIMER if wparam.0 == BADGE_TIMER => {
            with_app(|a| {
                if !a.badge.tick(a.converting.is_some()) {
                    // SAFETY: killing our own timer.
                    let _ = unsafe { KillTimer(Some(a.main), BADGE_TIMER) };
                }
            });
        }
        WM_TIMER if wparam.0 == CARET_TIMER => {
            with_app(|a| a.caret_timeout());
        }
        WM_TIMER if wparam.0 == REOPEN_TIMER => {
            with_app(|a| a.give_up_reopening());
        }
        WM_APP_TARGET => {
            with_app(|a| a.on_target());
        }
        WM_APP_FLUSH => flush(),
        WM_APP_PASTED => on_pasted(),
        WM_APP_TRAY => on_tray((lparam.0 & 0xFFFF) as u32),
        WM_APP_ENGINE => on_engine_events(),
        // The installer asks a running copy to quit this way.
        WM_CLOSE => quit(),
        WM_APP_SETTINGS => open_settings(),
        WM_APP_SAVE_LEARNED => {
            with_app(|a| a.save_learned());
        }
        WM_APP_FOREGROUND => {
            let fg = HWND(wparam.0 as *mut _);
            with_app(|a| a.on_foreground(fg));
        }
        WM_DESTROY => {
            // SAFETY: ends our message loop.
            unsafe { PostQuitMessage(0) };
        }
        m if m != 0 && m == TASKBAR_CREATED.get() => {
            with_app(|a| {
                let _ = a.tray.register();
            });
        }
        // SAFETY: default processing for everything else.
        _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
    LRESULT(0)
}

unsafe extern "system" fn popup_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_ERASEBKGND => return LRESULT(1),
        WM_DPICHANGED => {} // sized explicitly each time a word starts
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            // SAFETY: Begin/EndPaint pair on our own window.
            unsafe {
                let hdc = BeginPaint(hwnd, &mut ps);
                with_app(|a| a.popup.paint(hdc, &a.view()));
                let _ = EndPaint(hwnd, &ps);
            }
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            with_app(|a| {
                if let Some(row) = a.popup.row_at(x, y) {
                    a.pick(row);
                }
            });
        }
        // SAFETY: default processing for everything else.
        _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
    LRESULT(0)
}

// ---------------------------------------------------------------- hooks

fn down(vk: u16) -> bool {
    // SAFETY: plain query.
    (unsafe { GetAsyncKeyState(vk as i32) }) < 0
}

fn is_modifier(vk: u16) -> bool {
    [
        VK_SHIFT,
        VK_LSHIFT,
        VK_RSHIFT,
        VK_CONTROL,
        VK_LCONTROL,
        VK_RCONTROL,
        VK_MENU,
        VK_LMENU,
        VK_RMENU,
        VK_LWIN,
        VK_RWIN,
        VK_CAPITAL,
    ]
    .iter()
    .any(|k| k.0 == vk)
}

/// The character a key would type with the current Shift/Caps state, in
/// the foreground app's keyboard layout. Does not disturb dead-key state.
fn key_char(vk: u32, scan: u32) -> Option<char> {
    let mut state = [0u8; 256];
    if down(VK_SHIFT.0) {
        state[VK_SHIFT.0 as usize] = 0x80;
    }
    // SAFETY: plain queries; ToUnicodeEx writes at most `buf.len()` units.
    unsafe {
        if GetKeyState(VK_CAPITAL.0 as i32) & 1 != 0 {
            state[VK_CAPITAL.0 as usize] = 1;
        }
        let tid = GetWindowThreadProcessId(GetForegroundWindow(), None);
        let layout = GetKeyboardLayout(tid);
        let mut buf = [0u16; 4];
        // Flag 0x4: don't change the keyboard state (Windows 10 1607+).
        let n = ToUnicodeEx(vk, scan, &state, &mut buf, 0x4, Some(layout));
        (n == 1).then(|| char::from_u32(buf[0] as u32)).flatten()
    }
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        // SAFETY: for WH_KEYBOARD_LL with code >= 0, lparam points to a KBDLLHOOKSTRUCT.
        let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let ev = KeyEvent {
            vk: kb.vkCode as u16,
            scan: kb.scanCode,
            down: wparam.0 as u32 == WM_KEYDOWN || wparam.0 as u32 == WM_SYSKEYDOWN,
            extended: kb.flags & LLKHF_EXTENDED == LLKHF_EXTENDED,
            ours: kb.dwExtraInfo == insert::MARK,
        };
        // If the state is busy (re-entrant call), let the key through.
        if with_app(|a| a.on_hook(ev)) == Some(true) {
            return LRESULT(1);
        }
    }
    // SAFETY: forwarding to the rest of the hook chain.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Another window came to the foreground (click, Alt+Tab): usually drops the
/// word and may change the mode (see `App::on_foreground`).
unsafe extern "system" fn foreground_changed(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if let Some(main) = with_app(|a| a.main) {
        // SAFETY: posting to our own window; the handle travels as a value.
        let _ = unsafe {
            PostMessageW(
                Some(main),
                WM_APP_FOREGROUND,
                WPARAM(hwnd.0 as usize),
                LPARAM(0),
            )
        };
    }
}

/// Shows a fatal startup error (no console in release builds).
pub fn report_fatal(e: &anyhow::Error) {
    error_box(None, &format!("Ezhuthu could not start:\n\n{e:#}"));
}
