//! Splits Pascal text into raw tokens, comments and compiler directives.
//!
//! The scanner knows nothing about conditional compilation or macros; the preprocessor drives it
//! and tells it about the state that changes lexing (nested comments, `asm` blocks, ...).

use super::{
    ast::CommentKind,
    name::Name,
    token::{Keyword, TokenKind},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawToken {
    pub kind: TokenKind,
    pub start: usize,
    pub end: usize,
    pub name: Name,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LexItem {
    Token(RawToken),
    Comment {
        kind: CommentKind,
        start: usize,
        end: usize,
    },
    /// `{$...}` or `(*$...*)`, including the delimiters.
    Directive {
        kind: CommentKind,
        start: usize,
        end: usize,
    },
    EndOfFile,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LexErrorKind {
    UnterminatedComment,
    UnterminatedString,
    IllegalCharacter,
    InvalidNumber,
    InvalidCharacterConstant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LexError {
    pub kind: LexErrorKind,
    pub start: usize,
    pub end: usize,
}

/// The state outside of the text that decides how characters combine.
#[derive(Clone, Copy, Debug, Default)]
pub struct LexContext {
    pub nested_comments: bool,
    /// ISO modes allow closing `{` with `*)` and `(*` with `}`.
    pub iso_comments: bool,
    /// Mac Pascal's `&` and `|` operators.
    pub mac_operators: bool,
    /// `^M` at this position is a control character, not a pointer type or a dereference.
    pub control_character: bool,
    /// A `(.` is open, so `.)` closes it. Otherwise `.)` is an unfinished member access inside of
    /// parentheses, which is what `Foo(Bar.)` looks like while typing.
    pub digraph_open: bool,
}

/// Remembers recently seen identifiers, because the global interner behind [`Name`] is shared
/// between all threads and too slow to ask for every single token.
pub struct NameCache {
    slots: Vec<(&'static str, Name)>,
}

const NAME_CACHE_BITS: u32 = 12;

impl Default for NameCache {
    fn default() -> Self {
        Self {
            slots: vec![("", Name::EMPTY); 1 << NAME_CACHE_BITS],
        }
    }
}

impl NameCache {
    pub fn name(&mut self, text: &str) -> Name {
        let hash = text.bytes().fold(0, hash_step);
        self.name_with_hash(text, hash)
    }

    fn name_with_hash(&mut self, text: &str, hash: u64) -> Name {
        let index = (hash >> (64 - NAME_CACHE_BITS)) as usize;
        let Some(slot) = self.slots.get_mut(index) else {
            return Name::new(text);
        };
        if slot.0.len() == text.len() && slot.0.eq_ignore_ascii_case(text) {
            return slot.1;
        }
        let name = Name::new(text);
        *slot = (name.as_str(), name);
        name
    }
}

#[inline(always)]
fn hash_step(hash: u64, byte: u8) -> u64 {
    // Setting bit 5 folds the case of ASCII letters.
    (hash.rotate_left(5) ^ (byte | 0x20) as u64).wrapping_mul(0x517c_c1b7_2722_0a95)
}

const IDENTIFIER_START: u8 = 1;
const IDENTIFIER_PART: u8 = 2;
/// Bytes that can start something other than plain text while skipping an inactive branch.
const SKIP_STOP: u8 = 4;
const BLANK: u8 = 8;

static CLASSES: [u8; 256] = {
    let mut classes = [0; 256];
    let mut byte = 0;
    while byte < 256 {
        let character = byte as u8;
        let mut class = 0;
        if character.is_ascii_alphabetic() || character == b'_' {
            class |= IDENTIFIER_START | IDENTIFIER_PART;
        }
        if character.is_ascii_digit() {
            class |= IDENTIFIER_PART;
        }
        if matches!(character, b'{' | b'(' | b'/' | b'\'') {
            class |= SKIP_STOP;
        }
        if character <= b' ' && character != 0x1a {
            class |= BLANK;
        }
        classes[byte] = class;
        byte += 1;
    }
    classes
};

#[inline(always)]
fn has_class(byte: u8, class: u8) -> bool {
    CLASSES[byte as usize] & class != 0
}

pub fn is_identifier_start(character: char) -> bool {
    character == '_' || character.is_alphabetic()
}

pub fn is_identifier_part(character: char) -> bool {
    character == '_' || character.is_alphanumeric()
}

/// Also found in the middle of files that were put together from several ones.
const BYTE_ORDER_MARK: &[u8] = "\u{feff}".as_bytes();

pub struct Scanner<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pub position: usize,
    /// The first problem of the last item, to be taken by the caller.
    pub error: Option<LexError>,
    pub failed_searches: FailedSearches,
}

/// What reached the end of the text without finding its end, so that a file full of unfinished
/// comments or strings is not searched again and again.
#[derive(Clone, Copy, Debug, Default)]
pub struct FailedSearches {
    multi_line_string: bool,
    brace: bool,
    parenthesis: bool,
    nested_comments: u8,
}

/// Unfinished comments up to which nested ones are recognized. Whether a comment in a file with an
/// unfinished one ends can not be told without a search in that case.
const MAX_NESTED_SEARCHES: u8 = 20;

impl<'a> Scanner<'a> {
    pub fn new(text: &'a str, position: usize) -> Self {
        Self {
            text,
            bytes: text.as_bytes(),
            position,
            error: None,
            failed_searches: FailedSearches::default(),
        }
    }

    #[inline(always)]
    fn byte(&self, position: usize) -> u8 {
        self.bytes.get(position).copied().unwrap_or(0)
    }

    pub fn slice(&self, start: usize, end: usize) -> &'a str {
        self.text.get(start..end).unwrap_or_default()
    }

    fn report(&mut self, kind: LexErrorKind, start: usize, end: usize) {
        if self.error.is_none() {
            self.error = Some(LexError { kind, start, end });
        }
    }

    fn skip_blanks(&mut self) {
        while let Some(&byte) = self.bytes.get(self.position) {
            if has_class(byte, BLANK) {
                self.position += 1;
            } else if byte == 0x1a {
                // Ctrl+Z ends the text, like it did for DOS.
                self.position = self.bytes.len();
            } else if self.bytes[self.position..].starts_with(BYTE_ORDER_MARK) {
                self.position += BYTE_ORDER_MARK.len();
            } else {
                break;
            }
        }
    }

    pub fn next(&mut self, names: &mut NameCache, context: LexContext) -> LexItem {
        self.skip_blanks();
        let start = self.position;
        let Some(&byte) = self.bytes.get(start) else {
            return LexItem::EndOfFile;
        };
        if has_class(byte, IDENTIFIER_START) {
            return LexItem::Token(self.identifier(names, start, start));
        }
        if let Some(item) = self.comment(context) {
            return item;
        }

        let following = self.byte(start + 1);
        let (kind, length) = match byte {
            b'0'..=b'9' => return LexItem::Token(self.number(start, context)),
            b';' => (TokenKind::Semicolon, 1),
            b',' => (TokenKind::Comma, 1),
            b':' => match following {
                b'=' => (TokenKind::Assign, 2),
                _ => (TokenKind::Colon, 1),
            },
            b'.' => match following {
                b'.' if self.byte(start + 2) == b'.' => (TokenKind::Ellipsis, 3),
                b'.' => (TokenKind::DotDot, 2),
                b')' if context.digraph_open => (TokenKind::RightBracket, 2),
                _ => (TokenKind::Dot, 1),
            },
            b'(' => match following {
                b'.' => (TokenKind::LeftBracket, 2),
                _ => (TokenKind::LeftParen, 1),
            },
            b')' => (TokenKind::RightParen, 1),
            b'[' => (TokenKind::LeftBracket, 1),
            b']' => (TokenKind::RightBracket, 1),
            b'=' => (TokenKind::Equal, 1),
            b'<' => match following {
                b'>' => (TokenKind::NotEqual, 2),
                b'=' => (TokenKind::LessEqual, 2),
                b'<' => (TokenKind::ShiftLeft, 2),
                _ => (TokenKind::Less, 1),
            },
            b'>' => match following {
                b'=' => (TokenKind::GreaterEqual, 2),
                b'<' => (TokenKind::SymmetricDifference, 2),
                _ => (TokenKind::Greater, 1),
            },
            b'+' => match following {
                b'=' => (TokenKind::PlusAssign, 2),
                _ => (TokenKind::Plus, 1),
            },
            b'-' => match following {
                b'=' => (TokenKind::MinusAssign, 2),
                _ => (TokenKind::Minus, 1),
            },
            b'*' => match following {
                b'=' => (TokenKind::StarAssign, 2),
                b'*' => (TokenKind::Power, 2),
                _ => (TokenKind::Star, 1),
            },
            b'/' => match following {
                b'=' => (TokenKind::SlashAssign, 2),
                _ => (TokenKind::Slash, 1),
            },
            b'@' => (TokenKind::At, 1),
            b'^' => {
                // `^)` can not be anything else here, but is a lot less clear behind a string.
                let is_symbol = matches!(following, b')' | b'.' | b'*' | b'+' | b'-' | b'/');
                if context.control_character && (is_symbol || self.is_control_character(start)) {
                    if is_symbol {
                        self.position = start + 2;
                        return LexItem::Token(self.literal(TokenKind::String, start));
                    }
                    return LexItem::Token(self.string(start));
                }
                (TokenKind::Caret, 1)
            }
            b'\'' | b'#' => return LexItem::Token(self.string(start)),
            b'`' => {
                if self.bytes[start + 1..].contains(&b'`') {
                    return LexItem::Token(self.string(start));
                }
                self.report(LexErrorKind::IllegalCharacter, start, start + 1);
                (TokenKind::Unknown, 1)
            }
            b'$' if following.is_ascii_hexdigit() => {
                self.digits(start + 1, |byte| byte.is_ascii_hexdigit());
                return LexItem::Token(self.integer(start));
            }
            b'%' if matches!(following, b'0' | b'1') => {
                self.digits(start + 1, |byte| matches!(byte, b'0' | b'1'));
                return LexItem::Token(self.integer(start));
            }
            b'&' => return LexItem::Token(self.ampersand(names, start, context)),
            b'|' if context.mac_operators => {
                self.position = start + 1;
                return LexItem::Token(RawToken {
                    kind: TokenKind::Keyword(Keyword::Or),
                    start,
                    end: start + 1,
                    name: Name::of_keyword(Keyword::Or),
                });
            }
            0x80.. => {
                let character = self.character(start);
                if character.is_some_and(is_identifier_start) {
                    return LexItem::Token(self.identifier(names, start, start));
                }
                let length = character.map_or(1, char::len_utf8);
                self.report(LexErrorKind::IllegalCharacter, start, start + length);
                (TokenKind::Unknown, length)
            }
            _ => {
                self.report(LexErrorKind::IllegalCharacter, start, start + 1);
                (TokenKind::Unknown, 1)
            }
        };
        self.position = start + length;
        LexItem::Token(RawToken {
            kind,
            start,
            end: start + length,
            name: Name::EMPTY,
        })
    }

    fn character(&self, position: usize) -> Option<char> {
        self.text.get(position..)?.chars().next()
    }

    /// Reads the identifier at `text_start`. `start` is in front of it when it has a `&` prefix.
    fn identifier(&mut self, names: &mut NameCache, start: usize, text_start: usize) -> RawToken {
        let mut position = text_start;
        let mut hash = 0;
        while let Some(&byte) = self.bytes.get(position) {
            if has_class(byte, IDENTIFIER_PART) {
                hash = hash_step(hash, byte);
                position += 1;
            } else if byte >= 0x80 {
                match self.character(position) {
                    Some(character) if is_identifier_part(character) => {
                        for &byte in &self.bytes[position..position + character.len_utf8()] {
                            hash = hash_step(hash, byte);
                        }
                        position += character.len_utf8();
                    }
                    _ => break,
                }
            } else {
                break;
            }
        }
        self.position = position;
        let name = names.name_with_hash(self.slice(text_start, position), hash);
        let kind = match name.keyword() {
            Some(keyword) if start == text_start => TokenKind::Keyword(keyword),
            _ => TokenKind::Identifier,
        };
        RawToken {
            kind,
            start,
            end: position,
            name,
        }
    }

    fn ampersand(&mut self, names: &mut NameCache, start: usize, context: LexContext) -> RawToken {
        let following = self.byte(start + 1);
        if context.mac_operators {
            self.position = start + 1;
            return RawToken {
                kind: TokenKind::Keyword(Keyword::And),
                start,
                end: start + 1,
                name: Name::of_keyword(Keyword::And),
            };
        }
        if matches!(following, b'0'..=b'7') {
            self.digits(start + 1, |byte| matches!(byte, b'0'..=b'7'));
            return self.integer(start);
        }
        // Delphi accepts `&&Name` too.
        let text_start = if following == b'&' {
            start + 2
        } else {
            start + 1
        };
        if self.character(text_start).is_some_and(is_identifier_start) {
            return self.identifier(names, start, text_start);
        }
        self.position = start + 1;
        self.report(LexErrorKind::IllegalCharacter, start, start + 1);
        RawToken {
            kind: TokenKind::Unknown,
            start,
            end: start + 1,
            name: Name::EMPTY,
        }
    }

    /// Consumes digits and the `_` separators between them.
    fn digits(&mut self, start: usize, is_digit: impl Fn(u8) -> bool) {
        let mut position = start;
        while is_digit(self.byte(position)) || (position > start && self.byte(position) == b'_') {
            position += 1;
        }
        self.position = position;
    }

    fn integer(&mut self, start: usize) -> RawToken {
        self.literal(TokenKind::Integer, start)
    }

    fn literal(&mut self, kind: TokenKind, start: usize) -> RawToken {
        RawToken {
            kind,
            start,
            end: self.position,
            name: Name::EMPTY,
        }
    }

    fn number(&mut self, start: usize, context: LexContext) -> RawToken {
        self.digits(start, |byte| byte.is_ascii_digit());
        let mut kind = TokenKind::Integer;
        if self.byte(self.position) == b'.' {
            let following = self.byte(self.position + 1);
            if following.is_ascii_digit() {
                self.digits(self.position + 1, |byte| byte.is_ascii_digit());
                kind = TokenKind::Float;
            } else if matches!(following, b'e' | b'E') && self.has_exponent(self.position + 1) {
                self.position += 1;
            } else {
                // `4. * Pi`, but not `1..5`, `1.ToString` or `(.1.)`.
                let is_number = !(following == b'.'
                    || (following == b')' && context.digraph_open)
                    || has_class(following, IDENTIFIER_START)
                    || following >= 0x80);
                if is_number {
                    self.position += 1;
                    kind = TokenKind::Float;
                }
            }
        }
        if matches!(self.byte(self.position), b'e' | b'E') {
            if self.has_exponent(self.position) {
                let sign = matches!(self.byte(self.position + 1), b'+' | b'-') as usize;
                self.digits(self.position + 1 + sign, |byte| byte.is_ascii_digit());
                kind = TokenKind::Float;
            } else {
                self.position += 1;
                if matches!(self.byte(self.position), b'+' | b'-') {
                    self.position += 1;
                }
                self.report(LexErrorKind::InvalidNumber, start, self.position);
                kind = TokenKind::Float;
            }
        }
        self.literal(kind, start)
    }

    fn has_exponent(&self, position: usize) -> bool {
        match self.byte(position + 1) {
            b'+' | b'-' => self.byte(position + 2).is_ascii_digit(),
            byte => byte.is_ascii_digit(),
        }
    }

    fn is_control_character(&self, position: usize) -> bool {
        let character = self.byte(position + 1);
        match character {
            b'A'..=b'Z' | b'a'..=b'z' => {
                // `^M` is a carriage return, `^Main` a pointer type.
                let following = self.byte(position + 2);
                !has_class(following, IDENTIFIER_PART) && following < 0x80
            }
            b'@' | b'[' | b'\\' | b']' | b'^' | b'_' | b'?' => true,
            _ => false,
        }
    }

    /// A sequence of quoted parts, `#13` and `^M` without anything between them.
    fn string(&mut self, start: usize) -> RawToken {
        self.position = start;
        loop {
            match self.byte(self.position) {
                b'\'' => {
                    if !self.quoted_string() {
                        break;
                    }
                }
                b'`' => {
                    let mut position = self.position + 1;
                    loop {
                        match self.bytes.get(position) {
                            None => break,
                            Some(b'`') if self.byte(position + 1) == b'`' => position += 2,
                            Some(b'`') => {
                                position += 1;
                                break;
                            }
                            Some(_) => position += 1,
                        }
                    }
                    self.position = position;
                }
                b'#' => {
                    let hash = self.position;
                    let digits_start = match self.byte(hash + 1) {
                        b'$' | b'%' | b'&' => hash + 2,
                        _ => hash + 1,
                    };
                    match self.byte(hash + 1) {
                        b'$' => self.digits(digits_start, |byte| byte.is_ascii_hexdigit()),
                        b'%' => self.digits(digits_start, |byte| matches!(byte, b'0' | b'1')),
                        b'&' => self.digits(digits_start, |byte| matches!(byte, b'0'..=b'7')),
                        _ => self.digits(digits_start, |byte| byte.is_ascii_digit()),
                    }
                    if self.position == digits_start {
                        self.report(LexErrorKind::InvalidCharacterConstant, hash, digits_start);
                    }
                }
                b'^' if self.is_control_character(self.position) => self.position += 2,
                _ => break,
            }
        }
        if self.position == start {
            self.position = (start + 1).min(self.bytes.len());
        }
        self.literal(TokenKind::String, start)
    }

    /// Returns false when the string is not terminated.
    fn quoted_string(&mut self) -> bool {
        let start = self.position;
        let quotes = self.bytes[start..]
            .iter()
            .take_while(|byte| **byte == b'\'')
            .count();
        if quotes >= 3 && quotes % 2 == 1 && !self.failed_searches.multi_line_string {
            let mut line_end = start + quotes;
            while matches!(self.byte(line_end), b' ' | b'\t') {
                line_end += 1;
            }
            if matches!(self.byte(line_end), b'\n' | b'\r') {
                if let Some(end) = self.multi_line_string_end(line_end, quotes) {
                    self.position = end;
                    return true;
                }
                self.failed_searches.multi_line_string = true;
            }
        }
        let mut position = start + 1;
        loop {
            match self.bytes.get(position) {
                Some(b'\'') => {
                    if self.byte(position + 1) != b'\'' {
                        self.position = position + 1;
                        return true;
                    }
                    position += 2;
                }
                None | Some(b'\n' | b'\r') => {
                    self.position = position;
                    self.report(LexErrorKind::UnterminatedString, start, position);
                    return false;
                }
                Some(_) => position += 1,
            }
        }
    }

    fn multi_line_string_end(&self, position: usize, quotes: usize) -> Option<usize> {
        let mut line_start = position;
        loop {
            line_start += self
                .bytes
                .get(line_start..)?
                .iter()
                .position(|byte| *byte == b'\n')?
                + 1;
            let rest = self.bytes.get(line_start..)?;
            let blanks = rest
                .iter()
                .take_while(|byte| matches!(**byte, b' ' | b'\t'))
                .count();
            let found = rest
                .iter()
                .skip(blanks)
                .take_while(|byte| **byte == b'\'')
                .count();
            if found == quotes {
                return Some(line_start + blanks + quotes);
            }
        }
    }

    /// The comment or directive at the current position.
    fn comment(&mut self, context: LexContext) -> Option<LexItem> {
        let start = self.position;
        let kind = match self.byte(start) {
            b'{' => CommentKind::Brace,
            b'(' if self.byte(start + 1) == b'*' => CommentKind::Parenthesis,
            b'/' if self.byte(start + 1) == b'/' => CommentKind::Line,
            // `#!/usr/bin/instantfpc`
            b'#' if start == 0 && self.byte(1) == b'!' => CommentKind::Line,
            _ => return None,
        };
        let content = match kind {
            CommentKind::Brace => start + 1,
            CommentKind::Line | CommentKind::Parenthesis => start + 2,
        };
        self.position = content;
        if kind != CommentKind::Line && self.byte(content) == b'$' {
            self.skip_directive_string();
        }
        let is_finished = self.finish_comment(kind, start, context);
        let end = self.position;
        // `{$IFDEF FOO` without its brace must not hide the rest of the file.
        let is_directive = kind != CommentKind::Line && self.byte(content) == b'$' && is_finished;
        Some(if is_directive {
            LexItem::Directive { kind, start, end }
        } else {
            LexItem::Comment { kind, start, end }
        })
    }

    /// The quoted argument of a directive may contain braces: `{$REGION ' { helpers } '}`.
    fn skip_directive_string(&mut self) {
        let mut position = self.position + 1;
        while has_class(self.byte(position), IDENTIFIER_PART) {
            position += 1;
        }
        while matches!(self.byte(position), b' ' | b'\t') {
            position += 1;
        }
        if self.byte(position) != b'\'' {
            return;
        }
        loop {
            position += 1;
            match self.byte(position) {
                b'\'' => break,
                b'\n' | b'\r' | 0 => return,
                _ => {}
            }
        }
        self.position = position + 1;
    }

    fn skip_line(&mut self) {
        let rest = self.bytes.get(self.position..).unwrap_or_default();
        self.position += rest
            .iter()
            .position(|byte| matches!(byte, b'\n' | b'\r'))
            .unwrap_or(rest.len());
    }

    /// Moves behind the end of a comment whose opening delimiter has been consumed. One without an end only
    /// reaches to the end of its line, since it is most likely being typed in front of code. Returns
    /// false in that case.
    fn finish_comment(&mut self, kind: CommentKind, start: usize, context: LexContext) -> bool {
        let mut position = self.position;
        let mut level = 1;
        let nested_comments =
            context.nested_comments && self.failed_searches.nested_comments < MAX_NESTED_SEARCHES;
        let has_no_end = match kind {
            CommentKind::Line => {
                self.skip_line();
                return true;
            }
            CommentKind::Brace => self.failed_searches.brace,
            CommentKind::Parenthesis => self.failed_searches.parenthesis,
        };
        match kind {
            _ if has_no_end => {}
            CommentKind::Line => {}
            CommentKind::Brace => {
                while let Some(&byte) = self.bytes.get(position) {
                    position += 1;
                    match byte {
                        b'}' => level -= 1,
                        b'{' if nested_comments => level += 1,
                        b'*' if context.iso_comments && self.byte(position) == b')' => {
                            position += 1;
                            level -= 1;
                        }
                        _ => {}
                    }
                    if level == 0 {
                        self.position = position;
                        return true;
                    }
                }
            }
            CommentKind::Parenthesis => {
                while let Some(&byte) = self.bytes.get(position) {
                    position += 1;
                    match byte {
                        b'*' if self.byte(position) == b')' => {
                            position += 1;
                            level -= 1;
                        }
                        b'(' if nested_comments && self.byte(position) == b'*' => {
                            position += 1;
                            level += 1;
                        }
                        b'}' if context.iso_comments => level -= 1,
                        _ => {}
                    }
                    if level == 0 {
                        self.position = position;
                        return true;
                    }
                }
            }
        }
        if nested_comments {
            self.failed_searches.nested_comments += 1;
        } else if kind == CommentKind::Brace {
            self.failed_searches.brace = true;
        } else {
            self.failed_searches.parenthesis = true;
        }
        self.skip_line();
        let marker_length = if kind == CommentKind::Brace { 1 } else { 2 };
        self.report(
            LexErrorKind::UnterminatedComment,
            start,
            start + marker_length,
        );
        false
    }

    /// Finds the next directive while skipping an inactive branch, ignoring directives inside of
    /// comments and strings the way the compiler does.
    pub fn skip_to_directive(&mut self, context: LexContext) -> LexItem {
        while let Some(&byte) = self.bytes.get(self.position) {
            if !has_class(byte, SKIP_STOP) {
                self.position += 1;
                continue;
            }
            if byte == b'\'' {
                self.position += 1;
                while let Some(&byte) = self.bytes.get(self.position) {
                    if matches!(byte, b'\n' | b'\r') {
                        break;
                    }
                    self.position += 1;
                    if byte == b'\'' {
                        break;
                    }
                }
                continue;
            }
            match self.comment(context) {
                Some(item @ LexItem::Directive { .. }) => return item,
                Some(_) => {}
                None => self.position += 1,
            }
        }
        LexItem::EndOfFile
    }

    /// Like [`Self::next`] inside of an `asm` block: yields the text of each line and the `end`
    /// keyword that closes the block.
    pub fn next_assembler(&mut self, context: LexContext) -> LexItem {
        self.skip_blanks();
        let start = self.position;
        if start >= self.bytes.len() {
            return LexItem::EndOfFile;
        }
        if let Some(item) = self.comment(context) {
            return item;
        }
        let mut position = start;
        while let Some(&byte) = self.bytes.get(position) {
            match byte {
                b'\n' | b'\r' | b'{' => break,
                b'(' if self.byte(position + 1) == b'*' => break,
                b'/' if self.byte(position + 1) == b'/' => break,
                b'\'' | b'"' => {
                    let rest = &self.bytes[position + 1..];
                    let length = rest
                        .iter()
                        .position(|other| *other == byte || matches!(other, b'\n' | b'\r'))
                        .unwrap_or(rest.len());
                    position += 1 + length;
                    if self.byte(position) == byte {
                        position += 1;
                    }
                }
                b'@' | b'.' | b'$' | b'%' | b'&' | b'?' => {
                    position += 1;
                    position += self.assembler_word_length(position);
                }
                _ if has_class(byte, IDENTIFIER_PART) => {
                    let length = self.assembler_word_length(position);
                    if length == 3
                        && self
                            .slice(position, position + 3)
                            .eq_ignore_ascii_case("end")
                        && !self.is_followed_by_colon(position + 3)
                    {
                        if position > start {
                            break;
                        }
                        self.position = position + 3;
                        return LexItem::Token(RawToken {
                            kind: TokenKind::Keyword(Keyword::End),
                            start: position,
                            end: position + 3,
                            name: Name::of_keyword(Keyword::End),
                        });
                    }
                    position += length;
                }
                _ => position += 1,
            }
        }
        while position < self.bytes.len() && !self.text.is_char_boundary(position) {
            position += 1;
        }
        self.position = position;
        let end = start + self.slice(start, position).trim_end().len();
        LexItem::Token(RawToken {
            kind: TokenKind::AsmText,
            start,
            end,
            name: Name::EMPTY,
        })
    }

    fn assembler_word_length(&self, position: usize) -> usize {
        self.bytes[position.min(self.bytes.len())..]
            .iter()
            .take_while(|byte| {
                has_class(**byte, IDENTIFIER_PART) || matches!(byte, b'@' | b'$' | b'?')
            })
            .count()
    }

    fn is_followed_by_colon(&self, mut position: usize) -> bool {
        while matches!(self.byte(position), b' ' | b'\t') {
            position += 1;
        }
        self.byte(position) == b':'
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    /// The items separated by `|`: their kind and text, or only the text for symbols and keywords.
    /// Errors follow the item they belong to.
    fn lex_with(text: &str, context: LexContext) -> String {
        let mut names = NameCache::default();
        let mut scanner = Scanner::new(text, 0);
        let mut output = Vec::new();
        loop {
            let item = scanner.next(&mut names, context);
            output.push(match item {
                LexItem::EndOfFile => break,
                LexItem::Token(token) => {
                    let text = scanner.slice(token.start, token.end);
                    match token.kind {
                        TokenKind::Identifier
                        | TokenKind::Integer
                        | TokenKind::Float
                        | TokenKind::String
                        | TokenKind::LeftBracket
                        | TokenKind::RightBracket
                        | TokenKind::Unknown => format!("{:?} {text}", token.kind),
                        _ => text.to_string(),
                    }
                }
                LexItem::Comment { start, end, .. } => {
                    format!("Comment {}", scanner.slice(start, end))
                }
                LexItem::Directive { start, end, .. } => {
                    format!("Directive {}", scanner.slice(start, end))
                }
            });
            if let Some(error) = scanner.error.take() {
                output.push(format!("{:?}", error.kind));
            }
        }
        output.join("|")
    }

    fn lex(text: &str) -> String {
        lex_with(text, LexContext::default())
    }

    fn lex_assembler(text: &str) -> String {
        let mut scanner = Scanner::new(text, 0);
        let mut output = Vec::new();
        loop {
            match scanner.next_assembler(LexContext::default()) {
                LexItem::EndOfFile => break,
                LexItem::Token(token) => {
                    output.push(scanner.slice(token.start, token.end));
                    if token.kind == TokenKind::Keyword(Keyword::End) {
                        output.push("END");
                        break;
                    }
                }
                LexItem::Comment { start, end, .. } | LexItem::Directive { start, end, .. } => {
                    output.push(scanner.slice(start, end));
                }
            }
        }
        output.join("|")
    }

    #[test]
    fn numbers() {
        assert_eq!(
            lex("0 $FF_ff %1010 &17 1_000 1.5 1e10 1.5E-3 2.e5"),
            "Integer 0|Integer $FF_ff|Integer %1010|Integer &17|Integer 1_000|Float 1.5|\
             Float 1e10|Float 1.5E-3|Float 2.e5"
        );
        assert_eq!(lex("1..2"), "Integer 1|..|Integer 2");
        assert_eq!(lex("1.5..2"), "Float 1.5|..|Integer 2");
        assert_eq!(lex("$a..$b"), "Integer $a|..|Integer $b");
        assert_eq!(lex("4. * 2"), "Float 4.|*|Integer 2");
        assert_eq!(lex("1.ToString"), "Integer 1|.|Identifier ToString");
        assert_eq!(lex("1e+"), "Float 1e+|InvalidNumber");
        assert_eq!(lex("$x"), "Unknown $|IllegalCharacter|Identifier x");
    }

    #[test]
    fn identifiers() {
        assert_eq!(
            lex("Begin &Begin &&End Straße _1 ação"),
            "Begin|Identifier &Begin|Identifier &&End|Identifier Straße|Identifier _1|\
             Identifier ação"
        );
        let mut names = NameCache::default();
        assert_eq!(names.name("Foo"), names.name("fOO"));
        assert_eq!(names.name("Foo"), Name::new("foo"));
    }

    #[test]
    fn strings() {
        assert_eq!(lex("'It''s' ''"), "String 'It''s'|String ''");
        assert_eq!(lex("'a'#13#$0A#%1#&7'b'"), "String 'a'#13#$0A#%1#&7'b'");
        assert_eq!(lex("'a' #13"), "String 'a'|String #13");
        assert_eq!(
            lex("'open;\nB"),
            "String 'open;|UnterminatedString|Identifier B"
        );
        assert_eq!(lex("#x"), "String #|InvalidCharacterConstant|Identifier x");
        assert_eq!(lex("`a\nb`"), "String `a\nb`");
    }

    #[test]
    fn multi_line_strings() {
        assert_eq!(
            lex("'''\n  It's\n  ''\n  '''; B"),
            "String '''\n  It's\n  ''\n  '''|;|Identifier B"
        );
        assert_eq!(lex("'''''\n '''\n ''''';"), "String '''''\n '''\n '''''|;");
        assert_eq!(lex("'''\nA"), "String '''|UnterminatedString|Identifier A");
        // An apostrophe at the start and end of an ordinary string.
        assert_eq!(lex("'''a'''"), "String '''a'''");
    }

    #[test]
    fn control_characters() {
        assert_eq!(lex("^M"), "^|Identifier M");
        let context = LexContext {
            control_character: true,
            ..LexContext::default()
        };
        assert_eq!(lex_with("^M^J'a'", context), "String ^M^J'a'");
        assert_eq!(lex_with("^Main", context), "^|Identifier Main");
        assert_eq!(lex_with("^[", context), "String ^[");
    }

    #[test]
    fn symbols() {
        assert_eq!(
            lex(":= += -= *= /= ** <> <= >= >< << > > . .. ... @"),
            ":=|+=|-=|*=|/=|**|<>|<=|>=|><|<<|>|>|.|..|...|@"
        );
        assert_eq!(lex("(Foo.)"), "(|Identifier Foo|.|)");
        assert_eq!(lex("(.1"), "LeftBracket (.|Integer 1");
        let context = LexContext {
            digraph_open: true,
            ..LexContext::default()
        };
        assert_eq!(lex_with("1.)", context), "Integer 1|RightBracket .)");
        let context = LexContext {
            mac_operators: true,
            ..LexContext::default()
        };
        assert_eq!(
            lex_with("a & b | c", context),
            "Identifier a|&|Identifier b|||Identifier c"
        );
    }

    #[test]
    fn comments() {
        assert_eq!(
            lex("a{ b }c(* d } *)e// f\ng"),
            "Identifier a|Comment { b }|Identifier c|Comment (* d } *)|Identifier e|\
             Comment // f|Identifier g"
        );
        assert_eq!(lex("{ { } a"), "Comment { { }|Identifier a");
        let nested = LexContext {
            nested_comments: true,
            ..LexContext::default()
        };
        assert_eq!(
            lex_with("{ { } a } b (* (* *) *)", nested),
            "Comment { { } a }|Identifier b|Comment (* (* *) *)"
        );
        let iso = LexContext {
            iso_comments: true,
            ..LexContext::default()
        };
        assert_eq!(lex_with("{ a *) b", iso), "Comment { a *)|Identifier b");
    }

    #[test]
    fn unfinished_comments_end_with_their_line() {
        assert_eq!(
            lex("a { b\nc (* d\ne"),
            "Identifier a|Comment { b|UnterminatedComment|Identifier c|Comment (* d|\
             UnterminatedComment|Identifier e"
        );
        assert_eq!(
            lex("{$ifdef a\nb"),
            "Comment {$ifdef a|UnterminatedComment|Identifier b"
        );
        let nested = LexContext {
            nested_comments: true,
            ..LexContext::default()
        };
        assert_eq!(
            lex_with("{ a\nb { c } d", nested),
            "Comment { a|UnterminatedComment|Identifier b|Comment { c }|Identifier d"
        );
    }

    #[test]
    fn directives() {
        assert_eq!(
            lex("{$H+}(*$I x.inc*){ $H+}"),
            "Directive {$H+}|Directive (*$I x.inc*)|Comment { $H+}"
        );
        assert_eq!(
            lex("{$region ' { helpers } '} a"),
            "Directive {$region ' { helpers } '}|Identifier a"
        );
        assert_eq!(
            lex("{$define it's} a"),
            "Directive {$define it's}|Identifier a"
        );
    }

    #[test]
    fn unusual_characters() {
        assert_eq!(lex("\u{feff}\u{feff}a\0b"), "Identifier a|Identifier b");
        assert_eq!(lex("a\u{1a}b"), "Identifier a");
        assert_eq!(
            lex("#!/usr/bin/instantfpc\na"),
            "Comment #!/usr/bin/instantfpc|Identifier a"
        );
        assert_eq!(
            lex("a ? €"),
            "Identifier a|Unknown ?|IllegalCharacter|Unknown €|IllegalCharacter"
        );
    }

    #[test]
    fn assembler() {
        assert_eq!(
            lex_assembler(
                "\n  mov eax, [ebx] { x }\n@@end: cmp al, 'end'\n  jmp @@end // y\n end; a"
            ),
            "mov eax, [ebx]|{ x }|@@end: cmp al, 'end'|jmp @@end|// y|end|END"
        );
        assert_eq!(
            lex_assembler("movl %eax, $end\nend: nop\n.Lend: .ascii \"end\"\nnop end"),
            "movl %eax, $end|end: nop|.Lend: .ascii \"end\"|nop|end|END"
        );
    }

    #[test]
    fn inactive_branches() {
        let mut scanner = Scanner::new("a 'b {$c}' { {$d} // {$e}\n it's {$f} g\n {$h}", 0);
        let item = scanner.skip_to_directive(LexContext::default());
        let LexItem::Directive { start, end, .. } = item else {
            panic!("no directive found: {item:?}");
        };
        assert_eq!(scanner.slice(start, end), "{$h}");
        assert_eq!(
            scanner.skip_to_directive(LexContext::default()),
            LexItem::EndOfFile
        );
    }
}
