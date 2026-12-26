//! Decoding of source files, and conversion between byte offsets and LSP positions.

use std::{fs, io, path::Path, sync::Arc};

use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE, WINDOWS_1252};
use lsp_types::{Position, Range};

#[derive(Clone, Debug)]
pub struct SourceText {
    pub text: Arc<str>,
    pub line_index: LineIndex,
    /// How the file is stored. Offsets always refer to the decoded text.
    pub encoding: &'static Encoding,
}

impl SourceText {
    pub fn new(text: impl Into<Arc<str>>) -> Self {
        let text = text.into();
        Self {
            line_index: LineIndex::new(&text),
            text,
            encoding: UTF_8,
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        let (text, encoding) = decode(bytes);
        Self {
            line_index: LineIndex::new(&text),
            text,
            encoding,
        }
    }

    pub fn read(path: &Path) -> io::Result<Self> {
        Ok(Self::from_bytes(&fs::read(path)?))
    }

    pub fn position(&self, offset: usize) -> Position {
        self.line_index.position(&self.text, offset)
    }

    pub fn offset(&self, position: Position) -> usize {
        self.line_index.offset(&self.text, position)
    }

    pub fn range(&self, start: usize, end: usize) -> Range {
        Range::new(self.position(start), self.position(end))
    }
}

/// Decodes a source file: a byte order mark decides, then valid UTF-8 is UTF-8. Everything else is
/// taken as Windows-1252, the code page of most Delphi sources.
pub fn decode(bytes: &[u8]) -> (Arc<str>, &'static Encoding) {
    if let Some((encoding, length)) = Encoding::for_bom(bytes) {
        let content = bytes.get(length..).unwrap_or_default();
        let (text, _) = encoding.decode_without_bom_handling(content);
        return (text.into(), encoding);
    }
    if let Some(encoding) = guess_utf_16(bytes) {
        let (text, _) = encoding.decode_without_bom_handling(bytes);
        return (text.into(), encoding);
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => (text.into(), UTF_8),
        Err(_) => {
            let (text, _) = WINDOWS_1252.decode_without_bom_handling(bytes);
            (text.into(), WINDOWS_1252)
        }
    }
}

/// UTF-16 without a byte order mark: source text starts with ASCII characters, so every second
/// byte is zero.
fn guess_utf_16(bytes: &[u8]) -> Option<&'static Encoding> {
    let start = bytes.get(..bytes.len().min(64) & !1)?;
    if start.len() < 4 {
        return None;
    }
    let zeros = |offset| {
        start
            .iter()
            .skip(offset)
            .step_by(2)
            .filter(|byte| **byte == 0)
            .count()
    };
    let half = start.len() / 2;
    if zeros(1) == half && zeros(0) == 0 {
        Some(UTF_16LE)
    } else if zeros(0) == half && zeros(1) == 0 {
        Some(UTF_16BE)
    } else {
        None
    }
}

/// Byte offsets of the line starts of a text. Lines end with `\n`, `\r\n` or `\r` as in the
/// protocol. The text itself is not stored, it has to be passed to the methods.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineIndex {
    line_starts: Vec<u32>,
    text_length: u32,
}

impl LineIndex {
    pub fn new(text: &str) -> Self {
        let bytes = text.as_bytes();
        let mut line_starts = vec![0];
        for (index, byte) in bytes.iter().enumerate() {
            let ends_line =
                *byte == b'\n' || (*byte == b'\r' && bytes.get(index + 1) != Some(&b'\n'));
            if ends_line {
                line_starts.push(index as u32 + 1);
            }
        }
        line_starts.shrink_to_fit();
        Self {
            line_starts,
            text_length: text.len() as u32,
        }
    }

    pub fn line_count(&self) -> usize {
        self.line_starts.len()
    }

    /// Follows the replacement of `start..end` in a text of which `text` is the result. `length` is
    /// that of the inserted part. A lot cheaper than a new index when one key is pressed in a large
    /// file.
    pub fn replaced(&mut self, text: &str, start: usize, end: usize, length: usize) {
        // Whether the `\r` in front of the change ends a line depends on what follows it.
        let first = self
            .line_starts
            .partition_point(|line_start| (*line_start as usize) < start.max(1));
        let last = self
            .line_starts
            .partition_point(|line_start| *line_start as usize <= end + 1)
            .max(first);
        let bytes = text.as_bytes();
        let changed_end = (start + length + 1).min(bytes.len());
        let inserted = (start.saturating_sub(1)..changed_end).filter_map(|index| {
            let ends_line = match bytes.get(index)? {
                b'\n' => true,
                b'\r' => bytes.get(index + 1) != Some(&b'\n'),
                _ => false,
            };
            ends_line.then_some(index as u32 + 1)
        });
        let count_behind = self.line_starts.len() - last;
        self.line_starts.splice(first..last, inserted);
        let behind = self.line_starts.len() - count_behind;
        for line_start in self.line_starts.iter_mut().skip(behind) {
            *line_start = (*line_start as usize + start + length - end) as u32;
        }
        self.text_length = text.len() as u32;
    }

    /// The line which contains a byte offset.
    pub fn line(&self, offset: usize) -> usize {
        self.line_starts
            .partition_point(|start| *start as usize <= offset)
            .saturating_sub(1)
    }

    /// Offset of the first character of a line, or the end of the text behind the last line.
    pub fn line_start(&self, line: usize) -> usize {
        self.line_starts
            .get(line)
            .copied()
            .unwrap_or(self.text_length) as usize
    }

    /// The content of a line without its line break.
    pub fn line_text<'a>(&self, text: &'a str, line: usize) -> &'a str {
        text.get(self.line_start(line)..self.line_start(line + 1))
            .unwrap_or_default()
            .trim_end_matches(['\r', '\n'])
    }

    /// The UTF-16 based position of a byte offset. An offset inside of a character counts as the
    /// start of that character.
    pub fn position(&self, text: &str, offset: usize) -> Position {
        let mut offset = offset.min(text.len());
        while !text.is_char_boundary(offset) {
            offset -= 1;
        }
        let line = self.line(offset);
        let prefix = text.get(self.line_start(line)..offset).unwrap_or_default();
        Position::new(line as u32, utf_16_length(prefix) as u32)
    }

    /// The byte offset of a UTF-16 based position. Positions behind the end of a line mean the end
    /// of that line, as the protocol demands.
    pub fn offset(&self, text: &str, position: Position) -> usize {
        let line = position.line as usize;
        if line >= self.line_count() {
            return text.len();
        }
        let start = self.line_start(line);
        let mut remaining = position.character as usize;
        let content = self.line_text(text, line);
        for (index, character) in content.char_indices() {
            if remaining < character.len_utf16() {
                return start + index;
            }
            remaining -= character.len_utf16();
        }
        start + content.len()
    }
}

fn utf_16_length(text: &str) -> usize {
    if text.is_ascii() {
        text.len()
    } else {
        text.chars().map(char::len_utf16).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_source_files() {
        let decoded = |bytes: &[u8]| {
            let (text, encoding) = decode(bytes);
            (text.to_string(), encoding.name())
        };
        assert_eq!(decoded("ação".as_bytes()), ("ação".into(), "UTF-8"));
        assert_eq!(decoded(b"\xef\xbb\xbfunit A;"), ("unit A;".into(), "UTF-8"));
        assert_eq!(
            decoded(b"// a\xe7\xe3o"),
            ("// ação".into(), "windows-1252")
        );
        assert_eq!(decoded(b"\xff\xfeu\0n\0"), ("un".into(), "UTF-16LE"));
        assert_eq!(decoded(b"u\0n\0i\0t\0"), ("unit".into(), "UTF-16LE"));
        assert_eq!(decoded(b""), (String::new(), "UTF-8"));
    }

    #[test]
    fn follows_changes() {
        let texts = [
            "",
            "\r",
            "\n",
            "\r\n",
            "a",
            "a\r\nb",
            "\n\r",
            "\r\r\n\n",
            "ab\ncd\rx",
        ];
        for text in ["", "\r\n", "one\r\ntwo\rthree\nfour", "\r\r\n\n\r"] {
            for start in 0..=text.len() {
                for end in start..=text.len() {
                    for inserted in texts {
                        let mut index = LineIndex::new(text);
                        let mut changed = text.to_owned();
                        changed.replace_range(start..end, inserted);
                        index.replaced(&changed, start, end, inserted.len());
                        assert_eq!(
                            index,
                            LineIndex::new(&changed),
                            "{text:?} {start}..{end} {inserted:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn converts_positions() {
        let source = SourceText::new("ab\r\nç😀x\rlast\n");
        let index = &source.line_index;
        assert_eq!(index.line_count(), 4);
        assert_eq!(index.line_text(&source.text, 1), "ç😀x");

        assert_eq!(source.position(0), Position::new(0, 0));
        assert_eq!(source.position(4), Position::new(1, 0));
        // Inside of the two bytes of `ç`.
        assert_eq!(source.position(5), Position::new(1, 0));
        assert_eq!(source.position(6), Position::new(1, 1));
        assert_eq!(source.position(10), Position::new(1, 3));
        assert_eq!(source.position(1000), Position::new(3, 0));

        for offset in [0, 1, 2, 4, 6, 10, 11, 12, 16, 17] {
            assert_eq!(source.offset(source.position(offset)), offset, "{offset}");
        }
        assert_eq!(source.offset(Position::new(0, 99)), 2);
        assert_eq!(source.offset(Position::new(1, 2)), 6);
        assert_eq!(source.offset(Position::new(9, 0)), source.text.len());
    }
}
