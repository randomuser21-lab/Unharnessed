//! Browser launch for a URL: the platform opener (darwin `open`,
//! Windows `rundll32 url.dll,FileProtocolHandler`, otherwise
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

/// The opener program and its argument list for one URL.
#[cfg(windows)]
fn opener(url: &str) -> (String, Vec<String>) {
    // The program is rundll32's absolute System32 path (resolved from
    // `SystemRoot`, defaulting to `C:\Windows`), never an argument:
    // rundll32 reads its first argument as the DLL, so the path there makes
    // it load itself and fail with "Missing entry:
    // url.dll,FileProtocolHandler".
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
    let rundll32 = std::path::Path::new(&system_root)
        .join("System32")
        .join("rundll32.exe");
    (
        rundll32.to_string_lossy().into_owned(),
        vec!["url.dll,FileProtocolHandler".to_string(), url.to_string()],
    )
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
        #[cfg(windows)]
        {
            assert_eq!(program, "rundll32");
            assert!(args[0].ends_with("rundll32.exe"));
            assert_eq!(args[1], "url.dll,FileProtocolHandler");
            assert_eq!(args[2], url);
        }
    }
}
