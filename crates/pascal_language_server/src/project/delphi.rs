//! Readers for the project files of all Delphi versions: `.dproj`, `.bdsproj`, `.dof`, `.cfg`,
//! `.dpr`, `.dpk` and the project groups.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use roxmltree::Node;
use rustc_hash::FxHashMap;

use super::{
    compiler_options::{split_paths, unquote},
    files::{extension, file_stem, parent_directory, read_text, resolve_path, unit_name_of_file},
    target::LATEST_DELPHI,
    xml::{XmlFile, attribute, child, descend, elements_named, list_items},
};

const MAXIMUM_IMPORT_DEPTH: usize = 8;
const MAXIMUM_CONDITION_DEPTH: usize = 50;

/// What a project of this file kind calls "Base" when it has no configurations.
const DEFAULT_CONFIGURATION: &str = "Debug";
const DEFAULT_PLATFORM: &str = "Win32";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsedUnit {
    pub name: String,
    /// The text of the `in` clause.
    pub file: Option<String>,
    /// `Form1`, or `Module1: TDataModule`, from the comment the IDE writes behind the file name.
    pub form: Option<String>,
}

/// What the main source file of a program, library or package says about its parts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MainSource {
    pub name: String,
    /// `program`, `library`, `package` or `unit`.
    pub keyword: String,
    /// `uses` of programs and libraries, `contains` of packages.
    pub units: Vec<UsedUnit>,
    /// `requires` of packages.
    pub requires: Vec<String>,
}

/// Reads the unit list of a main source file. Conditional directives are ignored: a unit which is
/// used for one platform only still belongs to the project.
pub fn read_main_source(text: &str) -> MainSource {
    let mut result = MainSource::default();
    let mut scanner = SourceScanner { rest: text };
    #[derive(PartialEq)]
    enum State {
        Start,
        Name,
        Header,
        Units,
        InFile,
        Requires,
    }
    let mut state = State::Start;
    while let Some(token) = scanner.next_token() {
        match token {
            SourceToken::Word(word) => {
                let keyword = word.to_ascii_lowercase();
                match (&state, keyword.as_str()) {
                    (State::Start, "program" | "library" | "package" | "unit") => {
                        result.keyword = keyword;
                        state = State::Name;
                    }
                    (State::Name, _) => {
                        result.name = word.to_owned();
                        state = State::Header;
                    }
                    (State::Units, "in") => state = State::InFile,
                    (State::Units, _) => result.units.push(UsedUnit {
                        name: word.to_owned(),
                        file: None,
                        form: None,
                    }),
                    (State::Requires, _) => result.requires.push(word.to_owned()),
                    (_, "uses" | "contains") => state = State::Units,
                    (_, "requires") => state = State::Requires,
                    (_, "begin" | "type" | "var" | "const" | "procedure" | "function") => break,
                    _ => {}
                }
            }
            SourceToken::Text(text) => {
                if state == State::InFile
                    && let Some(unit) = result.units.last_mut()
                {
                    unit.file = Some(text);
                }
            }
            SourceToken::Comment(comment) => {
                if state == State::InFile
                    && let Some(unit) = result.units.last_mut()
                    && unit.file.is_some()
                {
                    let form = comment.split(':').next().unwrap_or_default().trim();
                    if !form.is_empty() && !form.contains(char::is_whitespace) {
                        unit.form = Some(form.to_owned());
                    }
                }
            }
            SourceToken::Symbol(',') if state == State::InFile => state = State::Units,
            SourceToken::Symbol(';') => {
                let is_program = matches!(result.keyword.as_str(), "" | "program" | "library");
                if is_program && matches!(state, State::Units | State::InFile) {
                    break;
                }
                state = State::Header;
            }
            SourceToken::Symbol(_) => {}
        }
    }
    result
}

enum SourceToken<'a> {
    Word(&'a str),
    Text(String),
    Comment(&'a str),
    Symbol(char),
}

struct SourceScanner<'a> {
    rest: &'a str,
}

impl<'a> SourceScanner<'a> {
    fn take(&mut self, length: usize) -> &'a str {
        let (token, rest) = self
            .rest
            .split_at_checked(length)
            .unwrap_or((self.rest, ""));
        self.rest = rest;
        token
    }

    fn next_token(&mut self) -> Option<SourceToken<'a>> {
        loop {
            self.rest = self
                .rest
                .trim_start_matches(|character: char| character <= ' ' || character == '\u{feff}');
            let first = self.rest.chars().next()?;
            if self.rest.starts_with("//") {
                let end = self.rest.find('\n').unwrap_or(self.rest.len());
                self.take(end);
                continue;
            }
            for (opening, closing) in [("{", "}"), ("(*", "*)")] {
                if self.rest.starts_with(opening) {
                    let length = self
                        .rest
                        .find(closing)
                        .map_or(self.rest.len(), |end| end + closing.len());
                    let comment = self.take(length);
                    let text = comment
                        .strip_prefix(opening)
                        .and_then(|text| text.strip_suffix(closing))
                        .unwrap_or_default();
                    return Some(SourceToken::Comment(text));
                }
            }
            if first == '\'' {
                self.take(1);
                let end = self.rest.find(['\'', '\n']).unwrap_or(self.rest.len());
                let text = self.take(end).to_owned();
                if self.rest.starts_with('\'') {
                    self.take(1);
                }
                return Some(SourceToken::Text(text));
            }
            if first.is_alphabetic() || matches!(first, '_' | '&') {
                let end = self
                    .rest
                    .find(|character: char| {
                        !character.is_alphanumeric() && !matches!(character, '_' | '.' | '&')
                    })
                    .unwrap_or(self.rest.len());
                return Some(SourceToken::Word(self.take(end).trim_end_matches('.')));
            }
            self.take(first.len_utf8());
            return Some(SourceToken::Symbol(first));
        }
    }
}

#[derive(Clone, Debug)]
struct Property {
    name: String,
    condition: Option<String>,
    value: String,
}

#[derive(Clone, Debug)]
enum BuildStatement {
    Properties {
        condition: Option<String>,
        properties: Vec<Property>,
    },
    Import {
        condition: Option<String>,
        file: String,
    },
}

/// The part of an MSBuild file that is needed to evaluate its properties.
#[derive(Clone, Debug, Default)]
pub struct BuildFile {
    path: PathBuf,
    statements: Vec<BuildStatement>,
}

/// Case-insensitive properties.
#[derive(Clone, Debug, Default)]
pub struct Properties {
    values: FxHashMap<String, String>,
    /// Environment variables, used when the project file does not set the property.
    environment: FxHashMap<String, String>,
}

impl Properties {
    pub fn set(&mut self, name: &str, value: impl Into<String>) {
        self.values.insert(name.to_ascii_lowercase(), value.into());
    }

    pub fn set_environment(&mut self, name: &str, value: impl Into<String>) {
        self.environment
            .insert(name.to_ascii_lowercase(), value.into());
    }

    pub fn get(&self, name: &str) -> &str {
        let key = name.to_ascii_lowercase();
        self.values
            .get(&key)
            .or_else(|| self.environment.get(&key))
            .map(String::as_str)
            .unwrap_or_default()
    }

    /// Replaces `$(Name)`. Unknown properties are empty.
    pub fn expand(&self, text: &str) -> String {
        let mut result = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(start) = rest.find("$(") {
            let (before, tail) = rest.split_at(start);
            result.push_str(before);
            let Some(end) = tail.find(')') else {
                rest = tail;
                break;
            };
            result.push_str(self.get(tail.get(2..end).unwrap_or_default()));
            rest = tail.get(end + 1..).unwrap_or_default();
        }
        result.push_str(rest);
        result
    }
}

impl BuildFile {
    fn from_node(path: &Path, root: Node) -> Self {
        let condition = |node: Node| {
            attribute(node, "Condition").filter(|condition| !condition.trim().is_empty())
        };
        let mut statements = Vec::new();
        for node in root.children().filter(Node::is_element) {
            match node.tag_name().name() {
                "PropertyGroup" => statements.push(BuildStatement::Properties {
                    condition: condition(node),
                    properties: node
                        .children()
                        .filter(Node::is_element)
                        .map(|property| Property {
                            name: property.tag_name().name().to_owned(),
                            condition: condition(property),
                            value: property.text().unwrap_or_default().trim().to_owned(),
                        })
                        .collect(),
                }),
                "Import" => {
                    // Option sets are property files. The others contain the rules of MSBuild.
                    if let Some(file) = attribute(node, "Project")
                        && file.to_ascii_lowercase().ends_with(".optset")
                    {
                        statements.push(BuildStatement::Import {
                            condition: condition(node),
                            file,
                        });
                    }
                }
                _ => {}
            }
        }
        Self {
            path: path.to_path_buf(),
            statements,
        }
    }

    pub fn read(path: &Path) -> Result<Self> {
        let file = XmlFile::read(path)?;
        let document = file.parse()?;
        Ok(Self::from_node(path, document.root_element()))
    }

    pub fn evaluate(&self, properties: &mut Properties) {
        self.evaluate_nested(properties, 0);
    }

    fn imported_option_sets(&self) -> Vec<PathBuf> {
        let mut files = Vec::new();
        self.collect_option_sets(&mut files, 0);
        files
    }

    fn collect_option_sets(&self, files: &mut Vec<PathBuf>, depth: usize) {
        if depth >= MAXIMUM_IMPORT_DEPTH {
            return;
        }
        let directory = parent_directory(&self.path);
        for statement in &self.statements {
            let BuildStatement::Import { file, .. } = statement else {
                continue;
            };
            let path = resolve_path(&directory, file);
            if files.iter().any(|known| known == &path) {
                continue;
            }
            files.push(path.clone());
            if let Ok(imported) = Self::read(&path) {
                imported.collect_option_sets(files, depth + 1);
            }
        }
    }

    fn evaluate_nested(&self, properties: &mut Properties, depth: usize) {
        let directory = parent_directory(&self.path);
        let holds = |condition: &Option<String>, properties: &Properties| {
            condition.as_ref().is_none_or(|condition| {
                evaluate_condition(condition, properties, &directory).unwrap_or_else(|error| {
                    log::debug!(
                        "condition {condition} in {}: {error:#}",
                        self.path.display()
                    );
                    false
                })
            })
        };
        for statement in &self.statements {
            match statement {
                BuildStatement::Properties {
                    condition,
                    properties: assignments,
                } => {
                    if !holds(condition, properties) {
                        continue;
                    }
                    for property in assignments {
                        if holds(&property.condition, properties) {
                            let value = properties.expand(&property.value);
                            properties.set(&property.name, value);
                        }
                    }
                }
                BuildStatement::Import { condition, file } => {
                    if depth >= MAXIMUM_IMPORT_DEPTH || !holds(condition, properties) {
                        continue;
                    }
                    let path = resolve_path(&directory, &properties.expand(file));
                    match Self::read(&path) {
                        Ok(imported) => imported.evaluate_nested(properties, depth + 1),
                        Err(error) => log::debug!("option set: {error:#}"),
                    }
                }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum ConditionToken {
    Text(String),
    Equal,
    Different,
    And,
    Or,
    Not,
    Open,
    Close,
    Exists,
}

fn evaluate_condition(text: &str, properties: &Properties, directory: &Path) -> Result<bool> {
    let tokens = tokenize_condition(text)?;
    let mut evaluator = ConditionEvaluator {
        tokens: &tokens,
        position: 0,
        properties,
        directory,
    };
    let result = evaluator.disjunction(0)?;
    if evaluator.position < tokens.len() {
        bail!("unexpected text at the end");
    }
    Ok(result)
}

fn tokenize_condition(text: &str) -> Result<Vec<ConditionToken>> {
    let mut tokens = Vec::new();
    let mut rest = text.trim_start();
    while let Some(first) = rest.chars().next() {
        let length = if first == '\'' {
            let end = rest
                .get(1..)
                .and_then(|text| text.find('\''))
                .context("a quote is missing")?;
            tokens.push(ConditionToken::Text(
                rest.get(1..end + 1).unwrap_or_default().to_owned(),
            ));
            end + 2
        } else if rest.starts_with("==") {
            tokens.push(ConditionToken::Equal);
            2
        } else if rest.starts_with("!=") {
            tokens.push(ConditionToken::Different);
            2
        } else if first == '!' {
            tokens.push(ConditionToken::Not);
            1
        } else if first == '(' {
            tokens.push(ConditionToken::Open);
            1
        } else if first == ')' {
            tokens.push(ConditionToken::Close);
            1
        } else {
            let mut end = 0;
            let mut depth = 0usize;
            for (offset, character) in rest.char_indices() {
                end = offset;
                match character {
                    '(' if rest.get(..offset).is_some_and(|text| text.ends_with('$')) => {
                        depth += 1;
                    }
                    ')' if depth > 0 => depth -= 1,
                    _ if depth > 0 => {}
                    '(' | ')' | '\'' | '=' | '!' => break,
                    _ if character.is_whitespace() => break,
                    _ => {}
                }
                end = offset + character.len_utf8();
            }
            if end == 0 {
                bail!("unexpected character '{first}'");
            }
            let word = rest.get(..end).unwrap_or_default();
            tokens.push(match word.to_ascii_lowercase().as_str() {
                "and" => ConditionToken::And,
                "or" => ConditionToken::Or,
                "exists" => ConditionToken::Exists,
                _ => ConditionToken::Text(word.to_owned()),
            });
            end
        };
        rest = rest.get(length..).unwrap_or_default().trim_start();
    }
    Ok(tokens)
}

struct ConditionEvaluator<'a> {
    tokens: &'a [ConditionToken],
    position: usize,
    properties: &'a Properties,
    directory: &'a Path,
}

impl ConditionEvaluator<'_> {
    fn accept(&mut self, token: &ConditionToken) -> bool {
        let accepted = self.tokens.get(self.position) == Some(token);
        self.position += usize::from(accepted);
        accepted
    }

    fn disjunction(&mut self, depth: usize) -> Result<bool> {
        let mut result = self.conjunction(depth)?;
        while self.accept(&ConditionToken::Or) {
            result |= self.conjunction(depth)?;
        }
        Ok(result)
    }

    fn conjunction(&mut self, depth: usize) -> Result<bool> {
        let mut result = self.comparison(depth)?;
        while self.accept(&ConditionToken::And) {
            result &= self.comparison(depth)?;
        }
        Ok(result)
    }

    fn comparison(&mut self, depth: usize) -> Result<bool> {
        if depth > MAXIMUM_CONDITION_DEPTH {
            bail!("too many parentheses");
        }
        if self.accept(&ConditionToken::Not) {
            return Ok(!self.comparison(depth + 1)?);
        }
        if self.accept(&ConditionToken::Open) {
            let result = self.disjunction(depth + 1)?;
            if !self.accept(&ConditionToken::Close) {
                bail!("a parenthesis is missing");
            }
            return Ok(result);
        }
        if self.accept(&ConditionToken::Exists) {
            if !self.accept(&ConditionToken::Open) {
                bail!("Exists needs a parameter");
            }
            let path = self.text()?;
            if !self.accept(&ConditionToken::Close) {
                bail!("a parenthesis is missing");
            }
            return Ok(resolve_path(self.directory, &path).exists());
        }
        let left = self.text()?;
        if self.accept(&ConditionToken::Equal) {
            Ok(left.eq_ignore_ascii_case(&self.text()?))
        } else if self.accept(&ConditionToken::Different) {
            Ok(!left.eq_ignore_ascii_case(&self.text()?))
        } else {
            Ok(left.eq_ignore_ascii_case("true"))
        }
    }

    fn text(&mut self) -> Result<String> {
        match self.tokens.get(self.position) {
            Some(ConditionToken::Text(text)) => {
                self.position += 1;
                Ok(self.properties.expand(text))
            }
            _ => bail!("a value is missing"),
        }
    }
}

/// A source file listed in a project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DelphiReference {
    pub file: String,
    pub form: Option<String>,
}

/// The settings for one configuration and platform.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DelphiOptions {
    pub unit_paths: Vec<String>,
    pub include_paths: Vec<String>,
    pub defines: Vec<String>,
    pub unit_scopes: Vec<String>,
    pub unit_aliases: Vec<(String, String)>,
    pub executable_directory: String,
    pub unit_output_directory: String,
    pub package_output_directory: String,
    pub output_name: String,
    pub is_library: bool,
    pub run_parameters: String,
    pub host_application: String,
    pub working_directory: String,
    pub has_debug_information: bool,
    pub range_checks: Option<bool>,
    pub overflow_checks: Option<bool>,
    pub io_checks: Option<bool>,
    pub assertions: Option<bool>,
}

impl DelphiOptions {
    pub fn letter_switches(&self) -> Vec<(char, bool)> {
        let mut switches = vec![('D', self.has_debug_information)];
        if let Some(enabled) = self.range_checks {
            switches.push(('R', enabled));
        }
        if let Some(enabled) = self.overflow_checks {
            switches.push(('Q', enabled));
        }
        if let Some(enabled) = self.io_checks {
            switches.push(('I', enabled));
        }
        if let Some(enabled) = self.assertions {
            switches.push(('C', enabled));
        }
        switches
    }
}

#[derive(Clone, Debug)]
enum OptionsSource {
    Build(BuildFile),
    /// Versions before Delphi 2007 have one set of options.
    Fixed(Box<DelphiOptions>),
}

#[derive(Clone, Debug)]
pub struct DelphiProjectFile {
    /// The `.dproj`, `.bdsproj`, or the main source when there is neither.
    pub path: PathBuf,
    pub main_source: Option<PathBuf>,
    /// Ten times `CompilerVersion`, if the file tells.
    pub compiler_version: Option<u32>,
    pub configurations: Vec<String>,
    pub default_configuration: String,
    pub platforms: Vec<String>,
    pub default_platform: String,
    pub references: Vec<DelphiReference>,
    pub required_packages: Vec<String>,
    pub is_package: bool,
    pub uses_firemonkey: bool,
    options: OptionsSource,
}

impl DelphiProjectFile {
    pub fn directory(&self) -> PathBuf {
        parent_directory(&self.path)
    }

    pub fn read(path: &Path) -> Result<Self> {
        let mut project = match extension(path).as_str() {
            "dproj" => Self::read_build_project(path),
            "bdsproj" => Self::read_borland_project(path),
            _ => Self::read_source_project(path),
        }
        .with_context(|| format!("{} is not a valid project", path.display()))?;
        project.add_main_source_units();
        Ok(project)
    }

    /// The `uses` clause and the list in the project file are the same unless someone edited one
    /// of them by hand.
    fn add_main_source_units(&mut self) {
        let Some(main_source) = &self.main_source else {
            return;
        };
        let text = match read_text(main_source) {
            Ok(text) => text,
            Err(error) => {
                log::debug!("failed to read {}: {error}", main_source.display());
                return;
            }
        };
        let source = read_main_source(&text);
        self.is_package |= source.keyword == "package";
        let known: Vec<String> = self
            .references
            .iter()
            .map(|reference| reference.file.replace('\\', "/").to_lowercase())
            .collect();
        for unit in source.units {
            if let Some(file) = unit.file
                && !known.contains(&file.replace('\\', "/").to_lowercase())
            {
                self.references.push(DelphiReference {
                    file,
                    form: unit.form,
                });
            }
        }
        for package in source.requires {
            if !self
                .required_packages
                .iter()
                .any(|known| known.eq_ignore_ascii_case(&package))
            {
                self.required_packages.push(package);
            }
        }
        if let OptionsSource::Fixed(options) = &mut self.options {
            options.is_library |= source.keyword == "library";
        }
    }

    fn read_build_project(path: &Path) -> Result<Self> {
        let file = XmlFile::read(path)?;
        let document = file.parse()?;
        let root = document.root_element();
        if root.tag_name().name() != "Project" {
            bail!("the element Project is missing");
        }
        let build = BuildFile::from_node(path, root);
        let mut properties = Properties::default();
        build.evaluate(&mut properties);

        let mut configurations = Vec::new();
        let mut references = Vec::new();
        let mut required_packages = Vec::new();
        for group in root
            .children()
            .filter(|node| node.tag_name().name() == "ItemGroup")
        {
            for item in group.children().filter(Node::is_element) {
                let Some(include) = attribute(item, "Include") else {
                    continue;
                };
                match item.tag_name().name() {
                    "BuildConfiguration" if !include.eq_ignore_ascii_case("Base") => {
                        configurations.push(include);
                    }
                    "DCCReference" => {
                        if let Some(package) = strip_extension(&include, ".dcp") {
                            required_packages.push(package.to_owned());
                        } else {
                            references.push(DelphiReference {
                                file: include,
                                form: child(item, "Form")
                                    .and_then(|form| form.text())
                                    .map(|form| form.trim().to_owned()),
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
        if configurations.is_empty() {
            configurations = vec!["Debug".to_owned(), "Release".to_owned()];
        }
        let default_configuration = ["Config", "Configuration"]
            .iter()
            .map(|name| properties.get(name))
            .find(|name| !name.is_empty())
            .unwrap_or(DEFAULT_CONFIGURATION)
            .to_owned();

        let mut platforms: Vec<String> = elements_named(root, "Platform")
            .into_iter()
            .filter(|node| node.text().unwrap_or_default().eq_ignore_ascii_case("true"))
            .filter_map(|node| attribute(node, "value"))
            .collect();
        let default_platform = Some(properties.get("Platform"))
            .filter(|platform| !platform.is_empty())
            .unwrap_or(DEFAULT_PLATFORM)
            .to_owned();
        if !platforms
            .iter()
            .any(|platform| platform.eq_ignore_ascii_case(&default_platform))
        {
            platforms.insert(0, default_platform.clone());
        }
        let main_source = Some(properties.get("MainSource"))
            .filter(|source| !source.is_empty())
            .map(|source| resolve_path(&parent_directory(path), source));
        Ok(Self {
            path: path.to_path_buf(),
            compiler_version: compiler_version_of_project(
                properties.get("ProjectVersion"),
                properties.get("DCC_DCCCompiler"),
            ),
            configurations,
            default_configuration,
            platforms,
            default_platform,
            references,
            required_packages,
            is_package: properties.get("AppType").eq_ignore_ascii_case("Package"),
            uses_firemonkey: properties.get("FrameworkType").eq_ignore_ascii_case("FMX"),
            main_source,
            options: OptionsSource::Build(build),
        })
    }

    fn read_borland_project(path: &Path) -> Result<Self> {
        let file = XmlFile::read(path)?;
        let document = file.parse()?;
        let root = document.root_element();
        let personality =
            child(root, "Delphi.Personality").context("this is not a project of Delphi")?;
        let entry = |section: &str, name: &str| -> String {
            child(personality, section)
                .into_iter()
                .flat_map(|section| section.children())
                .find(|node| {
                    attribute(*node, "Name").is_some_and(|value| value.eq_ignore_ascii_case(name))
                })
                .and_then(|node| node.text())
                .unwrap_or_default()
                .to_owned()
        };
        let main_source = Some(entry("Source", "MainSource")).filter(|source| !source.is_empty());
        let mut options = DelphiOptions {
            unit_paths: split_paths(&entry("Directories", "SearchPath")),
            defines: split_names(&entry("Directories", "Conditionals")),
            unit_aliases: split_aliases(&entry("Compiler", "UnitAliases")),
            executable_directory: entry("Directories", "OutputDir"),
            unit_output_directory: entry("Directories", "UnitOutputDir"),
            package_output_directory: entry("Directories", "PackageDLLOutputDir"),
            run_parameters: entry("Parameters", "RunParams"),
            host_application: entry("Parameters", "HostApplication"),
            ..DelphiOptions::default()
        };
        options.read_command_line_file(&path.with_extension("cfg"));
        let mut project = Self::with_fixed_options(
            path,
            main_source.map(|source| resolve_path(&parent_directory(path), &source)),
            options,
        );
        project.compiler_version = Some(180);
        Ok(project)
    }

    /// `path` is a `.dpr` or `.dpk`, accompanied by `.dof` and `.cfg` in old versions.
    fn read_source_project(path: &Path) -> Result<Self> {
        let mut options = DelphiOptions::default();
        let mut compiler_version = None;
        let settings = path.with_extension("dof");
        if settings.is_file() {
            options.read_settings_file(&settings);
            // The oldest compiler with this file is Delphi 5, the last is Delphi 7.
            compiler_version = Some(150);
        }
        options.read_command_line_file(&path.with_extension("cfg"));
        let mut project = Self::with_fixed_options(path, Some(path.to_path_buf()), options);
        project.compiler_version = compiler_version;
        project.is_package = extension(path) == "dpk";
        Ok(project)
    }

    fn with_fixed_options(
        path: &Path,
        main_source: Option<PathBuf>,
        options: DelphiOptions,
    ) -> Self {
        Self {
            path: path.to_path_buf(),
            main_source,
            compiler_version: None,
            configurations: vec![DEFAULT_CONFIGURATION.to_owned()],
            default_configuration: DEFAULT_CONFIGURATION.to_owned(),
            platforms: vec![DEFAULT_PLATFORM.to_owned()],
            default_platform: DEFAULT_PLATFORM.to_owned(),
            references: Vec::new(),
            required_packages: Vec::new(),
            is_package: false,
            uses_firemonkey: false,
            options: OptionsSource::Fixed(Box::new(options)),
        }
    }

    /// Option sets imported by the project file, including nested ones.
    pub fn option_sets(&self) -> Vec<PathBuf> {
        match &self.options {
            OptionsSource::Fixed(_) => Vec::new(),
            OptionsSource::Build(build) => build.imported_option_sets(),
        }
    }

    /// `variables` are properties such as `BDS`. `environment` supplies `$(NAME)` when the file
    /// does not set the property, as MSBuild does.
    pub fn options(
        &self,
        configuration: &str,
        platform: &str,
        variables: &[(&str, String)],
        environment: &[(&str, &str)],
    ) -> DelphiOptions {
        let build = match &self.options {
            OptionsSource::Fixed(options) => return (**options).clone(),
            OptionsSource::Build(build) => build,
        };
        let mut properties = Properties::default();
        for (name, value) in environment {
            properties.set_environment(name, *value);
        }
        for (name, value) in variables {
            properties.set(name, value.as_str());
        }
        let name = file_stem(&self.path);
        for (property, value) in [
            ("Config", configuration),
            ("Configuration", configuration),
            ("Platform", platform),
            ("MSBuildProjectName", name.as_str()),
        ] {
            properties.set(property, value);
        }
        build.evaluate(&mut properties);
        let sanitized_name = properties.get("SanitizedProjectName");
        DelphiOptions {
            unit_paths: split_paths(properties.get("DCC_UnitSearchPath")),
            include_paths: split_paths(properties.get("DCC_IncludePath")),
            defines: split_names(properties.get("DCC_Define")),
            unit_scopes: split_names(properties.get("DCC_Namespace")),
            unit_aliases: split_aliases(properties.get("DCC_UnitAlias")),
            executable_directory: properties.get("DCC_ExeOutput").to_owned(),
            unit_output_directory: properties.get("DCC_DcuOutput").to_owned(),
            package_output_directory: properties.get("DCC_BplOutput").to_owned(),
            output_name: if sanitized_name.is_empty() {
                name
            } else {
                sanitized_name.to_owned()
            },
            is_library: properties.get("AppType").eq_ignore_ascii_case("Library")
                || properties.get("DCC_GenDll").eq_ignore_ascii_case("true"),
            run_parameters: properties.get("Debugger_RunParams").to_owned(),
            host_application: properties.get("Debugger_HostApplication").to_owned(),
            working_directory: properties.get("Debugger_CWD").to_owned(),
            has_debug_information: !properties
                .get("DCC_DebugInformation")
                .eq_ignore_ascii_case("0")
                && !properties
                    .get("DCC_DebugInformation")
                    .eq_ignore_ascii_case("false"),
            range_checks: delphi_flag(properties.get("DCC_RangeChecking")),
            overflow_checks: delphi_flag(properties.get("DCC_OverflowChecking")),
            io_checks: delphi_flag(properties.get("DCC_IOChecking")),
            assertions: delphi_flag(properties.get("DCC_Assertions")),
        }
    }
}

fn delphi_flag(value: &str) -> Option<bool> {
    if value.is_empty() {
        None
    } else {
        Some(!value.eq_ignore_ascii_case("0") && !value.eq_ignore_ascii_case("false"))
    }
}

impl DelphiOptions {
    /// `.dof`, an INI file.
    fn read_settings_file(&mut self, path: &Path) {
        let text = match read_text(path) {
            Ok(text) => text,
            Err(error) => {
                log::warn!("failed to read {}: {error}", path.display());
                return;
            }
        };
        let mut section = String::new();
        for line in text.lines().map(str::trim) {
            if let Some(name) = line
                .strip_prefix('[')
                .and_then(|line| line.strip_suffix(']'))
            {
                section = name.to_ascii_lowercase();
                continue;
            }
            let Some((name, value)) = line.split_once('=') else {
                continue;
            };
            let name = name.trim().to_ascii_lowercase();
            match (section.as_str(), name.as_str()) {
                ("directories", "searchpath") => self.unit_paths = split_paths(value),
                ("directories", "conditionals") => self.defines = split_names(value),
                ("directories", "outputdir") => value.clone_into(&mut self.executable_directory),
                ("directories", "unitoutputdir") => {
                    value.clone_into(&mut self.unit_output_directory);
                }
                ("directories", "packagedlloutputdir") => {
                    value.clone_into(&mut self.package_output_directory);
                }
                ("compiler", "unitaliases") => self.unit_aliases = split_aliases(value),
                ("compiler", "namespaceprefix") => self.unit_scopes = split_names(value),
                ("parameters", "runparams") => value.clone_into(&mut self.run_parameters),
                ("parameters", "hostapplication") => value.clone_into(&mut self.host_application),
                _ => {}
            }
        }
    }

    /// `.cfg`, one option for the command line compiler in each line.
    fn read_command_line_file(&mut self, path: &Path) {
        if !path.is_file() {
            return;
        }
        let text = match read_text(path) {
            Ok(text) => text,
            Err(error) => {
                log::warn!("failed to read {}: {error}", path.display());
                return;
            }
        };
        for line in text.lines() {
            let Some(option) = line.trim().strip_prefix('-') else {
                continue;
            };
            let argument = |length: usize| unquote(option.get(length..).unwrap_or_default());
            let upper = option.to_ascii_uppercase();
            if upper.starts_with("NS") {
                add_missing(&mut self.unit_scopes, split_names(&argument(2)));
                continue;
            }
            // `-LE`, `-LN` and `-cg` have to be distinguished from options of one letter.
            match upper.as_bytes().first() {
                Some(b'U') => add_missing(&mut self.unit_paths, split_paths(&argument(1))),
                Some(b'I') => add_missing(&mut self.include_paths, split_paths(&argument(1))),
                Some(b'D') => add_missing(&mut self.defines, split_names(&argument(1))),
                Some(b'A') => add_missing(&mut self.unit_aliases, split_aliases(&argument(1))),
                Some(b'E') if self.executable_directory.is_empty() => {
                    self.executable_directory = argument(1);
                }
                Some(b'N') if self.unit_output_directory.is_empty() => {
                    self.unit_output_directory = argument(1);
                }
                _ => {}
            }
        }
    }
}

fn add_missing<T: PartialEq>(items: &mut Vec<T>, added: Vec<T>) {
    for item in added {
        super::evaluation::push_unique(items, item);
    }
}

fn strip_extension<'a>(name: &'a str, extension: &str) -> Option<&'a str> {
    let length = name.len().checked_sub(extension.len())?;
    let (stem, found) = name.split_at_checked(length)?;
    found.eq_ignore_ascii_case(extension).then_some(stem)
}

fn split_names(text: &str) -> Vec<String> {
    text.split([';', ','])
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

fn split_aliases(text: &str) -> Vec<(String, String)> {
    text.split(';')
        .filter_map(|alias| alias.split_once('='))
        .map(|(alias, unit)| (alias.trim().to_owned(), unit.trim().to_owned()))
        .filter(|(alias, unit)| !alias.is_empty() && !unit.is_empty())
        .collect()
}

/// `ProjectVersion` of a .dproj -> ten times `CompilerVersion`.
fn compiler_version_of_project(version: &str, compiler: &str) -> Option<u32> {
    let mut parts = version.split('.').map(|part| part.parse::<u32>().ok());
    let major = parts.next().flatten();
    let minor = parts.next().flatten().unwrap_or(0);
    let Some(major) = major else {
        // Delphi 2007 did not write a version.
        return (!compiler.is_empty()).then_some(185);
    };
    Some(match (major, minor) {
        (0..=11, _) => 185,
        (12, 0) => 210,
        (12, _) => 220,
        (13, _) => 230,
        (14, 0..=3) => 240,
        (14, _) => 250,
        (15, 0..=1) => 260,
        (15, _) => 270,
        (16, _) => 280,
        (17, _) => 290,
        (18, 0) => 300,
        (18, 1) => 310,
        (18, 2..=4) => 320,
        (18, _) => 330,
        (19, 0..=2) => 340,
        (19, _) => 350,
        (20, 0..=3) => 360,
        _ => LATEST_DELPHI,
    })
}

/// Extensions of the files [`read_project_group`] reads.
pub const PROJECT_GROUP_EXTENSIONS: &[&str] = &["groupproj", "bdsgroup", "bpg", "lpg"];

/// The projects of a group of RAD Studio or Lazarus.
pub fn read_project_group(path: &Path) -> Result<Vec<PathBuf>> {
    let directory = parent_directory(path);
    if extension(path) == "bpg" {
        let text = read_text(path).with_context(|| format!("failed to read {}", path.display()))?;
        return Ok(text
            .lines()
            .filter(|line| !line.starts_with([' ', '\t', '#', '!']))
            .filter_map(|line| line.split_once(':'))
            .map(|(_, source)| source.trim())
            .filter(|source| {
                let source = source.to_ascii_lowercase();
                source.ends_with(".dpr") || source.ends_with(".dpk")
            })
            .map(|source| resolve_path(&directory, source))
            .collect());
    }
    let file = XmlFile::read(path)?;
    let document = file
        .parse()
        .with_context(|| format!("{} is not a valid project group", path.display()))?;
    let root = document.root_element();
    if extension(path) == "lpg" {
        return Ok(list_items(descend(root, "ProjectGroup/Targets"), "Target")
            .filter_map(|node| attribute(node, "FileName"))
            .map(|file| resolve_path(&directory, &file))
            .collect());
    }
    let mut projects: Vec<PathBuf> = elements_named(root, "Projects")
        .into_iter()
        .filter_map(|node| {
            attribute(node, "Include").or_else(|| {
                let name = attribute(node, "Name")?;
                (!name.eq_ignore_ascii_case("Targets"))
                    .then(|| node.text().unwrap_or_default().to_owned())
            })
        })
        .filter(|file| !file.trim().is_empty())
        .map(|file| resolve_path(&directory, &file))
        .collect();
    projects.retain(|project| {
        matches!(
            extension(project).as_str(),
            "dproj" | "bdsproj" | "dpr" | "dpk"
        )
    });
    Ok(projects)
}

/// The unit name of a listed file, as `Unit1` for `..\Unit1.pas`.
pub fn unit_name_of_reference(file: &str) -> Option<&str> {
    unit_name_of_file(file.rsplit(['/', '\\']).next().unwrap_or(file))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn main_sources_list_their_units() {
        let source = read_main_source(
            "// comment\nprogram Demo.App;\n{$R *.res}\nuses\n  Vcl.Forms,\n\
             {$IFDEF X} Extra in 'x\\Extra.pas', {$ENDIF}\n\
             Main in '..\\Main.pas' {FormMain},\n Data in 'Data.pas' {Module: TDataModule};\n\
             begin uses never; end.",
        );
        assert_eq!(
            (source.name.as_str(), source.keyword.as_str()),
            ("Demo.App", "program")
        );
        let units: Vec<_> = source
            .units
            .iter()
            .map(|unit| {
                (
                    unit.name.as_str(),
                    unit.file.as_deref(),
                    unit.form.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            units,
            [
                ("Vcl.Forms", None, None),
                ("Extra", Some("x\\Extra.pas"), None),
                ("Main", Some("..\\Main.pas"), Some("FormMain")),
                ("Data", Some("Data.pas"), Some("Module")),
            ]
        );
        let package =
            read_main_source("package P; requires rtl, vcl; contains A in 'a.pas', B; end.");
        assert_eq!(package.requires, ["rtl", "vcl"]);
        assert_eq!(package.units.len(), 2);
        for broken in [
            "program",
            "program X uses",
            "uses 'a",
            "{",
            "program x; uses a in",
        ] {
            read_main_source(broken);
        }
    }

    #[test]
    fn conditions_are_evaluated() -> Result<()> {
        let mut properties = Properties::default();
        properties.set("Config", "Debug");
        properties.set("Base", "true");
        for (condition, expected) in [
            ("'$(config)'=='debug'", true),
            ("'$(Config)'=='Base' or '$(Base)'!=''", true),
            (
                "('$(Platform)'=='Win32' and '$(Base)'=='true') or '$(Base_Win32)'!=''",
                false,
            ),
            (" '$(Config)|$(Platform)' == 'Debug|' ", true),
            ("Exists('no such file')", false),
            ("!Exists('no such file')", true),
            ("$(Base)", true),
        ] {
            assert_eq!(
                evaluate_condition(condition, &properties, Path::new("/"))?,
                expected,
                "{condition}"
            );
        }
        for broken in ["'a", "'a' ==", "( 'a'=='a'", "'a'=='a' 'b'", ")", "or"] {
            assert!(
                evaluate_condition(broken, &properties, Path::new("/")).is_err(),
                "{broken}"
            );
        }
        Ok(())
    }

    const PROJECT: &str = r#"<Project xmlns="http://schemas.microsoft.com/developer/msbuild/2003">
      <PropertyGroup><ProjectVersion>19.5</ProjectVersion><MainSource>App.dpr</MainSource>
        <Config Condition="'$(Config)'==''">Release</Config><Platform Condition="'$(Platform)'==''">Win32</Platform></PropertyGroup>
      <PropertyGroup Condition="'$(Config)'=='Base' or '$(Base)'!=''"><Base>true</Base></PropertyGroup>
      <PropertyGroup Condition="'$(Config)'=='Release' or '$(Cfg_1)'!=''"><Cfg_1>true</Cfg_1><Base>true</Base></PropertyGroup>
      <PropertyGroup Condition="'$(Config)'=='Debug' or '$(Cfg_2)'!=''"><Cfg_2>true</Cfg_2><Base>true</Base></PropertyGroup>
      <PropertyGroup Condition="'$(Base)'!=''"><DCC_Define>ONE;$(DCC_Define)</DCC_Define>
        <DCC_UnitSearchPath>..\lib;$(DCC_UnitSearchPath)</DCC_UnitSearchPath>
        <DCC_Namespace>System;Vcl;$(DCC_Namespace)</DCC_Namespace><DCC_ExeOutput>bin\$(Platform)\$(Config)</DCC_ExeOutput></PropertyGroup>
      <PropertyGroup Condition="'$(Cfg_2)'!=''"><DCC_Define>DEBUG;$(DCC_Define)</DCC_Define></PropertyGroup>
      <ItemGroup><DCCReference Include="vcl.dcp"/><DCCReference Include="Main.pas"><Form>Form1</Form></DCCReference>
        <BuildConfiguration Include="Base"/><BuildConfiguration Include="Release"/><BuildConfiguration Include="Debug"/></ItemGroup>
      <ProjectExtensions><BorlandProject><Platforms><Platform value="Win32">True</Platform><Platform value="Win64">False</Platform>
        </Platforms></BorlandProject></ProjectExtensions></Project>"#;

    #[test]
    fn build_projects_have_configurations() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("App.dproj");
        fs::write(&path, PROJECT)?;
        fs::write(
            directory.path().join("App.dpr"),
            "program App; uses Main in 'main.pas', Extra in 'Extra.pas'; begin end.",
        )?;
        let project = DelphiProjectFile::read(&path)?;
        assert_eq!(project.compiler_version, Some(350));
        assert_eq!(project.configurations, ["Release", "Debug"]);
        assert_eq!(project.default_configuration, "Release");
        assert_eq!(project.platforms, ["Win32"]);
        assert_eq!(project.required_packages, ["vcl"]);
        let files: Vec<&str> = project
            .references
            .iter()
            .map(|reference| reference.file.as_str())
            .collect();
        assert_eq!(files, ["Main.pas", "Extra.pas"]);
        let options = project.options("Debug", "Win32", &[], &[]);
        assert_eq!(options.defines, ["DEBUG", "ONE"]);
        assert_eq!(options.unit_paths, ["..\\lib"]);
        assert_eq!(options.executable_directory, "bin\\Win32\\Debug");
        assert_eq!(
            project.options("Release", "Win32", &[], &[]).defines,
            ["ONE"]
        );
        fs::write(&path, "<Project><PropertyGroup>")?;
        assert!(DelphiProjectFile::read(&path).is_err());
        Ok(())
    }

    #[test]
    fn projects_of_old_versions_are_read() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("Old.dpr");
        fs::write(&path, "library Old; uses A in 'a.pas'; begin end.")?;
        fs::write(
            path.with_extension("dof"),
            "[Directories]\r\nSearchPath=$(DELPHI)\\Lib;..\\x\r\nConditionals=A;B\r\n\
             [Compiler]\r\nUnitAliases=WinTypes=Windows;\r\n",
        )?;
        fs::write(
            path.with_extension("cfg"),
            "-$A8\r\n-U\"..\\x;..\\y\"\r\n-DB;C\r\n-cg\r\n",
        )?;
        let project = DelphiProjectFile::read(&path)?;
        let options = project.options("", "", &[], &[]);
        assert_eq!(options.unit_paths, ["$(DELPHI)\\Lib", "..\\x", "..\\y"]);
        assert_eq!(options.defines, ["A", "B", "C"]);
        assert_eq!(
            options.unit_aliases,
            [("WinTypes".to_owned(), "Windows".to_owned())]
        );
        assert!(options.is_library);
        let borland = directory.path().join("New.bdsproj");
        fs::write(
            &borland,
            r#"<BorlandProject><Delphi.Personality><Source><Source Name="MainSource">Old.dpr</Source></Source>
            <Directories><Directories Name="Conditionals">X</Directories></Directories></Delphi.Personality></BorlandProject>"#,
        )?;
        let project = DelphiProjectFile::read(&borland)?;
        assert_eq!(project.options("", "", &[], &[]).defines, ["X"]);
        assert_eq!(project.references.len(), 1);
        Ok(())
    }

    #[test]
    fn project_groups_list_projects() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let group = directory.path().join("all.groupproj");
        fs::write(
            &group,
            r#"<Project><ItemGroup><Projects Include="a\A.dproj"><Dependencies/></Projects></ItemGroup></Project>"#,
        )?;
        assert_eq!(
            read_project_group(&group)?,
            [directory.path().join("a").join("A.dproj")]
        );
        let old = directory.path().join("all.bpg");
        fs::write(
            &old,
            "PROJECTS = a.exe b.bpl\r\na.exe: a.dpr\r\n  $(DCC)\r\nb.bpl: x\\b.dpk\r\n",
        )?;
        assert_eq!(read_project_group(&old)?.len(), 2);
        let lazarus = directory.path().join("all.lpg");
        fs::write(
            &lazarus,
            r#"<CONFIG><ProjectGroup FileVersion="1"><Targets Count="1">
               <Target0 FileName="a/a.lpi"/></Targets></ProjectGroup></CONFIG>"#,
        )?;
        assert_eq!(
            read_project_group(&lazarus)?,
            [directory.path().join("a").join("a.lpi")]
        );
        Ok(())
    }
}
