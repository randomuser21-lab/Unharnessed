//! The bounded backward line reader behind cold opens.

use std::io::{self, Read, Seek, SeekFrom};

use super::WindowReadStats;
use super::CHUNK_BYTES;

pub(super) struct ReverseLines {
    pub(super) file: std::fs::File,
    pub(super) position: u64,
    pub(super) pending: Vec<u8>,
    /// One reusable line assembler, cleared on every `next`: a long backward
    /// walk allocates its line buffers once instead of once per row.
    pub(super) scratch: Vec<u8>,
    /// Spare chunk buffers recycled across lines: the 64 KiB read buffer is
    /// reused instead of reallocated for every chunk.
    pub(super) pool: Vec<Vec<u8>>,
    pub(super) reads: WindowReadStats,
    pub(super) line_start: u64,
}

impl ReverseLines {
    /// Read the next line (newest first) into `self.scratch`; `false` at EOF.
    pub(super) fn next(&mut self) -> io::Result<bool> {
        self.scratch.clear();
        let mut pieces: Vec<Vec<u8>> = Vec::new();
        let read = self.walk(&mut pieces);
        // The chunk buffers go back to the pool for the next line.
        self.pool.extend(pieces);
        read
    }

    /// The backward walk; `pieces` collects the line's chunks, oldest last.
    fn walk(&mut self, pieces: &mut Vec<Vec<u8>>) -> io::Result<bool> {
        // One huge line must not accumulate without bound in `scratch` /
        // `pieces`: past the cap the walk declines (`Ok(false)`), which
        // makes the windowed open fall back to the full reader instead of
        // allocating the line whole here.
        const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
        loop {
            let buffered: usize = self.pending.len() + pieces.iter().map(Vec::len).sum::<usize>();
            if buffered > MAX_LINE_BYTES {
                return Ok(false);
            }
            if let Some(index) = self.pending.iter().rposition(|byte| *byte == b'\n') {
                self.scratch.extend_from_slice(&self.pending[index + 1..]);
                for piece in pieces.iter().rev() {
                    self.scratch.extend_from_slice(piece);
                }
                self.pending.truncate(index);
                self.line_start = self.position + index as u64 + 1;
                if !self.scratch.is_empty() {
                    return Ok(true);
                }
                self.pool.append(pieces);
                continue;
            }
            // Reuse a pooled buffer: the read allocates only when the line
            // is longer than any buffer the pool holds.
            let mut buffer = self.pool.pop().unwrap_or_default();
            buffer.clear();
            pieces.push(std::mem::replace(&mut self.pending, buffer));
            if self.position == 0 {
                self.line_start = 0;
                for piece in pieces.iter().rev() {
                    self.scratch.extend_from_slice(piece);
                }
                return Ok(!self.scratch.is_empty());
            }
            let count = self.position.min(CHUNK_BYTES as u64) as usize;
            self.position -= count as u64;
            self.file.seek(SeekFrom::Start(self.position))?;
            self.pending.resize(count, 0);
            self.file.read_exact(&mut self.pending)?;
            self.reads.jsonl_bytes += count as u64;
            self.reads.jsonl_ranges.push((self.position, count as u64));
        }
    }
}
