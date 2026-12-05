//! The image on the user's clipboard, for a message to carry: a terminal
//! pastes text only, so the system's own tool is asked for it
//! (`osascript` on macOS, `wl-paste` or `xclip` elsewhere). On macOS a
//! file copied in Finder comes first, as its path: the clipboard holds its
//! icon as an image beside it.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::message::{base64, from_hex};
use std::io::Write;

/// How long a clipboard tool may hold the selection before it is stopped.
const CLIP_WAIT: Duration = Duration::from_secs(2);
/// How often to see whether it answered.
const CLIP_STEP: Duration = Duration::from_millis(20);

/// What the clipboard holds of an image.
#[derive(Debug)]
pub(crate) enum Clip {
    /// A file copied in Finder: its path.
    File(PathBuf),
    /// An image itself (a screenshot, one copied in a browser): its bytes.
    Image(Vec<u8>),
}

/// The `AppleScript` that asks for a file first (only one the clipboard
/// holds: its text would be taken for a path), then for the image: its
/// lines, one `-e` each. A file comes as `file <path>`, an image in
/// hexadecimal (`«data PNGf89504E47…»`), nothing as nothing.
const ASK: [&str; 11] = [
    "try",
    "repeat with kind in (clipboard info)",
    "if item 1 of kind is «class furl» then return \"file \" & POSIX path of (the clipboard as «class furl»)",
    "end repeat",
    "end try",
    "try",
    "return the clipboard as «class PNGf»",
    "end try",
    "try",
    "return the clipboard as «class JPEG»",
    "end try",
];

/// Why a clipboard tool gave no image.
#[derive(Clone, Copy)]
enum Failed {
    /// It ran and failed, or wrote nothing.
    Empty,
    /// It held the clipboard without answering and was stopped.
    Slow,
}

/// What a tool wrote, when it ran and did not fail; `None` when it is not
/// there to run. A tool that does not answer is stopped: a clipboard with
/// no owner can hold `xclip` or `wl-paste` forever, which would leave the
/// paste flag set for the rest of the session.
fn said(program: &str, args: &[&str]) -> Option<Result<Vec<u8>, Failed>> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // An image can be larger than a pipe: drain it while waiting, as
    // `output()` would, so a tool that writes a lot is not called slow.
    let mut pipe = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        bytes
    });
    let deadline = Instant::now() + CLIP_WAIT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(CLIP_STEP),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Some(Err(Failed::Slow));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
    };
    let bytes = reader.join().unwrap_or_default();
    Some(if status.success() {
        Ok(bytes)
    } else {
        Err(Failed::Empty)
    })
}

/// The image on the clipboard: a file's, or its bytes.
///
/// # Errors
///
/// A sentence to show: the clipboard holds no image, or nothing here can read it.
pub(crate) fn image() -> Result<Clip, String> {
    let none = || "The clipboard holds no image.".to_string();
    let slow = || "The clipboard did not answer in time; nothing was pasted.".to_string();
    if cfg!(target_os = "macos") {
        let args: Vec<&str> = ASK.iter().flat_map(|line| ["-e", line]).collect();
        let Some(written) = said("osascript", &args) else {
            return Err("The clipboard could not be read: osascript is not there.".to_string());
        };
        let written = written.map_err(|failed| match failed {
            Failed::Slow => slow(),
            Failed::Empty => none(),
        })?;
        let written = String::from_utf8_lossy(&written).into_owned();
        // A path ends with its line, spaces kept.
        if let Some(path) = written.strip_prefix("file ") {
            let path = path.strip_suffix('\n').unwrap_or(path);
            return Ok(Clip::File(PathBuf::from(path)));
        }
        return from_hex(&written).map(Clip::Image).ok_or_else(none);
    }
    let tools: [(&str, &[&str]); 2] = [
        ("wl-paste", &["--type", "image/png"]),
        (
            "xclip",
            &["-selection", "clipboard", "-t", "image/png", "-o"],
        ),
    ];
    let mut ran = false;
    for (program, args) in tools {
        match said(program, args) {
            Some(Ok(bytes)) if !bytes.is_empty() => return Ok(Clip::Image(bytes)),
            Some(Err(Failed::Slow)) => return Err(slow()),
            Some(_) => ran = true,
            None => {}
        }
    }
    if ran {
        Err(none())
    } else {
        Err("To paste an image, install wl-clipboard or xclip.".to_string())
    }
}

/// Put `text` on the user's clipboard through the terminal (OSC 52): no tool
/// to find, and it works over the session's own tty. A terminal that turns
/// OSC 52 off shows nothing and does no harm.
pub(crate) fn write(text: &str) {
    if text.is_empty() {
        return;
    }
    let mut out = String::from("\x1b]52;c;");
    out.push_str(&base64(text.as_bytes()));
    out.push_str("\x07");
    let mut screen = std::io::stdout();
    let _ = screen.write_all(out.as_bytes());
    let _ = screen.flush();
}
