//! The text form of `.lfm`, `.dfm`, `.fmx` and `.xfm` files, which name published fields, methods,
//! properties, classes and enumeration values.

use std::{cell::OnceCell, ops::Range, path::Path, sync::Arc};

use lsp_types::{LocationLink, TextDocumentPositionParams};

use super::{
    FeatureResult,
    cursor::{Places, Target},
    navigation, path_of_uri,
};
use crate::{
    project::files::extension,
    semantics::{Definition, Semantics, Type},
    syntax::Name,
    text::SourceText,
    workspace::{UnitKey, Workspace},
};

/// Objects, collections and sets nest up to this level.
const MAX_DEPTH: usize = 64;

const FORM_EXTENSIONS: [&str; 4] = ["lfm", "dfm", "fmx", "xfm"];

#[derive(Debug, Default)]
struct FormObject {
    name: Option<Range<usize>>,
    class: Range<usize>,
    /// The names inside belong to the class of this frame and not to that of the form.
    is_inline: bool,
    properties: Vec<FormProperty>,
    children: Vec<FormObject>,
}

#[derive(Debug)]
struct FormProperty {
    /// `Font.Color`
    path: Vec<Range<usize>>,
    value: FormValue,
}

#[derive(Debug)]
enum FormValue {
    Identifier(Range<usize>),
    Set(Vec<Range<usize>>),
    Collection(Vec<Vec<FormProperty>>),
    Other,
}

/// A name in a form.
#[derive(Clone, Debug)]
pub struct FormReference {
    pub range: Range<usize>,
    pub definition: Definition,
}

pub fn is_form(path: &Path) -> bool {
    FORM_EXTENSIONS.contains(&extension(path).as_str())
}

/// Nobody tells the server about changes of forms, so they are read each time.
pub fn read_form(workspace: &Workspace, path: &Path) -> Option<Arc<SourceText>> {
    if let Some(document) = workspace.document(path) {
        return Some(document.source.clone());
    }
    match SourceText::read(path) {
        Ok(source) => Some(Arc::new(source)),
        Err(error) => {
            log::warn!("{} can not be read: {error}", path.display());
            None
        }
    }
}

/// The unit with the class of a form.
fn unit_of_form(workspace: &Workspace, form: &Path) -> Option<UnitKey> {
    let path = ["pas", "pp", "p", "PAS"]
        .iter()
        .map(|extension| form.with_extension(extension))
        .find(|path| workspace.document(path).is_some() || path.is_file())?;
    let (unit, _) = workspace.unit_for_file(&path).first().copied()?;
    Some(unit)
}

/// The names of a form for which `is_wanted` returns true and what they stand for.
pub fn form_references(
    semantics: &Semantics,
    unit: UnitKey,
    text: &str,
    is_wanted: &dyn Fn(&str) -> bool,
) -> Vec<FormReference> {
    let Some(form) = parse(text) else {
        return Vec::new();
    };
    let mut visitor = Visitor {
        semantics,
        unit,
        text,
        is_wanted,
        references: Vec::new(),
    };
    let class = visitor.type_named(&form.class);
    if visitor.is_wanted(&form.class)
        && let Some(declaration) = class.declaration()
    {
        visitor.add(&form.class, Definition::Declaration(declaration));
    }
    visitor.visit_object(&form, &class, &class);
    let mut references = visitor.references;
    references.sort_by_key(|reference| reference.range.start);
    references
}

struct Visitor<'a, 'w> {
    semantics: &'a Semantics<'w>,
    unit: UnitKey,
    text: &'a str,
    is_wanted: &'a dyn Fn(&str) -> bool,
    references: Vec<FormReference>,
}

impl Visitor<'_, '_> {
    fn word(&self, range: &Range<usize>) -> &str {
        self.text.get(range.clone()).unwrap_or_default()
    }

    fn is_wanted(&self, range: &Range<usize>) -> bool {
        (self.is_wanted)(self.word(range))
    }

    fn add(&mut self, range: &Range<usize>, definition: Definition) {
        self.references.push(FormReference {
            range: range.clone(),
            definition,
        });
    }

    /// Lazarus writes the unit in front of ambiguous classes: `Unit1/TForm1`.
    fn type_named(&self, range: &Range<usize>) -> Type {
        self.semantics
            .find_type(self.unit, Name::new(self.word(range)))
            .map(|declaration| self.semantics.type_of_declaration(declaration))
            .unwrap_or_default()
    }

    fn member(&self, ty: &Type, range: &Range<usize>) -> Option<(Definition, Type)> {
        let (member, environment) = self
            .semantics
            .find_member(ty, Name::new(self.word(range)))?;
        let definition = Definition::Declaration(member);
        let ty = self.semantics.declared_type(member);
        Some((definition, ty.substitute(&environment)))
    }

    /// `owner` is the class with the fields and methods, `class` that of the object.
    fn visit_object(&mut self, object: &FormObject, owner: &Type, class: &Type) {
        self.visit_properties(&object.properties, owner, &|| class.clone());
        let owner = if object.is_inline { class } else { owner };
        for child in &object.children {
            let field = child
                .name
                .as_ref()
                .and_then(|name| Some((name, self.member(owner, name)?)));
            if let Some((name, (definition, _))) = &field
                && self.is_wanted(name)
            {
                self.add(name, *definition);
            }
            let class = match &field {
                // The name of a class can stand for several ones, the field knows the right one.
                Some((_, (_, ty)))
                    if ty.declaration().is_some_and(|declaration| {
                        self.semantics
                            .declaration(declaration)
                            .is_some_and(|found| found.name == Name::new(self.word(&child.class)))
                    }) =>
                {
                    ty.clone()
                }
                _ => self.type_named(&child.class),
            };
            if self.is_wanted(&child.class)
                && let Some(declaration) = class.declaration()
            {
                self.add(&child.class, Definition::Declaration(declaration));
            }
            self.visit_object(child, owner, &class);
        }
    }

    fn visit_properties(
        &mut self,
        properties: &[FormProperty],
        owner: &Type,
        class: &dyn Fn() -> Type,
    ) {
        let own_class = OnceCell::new();
        for property in properties {
            let is_interesting = property.path.iter().any(|name| self.is_wanted(name))
                || match &property.value {
                    FormValue::Identifier(name) => self.is_wanted(name),
                    FormValue::Set(names) => names.iter().any(|name| self.is_wanted(name)),
                    FormValue::Collection(_) => true,
                    FormValue::Other => false,
                };
            if !is_interesting {
                continue;
            }
            let mut ty: Type = own_class.get_or_init(class).clone();
            for name in &property.path {
                let base = self.semantics.dereferenced_type(&ty);
                ty = match self.member(&base, name) {
                    Some((definition, ty)) => {
                        if self.is_wanted(name) {
                            self.add(name, definition);
                        }
                        ty
                    }
                    None => Type::Unknown,
                };
            }
            match &property.value {
                FormValue::Identifier(name) if self.is_wanted(name) => {
                    self.visit_value(name, owner, &ty);
                }
                FormValue::Set(names) => {
                    let element = match self.semantics.resolve_alias(&ty) {
                        Type::Set(element) => (*element).clone(),
                        _ => Type::Unknown,
                    };
                    for name in names {
                        if self.is_wanted(name)
                            && let Some(value) = self
                                .semantics
                                .enumeration_value(&element, Name::new(self.word(name)))
                        {
                            self.add(name, Definition::Declaration(value));
                        }
                    }
                }
                FormValue::Collection(items) => {
                    let item = self.collection_item(&ty);
                    for properties in items {
                        self.visit_properties(properties, owner, &|| item.clone());
                    }
                }
                _ => {}
            }
        }
    }

    /// Events name a method of the form and references to components one of its fields.
    fn visit_value(&mut self, name: &Range<usize>, owner: &Type, ty: &Type) {
        let ty = self.semantics.resolve_alias(ty);
        let word = Name::new(self.word(name));
        let definition = match &ty {
            Type::Procedure(_) | Type::Unknown => self.member(owner, name).map(|found| found.0),
            _ if self.semantics.is_class_like(&ty) => self.member(owner, name).map(|found| found.0),
            _ => self
                .semantics
                .enumeration_value(&ty, word)
                .map(Definition::Declaration)
                // `Color = clRed`: a constant.
                .or_else(|| {
                    self.semantics
                        .find_at_end(self.unit, word)
                        .filter(|definition| definition.declaration().is_some())
                }),
        };
        if let Some(definition) = definition {
            self.add(name, definition);
        }
    }

    /// The type of `Items[0]` of a collection.
    fn collection_item(&self, collection: &Type) -> Type {
        self.semantics
            .find_member(collection, Name::new("Items"))
            .map(|(member, environment)| {
                self.semantics
                    .declared_type(member)
                    .substitute(&environment)
            })
            .unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------------------------
// Requests in a form
// ---------------------------------------------------------------------------------------------

pub struct FormCursor<'w> {
    workspace: &'w Workspace,
    source: Arc<SourceText>,
    unit: UnitKey,
    offset: usize,
}

impl<'w> FormCursor<'w> {
    /// `None` when the document is no form.
    pub fn new(
        workspace: &'w Workspace,
        position: &TextDocumentPositionParams,
    ) -> FeatureResult<Option<Self>> {
        let Some(path) = path_of_uri(&position.text_document.uri).filter(|path| is_form(path))
        else {
            return Ok(None);
        };
        let (Some(source), Some(unit)) =
            (read_form(workspace, &path), unit_of_form(workspace, &path))
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            workspace,
            offset: source.offset(position.position),
            source,
            unit,
        }))
    }

    pub fn source(&self) -> &SourceText {
        &self.source
    }

    pub fn unit(&self) -> UnitKey {
        self.unit
    }

    pub fn reference(&self) -> FeatureResult<Option<FormReference>> {
        let semantics = Semantics::new(self.workspace);
        let references = form_references(&semantics, self.unit, &self.source.text, &|_| true);
        self.workspace.check_cancelled()?;
        Ok(references.into_iter().find(|reference| {
            reference.range.start <= self.offset && self.offset <= reference.range.end
        }))
    }

    pub fn definition_link(&self) -> FeatureResult<Option<LocationLink>> {
        let Some(reference) = self.reference()? else {
            return Ok(None);
        };
        let semantics = Semantics::new(self.workspace);
        // An event leads to the code and not to the header.
        let definition = match reference.definition {
            Definition::Declaration(declaration) => {
                Definition::Declaration(semantics.body_of(declaration).unwrap_or(declaration))
            }
            definition => definition,
        };
        let target: Option<Target> =
            navigation::target_of(&semantics, &mut Places::new(self.workspace), definition);
        let origin = self
            .source
            .range(reference.range.start, reference.range.end);
        Ok(target.map(|target| target.link(origin)))
    }
}

// ---------------------------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------------------------

/// `None` for binary forms and everything else that is no form.
fn parse(text: &str) -> Option<FormObject> {
    let mut parser = Parser { text, offset: 0 };
    let keyword = parser.word()?;
    parser.object(&keyword, 0)
}

struct Parser<'a> {
    text: &'a str,
    offset: usize,
}

impl Parser<'_> {
    fn rest(&self) -> &str {
        self.text.get(self.offset..).unwrap_or_default()
    }

    fn skip_blanks(&mut self) {
        let rest = self.rest();
        self.offset += rest.len()
            - rest
                .trim_start_matches(|character: char| {
                    character.is_whitespace() || character == '\u{feff}'
                })
                .len();
    }

    fn peek(&mut self) -> Option<char> {
        self.skip_blanks();
        self.rest().chars().next()
    }

    fn accept(&mut self, character: char) -> bool {
        if self.peek() == Some(character) {
            self.offset += character.len_utf8();
            return true;
        }
        false
    }

    fn word(&mut self) -> Option<Range<usize>> {
        self.skip_blanks();
        let rest = self.rest();
        let length = rest
            .find(|character: char| !(character.is_alphanumeric() || character == '_'))
            .unwrap_or(rest.len());
        let start = self.offset;
        self.offset += length;
        (length > 0).then_some(start..start + length)
    }

    fn is(&self, word: &Range<usize>, text: &str) -> bool {
        self.text
            .get(word.clone())
            .is_some_and(|word| word.eq_ignore_ascii_case(text))
    }

    /// Behind `object`, `inherited` or `inline`.
    fn object(&mut self, keyword: &Range<usize>, depth: usize) -> Option<FormObject> {
        let is_object = ["object", "inherited", "inline"]
            .iter()
            .any(|text| self.is(keyword, text));
        if !is_object || depth > MAX_DEPTH {
            return None;
        }
        let first = self.word()?;
        let (name, mut class) = if self.accept(':') {
            (Some(first), self.word()?)
        } else {
            (None, first)
        };
        // `Unit1/TForm1`
        while self.accept('/') || self.accept('.') {
            class = self.word()?;
        }
        if self.accept('[') {
            self.skip_behind(']');
        }
        let mut object = FormObject {
            name,
            class,
            is_inline: self.is(keyword, "inline"),
            ..FormObject::default()
        };
        while let Some(word) = self.word() {
            if self.is(&word, "end") {
                break;
            }
            let is_child = !matches!(self.peek(), Some('=' | '.'));
            if is_child {
                match self.object(&word, depth + 1) {
                    Some(child) => object.children.push(child),
                    // Broken files end here: guessing would attach names to the wrong object.
                    None => break,
                }
            } else {
                object.properties.push(self.property(word, depth)?);
            }
        }
        Some(object)
    }

    fn property(&mut self, first: Range<usize>, depth: usize) -> Option<FormProperty> {
        let mut path = vec![first];
        while self.accept('.') {
            path.push(self.word()?);
        }
        if !self.accept('=') {
            return None;
        }
        Some(FormProperty {
            path,
            value: self.value(depth)?,
        })
    }

    fn value(&mut self, depth: usize) -> Option<FormValue> {
        match self.peek()? {
            '\'' | '#' => {
                self.skip_string();
                Some(FormValue::Other)
            }
            '{' => {
                self.skip_behind('}');
                Some(FormValue::Other)
            }
            '(' => {
                self.offset += 1;
                loop {
                    match self.peek()? {
                        ')' => {
                            self.offset += 1;
                            break;
                        }
                        '\'' | '#' => self.skip_string(),
                        character => self.offset += character.len_utf8(),
                    }
                }
                Some(FormValue::Other)
            }
            '[' => {
                self.offset += 1;
                let mut names = Vec::new();
                loop {
                    match self.peek()? {
                        ']' => {
                            self.offset += 1;
                            break;
                        }
                        character => match self.word() {
                            Some(word) => names.push(word),
                            None => self.offset += character.len_utf8(),
                        },
                    }
                }
                Some(FormValue::Set(names))
            }
            '<' if depth < MAX_DEPTH => {
                self.offset += 1;
                let mut items = Vec::new();
                while !self.accept('>') {
                    let item = self.word()?;
                    if !self.is(&item, "item") {
                        return None;
                    }
                    if self.accept('[') {
                        self.skip_behind(']');
                    }
                    let mut properties = Vec::new();
                    loop {
                        let word = self.word()?;
                        if self.is(&word, "end") && !matches!(self.peek(), Some('=' | '.')) {
                            break;
                        }
                        properties.push(self.property(word, depth + 1)?);
                    }
                    items.push(properties);
                }
                Some(FormValue::Collection(items))
            }
            character if character.is_alphabetic() || character == '_' => {
                let mut word = self.word()?;
                // Of `DataModule1.Source` the form only knows the first name.
                let mut is_qualified = false;
                while self.accept('.') {
                    is_qualified = true;
                    word = self.word()?;
                }
                Some(if is_qualified {
                    FormValue::Other
                } else {
                    FormValue::Identifier(word)
                })
            }
            _ => {
                let rest = self.rest();
                self.offset += rest.find(['\n', '\r', '>']).unwrap_or(rest.len());
                Some(FormValue::Other)
            }
        }
    }

    fn skip_behind(&mut self, character: char) {
        let rest = self.rest();
        self.offset += rest
            .find(character)
            .map_or(rest.len(), |index| index + character.len_utf8());
    }

    /// `'text'#13#10'more' +` on several lines.
    fn skip_string(&mut self) {
        loop {
            let rest = self.rest();
            if let Some(content) = rest.strip_prefix('\'') {
                let end = content.find(['\'', '\n']).unwrap_or(content.len());
                self.offset = (self.offset + end + 2).min(self.text.len());
            } else if let Some(content) = rest.strip_prefix('#') {
                let end = content
                    .find(|character: char| !character.is_ascii_alphanumeric() && character != '$')
                    .unwrap_or(content.len());
                self.offset += 1 + end;
            } else if self.peek() == Some('+') {
                self.offset += 1;
                self.skip_blanks();
            } else {
                return;
            }
        }
    }
}
