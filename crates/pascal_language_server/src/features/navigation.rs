//! Go to definition, declaration, type definition and implementation.

use std::path::Path;

use lsp_types::{Location, LocationLink, TextDocumentPositionParams};
use rustc_hash::FxHashSet;

use super::{
    FeatureResult,
    cursor::{Cursor, Named, Places, Target},
    forms,
};
use crate::{
    project::files::extension,
    semantics::{Access, DeclarationRef, Definition, Semantics, Type},
    syntax::{
        Name, ParsedUnit,
        ast::{DeclarationKind, Directive, ExpressionKind, StatementKind},
        token::{FileRange, Keyword, Token, TokenIndex, TokenKind, TokenSpan},
    },
    workspace::{Cancellable, SearchScope, UnitKey, Workspace},
};

/// More implementations than anybody can read slow the editor down.
const MAX_IMPLEMENTATIONS: usize = 500;

/// Where the identifier at the position is declared, or for a routine its body, which is what the
/// user wants to read. In the header of a body this is the declaration, because editors ignore an
/// answer that points to the position itself.
pub fn definition(
    workspace: &Workspace,
    position: &TextDocumentPositionParams,
) -> FeatureResult<Vec<LocationLink>> {
    if let Some(form) = forms::FormCursor::new(workspace, position)? {
        return Ok(form.definition_link()?.into_iter().collect());
    }
    let Some(cursor) = Cursor::new(workspace, position)? else {
        return Ok(Vec::new());
    };
    if let Some(directive) = cursor.directive() {
        return Ok(directive_link(&cursor, directive).into_iter().collect());
    }
    let semantics = &cursor.semantics;
    let mut places = Places::new(workspace);
    let Some(named) = cursor.named()? else {
        return Ok(used_file_link(&cursor, &mut places).into_iter().collect());
    };
    if let Some(token) = named.token.and_then(|token| cursor.tree().token(token))
        && token.from_macro
    {
        return Ok(macro_link(&cursor, *token).into_iter().collect());
    }
    let target = match named.definition {
        Definition::Declaration(declaration) if named.access == Access::Declaration => {
            let is_forward = semantics.declaration(declaration).is_some_and(|found| {
                matches!(found.kind, DeclarationKind::Type(_))
                    && Some(found.name_token) != named.token
            });
            let related = match semantics.declaration(declaration).map(|found| &found.kind) {
                _ if is_forward => None,
                Some(DeclarationKind::Procedure(_)) => semantics.body_of(declaration),
                Some(DeclarationKind::Property(property)) if property.ty.is_none() => {
                    let (typed, _) = semantics.full_property(declaration);
                    (typed != declaration).then_some(typed)
                }
                _ => None,
            };
            places.target(semantics, related.unwrap_or(declaration))
        }
        Definition::Declaration(declaration) if named.access != Access::Implementation => places
            .target(
                semantics,
                semantics.body_of(declaration).unwrap_or(declaration),
            ),
        definition => target_of(semantics, &mut places, definition),
    };
    Ok(link(&cursor, &named, target).into_iter().collect())
}

/// The header in the class or interface section.
pub fn declaration(
    workspace: &Workspace,
    position: &TextDocumentPositionParams,
) -> FeatureResult<Vec<LocationLink>> {
    let Some(cursor) = Cursor::new(workspace, position)? else {
        return definition(workspace, position);
    };
    if cursor.directive().is_some() {
        return definition(workspace, position);
    }
    let Some(named) = cursor.named()? else {
        return definition(workspace, position);
    };
    let semantics = &cursor.semantics;
    let mut places = Places::new(workspace);
    let target = match named.definition {
        Definition::Declaration(declaration) => {
            let is_parameter = semantics.declaration(declaration).is_some_and(|found| {
                matches!(
                    found.kind,
                    DeclarationKind::Parameter(_) | DeclarationKind::TypeParameter(_)
                )
            });
            let in_header = is_parameter
                .then(|| semantics.counterpart_parameter(declaration))
                .flatten()
                .filter(|_| {
                    semantics
                        .parent(declaration)
                        .is_some_and(|routine| semantics.main_declaration(routine) != routine)
                });
            places.target(semantics, in_header.unwrap_or(declaration))
        }
        definition => target_of(semantics, &mut places, definition),
    };
    Ok(link(&cursor, &named, target).into_iter().collect())
}

/// The class or record of a variable, also behind pointers and in arrays.
pub fn type_definition(
    workspace: &Workspace,
    position: &TextDocumentPositionParams,
) -> FeatureResult<Vec<LocationLink>> {
    let Some(cursor) = Cursor::new(workspace, position)? else {
        return Ok(Vec::new());
    };
    let Some(named) = cursor.named()? else {
        return Ok(Vec::new());
    };
    let semantics = &cursor.semantics;
    let ty = type_at(&cursor, &named)?;
    let target = declaration_of_type(semantics, &ty)
        .and_then(|declaration| Places::new(workspace).target(semantics, declaration));
    Ok(link(&cursor, &named, target).into_iter().collect())
}

/// The bodies of routines, overriding methods and classes which implement an interface.
pub fn implementation(
    workspace: &Workspace,
    position: &TextDocumentPositionParams,
) -> FeatureResult<Vec<LocationLink>> {
    let Some(cursor) = Cursor::new(workspace, position)? else {
        return Ok(Vec::new());
    };
    let Some(named) = cursor.named()? else {
        return definition(workspace, position);
    };
    let semantics = &cursor.semantics;
    let mut places = Places::new(workspace);
    let Definition::Declaration(declaration) = named.definition else {
        let target = target_of(semantics, &mut places, named.definition);
        return Ok(link(&cursor, &named, target).into_iter().collect());
    };
    let mut found = match semantics.declaration(declaration).map(|found| &found.kind) {
        Some(DeclarationKind::Procedure(_)) => {
            let mut bodies: Vec<DeclarationRef> =
                semantics.body_of(declaration).into_iter().collect();
            if is_overridable(semantics, declaration) {
                for method in overriding_methods(&cursor, declaration)? {
                    bodies.push(semantics.body_of(method).unwrap_or(method));
                }
            }
            bodies
        }
        Some(DeclarationKind::Type(_)) => {
            let mut types = Vec::new();
            for scope in search_scopes(workspace, cursor.unit()) {
                types.extend(semantics.descendants(declaration, scope)?);
            }
            types
        }
        Some(DeclarationKind::Property(_)) => {
            accessors(semantics, semantics.property_with_accessors(declaration))
                .into_iter()
                .map(|accessor| semantics.body_of(accessor).unwrap_or(accessor))
                .collect()
        }
        _ => Vec::new(),
    };
    if found.is_empty() {
        found.push(declaration);
    }
    let mut known = FxHashSet::default();
    let mut links = Vec::new();
    for declaration in found {
        workspace.check_cancelled()?;
        let Some(target) = places.target(semantics, declaration) else {
            continue;
        };
        let start = target.selection.start;
        if known.insert((target.uri.clone(), start.line, start.character)) {
            links.extend(link(&cursor, &named, Some(target)));
        }
        if links.len() >= MAX_IMPLEMENTATIONS {
            break;
        }
    }
    Ok(links)
}

/// The command `pascal.toggleDeclaration`: from a declaration to its body and back.
pub fn toggle_declaration(
    workspace: &Workspace,
    position: &TextDocumentPositionParams,
) -> FeatureResult<Option<Location>> {
    let Some(cursor) = Cursor::new(workspace, position)? else {
        return Ok(None);
    };
    let semantics = &cursor.semantics;
    let tree = cursor.tree();
    let Some((token, is_between)) = token_on_line(&cursor) else {
        return Ok(None);
    };
    let contains = |span: TokenSpan| {
        span.contains(token) && (!is_between || span.contains(TokenIndex(token.0.wrapping_sub(1))))
    };
    let mut around: Vec<(TokenSpan, DeclarationRef)> = tree
        .declarations
        .iter()
        .filter(|(_, declaration)| {
            contains(declaration.span)
                && matches!(
                    declaration.kind,
                    DeclarationKind::Procedure(_)
                        | DeclarationKind::Property(_)
                        | DeclarationKind::Variable(_)
                )
        })
        .map(|(id, declaration)| (declaration.span, DeclarationRef::new(cursor.unit(), id)))
        .collect();
    // `A, B: Integer` share their end, so the start decides.
    around.sort_by_key(|(span, _)| std::cmp::Reverse(span.start));
    let mut places = Places::new(workspace);
    for (_, declaration) in around {
        match semantics.declaration(declaration).map(|found| &found.kind) {
            Some(DeclarationKind::Procedure(_)) => {
                let Some(other) = semantics.counterpart(declaration) else {
                    continue;
                };
                let token = jump_target(semantics, declaration, other);
                return Ok(token.and_then(|range| {
                    places.location(other.unit, semantics.tree_of(other), range)
                }));
            }
            Some(DeclarationKind::Property(_)) => {
                let accessor = accessors(semantics, semantics.property_with_accessors(declaration))
                    .into_iter()
                    .next();
                let Some(accessor) = accessor else {
                    return Ok(None);
                };
                let range = match semantics.body_of(accessor) {
                    Some(body) => jump_target(semantics, accessor, body).and_then(|range| {
                        places.location(body.unit, semantics.tree_of(body), range)
                    }),
                    None => places.name_of(semantics, accessor),
                };
                return Ok(range);
            }
            Some(DeclarationKind::Variable(_)) => {
                if let Some(property) = property_of_field(semantics, declaration)? {
                    return Ok(places.name_of(semantics, property));
                }
            }
            _ => {}
        }
    }
    Ok(None)
}

/// Where the declaration of something is. `Result` leads to the header of the function around it.
pub(super) fn target_of(
    semantics: &Semantics,
    places: &mut Places,
    definition: Definition,
) -> Option<Target> {
    match definition {
        Definition::Declaration(declaration) | Definition::SelfInstance(declaration) => {
            places.target(semantics, declaration)
        }
        Definition::Result(routine) => {
            places.target(semantics, semantics.body_of(routine).unwrap_or(routine))
        }
        Definition::Unit(unit) => places.unit_target(semantics, unit),
        Definition::Builtin(_) => None,
    }
}

fn link(cursor: &Cursor, named: &Named, target: Option<Target>) -> Option<LocationLink> {
    target.map(|target| target.link(cursor.view.range(named.range)))
}

/// Files without text would only make the editor complain.
fn is_text_file(path: &Path) -> bool {
    !matches!(
        extension(path).as_str(),
        "res" | "dcr" | "ico" | "bmp" | "png" | "jpg" | "o" | "obj" | "a" | "lib" | "dll" | "so"
    )
}

/// Include files and resources, and `{$DEFINE}` for the symbols in conditions.
fn directive_link(cursor: &Cursor, directive: &Directive) -> Option<LocationLink> {
    let tree = cursor.tree();
    let path = directive
        .included_file
        .and_then(|file| tree.files.get(file.0 as usize))
        .map(|file| file.path.as_path())
        .or(directive.resolved_path.as_deref());
    if let Some(path) = path {
        return is_text_file(path)
            .then(|| Target::start_of_file(path))
            .flatten()
            .map(|target| target.link(cursor.view.range(directive.argument)));
    }
    let is_condition = [
        "ifdef", "ifndef", "if", "elseif", "elifdef", "elifndef", "elif", "undef",
    ]
    .iter()
    .any(|name| directive.name == *name);
    let argument = directive.argument;
    if !is_condition || cursor.offset < argument.start || argument.end < cursor.offset {
        return None;
    }
    let (start, end) = word_at(
        tree.text(argument),
        (cursor.offset - argument.start) as usize,
    )?;
    let range = FileRange {
        start: argument.start + start as u32,
        end: argument.start + end as u32,
        ..argument
    };
    let target = define_target(cursor, Name::new(tree.text(range)), directive.range)?;
    Some(target.link(cursor.view.range(range)))
}

fn macro_link(cursor: &Cursor, token: Token) -> Option<LocationLink> {
    let name = Name::new(cursor.tree().text(token.range()));
    let target = define_target(cursor, name, token.range())?;
    Some(target.link(cursor.view.range(token.range())))
}

/// The last `{$DEFINE}` of a symbol in front of a range.
fn define_target(cursor: &Cursor, symbol: Name, before: FileRange) -> Option<Target> {
    let tree = cursor.tree();
    let mut result = None;
    for directive in &tree.directives {
        if directive.range.file == before.file && directive.range.start >= before.start {
            break;
        }
        if directive.active && directive.name == "define" {
            let text = tree.text(directive.argument);
            let Some((start, end)) = word_at(text, 0) else {
                continue;
            };
            if start == 0
                && text
                    .get(start..end)
                    .is_some_and(|word| Name::new(word) == symbol)
            {
                result = Some(FileRange {
                    end: directive.argument.start + end as u32,
                    ..directive.argument
                });
            }
        }
    }
    let range = result?;
    let location = Places::new(cursor.workspace).location(cursor.unit(), tree, range)?;
    Some(Target {
        uri: location.uri,
        range: location.range,
        selection: location.range,
    })
}

fn word_at(text: &str, offset: usize) -> Option<(usize, usize)> {
    let is_word = |character: char| character.is_alphanumeric() || character == '_';
    let before = text.get(..offset)?;
    let start = before.trim_end_matches(is_word).len();
    let after = text.get(offset..)?;
    let end = offset + (after.len() - after.trim_start_matches(is_word).len());
    (start < end).then_some((start, end))
}

/// `uses Foo in 'foo.pas'`.
fn used_file_link(cursor: &Cursor, places: &mut Places) -> Option<LocationLink> {
    let token = cursor.token()?;
    let tree = cursor.tree();
    let used = [&tree.interface, &tree.implementation]
        .into_iter()
        .flatten()
        .flat_map(|section| &section.uses)
        .flat_map(|clause| &clause.units)
        .find(|used| used.in_file == Some(token))?;
    let reference = cursor
        .semantics
        .reference_at(cursor.unit(), *used.name.parts.last()?)
        .ok()
        .flatten()?;
    let target = target_of(&cursor.semantics, places, reference.definition)?;
    Some(target.link(cursor.token_range(token)))
}

/// The type of an expression with the types which the parameters of generics stand for, or else that
/// of the declaration.
pub(super) fn type_at(cursor: &Cursor, named: &Named) -> FeatureResult<Type> {
    let semantics = &cursor.semantics;
    let tree = cursor.tree();
    let resolution = match named.token {
        Some(token) => cursor.resolution(token)?,
        None => None,
    };
    if let (Some(resolution), Some(name_token)) = (&resolution, named.token) {
        let expression = resolution.expressions.iter().find(|(id, info)| {
            let is_named =
                tree.expressions
                    .get(**id)
                    .is_some_and(|expression| match &expression.kind {
                        ExpressionKind::Name(_) => expression.span.start == name_token,
                        ExpressionKind::Member {
                            name_token: own, ..
                        } => *own == name_token,
                        ExpressionKind::Inherited {
                            name: Some((_, own)),
                        } => *own == name_token,
                        _ => false,
                    });
            is_named && !info.ty.is_unknown()
        });
        if let Some((_, info)) = expression {
            return Ok(match &info.ty {
                Type::Procedure(signature) if signature.routine.is_some() => {
                    signature.result.clone().unwrap_or_default()
                }
                ty => ty.clone(),
            });
        }
    }
    Ok(semantics.type_of_value(named.definition))
}

/// The named type behind pointers, arrays, sets and `class of`.
pub(super) fn declaration_of_type(semantics: &Semantics, ty: &Type) -> Option<DeclarationRef> {
    let mut result = None;
    let mut current = ty.clone();
    for _ in 0..16 {
        if let Type::Declared(declaration, _) | Type::Parameter(declaration) = &current {
            result = Some(*declaration);
        }
        let resolved = semantics.resolve_alias(&current);
        if let Some(declaration) = resolved.declaration() {
            result = Some(declaration);
        }
        current = match &resolved {
            Type::Pointer(target) | Type::ClassReference(target) | Type::Set(target) => {
                (**target).clone()
            }
            Type::File(Some(element)) => (**element).clone(),
            Type::Array(array) => array.element.clone(),
            Type::Anonymous(_, owner, _) => return Some(result.unwrap_or(*owner)),
            _ => return result,
        };
    }
    result
}

/// Whether descendants or classes can have another body for a method.
pub(super) fn is_overridable(semantics: &Semantics, method: DeclarationRef) -> bool {
    let is_virtual = semantics.routine(method).is_some_and(|routine| {
        ["virtual", "dynamic", "abstract", "override"]
            .iter()
            .any(|directive| routine.has_directive(directive))
    });
    is_virtual
        || semantics
            .owner_of_routine(method)
            .is_some_and(|owner| semantics.is_interface(&semantics.type_of_declaration(owner)))
}

/// Where the users of a declaration are: in the workspace and in the project of the unit, which can
/// have units outside of the workspace.
pub(super) fn search_scopes(workspace: &Workspace, unit: UnitKey) -> Vec<SearchScope> {
    let mut scopes = vec![SearchScope::Workspace];
    scopes.extend(main_unit(workspace, unit).map(SearchScope::Program));
    scopes
}

/// The program or package a unit belongs to.
fn main_unit(workspace: &Workspace, unit: UnitKey) -> Option<UnitKey> {
    let path = workspace.unit_path(unit);
    let model = workspace.model();
    let project = model
        .associate(&path)
        .project
        .or_else(|| model.selected_project().cloned())?;
    let main_source = project.main_source.as_ref()?;
    workspace
        .unit_for_file(main_source)
        .first()
        .map(|(unit, _)| *unit)
}

fn overriding_methods(cursor: &Cursor, method: DeclarationRef) -> Cancellable<Vec<DeclarationRef>> {
    let mut methods: Vec<DeclarationRef> = Vec::new();
    for scope in search_scopes(cursor.workspace, cursor.unit()) {
        methods.extend(cursor.semantics.overriding_methods(method, scope)?);
    }
    Ok(methods)
}

/// What a property reads and writes, without duplicates.
pub(super) fn accessors(semantics: &Semantics, property: DeclarationRef) -> Vec<DeclarationRef> {
    let Some(DeclarationKind::Property(found)) =
        semantics.declaration(property).map(|found| &found.kind)
    else {
        return Vec::new();
    };
    let tree = semantics.tree_of(property);
    let resolution = semantics.declaration_resolution(property);
    let mut result = Vec::new();
    for accessor in [found.read, found.write].into_iter().flatten() {
        // Of `read FPoint.X` the last name counts.
        let name_token =
            tree.expressions
                .get(accessor)
                .and_then(|expression| match &expression.kind {
                    ExpressionKind::Member { name_token, .. } => Some(*name_token),
                    ExpressionKind::Name(_) => Some(expression.span.start),
                    _ => None,
                });
        let declaration = name_token
            .and_then(|token| resolution.definition(token))
            .and_then(|definition| definition.declaration());
        if let Some(declaration) = declaration
            && !result.contains(&declaration)
        {
            result.push(declaration);
        }
    }
    result
}

/// The property that reads or writes a field.
fn property_of_field(
    semantics: &Semantics,
    field: DeclarationRef,
) -> Cancellable<Option<DeclarationRef>> {
    let (Some(class), Some(found)) = (semantics.parent(field), semantics.declaration(field)) else {
        return Ok(None);
    };
    let tree = semantics.tree_of(field);
    let names_field = |property: DeclarationRef| {
        semantics.declaration(property).is_some_and(|declaration| {
            match &declaration.kind {
                DeclarationKind::Property(property) => [property.read, property.write]
                    .into_iter()
                    .flatten()
                    .filter_map(|accessor| tree.expressions.get(accessor))
                    .any(|accessor| {
                        matches!(accessor.kind, ExpressionKind::Name(name) if name == found.name)
                    }),
                _ => false,
            }
        })
    };
    let property = tree
        .declarations
        .iter()
        .filter(|(_, declaration)| declaration.parent == Some(class.id))
        .map(|(id, _)| DeclarationRef::new(field.unit, id))
        .find(|property| names_field(*property));
    Ok(property)
}

/// The token of the line which counts for a command: the one at the cursor or the next to it. On a
/// blank line it is the next one below, and the flag tells that the cursor is in front of it.
fn token_on_line(cursor: &Cursor) -> Option<(TokenIndex, bool)> {
    if let Some(token) = cursor.token() {
        return Some((token, false));
    }
    let tree = cursor.tree();
    let line_index = &cursor.view.source.line_index;
    let line = line_index.line(cursor.offset as usize);
    let tokens = tree
        .tokens
        .iter()
        .enumerate()
        .filter(|(_, token)| token.file == cursor.view.file && token.start < token.end);
    let mut before = None;
    let mut after = None;
    for (index, token) in tokens {
        let entry = (TokenIndex(index as u32), *token);
        if token.end <= cursor.offset {
            before = Some(entry);
        } else {
            after = Some(entry);
            break;
        }
    }
    let on_line = |entry: Option<(TokenIndex, Token)>| {
        entry.filter(|(_, token)| line_index.line(token.start as usize) == line)
    };
    on_line(after)
        .or_else(|| on_line(before))
        .map(|(index, _)| (index, false))
        .or_else(|| after.map(|(index, _)| (index, true)))
}

/// Where Lazarus puts the cursor after the jump: at the first difference of the headers so that it
/// can be fixed, or else in the first line of the body, or at the name in the class.
fn jump_target(
    semantics: &Semantics,
    from: DeclarationRef,
    to: DeclarationRef,
) -> Option<FileRange> {
    let tree = semantics.tree_of(to);
    let found = semantics.declaration(to)?;
    let routine = semantics.routine(to)?;
    if let Some(token) = first_difference(semantics, from, to) {
        return Some(tree.token(token)?.range());
    }
    let name = tree.token(found.name_token)?.range();
    let Some(body) = &routine.body else {
        return Some(name);
    };
    let block = tree.statements.get(body.block)?;
    if let StatementKind::Compound(statements) = &block.kind {
        let first = statements
            .iter()
            .filter_map(|statement| tree.statements.get(*statement))
            .find(|statement| !matches!(statement.kind, StatementKind::Empty));
        if let Some(first) = first {
            return Some(tree.token(first.span.start)?.range());
        }
        let begin = tree.token(block.span.start)?.range();
        return Some(end_of_next_line(tree, begin).unwrap_or(begin));
    }
    Some(tree.token(block.span.start)?.range())
}

/// The empty line behind a `begin`, where the user is going to write.
fn end_of_next_line(tree: &ParsedUnit, begin: FileRange) -> Option<FileRange> {
    let text = &tree.files.get(begin.file.0 as usize)?.text;
    let rest = text.get(begin.end as usize..)?;
    let start = rest.find('\n')? + 1;
    let line = rest.get(start..)?.split(['\n', '\r']).next()?;
    let end = begin.end + (start + line.len()) as u32;
    line.trim().is_empty().then_some(FileRange {
        file: begin.file,
        start: end,
        end,
    })
}

/// The first token of the header of `to` which `from` has not. What a body may leave out does not
/// count: its parameters and result, default values and directives.
fn first_difference(
    semantics: &Semantics,
    from: DeclarationRef,
    to: DeclarationRef,
) -> Option<TokenIndex> {
    let ours = header_tokens(semantics, from)?;
    let theirs = header_tokens(semantics, to)?;
    if ours.is_empty() || theirs.is_empty() {
        return None;
    }
    let (our_tree, their_tree) = (semantics.tree_of(from), semantics.tree_of(to));
    let is_same = |ours: &TokenIndex, theirs: &TokenIndex| match (
        our_tree.token(*ours),
        their_tree.token(*theirs),
    ) {
        (Some(ours), Some(theirs)) => ours.kind == theirs.kind && ours.name == theirs.name,
        _ => false,
    };
    let common = ours
        .iter()
        .zip(&theirs)
        .take_while(|(ours, theirs)| is_same(ours, theirs))
        .count();
    if common == ours.len() && common == theirs.len() {
        return None;
    }
    theirs.get(common).or(theirs.last()).copied()
}

fn header_tokens(semantics: &Semantics, declaration: DeclarationRef) -> Option<Vec<TokenIndex>> {
    let tree = semantics.tree_of(declaration);
    let found = semantics.declaration(declaration)?;
    let routine = semantics.routine(declaration)?;
    let end = routine
        .directives
        .first()
        .map_or(routine.header_end, |directive| directive.span.start);
    let mut result = Vec::new();
    let mut in_default = false;
    let mut brackets = 0usize;
    for index in found.name_token.0 + 1..end.0 {
        let token = tree.token(TokenIndex(index))?;
        match token.kind {
            TokenKind::LeftParen | TokenKind::LeftBracket => brackets += 1,
            TokenKind::RightParen | TokenKind::RightBracket => {
                brackets = brackets.saturating_sub(1);
                if brackets == 0 {
                    in_default = false;
                }
            }
            TokenKind::Semicolon => in_default = false,
            TokenKind::Equal => in_default = true,
            TokenKind::Keyword(Keyword::Function | Keyword::Procedure) => {}
            _ => {}
        }
        // The last semicolon belongs to the parameters' separators only inside of the brackets.
        let is_end = token.kind == TokenKind::Semicolon && brackets == 0;
        if !in_default && !is_end {
            result.push(TokenIndex(index));
        }
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::test_support::Fixture;

    type Request = fn(&Workspace, &TextDocumentPositionParams) -> FeatureResult<Vec<LocationLink>>;

    #[track_caller]
    fn check(fixture: &Fixture, request: Request, from: &str, expected: &[&str]) {
        let links = request(fixture.workspace(), &fixture.position(from)).unwrap();
        let names: Vec<String> = links
            .iter()
            .map(|link| fixture.name_of(&link.target_uri, link.target_selection_range.start))
            .collect();
        assert_eq!(names, expected, "from {from}");
        for link in &links {
            let position = fixture.position(from).position;
            let origin = link.origin_selection_range.unwrap();
            assert!(origin.start <= position && position <= origin.end);
            assert!(link.target_range.start <= link.target_selection_range.start);
            assert!(link.target_selection_range.end <= link.target_range.end);
        }
    }

    #[track_caller]
    fn check_toggle(fixture: &Fixture, from: &str, expected: &str) {
        let location = toggle_declaration(fixture.workspace(), &fixture.position(from)).unwrap();
        let name = location.map(|location| fixture.name_of(&location.uri, location.range.start));
        assert_eq!(
            name.as_deref().unwrap_or("nothing"),
            expected,
            "from {from}"
        );
    }

    fn animals() -> Fixture {
        Fixture::new(&[
            (
                "animals.pas",
                "unit «unit animals»Animals;\n\
                 {$mode objfpc}{$H+}\n\
                 interface\n\
                 type\n\
                 \x20 «forward TAnimal»TAnimal = class;\n\
                 \x20 PAnimal = ^TAnimal;\n\
                 \x20 INamed = interface\n\
                 \x20   function «INamed.GetName»GetName: string;\n\
                 \x20 end;\n\
                 \x20 «TAnimal»TAnimal = class(TInterfacedObject, INamed)\n\
                 \x20 private\n\
                 \x20   «FName»FName: string;\n\
                 \x20 protected\n\
                 \x20   property «typed»Title: string read «read FName»FName write FName;\n\
                 \x20 public\n\
                 \x20   constructor «Create»Create(const AName: string);\n\
                 \x20   function «GetName»GetName: string; virtual;\n\
                 \x20   procedure «Eat»Eat(«parameter Food»Food: Integer); overload;\n\
                 \x20   procedure «Eat string»Eat(Food: string); overload;\n\
                 \x20   procedure «Speak»Speak; virtual; abstract;\n\
                 \x20   property Name: string read «getter»GetName;\n\
                 \x20 end;\n\
                 \x20 «TDog»TDog = class(«ancestor TAnimal»TAnimal)\n\
                 \x20   procedure «TDog.Speak»Speak; override;\n\
                 \x20 published\n\
                 \x20   property «redeclared»Title;\n\
                 \x20 end;\n\
                 procedure «Feed»Feed(Animal: PAnimal);\n\
                 implementation\n\
                 constructor TAnimal.«Create body»Create(const «body parameter»AName: string);\n\
                 begin\n\
                 \x20 «inherited»inherited Create;\n\
                 \x20 «assign FName»FName := «use parameter»AName;\n\
                 end;\n\
                 function TAnimal.«GetName body»GetName: string;\n\
                 begin\n\
                 \x20 «Result»Result := «Self»Self.FName;\n\
                 end;\n\
                 procedure TAnimal.«Eat body»Eat(«Food body»Food: Integer);\n\
                 begin\n\
                 \x20 Eat«string argument»('x');\n\
                 end;\n\
                 procedure TAnimal.«Eat string body»Eat(Food: string);\n\
                 begin\n\
                 \x20 «call integer»Eat(1);\n\
                 end;\n\
                 procedure «qualifier TDog»TDog.«TDog.Speak body»Speak;\n\
                 begin\n\
                 \x20 Name;\n\
                 end;\n\
                 procedure «Feed body»Feed(«body Animal»Animal: PAnimal);\n\
                 begin\n\
                 \x20 «use Animal»Animal^.«use Speak»Speak;\n\
                 end;\n\
                 end.\n",
            ),
            (
                "zoo.pas",
                "unit Zoo;\n\
                 {$mode objfpc}\n\
                 interface\n\
                 uses\n\
                 \x20 «use animals»Animals, Other in «in»'other.pas';\n\
                 implementation\n\
                 {$DEFINE «define»FAST}\n\
                 {$I «include»defines.inc}\n\
                 procedure Run;\n\
                 var\n\
                 \x20 Dog: TDog;\n\
                 begin\n\
                 \x20 Dog := TDog.«call Create»Create('Rex');\n\
                 \x20 «qualified unit»Animals.«call Feed»Feed(@Dog);\n\
                 \x20 «Dog»Dog.«Title»Title := '';\n\
                 {$IFDEF «ifdef»FAST}\n\
                 {$ELSE}\n\
                 \x20 Dog.«inactive»Speak;\n\
                 {$ENDIF}\n\
                 end;\n\
                 end.\n",
            ),
            ("defines.inc", "«start of include»{$DEFINE X}\n"),
            (
                "other.pas",
                "unit «unit other»Other;\ninterface\nimplementation\nend.\n",
            ),
        ])
    }

    #[test]
    fn definitions() {
        let fixture = animals();
        let check = |from, expected| check(&fixture, definition, from, &[expected]);
        check("use Speak", "Speak");
        check("use Animal", "body Animal");
        check("use parameter", "body parameter");
        check("assign FName", "FName");
        check("read FName", "FName");
        check("getter", "GetName body");
        check("ancestor TAnimal", "TAnimal");
        check("forward TAnimal", "TAnimal");
        check("qualifier TDog", "TDog");
        check("use animals", "unit animals");
        check("qualified unit", "unit animals");
        check("in", "unit other");
        check("call Create", "Create body");
        check("call Feed", "Feed body");
        check("Dog", "zoo.pas:11:3");
        check("Title", "redeclared");
    }

    #[test]
    fn declarations_and_bodies_lead_to_each_other() {
        let fixture = animals();
        let check = |from, expected| check(&fixture, definition, from, &[expected]);
        check("GetName", "GetName body");
        check("GetName body", "GetName");
        check("Eat string", "Eat string body");
        check("Eat string body", "Eat string");
        check("Feed", "Feed body");
        check("Feed body", "Feed");
        check("redeclared", "typed");
        // Nothing else to show: the editor lists the uses instead.
        check("typed", "typed");
        check("Speak", "Speak");
        check("FName", "FName");
    }

    #[test]
    fn overloads_self_and_result() {
        let fixture = animals();
        let check = |from, expected| check(&fixture, definition, from, &[expected]);
        check("string argument", "Eat string body");
        check("call integer", "Eat body");
        check("Self", "TAnimal");
        check("Result", "GetName body");
    }

    #[test]
    fn directives() {
        let fixture = animals();
        check(&fixture, definition, "include", &["start of include"]);
        check(&fixture, definition, "ifdef", &["define"]);
    }

    #[test]
    fn inactive_code() {
        let fixture = animals();
        check(&fixture, definition, "inactive", &["TDog.Speak body"]);
    }

    #[test]
    fn other_requests() {
        let fixture = animals();
        check(&fixture, declaration, "Feed body", &["Feed"]);
        check(&fixture, declaration, "call Feed", &["Feed"]);
        check(&fixture, declaration, "call Create", &["Create"]);
        check(&fixture, declaration, "Food body", &["parameter Food"]);
        check(&fixture, type_definition, "Dog", &["TDog"]);
        check(&fixture, type_definition, "use Animal", &["TAnimal"]);
        check(&fixture, type_definition, "FName", &[]);
        check(&fixture, implementation, "use Speak", &["TDog.Speak body"]);
        check(&fixture, implementation, "call integer", &["Eat body"]);
        check(&fixture, implementation, "ancestor TAnimal", &["TDog"]);
        check(
            &fixture,
            implementation,
            "INamed.GetName",
            &["GetName body"],
        );
    }

    #[test]
    fn toggling() {
        let fixture = Fixture::new(&[(
            "a.pas",
            "unit A;\r\n\
             {$mode delphi}\r\n\
             interface\r\n\
             type\r\n\
             \x20 TFoo = class\r\n\
             \x20   «FValue»FValue: Integer;\r\n\
             «line start»    procedure «Bar»Bar(A: Integer);«line end»\r\n\
             \x20   procedure «Empty»Empty;\r\n\
             \x20   procedure «Changed»Changed(A: «old type»Integer);\r\n\
             \x20   property «Value»Value: Integer read FValue;\r\n\
             \x20 end;\r\n\
             implementation\r\n\
             procedure TFoo.Bar;\r\n\
             \x20 procedure «Nested»Nested;\r\n\
             \x20 begin\r\n\
             \x20 «in nested»end;\r\n\
             begin\r\n\
             \x20 «statement»Nested;\r\n\
             «blank»\r\n\
             end;\r\n\
             procedure TFoo.Empty;\r\n\
             begin\r\n\
             \x20 «empty body»\r\n\
             end;\r\n\
             procedure TFoo.Changed(A: «new type»string);\r\n\
             begin\r\n\
             end;\r\n\
             end.\r\n",
        )]);
        for from in ["Bar", "line start", "line end"] {
            check_toggle(&fixture, from, "statement");
        }
        for from in ["statement", "blank", "in nested", "Nested"] {
            check_toggle(&fixture, from, "Bar");
        }
        check_toggle(&fixture, "Empty", "empty body");
        check_toggle(&fixture, "empty body", "Empty");
        check_toggle(&fixture, "Changed", "new type");
        check_toggle(&fixture, "new type", "old type");
        check_toggle(&fixture, "Value", "FValue");
        check_toggle(&fixture, "FValue", "Value");
    }

    #[test]
    fn forms_lead_to_the_code() {
        let fixture = Fixture::new(&[
            (
                "main.pas",
                "unit Main;\n{$mode objfpc}\ninterface\ntype\n\
                 \x20 TAlign = («alNone»alNone, alClient);\n\
                 \x20 TNotify = procedure(Sender: TObject) of object;\n\
                 \x20 «TButton»TButton = class\n\
                 \x20 private\n\
                 \x20   FAlign: TAlign; FClick: TNotify;\n\
                 \x20 published\n\
                 \x20   property «Align»Align: TAlign read FAlign write FAlign;\n\
                 \x20   property OnClick: TNotify read FClick write FClick;\n\
                 \x20 end;\n\
                 \x20 «TMain»TMain = class\n\
                 \x20   «Button»Button1: TButton;\n\
                 \x20   procedure ButtonClick(Sender: TObject);\n\
                 \x20 end;\n\
                 implementation\n\
                 procedure TMain.«handler»ButtonClick(Sender: TObject);\nbegin\nend;\nend.\n",
            ),
            (
                "main.lfm",
                "object Main1: «class»TMain\n\
                 \x20 Caption = 'Ação'#13 + \n    'x'\n\
                 \x20 Icon.Data = {\n    0011\n  }\n\
                 \x20 object «name»Button1: «button class»TButton\n\
                 \x20   «property»Align = «value»alNone\n\
                 \x20   OnClick = «event»ButtonClick\n\
                 \x20 end\nend\n",
            ),
        ]);
        let check = |from, expected| check(&fixture, definition, from, &[expected]);
        check("class", "TMain");
        check("name", "Button");
        check("button class", "TButton");
        check("property", "Align");
        check("value", "alNone");
        check("event", "handler");
    }

    #[test]
    fn broken_code_and_missing_things() {
        let fixture = Fixture::new(&[(
            "a.pas",
            "unit A;\ninterface\nuses «missing»Missing;\nimplementation\n\
             procedure «Foo»Foo(X: «Integer»Integer);\nbegin\n\
             \x20 if «X»X = (1 then «keyword»begin «call»Foo(«unknown»Y.\n\
             end;\nend.\n",
        )]);
        for from in ["missing", "Integer", "unknown", "keyword"] {
            check(&fixture, definition, from, &[]);
        }
        check(&fixture, definition, "X", &["a.pas:5:15"]);
        check(&fixture, definition, "call", &["Foo"]);
    }
}
