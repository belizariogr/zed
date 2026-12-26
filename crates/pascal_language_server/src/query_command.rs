//! `pascal-language-server query`: a development tool which answers questions about positions in
//! source files, to compare the answers with those of other tools, and which resolves whole programs
//! to find identifiers that are not understood.

use std::{
    io::{BufRead, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use anyhow::{Context as _, Result, bail};
use pascal_language_server::{
    project::{
        model::ProjectModel,
        settings::{ServerSettings, SystemEnvironment},
    },
    semantics::{Access, DeclarationRef, Definition, Receiver, Resolution, Semantics, builtin},
    syntax::{
        ParsedUnit,
        ast::{DeclarationKind, ExpressionKind, ParseDepth},
        token::{FileIndex, FileRange, TokenIndex, TokenKind},
    },
    text::SourceText,
    workspace::{UnitKey, Workspace},
};
use rayon::prelude::*;
use serde_json::{Value, json};

pub const USAGE: &str = "\
query <config.json> [options]
  Reads questions such as {\"id\": 1, \"kind\": \"declaration\", \"file\": ..., \"line\": 1, \"col\": 1}, one
  per line, from the standard input. The configuration names a project and its build mode.
  --unresolved <unit>  list the unknown identifiers in everything the unit needs instead
  --timing <unit>      resolve everything the unit needs and print how long it takes
  --references <list>  print what every identifier refers to, for the units named in the list";

/// Nested expressions and classes need more than the usual stack.
const STACK_SIZE: usize = 32 << 20;

enum Mode {
    Questions,
    Unresolved(PathBuf),
    Timing(PathBuf),
    References(PathBuf),
}

pub fn run(mut arguments: impl Iterator<Item = String>) -> Result<()> {
    let mut configuration = None;
    let mut mode = Mode::Questions;
    while let Some(argument) = arguments.next() {
        let mut value = || {
            arguments
                .next()
                .with_context(|| format!("{argument} needs a value"))
        };
        match argument.as_str() {
            "--unresolved" => mode = Mode::Unresolved(std::path::absolute(value()?)?),
            "--timing" => mode = Mode::Timing(std::path::absolute(value()?)?),
            "--references" => mode = Mode::References(PathBuf::from(value()?)),
            _ if argument.starts_with('-') => bail!("unknown option {argument}\n{USAGE}"),
            _ => configuration = Some(PathBuf::from(argument)),
        }
    }
    let configuration = std::fs::read_to_string(configuration.context(USAGE)?)?;
    let workspace = load_workspace(&serde_json::from_str(&configuration)?);
    let pool = rayon::ThreadPoolBuilder::new()
        .stack_size(STACK_SIZE)
        .build()?;
    pool.install(|| match mode {
        Mode::Questions => answer_questions(&workspace),
        Mode::Unresolved(unit) => print_unresolved(&workspace, &unit),
        Mode::Timing(unit) => print_timing(&workspace, &unit),
        Mode::References(list) => print_references(&workspace, &list),
    })
}

fn load_workspace(configuration: &Value) -> Workspace {
    let text = |value: &Value| value.as_str().map(str::to_owned);
    let project = &configuration["project"];
    let settings = ServerSettings {
        lazarus_directory: text(&configuration["lazarus_dir"]),
        fpc_source_directory: text(&configuration["fpc"]["source_dir"]),
        widget_set: text(&configuration["widgetset"]),
        project_file: text(&project["file"]),
        build_mode: text(&project["build_mode"]),
        ..ServerSettings::default()
    };
    let roots = project["base_dir"].as_str().map(PathBuf::from);
    Workspace::new(ProjectModel::load(
        settings,
        roots.into_iter().collect(),
        SystemEnvironment::current(),
    ))
}

fn answer_questions(workspace: &Workspace) -> Result<()> {
    let mut questions: Vec<Value> = Vec::new();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        if !line.trim().is_empty() {
            questions.push(serde_json::from_str(&line)?);
        }
    }
    let answers: Vec<String> = questions
        .par_iter()
        .map(|question| {
            let mut answer = answer(workspace, question)
                .unwrap_or_else(|error| json!({"ok": false, "error": format!("{error:#}")}));
            answer["id"] = question["id"].clone();
            answer.to_string()
        })
        .collect();
    let mut output = std::io::stdout().lock();
    for answer in answers {
        writeln!(output, "{answer}")?;
    }
    Ok(())
}

/// A position in a file, seen from the unit that includes it.
struct Place<'a> {
    workspace: &'a Workspace,
    unit: UnitKey,
    tree: Arc<ParsedUnit>,
    token: TokenIndex,
}

fn answer(workspace: &Workspace, question: &Value) -> Result<Value> {
    let file = question["file"].as_str().context("no file")?;
    let line = question["line"].as_u64().context("no line")? as usize - 1;
    let column = question["col"].as_u64().context("no column")? as usize - 1;
    let main = question["main"].as_str().unwrap_or(file);
    let (unit, mut index) = workspace
        .unit_for_file(Path::new(main))
        .first()
        .copied()
        .context("no unit")?;
    let tree = workspace.parsed(unit, ParseDepth::Full);
    if main != file {
        index = tree
            .files
            .iter()
            .position(|known| known.path == Path::new(file))
            .map(|position| FileIndex(position as u16))
            .context("the unit does not include the file")?;
    }
    let source_file = tree.files.get(index.0 as usize).context("no such file")?;
    let source = workspace.source_of(source_file);
    let offset = offset_of(&source, line, column);

    let semantics = Semantics::new(workspace);
    let kind = question["kind"].as_str().context("no kind")?;
    let token = semantics
        .token_at(unit, index, offset as u32)
        .context("no token in active code")?;
    let place = Place {
        workspace,
        unit,
        tree,
        token,
    };
    match kind {
        "declaration" => answer_declaration(&semantics, &place),
        "smarthint" => {
            let reference = semantics
                .reference_at(unit, token)?
                .context("not resolved")?;
            Ok(json!({"ok": true, "hint": semantics.render_definition_of(reference.definition)}))
        }
        "exprtype" => answer_type(&semantics, &place),
        "completion" => answer_completion(&semantics, &place),
        "jump" => {
            let reference = semantics
                .reference_at(unit, token)?
                .context("not resolved")?;
            let declaration = reference
                .definition
                .declaration()
                .context("not a declaration")?;
            let target = if reference.access == Access::Implementation {
                Some(declaration)
            } else {
                semantics.body_of(declaration)
            };
            declared_at(&semantics, workspace, target.context("no counterpart")?)
        }
        other => bail!("unknown kind {other}"),
    }
}

/// Other tools count the bytes of the file on disk.
fn offset_of(source: &SourceText, line: usize, column: usize) -> usize {
    let start = source.line_index.line_start(line);
    let text = source.line_index.line_text(&source.text, line);
    if source.encoding == encoding_rs::UTF_8 {
        return start + column;
    }
    start
        + text
            .char_indices()
            .nth(column)
            .map_or(text.len(), |(offset, _)| offset)
}

fn position_json(workspace: &Workspace, tree: &ParsedUnit, range: FileRange) -> Result<Value> {
    let file = tree.files.get(range.file.0 as usize).context("no file")?;
    let source = workspace.source_of(file);
    let offset = range.start as usize;
    let line = source.line_index.line(offset);
    let start = source.line_index.line_start(line);
    let column = if source.encoding == encoding_rs::UTF_8 {
        offset - start
    } else {
        source
            .text
            .get(start..offset)
            .map_or(0, |text| text.chars().count())
    };
    Ok(json!({"ok": true, "file": file.path, "line": line + 1, "col": column + 1}))
}

fn declared_at(
    semantics: &Semantics,
    workspace: &Workspace,
    declaration: DeclarationRef,
) -> Result<Value> {
    let found = semantics
        .declaration(declaration)
        .context("the declaration is missing")?;
    token_position(semantics, workspace, declaration.unit, found.name_token)
}

fn token_position(
    semantics: &Semantics,
    workspace: &Workspace,
    unit: UnitKey,
    token: TokenIndex,
) -> Result<Value> {
    let tree = semantics.tree(unit);
    let token = tree.token(token).context("no token")?;
    let mut position = position_json(workspace, tree, token.range())?;
    if token.from_macro {
        position["macro"] = json!(true);
    }
    Ok(position)
}

/// Follows the conventions of the CodeTools of Lazarus for `Self`, `Result` and names of units.
fn answer_declaration(semantics: &Semantics, place: &Place) -> Result<Value> {
    let reference = semantics
        .reference_at(place.unit, place.token)?
        .context("not resolved")?;
    let workspace = place.workspace;
    match reference.definition {
        Definition::Declaration(declaration) => {
            let mut answer = declared_at(semantics, workspace, declaration)?;
            // Both headers of a routine, and both declarations of a class, are good answers.
            let other =
                forward_of(semantics, declaration).or_else(|| semantics.body_of(declaration));
            if let Some(other) = other {
                answer["alternative"] = declared_at(semantics, workspace, other)?;
            }
            Ok(answer)
        }
        Definition::Unit(unit) => {
            let uses = |tree: &ParsedUnit| {
                tree.interface
                    .iter()
                    .chain(&tree.implementation)
                    .flat_map(|section| &section.uses)
                    .flat_map(|clause| &clause.units)
                    .map(|used| used.name.parts.clone())
                    .collect::<Vec<_>>()
            };
            let clauses = uses(&place.tree);
            if reference.access == Access::Declaration {
                return token_position(semantics, workspace, place.unit, place.token);
            }
            if let Some(parts) = clauses.iter().find(|parts| parts.contains(&place.token)) {
                if parts.last() != Some(&place.token) {
                    return token_position(semantics, workspace, place.unit, place.token);
                }
                return Ok(json!({
                    "ok": true, "file": workspace.unit_path(unit), "line": 1, "col": 1,
                }));
            }
            for parts in clauses.iter().rev() {
                let target = parts.first().context("empty name")?;
                let resolved = semantics.reference_at(place.unit, *target)?;
                if resolved.is_some_and(|resolved| resolved.definition == reference.definition) {
                    return token_position(semantics, workspace, place.unit, *target);
                }
            }
            Ok(json!({"ok": true, "file": workspace.unit_path(unit), "line": 1, "col": 1}))
        }
        Definition::Builtin(builtin) => {
            Ok(json!({"ok": false, "error": "builtin", "builtin": builtin.name}))
        }
        Definition::Result(routine) => {
            let has_result = |routine: &DeclarationRef| {
                semantics
                    .routine(*routine)
                    .is_some_and(|routine| routine.result.is_some())
            };
            let routine = semantics
                .body_of(routine)
                .filter(has_result)
                .unwrap_or(routine);
            let result = semantics
                .routine(routine)
                .and_then(|found| found.result)
                .context("no result type")?;
            let tree = semantics.tree(routine.unit);
            let start = tree.types.get(result).context("no type")?.span.start;
            token_position(semantics, workspace, routine.unit, start)
        }
        Definition::SelfInstance(ty) => declared_at(semantics, workspace, ty),
    }
}

/// `TFoo = class;` in front of the declaration.
fn forward_of(semantics: &Semantics, declaration: DeclarationRef) -> Option<DeclarationRef> {
    let found = semantics.declaration(declaration)?;
    if !matches!(found.kind, DeclarationKind::Type(_)) {
        return None;
    }
    semantics
        .tree(declaration.unit)
        .declarations
        .iter()
        .take(declaration.id.0 as usize)
        .filter(|(_, other)| other.name == found.name && other.parent == found.parent)
        .map(|(id, _)| DeclarationRef::new(declaration.unit, id))
        .find(|other| semantics.main_declaration(*other) == declaration)
}

fn answer_type(semantics: &Semantics, place: &Place) -> Result<Value> {
    let resolution = semantics
        .resolution_at(place.unit, place.token)?
        .context("not resolved")?;
    let tree = semantics.tree(place.unit);
    let expression = tree
        .expressions
        .iter()
        .filter(|(_, expression)| match expression.kind {
            ExpressionKind::Name(_) => expression.span.start == place.token,
            ExpressionKind::Member { name_token, .. } => name_token == place.token,
            _ => false,
        })
        .map(|(id, _)| id)
        .last();
    let ty = match expression.and_then(|id| resolution.expression(id)) {
        Some(info) => info.ty.clone(),
        None => {
            let declaration = resolution
                .definition(place.token)
                .and_then(|definition| definition.declaration())
                .context("no type")?;
            semantics.declared_type(declaration)
        }
    };
    let base = semantics.base_type(&ty);
    Ok(json!({
        "ok": !ty.is_unknown(),
        "type": semantics.render_type(&ty),
        "base": semantics.render_type(&base),
    }))
}

fn answer_completion(semantics: &Semantics, place: &Place) -> Result<Value> {
    let position = semantics.position(place.unit, place.token)?;
    let names: Vec<String> = match &position.receiver {
        Some(Receiver::Value(ty) | Receiver::Type(ty)) => semantics
            .members_of(ty, &position.scope)?
            .iter()
            .map(|member| semantics.spelled_name(member.declaration))
            .collect(),
        Some(Receiver::Unit(Some(unit))) => semantics
            .unit_members(*unit)?
            .iter()
            .map(|member| semantics.spelled_name(*member))
            .collect(),
        Some(Receiver::Unit(None) | Receiver::Namespace(_)) => bail!("a namespace"),
        None => bail!("nothing in front of the position"),
    };
    Ok(json!({"ok": true, "names": names}))
}

fn program_units(workspace: &Workspace, file: &Path) -> Result<Arc<[UnitKey]>> {
    let (unit, _) = workspace
        .unit_for_file(file)
        .first()
        .copied()
        .context("no unit")?;
    Ok(workspace.program_units(unit)?)
}

fn resolve_all(
    workspace: &Workspace,
    units: &[UnitKey],
) -> Result<Vec<(UnitKey, Vec<Arc<Resolution>>)>> {
    units
        .par_iter()
        .map(|unit| {
            let semantics = Semantics::new(workspace);
            Ok((*unit, semantics.resolutions(*unit)?))
        })
        .collect()
}

fn print_timing(workspace: &Workspace, file: &Path) -> Result<()> {
    let start = Instant::now();
    let units = program_units(workspace, file)?;
    println!("{} units loaded in {:?}", units.len(), start.elapsed());
    for run in ["first", "second"] {
        let start = Instant::now();
        let resolutions = resolve_all(workspace, &units)?;
        let all = || resolutions.iter().flat_map(|(_, parts)| parts);
        println!(
            "{run} run: {:?}, {} references, {} unresolved, {} expressions",
            start.elapsed(),
            all().map(|part| part.references.len()).sum::<usize>(),
            all().map(|part| part.unresolved.len()).sum::<usize>(),
            all().map(|part| part.expressions.len()).sum::<usize>(),
        );
    }
    Ok(())
}

fn print_unresolved(workspace: &Workspace, file: &Path) -> Result<()> {
    let units = program_units(workspace, file)?;
    let mut output = std::io::stdout().lock();
    for (unit, parts) in resolve_all(workspace, &units)? {
        let semantics = Semantics::new(workspace);
        let tree = semantics.tree(unit);
        for part in &parts {
            for unresolved in &part.unresolved {
                let Some(token) = tree.token(unresolved.token) else {
                    continue;
                };
                if token.kind != TokenKind::Identifier || builtin(token.name).is_some() {
                    continue;
                }
                let position = position_json(workspace, tree, token.range())?;
                writeln!(
                    output,
                    "{}:{}:{}: {} {}",
                    position["file"].as_str().unwrap_or_default(),
                    position["line"],
                    position["col"],
                    if unresolved.is_certain {
                        "unknown"
                    } else {
                        "unsure"
                    },
                    tree.token_text(unresolved.token),
                )?;
            }
        }
    }
    Ok(())
}

/// Prints tab separated lines: the file, line and column of an identifier, how it was understood,
/// and the places of the declarations it refers to as pairs of file name and line.
fn print_references(workspace: &Workspace, list: &Path) -> Result<()> {
    let list = std::fs::read_to_string(list)?;
    let files: Vec<&str> = list.lines().filter(|line| !line.is_empty()).collect();
    let texts = files
        .par_iter()
        .map(|file| references_of(workspace, Path::new(file)).with_context(|| format!("in {file}")))
        .collect::<Result<Vec<String>>>()?;
    let mut output = std::io::stdout().lock();
    for text in texts {
        output.write_all(text.as_bytes())?;
    }
    Ok(())
}

fn references_of(workspace: &Workspace, file: &Path) -> Result<String> {
    let Some((unit, _)) = workspace.unit_for_file(file).first().copied() else {
        return Ok(String::new());
    };
    let semantics = Semantics::new(workspace);
    let tree = semantics.tree(unit);
    let mut text = String::new();
    let mut print = |token: TokenIndex, kind: &str, targets: &[DeclarationRef]| -> Result<()> {
        let Some(found) = tree.token(token).filter(|found| !found.from_macro) else {
            return Ok(());
        };
        let place = position_json(workspace, tree, found.range())?;
        text.push_str(place["file"].as_str().unwrap_or_default());
        text.push_str(&format!(
            "\t{}\t{}\t{}\t{kind}",
            place["line"],
            place["col"],
            tree.token_text(token)
        ));
        for target in targets {
            let place = declared_at(&semantics, workspace, *target)?;
            let path = Path::new(place["file"].as_str().unwrap_or_default());
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            text.push_str(&format!("\t{name}\t{}", place["line"]));
        }
        text.push('\n');
        Ok(())
    };
    for part in semantics.resolutions(unit)? {
        for (token, reference) in &part.references {
            match reference.definition {
                Definition::Declaration(declaration) => {
                    let targets: Vec<DeclarationRef> = [declaration]
                        .into_iter()
                        .chain(semantics.body_of(declaration))
                        .chain(forward_of(&semantics, declaration))
                        .collect();
                    let kind = match reference.access {
                        Access::Declaration | Access::Implementation => "declared",
                        _ => "declaration",
                    };
                    print(*token, kind, &targets)?;
                }
                Definition::Unit(_) => print(*token, "unit", &[])?,
                Definition::Builtin(_) => print(*token, "builtin", &[])?,
                Definition::Result(_) => print(*token, "result", &[])?,
                Definition::SelfInstance(_) => print(*token, "self", &[])?,
            }
        }
        for unresolved in &part.unresolved {
            let kind = if unresolved.is_certain {
                "unknown"
            } else {
                "unsure"
            };
            print(unresolved.token, kind, &[])?;
        }
    }
    Ok(text)
}
