//! Copy on select: a mouse highlight in the chat goes to the clipboard.
//!
//! The terminal does the selecting, and on Wayland it puts the highlight in
//! the primary selection. omanta watches the primary selection, and copies
//! a new one to the clipboard while its own window has the focus. That works
//! in any terminal, and tells the chat when to show that it copied.

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::thread;

use crate::paths::find_program;

/// Separates the selections in the output of `wl-paste --watch`.
const END: u8 = 0;

/// Calls `on_select` with each new primary selection, from a thread, until
/// it returns false. Does nothing without wl-clipboard.
pub fn watch(mut on_select: impl FnMut(String) -> bool + Send + 'static) {
    if find_program("wl-paste").is_none() || find_program("wl-copy").is_none() {
        return;
    }
    thread::spawn(move || {
        let child = Command::new("wl-paste")
            .args(["--primary", "--watch", "sh", "-c", "cat; printf '\\0'"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut child) = child else { return };
        let Some(out) = child.stdout.take() else { return };
        let mut out = BufReader::new(out);
        let mut first = true;
        loop {
            let mut buf = Vec::new();
            match out.read_until(END, &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            if buf.last() == Some(&END) {
                buf.pop();
            }
            // The first one is the selection from before omanta started.
            if std::mem::take(&mut first) {
                continue;
            }
            let text = String::from_utf8_lossy(&buf).into_owned();
            if !text.trim().is_empty() && !on_select(text) {
                break;
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    });
}

/// Puts `text` on the clipboard, from a thread.
pub fn to_clipboard(text: String) {
    thread::spawn(move || crate::daemon::selection::wl_copy(&text));
}

/// "copied 1 character", "copied 42 characters".
pub fn label(chars: usize) -> String {
    format!("copied {chars} character{}", if chars == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_in_the_label() {
        assert_eq!(label(1), "copied 1 character");
        assert_eq!(label(42), "copied 42 characters");
    }
}
