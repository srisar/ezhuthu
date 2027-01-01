//! Selecting the last word in Scintilla, the editor inside Notepad++,
//! Notepad3 and others. It has no UI Automation text interface, but answers
//! window messages that only carry numbers, which work across processes.

use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, SMTO_ABORTIFHUNG, SendMessageTimeoutW,
};

use crate::caret::Anchor;

// From Scintilla.h; these never change between versions.
const GET_CHAR_AT: u32 = 2007;
const GET_CURRENT_POS: u32 = 2008;
const GET_CODE_PAGE: u32 = 2137;
const GET_SELECTION_START: u32 = 2143;
const GET_SELECTION_END: u32 = 2145;
const SET_SEL: u32 = 2160;
const POINT_X_FROM_POSITION: u32 = 2164;
const POINT_Y_FROM_POSITION: u32 = 2165;
const LINE_FROM_POSITION: u32 = 2166;
const TEXT_HEIGHT: u32 = 2279;
const GET_SELECTIONS: u32 = 2570;
const UTF8: isize = 65001;

const ANSWER_TIMEOUT_MS: u32 = 200;

pub struct Editor(HWND);

impl Editor {
    /// `hwnd` as a Scintilla editor, if it is one.
    pub fn at(hwnd: HWND) -> Option<Self> {
        let mut buf = [0u16; 32];
        // SAFETY: writes at most `buf.len()` units.
        let n = unsafe { GetClassNameW(hwnd, &mut buf) };
        let class = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
        (class == "Scintilla").then_some(Self(hwnd))
    }

    fn ask(&self, msg: u32, wparam: usize, lparam: isize) -> Option<isize> {
        let mut answer = 0;
        // SAFETY: a message with plain numbers; `answer` outlives the call.
        let sent = unsafe {
            SendMessageTimeoutW(
                self.0,
                msg,
                WPARAM(wparam),
                LPARAM(lparam),
                SMTO_ABORTIFHUNG,
                ANSWER_TIMEOUT_MS,
                Some(&mut answer),
            )
        };
        (sent.0 != 0).then_some(answer as isize)
    }

    /// The selection, if there is just one (start = end: the caret).
    fn selection(&self) -> Option<(usize, usize)> {
        if self.ask(GET_SELECTIONS, 0, 0)? != 1 {
            return None;
        }
        let start = self.ask(GET_SELECTION_START, 0, 0)?;
        let end = self.ask(GET_SELECTION_END, 0, 0)?;
        Some((start as usize, end as usize))
    }

    /// Where `text` starts, if it ends right at the caret and nothing is
    /// selected.
    pub fn before_caret(&self, text: &str) -> Option<usize> {
        let (start, caret) = self.selection()?;
        if start != caret
            || self.ask(GET_CURRENT_POS, 0, 0)? as usize != caret
            || self.ask(GET_CODE_PAGE, 0, 0)? != UTF8
        {
            return None;
        }
        let start = caret.checked_sub(text.len())?;
        for (i, byte) in text.bytes().enumerate() {
            if self.ask(GET_CHAR_AT, start + i, 0)? as u8 != byte {
                return None;
            }
        }
        Some(start)
    }

    /// Selects `len` bytes from `start`; true if they are selected now.
    pub fn select(&self, start: usize, len: usize) -> bool {
        let end = start + len;
        self.ask(SET_SEL, start, end as isize);
        self.selection() == Some((start, end))
    }

    /// Where the text at `start` is on the screen.
    pub fn place(&self, start: usize) -> Option<Anchor> {
        let at = start as isize;
        let mut p = POINT {
            x: self.ask(POINT_X_FROM_POSITION, 0, at)? as i32,
            y: self.ask(POINT_Y_FROM_POSITION, 0, at)? as i32,
        };
        let line = self.ask(LINE_FROM_POSITION, start, 0)?;
        let height = self.ask(TEXT_HEIGHT, line as usize, 0)? as i32;
        // SAFETY: converts one POINT.
        if !unsafe { ClientToScreen(self.0, &mut p) }.as_bool() {
            return None;
        }
        Some(Anchor {
            x: p.x,
            below: p.y + height,
            above: p.y,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowExW, GetWindowTextW};
    use windows::core::{PCWSTR, w};

    /// Needs Notepad3 or Notepad++ with a file named ezhuthu-test.txt that
    /// ends in "அம்மா ". Doesn't need the focus.
    #[test]
    #[ignore]
    fn selects_the_last_word_in_an_open_editor() {
        let mut window = None;
        // SAFETY: plain queries.
        let editor = unsafe {
            loop {
                window = FindWindowExW(None, window, PCWSTR::null(), PCWSTR::null()).ok();
                let mut buf = [0u16; 200];
                let n = GetWindowTextW(window.expect("no editor open"), &mut buf);
                let title = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
                if title.contains("ezhuthu-test.txt")
                    && let Ok(h) = FindWindowExW(window, None, w!("Scintilla"), PCWSTR::null())
                {
                    break Editor::at(h).unwrap();
                }
            }
        };
        // The caret to the end of the text.
        editor.ask(SET_SEL, usize::MAX, -1);
        assert_eq!(editor.before_caret("வேறு "), None, "another word");
        let word = "அம்மா ";
        let start = editor.before_caret(word).expect("right before the caret");
        println!("at {:?}", editor.place(start).unwrap());
        assert!(editor.select(start, word.len()));
        assert_eq!(editor.before_caret(word), None, "it is selected already");
    }
}
