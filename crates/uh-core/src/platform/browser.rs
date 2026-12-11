//! Browser launch for a URL: the platform opener (darwin `open`, otherwise
//! `xdg-open`). Print mode's `open_page` uses it when `$BROWSER` is
//! unset (the former OAuth login dialog was its other caller).

use std::process::{Command, Stdio};

/// The opener program and its argument list for one URL.
#[cfg(target_os = "macos")]
fn opener(url: &str) -> (String, Vec<String>) {
    ("open".to_string(), vec![url.to_string()])
}

/// The opener program and its argument list for one URL.
#[cfg(all(unix, not(target_os = "macos")))]
fn opener(url: &str) -> (String, Vec<String>) {
    ("xdg-open".to_string(), vec![url.to_string()])
}

/// Open `url` in the user's browser. Fire-and-forget like the TS dialog
/// (`execFileHidden` with a swallowed callback): the caller also shows the
/// URL itself, so a failed launch (no desktop session, no opener) never
/// fails the caller. The spawn result is deliberately not an error surface.
pub fn open_in_browser(url: &str) {
    let (program, args) = opener(url);
    let _ = Command::new(program)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opener_selection() {
        // The command table per platform; the program matches the TS dialog.
        let url = "https://example.com/login";
        let (program, args) = opener(url);
        #[cfg(target_os = "macos")]
        assert_eq!((program, args), ("open".to_string(), vec![url.to_string()]));
        #[cfg(all(unix, not(target_os = "macos")))]
        assert_eq!(
            (program, args),
            ("xdg-open".to_string(), vec![url.to_string()])
        );
    }
}
