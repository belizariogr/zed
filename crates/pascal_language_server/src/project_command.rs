//! `pascal-language-server project`: a development tool which shows how a file or directory is
//! understood: toolchain, projects, search paths, and whether all used units can be found.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use anyhow::{Context as _, Result, bail};
use parking_lot::Mutex;
use pascal_language_server::{
    project::{
        context::{CompilationContext, UnitOrigin},
        files::{map_in_parallel, normalize_path, parent_directory},
        model::ProjectModel,
        projects::ProjectChoice,
        settings::{ServerSettings, SystemEnvironment},
        target::Target,
        tasks::{BuildAction, build_command, check_command, run_command},
    },
    syntax::{
        IncludeResolver, ParsedUnit,
        ast::{ParseDepth, SyntaxErrorKind, UsesKind},
        parse_unit,
    },
    text::decode,
};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::{Value, json};

pub const USAGE: &str = "\
project [options] <file or directory>
  --root <dir>       the workspace root, by default the directory (of the file)
  --settings <json>  the settings the editor would send
  --mode <name>      build mode or configuration of the project of the file
  --target <target>  x86_64-linux, win64, ...
  --resolve <unit>   where a unit is found when the file uses it (repeatable)
  --units            all units that can be used
  --files            for a directory: which project every Pascal file belongs to
  --closure          parse the file and everything it uses, and list what is missing
  --paths            only the search paths, one per line
  --check-library    parse the sources of all units installed with Free Pascal, and list what is
                     missing";

#[derive(Default)]
struct Arguments {
    path: PathBuf,
    root: Option<PathBuf>,
    settings: ServerSettings,
    choice: ProjectChoice,
    resolve: Vec<String>,
    units: bool,
    closure: bool,
    files: bool,
    paths: bool,
    check_library: bool,
}

impl Arguments {
    fn parse(mut arguments: impl Iterator<Item = String>) -> Result<Self> {
        let mut result = Self::default();
        let mut path = None;
        while let Some(argument) = arguments.next() {
            let mut value = || {
                arguments
                    .next()
                    .with_context(|| format!("{argument} needs a value"))
            };
            match argument.as_str() {
                "--root" => result.root = Some(PathBuf::from(value()?)),
                "--settings" => {
                    let settings = serde_json::from_str(&value()?)?;
                    let (settings, problems) = ServerSettings::from_json(&settings);
                    for problem in problems {
                        eprintln!("{problem}");
                    }
                    result.settings = settings;
                }
                "--mode" => result.choice.build_mode = Some(value()?),
                "--target" => {
                    let target = value()?;
                    result.choice.target = Some(
                        Target::parse(&target)
                            .with_context(|| format!("{target} is not the name of a target"))?,
                    );
                }
                "--resolve" => result.resolve.push(value()?),
                "--units" => result.units = true,
                "--closure" => result.closure = true,
                "--files" => result.files = true,
                "--paths" => result.paths = true,
                "--check-library" => result.check_library = true,
                _ if argument.starts_with('-') => bail!("unknown option {argument}\n{USAGE}"),
                _ => path = Some(std::path::absolute(&argument)?),
            }
        }
        result.path = path.with_context(|| USAGE.to_owned())?;
        Ok(result)
    }
}

pub fn run(arguments: impl Iterator<Item = String>) -> Result<()> {
    let arguments = Arguments::parse(arguments)?;
    let path = normalize_path(&arguments.path);
    let is_directory = path.is_dir();
    let root = match &arguments.root {
        Some(root) => std::path::absolute(root)?,
        None if is_directory => path.clone(),
        None => parent_directory(&path),
    };
    let start = Instant::now();
    let mut model = ProjectModel::load(
        arguments.settings.clone(),
        vec![root],
        SystemEnvironment::current(),
    );
    let load_time = start.elapsed();
    if is_directory && arguments.files {
        return print_files(&model);
    }
    if is_directory {
        let toolchain = model.toolchain();
        print_json(&json!({
            "load_milliseconds": load_time.as_millis() as u64,
            "toolchain": toolchain,
            "toolchain_problems": model.toolchain_problems(),
            "problems": model.problems(),
            "projects": model.summaries(),
            "workspace_units": model.workspace_files().units.len(),
        }))?;
        return Ok(());
    }

    let mut association = model.associate(&path);
    if arguments.choice != ProjectChoice::default() {
        let project = association
            .project
            .as_ref()
            .context("the file belongs to no project")?
            .file
            .clone();
        model.choose(&project, arguments.choice.clone());
        association = model.associate(&path);
    }
    let context = &association.context;
    let settings = &context.settings;
    if arguments.paths {
        for directory in &settings.unit_directories {
            println!("{}", directory.display());
        }
        return Ok(());
    }
    if arguments.check_library {
        return check_library(context);
    }
    if arguments.closure {
        let main_source = association
            .project
            .as_ref()
            .filter(|project| project.file == path)
            .and_then(|project| project.main_source.clone());
        return print_closure(&main_source.unwrap_or(path), context);
    }
    let resolved: Vec<Value> = arguments
        .resolve
        .iter()
        .map(|name| match context.resolve_unit(&path, name, None) {
            Some(unit) => json!({
                "unit": name,
                "file": unit.file,
                "origin": unit.origin,
                "context": unit.context.settings.name,
            }),
            None => json!({ "unit": name, "file": null }),
        })
        .collect();
    let units = arguments.units.then(|| {
        let start = Instant::now();
        let mut units: Vec<Value> = context
            .visible_units()
            .into_iter()
            .map(|unit| json!([unit.name, unit.file, unit.origin]))
            .collect();
        units.sort_by_key(|unit| unit.to_string().to_lowercase());
        eprintln!("{} units in {:?}", units.len(), start.elapsed());
        units
    });
    let project = association.project.as_ref().map(|project| {
        let command = |command: Result<_>| match command {
            Ok(command) => json!(command),
            Err(error) => json!(format!("{error:#}")),
        };
        json!({
            "file": project.file,
            "kind": project.kind,
            "name": project.name,
            "main_source": project.main_source,
            "build_mode": project.build_mode,
            "build_modes": project.build_modes,
            "platforms": project.platforms,
            "widget_set": project.widget_set,
            "units": project.units,
            "required_packages": project.required_packages,
            "executable": project.executable,
            "output_directory": project.output_directory,
            "run_parameters": project.run_parameters,
            "problems": project.problems,
            "build": command(build_command(project, model.toolchain(), BuildAction::Build)),
            "run": command(run_command(project)),
            "check": command(check_command(
                context,
                Some(project),
                model.toolchain(),
                &path,
                &std::env::temp_dir(),
            )),
        })
    });
    print_json(&json!({
        "load_milliseconds": load_time.as_millis() as u64,
        "reason": association.reason,
        "candidates": association
            .candidates
            .iter()
            .map(|candidate| json!([candidate.project.file, candidate.reason]))
            .collect::<Vec<_>>(),
        "project": project,
        "context": {
            "key": context.key,
            "name": settings.name,
            "target": settings.target.to_string(),
            "dialect": format!("{:?}", settings.dialect),
            "mode": format!("{:?}", settings.mode),
            "switches": settings
                .switches
                .iter_names()
                .map(|(name, _)| name)
                .collect::<Vec<_>>(),
            "defines": format!("{:?}", settings.defines),
            "base_directory": settings.base_directory,
            "unit_directories": settings.unit_directories,
            "include_directories": settings.include_directories,
            "unit_scopes": settings.unit_scopes,
            "packages": settings
                .packages
                .iter()
                .map(|package| json!([package.file.path, package.options.output_directory]))
                .collect::<Vec<_>>(),
            "missing_packages": settings.missing_packages,
            "dangling_units": settings.dangling_units.len(),
        },
        "resolved": resolved,
        "units": units,
    }))
}

fn print_files(model: &ProjectModel) -> Result<()> {
    let mut files: Vec<&PathBuf> = model.workspace_files().units.values().flatten().collect();
    files.sort();
    let start = Instant::now();
    let associations = map_in_parallel(&files, |file| model.associate(file));
    let elapsed = start.elapsed();
    let mut reasons: BTreeMap<String, usize> = BTreeMap::new();
    let mut lines = Vec::new();
    for (file, association) in files.iter().zip(&associations) {
        *reasons
            .entry(format!("{:?}", association.reason))
            .or_default() += 1;
        lines.push(json!([
            file,
            association.reason,
            association.project.as_ref().map(|project| &project.file),
            association.context.settings.name,
            association.candidates.len(),
        ]));
    }
    print_json(&json!({
        "milliseconds": elapsed.as_millis() as u64,
        "reasons": reasons,
        "files": lines,
    }))
}

fn print_json(value: &Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

type Texts = Mutex<FxHashMap<PathBuf, Option<Arc<str>>>>;

struct ContextIncludes<'a> {
    context: &'a CompilationContext,
    unit_file: &'a Path,
    texts: &'a Texts,
}

fn read(texts: &Texts, path: &Path) -> Option<Arc<str>> {
    if let Some(text) = texts.lock().get(path) {
        return text.clone();
    }
    let text = std::fs::read(path).ok().map(|bytes| decode(&bytes).0);
    texts.lock().insert(path.to_path_buf(), text.clone());
    text
}

impl IncludeResolver for ContextIncludes<'_> {
    fn resolve_include(&self, including_file: &Path, name: &str) -> Option<(PathBuf, Arc<str>)> {
        let path = self
            .context
            .find_include(self.unit_file, including_file, name)?;
        let text = read(self.texts, &path)?;
        Some((path, text))
    }

    fn resolve_resource(&self, _: &Path, name: &str) -> Option<PathBuf> {
        self.context.find_resource(self.unit_file, name)
    }
}

#[derive(Clone)]
struct Pending {
    file: PathBuf,
    context: Arc<CompilationContext>,
}

struct Visited {
    pending: Pending,
    /// The unit itself and its include files.
    files: Vec<PathBuf>,
    used: Vec<(String, Option<(Pending, UnitOrigin)>)>,
    errors: Vec<(SyntaxErrorKind, String)>,
}

fn used_units(unit: &ParsedUnit) -> Vec<(String, Option<String>)> {
    [&unit.interface, &unit.implementation]
        .into_iter()
        .flatten()
        .flat_map(|section| &section.uses)
        .filter(|clause| clause.kind != UsesKind::Requires)
        .flat_map(|clause| &clause.units)
        .map(|used| {
            let name: Vec<&str> = used
                .name
                .parts
                .iter()
                .map(|part| unit.token_text(*part).trim_start_matches('&'))
                .collect();
            let in_file = used
                .in_file
                .map(|token| unit.token_text(token).trim_matches('\'').to_owned());
            (name.join("."), in_file)
        })
        .collect()
}

fn visit(pending: &Pending, texts: &Texts) -> Visited {
    let Pending { file, context } = pending;
    let Some(text) = read(texts, file) else {
        return Visited {
            pending: pending.clone(),
            files: Vec::new(),
            used: Vec::new(),
            errors: vec![(
                SyntaxErrorKind::MissingInclude,
                "unreadable file".to_owned(),
            )],
        };
    };
    let includes = ContextIncludes {
        context,
        unit_file: file,
        texts,
    };
    let unit = parse_unit(
        file,
        text,
        &context.parse_options(ParseDepth::Full),
        &includes,
    );
    let name = file
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let implicit = context
        .implicit_units(&name, unit.mode, unit.switches)
        .into_iter()
        .map(|name| (name.to_owned(), None));
    let used = implicit
        .chain(used_units(&unit))
        .map(|(name, in_file)| {
            let resolved = context.resolve_unit(file, &name, in_file.as_deref());
            let resolved = resolved.map(|resolved| {
                (
                    Pending {
                        file: resolved.file,
                        context: resolved.context,
                    },
                    resolved.origin,
                )
            });
            (name, resolved)
        })
        .collect();
    Visited {
        pending: pending.clone(),
        files: unit.files.iter().map(|file| file.path.clone()).collect(),
        used,
        errors: unit
            .errors
            .iter()
            .map(|error| (error.kind, error.message.clone()))
            .collect(),
    }
}

fn print_closure(path: &Path, context: &Arc<CompilationContext>) -> Result<()> {
    let start = Instant::now();
    let texts = Texts::default();
    let mut seen = FxHashSet::default();
    let mut round = vec![Pending {
        file: path.to_path_buf(),
        context: context.clone(),
    }];
    seen.insert((path.to_path_buf(), context.key.clone()));
    let mut unresolved: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    let mut origins: BTreeMap<String, usize> = BTreeMap::new();
    let mut uncertain: BTreeMap<String, String> = BTreeMap::new();
    let mut contexts: BTreeMap<String, usize> = BTreeMap::new();
    let mut missing_includes = Vec::new();
    let mut directive_errors = Vec::new();
    let mut syntax_errors = Vec::new();
    let mut unit_count = 0;
    while !round.is_empty() {
        let visited = map_in_parallel(&round, |pending| visit(pending, &texts));
        round.clear();
        for unit in visited {
            unit_count += 1;
            *contexts
                .entry(unit.pending.context.settings.name.clone())
                .or_default() += 1;
            for (kind, message) in unit.errors {
                let text = format!("{}: {message}", unit.pending.file.display());
                match kind {
                    SyntaxErrorKind::MissingInclude => missing_includes.push(text),
                    SyntaxErrorKind::Directive => directive_errors.push(text),
                    SyntaxErrorKind::Syntax => syntax_errors.push(text),
                }
            }
            for (name, resolved) in unit.used {
                let Some((next, origin)) = resolved else {
                    unresolved
                        .entry(name)
                        .or_default()
                        .push(unit.pending.file.clone());
                    continue;
                };
                if seen.insert((next.file.clone(), next.context.key.clone())) {
                    *origins.entry(format!("{origin:?}")).or_default() += 1;
                    if !origin.is_found_by_compiler() || origin == UnitOrigin::ApproximateStandIn {
                        uncertain.insert(name, format!("{origin:?} {}", next.file.display()));
                    }
                    round.push(next);
                }
            }
        }
    }
    let files: FxHashSet<&PathBuf> = seen.iter().map(|(file, _)| file).collect();
    print_json(&json!({
        "milliseconds": start.elapsed().as_millis() as u64,
        "units": unit_count,
        "files": files.len(),
        "origins": origins,
        "contexts": contexts,
        "unresolved": unresolved,
        "uncertain": uncertain,
        "missing_includes": missing_includes,
        "directive_errors": directive_errors,
        "syntax_errors": syntax_errors,
    }))
}

/// Free Pascal's compiled units tell which units exist for the target.
fn check_library(context: &Arc<CompilationContext>) -> Result<()> {
    let sources = context
        .settings
        .free_pascal
        .as_ref()
        .context("the context does not use Free Pascal")?;
    let installation = context.installation();
    let mut names: Vec<&String> = sources.installed.units.keys().collect();
    names.sort();
    let texts = Texts::default();
    let results = map_in_parallel(&names, |name| {
        let unit = sources.unit(name, &installation.directories)?;
        let context = installation.free_pascal_context(&context.settings.target, &unit.file)?;
        let is_available = unit.is_available;
        let pending = Pending {
            file: unit.file,
            context,
        };
        Some((is_available, visit(&pending, &texts)))
    });
    let mut files = BTreeMap::new();
    let mut unmapped = Vec::new();
    let mut unavailable = Vec::new();
    let mut unresolved = Vec::new();
    let mut errors = Vec::new();
    for (name, result) in names.iter().zip(results) {
        let Some((is_available, unit)) = result else {
            unmapped.push(name);
            continue;
        };
        if !is_available {
            unavailable.push(name);
        }
        for (used, resolved) in unit.used {
            if resolved.is_none_or(|(_, origin)| !origin.is_found_by_compiler()) {
                unresolved.push(format!("{name}: {used}"));
            }
        }
        errors.extend(
            unit.errors
                .into_iter()
                .map(|(kind, message)| format!("{name}: {kind:?}: {message}")),
        );
        files.insert(name, unit.files);
    }
    print_json(&json!({
        "installed": names.len(),
        "unmapped": unmapped,
        "unavailable": unavailable,
        "unresolved": unresolved,
        "errors": errors,
        "files": files,
    }))
}
