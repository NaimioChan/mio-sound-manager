//! The Windows clipboard, for the renderer's own edit menu.
//!
//! The webview's native context menu is switched off at startup (see `run`), so
//! Cut and Paste have to come from somewhere. Chromium grants no clipboard-read
//! permission to a webview without a prompt, and `document.execCommand('paste')`
//! is disabled outright, so the read goes through one Win32 call instead of a
//! permission dance. The write goes through the same place for symmetry: the
//! copy path in the sound table already uses `navigator.clipboard`, but a menu
//! that silently does nothing on a build without that permission is worse than
//! one that never depends on it.
//!
//! Nothing here touches the audio path.

use windows::Win32::Foundation::{HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::CF_UNICODETEXT;

use crate::error::{AppError, AppResult};

/// The clipboard is a global lock: another process holding it for a moment is
/// normal (a browser copying a link, a screenshot tool), so a short retry loop
/// is the difference between "Paste did nothing" and "Paste worked".
fn open() -> AppResult<()> {
    for _ in 0..10 {
        if unsafe { OpenClipboard(None) }.is_ok() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    Err(AppError::internal("the clipboard is held by another program"))
}

/// Every early exit closes the clipboard. `OpenClipboard` is process-wide, so
/// leaking it would make the next call — and Explorer's own paste — fail.
fn with_clipboard<T>(f: impl FnOnce() -> AppResult<T>) -> AppResult<T> {
    open()?;
    let result = f();
    let _ = unsafe { CloseClipboard() };
    result
}

pub fn read_text() -> AppResult<String> {
    with_clipboard(|| unsafe {
        let Ok(handle) = GetClipboardData(CF_UNICODETEXT.0 as u32) else {
            // Nothing on the clipboard, or something that is not text. An empty
            // string is the honest answer; a menu cannot paste a picture into a
            // text field either.
            return Ok(String::new());
        };
        let global = HGLOBAL(handle.0);
        let ptr = GlobalLock(global) as *const u16;
        if ptr.is_null() {
            return Ok(String::new());
        }
        // The string is NUL-terminated and its length is not stored anywhere;
        // walking to the terminator is what the API expects.
        let mut len = 0usize;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr, len);
        let text = String::from_utf16_lossy(slice);
        let _ = GlobalUnlock(global);
        Ok(text)
    })
}

pub fn write_text(text: &str) -> AppResult<()> {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);

    with_clipboard(|| unsafe {
        EmptyClipboard()?;
        let bytes = wide.len() * size_of::<u16>();
        let mem = GlobalAlloc(GMEM_MOVEABLE, bytes)?;
        let ptr = GlobalLock(mem) as *mut u16;
        if ptr.is_null() {
            return Err(AppError::internal("could not lock the clipboard buffer"));
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        let _ = GlobalUnlock(mem);
        // On success the system owns `mem`; freeing it here would empty the
        // clipboard the moment another program read it.
        SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(mem.0)))?;
        Ok(())
    })
    .map_err(|e| AppError::internal(format!("clipboard write failed: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Round-trips through the real clipboard. Only one test touches it, and
    /// the two calls are sequential, so test parallelism cannot race it.
    #[test]
    fn text_round_trips() {
        let marker = format!("mio clipboard test {}", std::process::id());
        write_text(&marker).unwrap();
        assert_eq!(read_text().unwrap(), marker);
    }
}
