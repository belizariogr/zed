//! The comments which describe a declaration.

use super::{Semantics, types::DeclarationRef};
use crate::syntax::{
    ParsedUnit,
    ast::{Comment, CommentKind},
    token::{Keyword, TokenIndex, TokenKind},
};

impl Semantics<'_> {
    /// The text of the comments directly above a declaration, or behind it on its last line, without
    /// the comment signs. Tags of XMLDoc and PasDoc are left as they are. A routine can also be
    /// described at its body, and a method where the overridden one is declared.
    pub fn documentation(&self, declaration: DeclarationRef) -> Option<String> {
        let main = self.main_declaration(declaration);
        if let Some(text) = self.own_documentation(main) {
            return Some(text);
        }
        if let Some(body) = self.body_of(main)
            && let Some(text) = self.own_documentation(body)
        {
            return Some(text);
        }
        let mut current = main;
        for _ in 0..16 {
            current = self.inherited_method(current)?;
            if let Some(text) = self.own_documentation(current) {
                return Some(text);
            }
        }
        None
    }

    fn own_documentation(&self, declaration: DeclarationRef) -> Option<String> {
        let found = self.declaration(declaration)?;
        let tree = self.tree_of(declaration);
        let name = self.spelled_name(declaration);
        comments_above(tree, found.span.start, &name)
            .or_else(|| comments_behind(tree, found.span.start, found.span.end))
    }

    /// The comments above the header of a unit.
    pub fn unit_documentation(&self, unit: crate::workspace::UnitKey) -> Option<String> {
        let tree = self.interface_tree(unit);
        comments_above(tree, TokenIndex(0), "")
    }
}

fn comments_above(tree: &ParsedUnit, mut token: TokenIndex, name: &str) -> Option<String> {
    let mut comments = comments_before(tree, token);
    // A comment above `type` or `var` describes the first declaration of the section.
    if comments.is_empty()
        && let Some(previous) = token.0.checked_sub(1).map(TokenIndex)
        && tree.token(previous).is_some_and(|previous| {
            matches!(
                previous.kind,
                TokenKind::Keyword(
                    Keyword::Type | Keyword::Var | Keyword::Const | Keyword::ThreadVar
                )
            )
        })
    {
        token = previous;
        comments = comments_before(tree, token);
    }
    let mut below = tree.token(token)?.range();
    let mut start = comments.len();
    for (index, comment) in comments.iter().enumerate().rev() {
        if comment.range.file != below.file || is_behind_code(tree, comment) {
            break;
        }
        let between = tree
            .files
            .get(below.file.0 as usize)?
            .text
            .get(comment.range.end as usize..below.start as usize)?;
        // A line comment does not include the end of its line.
        if between.matches('\n').count() > 1 {
            break;
        }
        start = index;
        below = comment.range;
    }
    let text = comments
        .get(start..)?
        .iter()
        .map(|comment| comment_text(tree, comment))
        .collect::<Vec<_>>()
        .join("\n");
    let text = text.trim_matches(['\n', '\r', ' ']);
    // `{ TFoo }` only repeats the name.
    let is_title = text.eq_ignore_ascii_case(name) && !text.contains(' ');
    (is_text(text) && !is_title).then(|| text.to_owned())
}

/// Lines of dashes and commented code separators say nothing.
fn is_text(text: &str) -> bool {
    text.chars().any(char::is_alphabetic)
}

fn comments_before(tree: &ParsedUnit, token: TokenIndex) -> &[Comment] {
    let start = tree
        .comments
        .partition_point(|comment| comment.next_token < token);
    let end = tree
        .comments
        .partition_point(|comment| comment.next_token <= token);
    tree.comments.get(start..end).unwrap_or_default()
}

/// Whether the comment stands behind a token on the same line, and so describes that.
fn is_behind_code(tree: &ParsedUnit, comment: &Comment) -> bool {
    let Some(text) = tree
        .files
        .get(comment.range.file.0 as usize)
        .and_then(|file| file.text.get(..comment.range.start as usize))
    else {
        return false;
    };
    let line = text.rsplit('\n').next().unwrap_or_default();
    let Some(previous) = comment.next_token.0.checked_sub(1).map(TokenIndex) else {
        return false;
    };
    tree.token(previous).is_some_and(|previous| {
        previous.file == comment.range.file
            && previous.end as usize > text.len() - line.len()
            && previous.end <= comment.range.start
    })
}

fn comments_behind(tree: &ParsedUnit, start: TokenIndex, end: TokenIndex) -> Option<String> {
    let last = tree.token(TokenIndex(end.0.checked_sub(1)?))?;
    let is_long = tree
        .token(start)
        .is_none_or(|first| first.file != last.file);
    if is_long {
        return None;
    }
    let comment = comments_before(tree, end).first()?;
    if comment.range.file != last.file {
        return None;
    }
    let between = tree
        .files
        .get(last.file.0 as usize)?
        .text
        .get(last.end as usize..comment.range.start as usize)?;
    if between.contains('\n') {
        return None;
    }
    let text = comment_text(tree, comment);
    let text = text.trim();
    is_text(text).then(|| text.to_owned())
}

/// The text without comment signs and the frame many editors draw.
fn comment_text(tree: &ParsedUnit, comment: &Comment) -> String {
    let text = tree.text(comment.range);
    let text = match comment.kind {
        CommentKind::Line => {
            let text = text.trim_start_matches('/');
            text.strip_prefix(['<', '!']).unwrap_or(text)
        }
        CommentKind::Brace => text
            .strip_prefix('{')
            .unwrap_or(text)
            .trim_end_matches('}')
            .trim_start_matches(['*', ':', '!', '<']),
        CommentKind::Parenthesis => text
            .strip_prefix("(*")
            .unwrap_or(text)
            .trim_end_matches(')')
            .trim_end_matches('*')
            .trim_start_matches(['*', ':', '!', '<']),
    };
    if comment.kind == CommentKind::Line {
        return text.strip_prefix(' ').unwrap_or(text).trim_end().to_owned();
    }
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    let has_frame = lines.len() > 1
        && lines
            .iter()
            .skip(1)
            .filter(|line| !line.trim().is_empty())
            .all(|line| line.trim_start().starts_with('*'));
    let indent = lines
        .iter()
        .skip(1)
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.len() - line.trim_start().len())
        .min()
        .unwrap_or(0);
    let lines: Vec<&str> = lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            if index == 0 {
                line.trim_start()
            } else if has_frame {
                let line = line.trim_start().trim_start_matches('*');
                line.strip_prefix(' ').unwrap_or(line)
            } else {
                line.get(indent..).unwrap_or_else(|| line.trim_start())
            }
        })
        .collect();
    lines.join("\n").trim_matches(['\n', ' ']).to_owned()
}
