//! The header + rlm-depth concern (moved with its concern): the
//! first-line header read, the depth validation, and the root depth
//! from the environment.

use super::{Path, SessionHeader};

/// Upper bound on a first line this build will read for a header: a real
/// header is a few hundred bytes, so an unbounded first line is a crafted
/// or corrupt file whose read must not allocate without limit.
const MAX_HEADER_LINE_BYTES: u64 = 1024 * 1024;

/// Read just the header of a session file (first line).
#[must_use]
pub fn read_session_header(file_path: &Path) -> Option<SessionHeader> {
    use std::io::{BufRead, Read};
    let file = std::fs::File::open(file_path).ok()?;
    let mut first_line = String::new();
    let mut limited = std::io::BufReader::new(file).take(MAX_HEADER_LINE_BYTES + 1);
    limited.read_line(&mut first_line).ok()?;
    if first_line.len() as u64 > MAX_HEADER_LINE_BYTES {
        return None;
    }
    let wrapper: SessionHeaderWrapper = serde_json::from_str(&first_line).ok()?;
    Some(wrapper.header)
}

#[derive(serde::Deserialize)]
struct SessionHeaderWrapper {
    #[serde(flatten)]
    header: SessionHeader,
}
