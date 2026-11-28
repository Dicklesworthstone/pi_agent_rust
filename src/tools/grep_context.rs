//! Render the physical LF-delimited line numbers reported by both search backends.
//! Only selected lines enter the context buffer. Skipped input and the total
//! file size do not count against the output or line budgets.

use super::{
    DEFAULT_MAX_BYTES, GREP_MAX_LINE_LENGTH, HeadTruncatingLineWriter, append_artifact_source_line,
    format_hashline_tag, positioned_file_read, truncate_line,
};
use crate::agent_cx::AgentCx;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};

// Above this size retain the display prefix, but never derive an edit anchor
// from a partial line.
const MAX_ANCHOR_LINE_BYTES: usize = 10 * 1024 * 1024;

pub(super) struct GrepContextOutput {
    pub(super) preview: HeadTruncatingLineWriter,
    pub(super) artifact: String,
    pub(super) lines_truncated: bool,
}

impl GrepContextOutput {
    pub(super) fn new() -> Self {
        Self {
            preview: HeadTruncatingLineWriter::new(DEFAULT_MAX_BYTES),
            artifact: String::new(),
            lines_truncated: false,
        }
    }

    pub(super) fn push(&mut self, line: &str) {
        self.preview.push_line(line);
        append_artifact_source_line(&mut self.artifact, line);
    }

    pub(super) fn render(
        &mut self,
        file: File,
        path: &str,
        matches: &[usize],
        context: usize,
        hashline: bool,
        owner: &AgentCx,
    ) -> io::Result<()> {
        let mut reader = BufReader::with_capacity(
            64 * 1024,
            PositionedReader {
                file,
                offset: 0,
                owner,
            },
        );
        let mut bytes = Vec::new();
        let mut next_line = 1;
        let mut previous_end = 0usize;
        for &line_number in matches {
            let first = line_number.saturating_sub(context).max(1);
            let end = line_number.saturating_add(context);
            while next_line < first {
                if reader.skip_until(b'\n')? == 0 {
                    return Ok(());
                }
                next_line += 1;
            }
            let mut separate = previous_end != 0 && first > previous_end.saturating_add(1);
            while next_line <= end {
                let Some(complete) = read_display_line(&mut reader, &mut bytes, hashline)? else {
                    return Ok(());
                };
                if separate {
                    self.push("--");
                    separate = false;
                }
                let text = String::from_utf8_lossy(&bytes);
                let mut display = truncate_line(&text, GREP_MAX_LINE_LENGTH);
                if !complete && !display.was_truncated {
                    display.text.push_str("... [truncated]");
                }
                self.lines_truncated |= display.was_truncated || !complete;
                let sep = if matches.binary_search(&next_line).is_ok() {
                    ':'
                } else {
                    '-'
                };
                let tag = if hashline && complete {
                    format_hashline_tag(next_line - 1, &text)
                } else {
                    next_line.to_string()
                };
                let note = if hashline && !complete {
                    " [edit anchor unavailable for oversized line]"
                } else {
                    ""
                };
                self.push(&format!("{path}{sep}{tag}{sep} {}{note}", display.text));
                next_line += 1;
            }
            previous_end = end;
        }
        Ok(())
    }
}

/// Keep a bounded prefix while consuming the entire selected physical line.
/// CR is omitted from display and hash input as in the filesystem grep renderer.
fn read_display_line(
    reader: &mut impl BufRead,
    bytes: &mut Vec<u8>,
    hashline: bool,
) -> io::Result<Option<bool>> {
    let cap = if hashline {
        MAX_ANCHOR_LINE_BYTES
    } else {
        // At most four UTF-8 bytes per display character; one extra character
        // lets truncate_line distinguish an exact fit from a clipped line.
        (GREP_MAX_LINE_LENGTH + 1) * 4
    };
    bytes.clear();
    let mut complete = true;
    let mut saw_input = false;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            return Ok(saw_input.then_some(complete));
        }
        saw_input = true;
        let newline = chunk.iter().position(|&byte| byte == b'\n');
        let end = newline.unwrap_or(chunk.len());
        if complete {
            let mut visible = chunk[..end].iter().copied().filter(|&byte| byte != b'\r');
            bytes.extend(visible.by_ref().take(cap - bytes.len()));
            complete = visible.next().is_none();
        }
        reader.consume(end + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(Some(complete));
        }
    }
}

/// A cloned pinned file shares its OS cursor with the scanner. Context reads
/// begin at byte zero and never depend on that cursor's post-scan position.
struct PositionedReader<'a> {
    file: File,
    offset: u64,
    owner: &'a AgentCx,
}

impl Read for PositionedReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.owner
            .checkpoint()
            .map_err(|_| io::Error::other("grep context rendering cancelled"))?;
        let len = positioned_file_read(&self.file, buffer, self.offset)?;
        self.offset += len as u64;
        Ok(len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipped_preview_drains_the_line_and_preserves_the_next_utf8_line() {
        let mut source = vec![b'x'; (GREP_MAX_LINE_LENGTH + 1) * 4 + 17];
        source.extend_from_slice("\r\nλ🐉\r\n\nlast".as_bytes());
        let mut reader = BufReader::with_capacity(3, source.as_slice());
        let mut bytes = Vec::new();
        assert_eq!(
            read_display_line(&mut reader, &mut bytes, false).unwrap(),
            Some(false)
        );
        assert_eq!(bytes.len(), (GREP_MAX_LINE_LENGTH + 1) * 4);
        for expected in ["λ🐉", "", "last"] {
            assert_eq!(
                read_display_line(&mut reader, &mut bytes, false).unwrap(),
                Some(true)
            );
            assert_eq!(bytes, expected.as_bytes());
        }
        assert_eq!(
            read_display_line(&mut reader, &mut bytes, false).unwrap(),
            None
        );
    }

    #[test]
    fn oversized_selected_line_never_receives_a_partial_hash() {
        use std::io::Write as _;

        let mut file = tempfile::tempfile().unwrap();
        let line = vec![b'x'; MAX_ANCHOR_LINE_BYTES + 1];
        file.write_all(&line).unwrap();
        file.write_all(b"\nlater\n").unwrap();
        let mut out = GrepContextOutput::new();
        out.render(file, "log", &[1, 2], 0, true, &AgentCx::for_request())
            .unwrap();
        let lines = out.artifact.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("log:1: "));
        assert!(lines[0].ends_with("[edit anchor unavailable for oversized line]"));
        assert_eq!(
            lines[1],
            format!("log:{}: later", format_hashline_tag(1, "later"))
        );
        assert!(out.lines_truncated);
    }
}
