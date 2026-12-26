//! What is at the position of a request, and where declarations are.

use std::{path::Path, sync::Arc};

use lsp_types::{Location, LocationLink, Position, Range, TextDocumentPositionParams, Uri};
use rustc_hash::FxHashMap;

use super::{FeatureResult, FileView, span_in_file, uri_of_path};
use crate::{
    semantics::{Access, DeclarationRef, Definition, Reference, Resolution, Semantics, Type},
    syntax::{
        Name, ParsedUnit,
        ast::{DeclarationKind, Directive},
        token::{FileIndex, FileRange, Keyword, TokenIndex, TokenKind, TokenSpan},
    },
    text::SourceText,
    workspace::{UnitKey, Workspace},
};

/// The position of a request in its unit.
pub struct Cursor<'w> {
    pub workspace: &'w Workspace,
    pub semantics: Semantics<'w>,
    pub view: FileView,
    pub offset: u32,
}

impl<'w> Cursor<'w> {
    /// `None` for documents which are not files.
    pub fn new(
        workspace: &'w Workspace,
        position: &TextDocumentPositionParams,
    ) -> FeatureResult<Option<Self>> {
        let Some(view) = FileView::new(workspace, &position.text_document.uri)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            workspace,
            semantics: Semantics::new(workspace),
            offset: view.offset(position.position),
            view,
        }))
    }

    pub fn unit(&self) -> UnitKey {
        self.view.unit
    }

    pub fn tree(&self) -> &ParsedUnit {
        &self.view.parsed
    }

    pub fn token(&self) -> Option<TokenIndex> {
        self.semantics
            .token_at(self.view.unit, self.view.file, self.offset)
    }

    /// The identifier at the position and what it stands for. On the `inherited` in front of a name
    /// this is the name.
    pub fn reference(&self) -> FeatureResult<Option<(TokenIndex, Reference)>> {
        let Some(token) = self.token() else {
            return Ok(None);
        };
        if let Some(reference) = self.semantics.reference_at(self.unit(), token)? {
            return Ok(Some((token, reference)));
        }
        let is_inherited = self
            .tree()
            .token(token)
            .is_some_and(|token| token.kind == TokenKind::Keyword(Keyword::Inherited));
        if is_inherited {
            let name = TokenIndex(token.0 + 1);
            let reference = self.semantics.reference_at(self.unit(), name)?;
            return Ok(reference.map(|reference| (name, reference)));
        }
        Ok(None)
    }

    /// Like [`Self::reference`], with the range of the name. In inactive code the names are looked up
    /// as if it was active, which finds simple ones.
    pub fn named(&self) -> FeatureResult<Option<Named>> {
        if let Some((token, reference)) = self.reference()? {
            let range = match reference.definition {
                Definition::Unit(unit) => {
                    let span = self.unit_name_span(token, unit)?;
                    self.view.span_range(span)
                }
                _ => None,
            };
            let range = range.or_else(|| Some(self.tree().token(token)?.range()));
            return Ok(range.map(|range| Named {
                range,
                token: Some(token),
                definition: reference.definition,
                access: reference.access,
            }));
        }
        let is_inactive = self.tree().inactive_ranges.iter().any(|range| {
            range.file == self.view.file && range.start <= self.offset && self.offset <= range.end
        });
        if !is_inactive || self.directive().is_some() {
            return Ok(None);
        }
        let mut names = names_around(&self.view.source.text, self.offset as usize);
        let Some((range, last)) = names.pop() else {
            return Ok(None);
        };
        let next = self
            .tree()
            .tokens
            .iter()
            .position(|token| token.file == self.view.file && token.start >= self.offset);
        let Some(next) = next else {
            return Ok(None);
        };
        let position = self
            .semantics
            .position(self.unit(), TokenIndex(next as u32))?;
        let mut names = names.into_iter().map(|(_, name)| name);
        let definition = match names.next() {
            None => self.semantics.find_name(&position.scope, last),
            Some(first) => {
                let mut ty = self
                    .semantics
                    .find_name(&position.scope, first)
                    .map(|definition| self.semantics.type_of_value(definition))
                    .unwrap_or_default();
                let find = |ty: &Type, name: Name| {
                    let ty = self.semantics.dereferenced_type(ty);
                    self.semantics.find_member(&ty, name)
                };
                for name in names {
                    ty = find(&ty, name)
                        .map(|(member, environment)| {
                            self.semantics
                                .type_of_value(Definition::Declaration(member))
                                .substitute(&environment)
                        })
                        .unwrap_or_default();
                }
                find(&ty, last).map(|(member, _)| Definition::Declaration(member))
            }
        };
        Ok(definition.map(|definition| Named {
            range: FileRange {
                file: self.view.file,
                start: range.start as u32,
                end: range.end as u32,
            },
            token: None,
            definition,
            access: Access::Read,
        }))
    }

    pub fn resolution(&self, token: TokenIndex) -> FeatureResult<Option<Arc<Resolution>>> {
        Ok(self.semantics.resolution_at(self.unit(), token)?)
    }

    pub fn token_range(&self, token: TokenIndex) -> Range {
        self.tree()
            .token(token)
            .map(|token| self.view.range(token.range()))
            .unwrap_or_default()
    }

    /// The directive around the position, also in inactive code.
    pub fn directive(&self) -> Option<&Directive> {
        self.tree().directives.iter().find(|directive| {
            directive.range.file == self.view.file
                && directive.range.start <= self.offset
                && self.offset < directive.range.end
        })
    }

    /// The whole name of a unit such as `System.SysUtils` around one of its parts, given what comes
    /// from the same reference.
    pub fn unit_name_span(&self, token: TokenIndex, unit: UnitKey) -> FeatureResult<TokenSpan> {
        let tree = self.tree();
        let resolution = self.resolution(token)?;
        let is_part = |token: TokenIndex| {
            resolution
                .as_ref()
                .and_then(|resolution| resolution.definition(token))
                == Some(Definition::Unit(unit))
        };
        let is_dot = |token: TokenIndex| {
            tree.token(token)
                .is_some_and(|token| token.kind == TokenKind::Dot)
        };
        let mut start = token;
        while let Some(previous) = start.0.checked_sub(2)
            && is_dot(TokenIndex(previous + 1))
            && is_part(TokenIndex(previous))
        {
            start = TokenIndex(previous);
        }
        let mut last = token;
        while is_dot(TokenIndex(last.0 + 1)) && is_part(TokenIndex(last.0 + 2)) {
            last = TokenIndex(last.0 + 2);
        }
        Ok(TokenSpan::new(start, TokenIndex(last.0 + 1)))
    }
}

/// An identifier and what it stands for.
#[derive(Clone, Copy, Debug)]
pub struct Named {
    pub range: FileRange,
    /// `None` in inactive code.
    pub token: Option<TokenIndex>,
    pub definition: Definition,
    pub access: Access,
}

/// The name at an offset with the ones in front of it that are joined by dots.
fn names_around(text: &str, offset: usize) -> Vec<(std::ops::Range<usize>, Name)> {
    let is_word = |character: &char| character.is_alphanumeric() || *character == '_';
    let start_of_word = |end: usize| {
        let word = text.get(..end).unwrap_or_default();
        let length: usize = word
            .chars()
            .rev()
            .take_while(is_word)
            .map(char::len_utf8)
            .sum();
        end - length
    };
    let after = text.get(offset..).unwrap_or_default();
    let mut end = offset
        + after
            .chars()
            .take_while(is_word)
            .map(char::len_utf8)
            .sum::<usize>();
    let mut names = Vec::new();
    loop {
        let start = start_of_word(end);
        let Some(word) = text.get(start..end).filter(|word| !word.is_empty()) else {
            // A call or an index in front of the dot is more than this can follow.
            if !names.is_empty() {
                return Vec::new();
            }
            break;
        };
        let name = Name::new(word);
        let is_name =
            name.keyword().is_none() && !word.starts_with(|first: char| first.is_ascii_digit());
        if !is_name {
            return Vec::new();
        }
        names.push((start..end, name));
        match text.get(..start).and_then(|text| text.strip_suffix('.')) {
            Some(before) => end = before.len(),
            None => break,
        }
    }
    names.reverse();
    names
}

/// Converts ranges in many files. Keeps the texts, so that every file is looked up once.
pub struct Places<'w> {
    workspace: &'w Workspace,
    files: FxHashMap<(UnitKey, FileIndex), Option<(Uri, Arc<SourceText>)>>,
}

impl<'w> Places<'w> {
    pub fn new(workspace: &'w Workspace) -> Self {
        Self {
            workspace,
            files: FxHashMap::default(),
        }
    }

    pub fn location(
        &mut self,
        unit: UnitKey,
        tree: &ParsedUnit,
        range: FileRange,
    ) -> Option<Location> {
        let (uri, source) = self
            .files
            .entry((unit, range.file))
            .or_insert_with(|| {
                let file = tree.files.get(range.file.0 as usize)?;
                Some((uri_of_path(&file.path)?, self.workspace.source_of(file)))
            })
            .as_ref()?;
        Some(Location::new(
            uri.clone(),
            source.range(range.start as usize, range.end as usize),
        ))
    }

    pub fn token_location(
        &mut self,
        unit: UnitKey,
        tree: &ParsedUnit,
        token: TokenIndex,
    ) -> Option<Location> {
        self.location(unit, tree, tree.token(token)?.range())
    }

    /// The name of a declaration.
    pub fn name_of(
        &mut self,
        semantics: &Semantics,
        declaration: DeclarationRef,
    ) -> Option<Location> {
        let found = semantics.declaration(declaration)?;
        self.token_location(
            declaration.unit,
            semantics.tree_of(declaration),
            found.name_token,
        )
    }

    /// The whole declaration, and its name.
    pub fn target(&mut self, semantics: &Semantics, declaration: DeclarationRef) -> Option<Target> {
        let found = semantics.declaration(declaration)?;
        let tree = semantics.tree_of(declaration);
        let name = tree.token(found.name_token)?.range();
        let mut span = found.span;
        // Editors show the first lines of a body in a preview, but scroll to its end if the range
        // includes it.
        if let DeclarationKind::Procedure(routine) = &found.kind {
            span.end = routine.header_end.max(TokenIndex(found.name_token.0 + 1));
        }
        let mut whole = span_in_file(tree, span, name.file).unwrap_or(name);
        whole.start = whole.start.min(name.start);
        whole.end = whole.end.max(name.end);
        let selection = self.location(declaration.unit, tree, name)?;
        let range = self.location(declaration.unit, tree, whole)?.range;
        Some(Target {
            uri: selection.uri,
            range,
            selection: selection.range,
        })
    }

    /// The name in the header of a unit, or the start of the file without one.
    pub fn unit_target(&mut self, semantics: &Semantics, unit: UnitKey) -> Option<Target> {
        let tree = semantics.interface_tree(unit);
        let name = tree.name.as_ref().and_then(|name| {
            let first = tree.token(*name.parts.first()?)?.range();
            let last = tree.token(*name.parts.last()?)?.range();
            (first.file == last.file).then_some(FileRange {
                end: last.end,
                ..first
            })
        });
        let range = name.unwrap_or(FileRange {
            file: FileIndex::ROOT,
            start: 0,
            end: 0,
        });
        let location = self.location(unit, tree, range)?;
        Some(Target {
            uri: location.uri,
            range: location.range,
            selection: location.range,
        })
    }
}

/// Where a link leads to.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub uri: Uri,
    pub range: Range,
    pub selection: Range,
}

impl Target {
    pub fn start_of_file(path: &Path) -> Option<Self> {
        Some(Self {
            uri: uri_of_path(path)?,
            range: Range::new(Position::default(), Position::default()),
            selection: Range::new(Position::default(), Position::default()),
        })
    }

    pub fn link(self, origin: Range) -> LocationLink {
        LocationLink {
            origin_selection_range: Some(origin),
            target_uri: self.uri,
            target_range: self.range,
            target_selection_range: self.selection,
        }
    }
}
