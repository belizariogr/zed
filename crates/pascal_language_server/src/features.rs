//! What the editor can ask for. There is one module per family of requests, and one function per
//! request, which takes the workspace and the parameters of the protocol.
//!
//! The functions run on worker threads under the read lock of the workspace. They call
//! [`Workspace::check_cancelled`] in every loop that can take long and pass [`Cancelled`] up: the
//! server then runs the request again, or tells the editor that the document has changed.

pub mod call_hierarchy;
pub mod code_actions;
pub mod code_completion;
pub mod code_lenses;
pub mod completion;
mod constant_values;
mod cursor;
pub mod diagnostics;
pub mod document_links;
pub mod documentation;
pub mod folding;
pub mod formatting;
pub(super) mod forms;
pub mod hover;
pub mod inlay_hints;
pub mod layout;
pub mod navigation;
pub mod on_type;
pub mod projects;
pub mod references;
pub mod selection;
pub mod semantic_tokens;
pub mod signature_help;
pub mod source_edit;
pub mod symbols;
#[cfg(test)]
mod review;
#[cfg(test)]
mod test_support;
pub mod type_hierarchy;
pub mod uses;
pub mod workspace_symbols;

use std::{
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};

use lsp_types::{Location, Position, Range, Uri};

use crate::{
    project::files::normalize_path,
    syntax::{
        ParsedUnit,
        ast::ParseDepth,
        token::{FileIndex, FileRange, TokenIndex, TokenSpan},
    },
    text::SourceText,
    workspace::{Cancelled, UnitKey, Workspace},
};

/// Why a request has no answer. That there is nothing to show at a position is not an error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FeatureError {
    Cancelled,
    /// A sentence the user gets to read.
    Failed(String),
}

pub type FeatureResult<T> = Result<T, FeatureError>;

impl From<Cancelled> for FeatureError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

impl From<anyhow::Error> for FeatureError {
    fn from(error: anyhow::Error) -> Self {
        Self::Failed(format!("{error:#}"))
    }
}

impl fmt::Display for FeatureError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => Cancelled.fmt(formatter),
            Self::Failed(message) => formatter.write_str(message),
        }
    }
}

/// A file together with the unit it is analyzed in, which is another one for include files.
pub struct FileView {
    pub unit: UnitKey,
    pub file: FileIndex,
    pub path: PathBuf,
    /// With the depth `Full`.
    pub parsed: Arc<ParsedUnit>,
    /// The text `parsed` was made from.
    pub source: Arc<SourceText>,
}

impl FileView {
    /// `None` for documents which are not files.
    pub fn new(workspace: &Workspace, uri: &Uri) -> FeatureResult<Option<Self>> {
        match path_of_uri(uri) {
            Some(path) => Self::of_path(workspace, &path),
            None => Ok(None),
        }
    }

    pub fn of_path(workspace: &Workspace, path: &Path) -> FeatureResult<Option<Self>> {
        workspace.check_cancelled()?;
        let Some((unit, file)) = workspace.unit_for_file(path).first().copied() else {
            return Ok(None);
        };
        let parsed = workspace.parsed(unit, ParseDepth::Full);
        workspace.check_cancelled()?;
        let Some(source_file) = parsed.files.get(file.0 as usize) else {
            return Ok(None);
        };
        Ok(Some(Self {
            unit,
            file,
            path: path.to_path_buf(),
            source: workspace.source_of(source_file),
            parsed,
        }))
    }

    pub fn offset(&self, position: Position) -> u32 {
        self.source.offset(position) as u32
    }

    pub fn range(&self, range: FileRange) -> Range {
        self.source.range(range.start as usize, range.end as usize)
    }

    /// The part of the tokens which lies in this file.
    pub fn span_range(&self, span: TokenSpan) -> Option<FileRange> {
        span_in_file(&self.parsed, span, self.file)
    }

    /// The token which contains the offset or ends there.
    pub fn token_at(&self, offset: u32) -> Option<TokenIndex> {
        let mut result = None;
        for (index, token) in self.parsed.tokens.iter().enumerate() {
            if token.file != self.file || token.end < offset || token.start == token.end {
                continue;
            }
            if token.start > offset {
                break;
            }
            result = Some(TokenIndex(index as u32));
            if offset < token.end {
                break;
            }
        }
        result
    }
}

/// From the start of the first to the end of the last token of the span that lies in `file`.
pub fn span_in_file(parsed: &ParsedUnit, span: TokenSpan, file: FileIndex) -> Option<FileRange> {
    let tokens = parsed
        .tokens
        .get(span.start.0 as usize..(span.end.0 as usize).min(parsed.tokens.len()))?;
    let start = tokens.iter().find(|token| token.file == file)?.start;
    let end = tokens.iter().rev().find(|token| token.file == file)?.end;
    Some(FileRange { file, start, end })
}

pub fn path_of_uri(uri: &Uri) -> Option<PathBuf> {
    if uri.scheme() != "file" {
        return None;
    }
    uri.to_file_path().ok().map(|path| normalize_path(&path))
}

pub fn uri_of_path(path: &Path) -> Option<Uri> {
    let uri = Uri::from_file_path(path).ok();
    if uri.is_none() {
        log::warn!("{} is not an absolute path", path.display());
    }
    uri
}

/// Where a range of a parsed unit is, for answers which point to other files.
pub fn location(workspace: &Workspace, parsed: &ParsedUnit, range: FileRange) -> Option<Location> {
    let (path, range) = workspace.locate(parsed, range)?;
    Some(Location::new(uri_of_path(&path)?, range))
}
