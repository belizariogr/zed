//! `pascal-language-server workspace`: a development tool which measures how long it takes to load a
//! project, to search it and to react to edits, and checks the consistency of parse results.

use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail};
use lsp_types::{Position, Range, TextDocumentContentChangeEvent};
use pascal_language_server::{
    project::{
        files::{normalize_path, parent_directory},
        model::ProjectModel,
        settings::{ServerSettings, SystemEnvironment},
    },
    syntax::{
        Name,
        ast::{self, ParseDepth},
        token,
    },
    workspace::{Dependencies, SearchScope, UnitKey, Workspace, WorkspaceHost},
};

pub const USAGE: &str = "\
workspace [options] <main program or unit>
  --root <dir>       the workspace root, by default the directory of the file
  --edit <file>      type into this file, by default the largest unit of the workspace
  --word <name>      search for this identifier, by default Create
  --threads <n>";

struct Arguments {
    file: PathBuf,
    root: Option<PathBuf>,
    edit: Option<PathBuf>,
    word: String,
}

fn parse_arguments(mut arguments: impl Iterator<Item = String>) -> Result<Arguments> {
    let mut file = None;
    let mut root = None;
    let mut edit = None;
    let mut word = "Create".to_owned();
    while let Some(argument) = arguments.next() {
        let mut value = || {
            arguments
                .next()
                .with_context(|| format!("{argument} needs a value"))
        };
        match argument.as_str() {
            "--root" => root = Some(std::path::absolute(value()?)?),
            "--edit" => edit = Some(std::path::absolute(value()?)?),
            "--word" => word = value()?,
            "--threads" => rayon::ThreadPoolBuilder::new()
                .num_threads(value()?.parse()?)
                .build_global()?,
            _ if argument.starts_with('-') => bail!("unknown option {argument}\n{USAGE}"),
            _ => file = Some(normalize_path(&std::path::absolute(&argument)?)),
        }
    }
    Ok(Arguments {
        file: file.context(USAGE)?,
        root,
        edit,
        word,
    })
}

fn measure<Output>(what: &str, action: impl FnOnce() -> Output) -> Output {
    let start = Instant::now();
    let output = action();
    print_time(what, start.elapsed());
    output
}

fn print_time(what: &str, duration: Duration) {
    println!("{:>10.3} ms  {what}", duration.as_secs_f64() * 1000.0);
}

fn print_memory(what: &str) {
    let resident = std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|text| text.split(' ').nth(1)?.parse::<usize>().ok());
    if let Some(pages) = resident {
        println!("{:>10} MB  resident {what}", pages * 4096 / (1 << 20));
    }
}

pub fn run(arguments: impl Iterator<Item = String>) -> Result<()> {
    let arguments = parse_arguments(arguments)?;
    let root = arguments
        .root
        .clone()
        .unwrap_or_else(|| parent_directory(&arguments.file));
    let model = measure("load the project model", || {
        ProjectModel::load(
            ServerSettings::default(),
            vec![root],
            SystemEnvironment::current(),
        )
    });
    print_memory("with the model");
    let host = WorkspaceHost::new(Workspace::new(model));
    let main = {
        let workspace = host.read();
        let unit = workspace.unit_for_file(&arguments.file);
        unit.first().context("no unit")?.0
    };
    measure_loading(&host.read(), main)?;
    measure_searches(&host.read(), main, &arguments.word)?;
    check_depths(&host.read(), main)?;
    let edited = match arguments.edit {
        Some(file) => file,
        None => largest_unit(&host.read())?,
    };
    measure_edits(&host, main, edited)?;
    print_memory("at the end");
    Ok(())
}

fn measure_loading(workspace: &Workspace, main: UnitKey) -> Result<()> {
    let closure = measure("load the interface closure", || workspace.closure(main))?;
    println!("{:>10} units", closure.len());
    print_memory("with the interfaces");
    measure("interface closure, cached", || workspace.closure(main))?;
    measure("used and implicit units of all, cached", || {
        for unit in closure.iter() {
            workspace.used_units(*unit, ParseDepth::Interface);
            workspace.implicit_units(*unit);
        }
    });
    measure("trees of all, cached", || {
        for unit in closure.iter() {
            workspace.parsed(*unit, ParseDepth::Interface);
        }
    });
    print_tree_sizes(workspace, &closure);
    let program = measure("load the whole program", || workspace.program_units(main))?;
    println!("{:>10} units", program.len());
    measure("units of the program, cached", || {
        workspace.program_units(main)
    })?;
    for state in ["first", "again"] {
        measure(&format!("whole trees of the program, {state}"), || {
            workspace.parallel_map(&program, |unit| {
                Ok(workspace.parsed(*unit, ParseDepth::Full).tokens.len())
            })
        })?;
        println!("{:>10} MB  of them kept", workspace.full_tree_size() >> 20);
    }
    print_memory("with the program");
    Ok(())
}

fn print_tree_sizes(workspace: &Workspace, units: &[UnitKey]) {
    fn add<T>(total: &mut usize, count: usize) {
        *total += count * size_of::<T>();
    }

    let mut sizes = [0; 8];
    let mut seen = std::collections::HashSet::new();
    for unit in units {
        let parsed = workspace.parsed(*unit, ParseDepth::Interface);
        for file in &parsed.files {
            if seen.insert(file.path.clone()) {
                add::<u8>(&mut sizes[0], file.text.len());
            }
        }
        add::<ast::Comment>(&mut sizes[2], parsed.comments.len());
        add::<ast::Directive>(&mut sizes[3], parsed.directives.len());
        add::<token::Token>(&mut sizes[1], parsed.tokens.len());
        add::<ast::Declaration>(&mut sizes[4], parsed.declarations.len());
        add::<ast::TypeNode>(&mut sizes[5], parsed.types.len());
        add::<ast::Expression>(&mut sizes[6], parsed.expressions.len());
        add::<ast::Statement>(&mut sizes[7], parsed.statements.len());
    }
    println!(
        "            KB: {:?} (text, tokens, comments, directives, declarations, types, \
         expressions, statements)",
        sizes.map(|size| size >> 10)
    );
}

fn measure_searches(workspace: &Workspace, main: UnitKey, word: &str) -> Result<()> {
    let units = measure("units of the workspace", || workspace.workspace_units())?;
    println!("{:>10} units", units.len());
    let name = Name::new(word);
    for scope in [SearchScope::Workspace, SearchScope::Program(main)] {
        for state in ["first", "cached"] {
            let found = measure(
                &format!("units containing {word} in {scope:?}, {state}"),
                || workspace.units_containing(&[name], scope),
            )?;
            println!("{:>10} units", found.len());
        }
    }
    for state in ["first", "cached"] {
        let found = measure(&format!("search for the symbol {word}, {state}"), || {
            workspace.search_symbols(word, 100)
        })?;
        println!("{:>10} symbols", found.len());
    }
    for state in ["first", "cached"] {
        let found = measure(&format!("visible symbols called {word}, {state}"), || {
            workspace.visible_symbols(main, name)
        })?;
        println!("{:>10} symbols", found.len());
    }
    let names = workspace.visible_unit_names(main)?;
    println!("{:>10} visible units", names.len());
    let system = workspace.resolve_unit(main, "SysUtils", None);
    if let Some(unit) = system {
        for state in ["first", "cached"] {
            let users = measure(&format!("units using SysUtils, {state}"), || {
                workspace.units_using(unit, SearchScope::Workspace)
            })?;
            println!("{:>10} units", users.len());
        }
    }
    println!(
        "{:>10} MB  trees of whole units",
        workspace.full_tree_size() >> 20
    );
    print_memory("after the searches");
    Ok(())
}

/// Ids and tokens of the interface have to be the same for both parse depths.
fn check_depths(workspace: &Workspace, main: UnitKey) -> Result<()> {
    let units = workspace.closure(main)?;
    let differences = workspace.parallel_map(&units, |unit| {
        let interface = workspace.parsed(*unit, ParseDepth::Interface);
        let revision = workspace.interface_revision();
        let full = workspace.parsed(*unit, ParseDepth::Full);
        let end = interface
            .interface
            .as_ref()
            .map_or(0, |section| section.span.end.0 as usize);
        let same_tokens = interface
            .tokens
            .iter()
            .take(end)
            .eq(full.tokens.iter().take(end));
        let same_declarations = interface
            .declarations
            .iter()
            .zip(full.declarations.iter())
            .all(|((_, left), (_, right))| left.name == right.name && left.span == right.span);
        let same_end = interface.interface.as_ref().map(|section| section.span)
            == full.interface.as_ref().map(|section| section.span);
        let is_same = same_tokens && same_declarations && same_end;
        Ok((!is_same).then(|| (workspace.unit_path(*unit), revision)))
    })?;
    let differences: Vec<_> = differences.into_iter().flatten().collect();
    println!("{:>10} units with different interfaces", differences.len());
    for (path, _) in differences {
        println!("            {}", path.display());
    }
    Ok(())
}

fn largest_unit(workspace: &Workspace) -> Result<PathBuf> {
    let units = workspace.workspace_units()?;
    let path = units
        .iter()
        .map(|unit| workspace.unit_path(*unit))
        .max_by_key(|path| std::fs::metadata(path).map_or(0, |metadata| metadata.len()))
        .context("no units")?;
    Ok(path.to_path_buf())
}

struct Expensive(#[allow(dead_code)] UnitKey);

fn measure_edits(host: &WorkspaceHost, main: UnitKey, file: PathBuf) -> Result<()> {
    let source = host.read().source(&file).context("the file is missing")?;
    println!(
        "            {}: {} bytes",
        file.display(),
        source.text.len()
    );
    host.update(|workspace| workspace.open_document(&file, 0, source.text.clone()));
    let (unit, others) = {
        let workspace = host.read();
        let unit = workspace.unit_for_file(&file).first().context("no unit")?.0;
        workspace.parsed(unit, ParseDepth::Full);
        (unit, workspace.closure(main)?)
    };
    let recomputed = |workspace: &Workspace| -> Result<usize> {
        let count = std::sync::atomic::AtomicUsize::new(0);
        for other in others.iter() {
            workspace.memoize(*other, Dependencies::Interfaces, || {
                count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(Expensive(*other))
            })?;
        }
        Ok(count.into_inner())
    };
    recomputed(&host.read())?;
    let end = source.text.rfind("end.").unwrap_or(source.text.len());
    let start = source.text.find("interface").unwrap_or(0) + "interface".len();
    for (what, offset, texts) in [
        ("behind the last body", end, ["{", "}", " "]),
        ("in the interface", start, [" const ", "x = 1", ";"]),
    ] {
        let mut position = source.position(offset);
        for text in texts {
            let begin = Instant::now();
            host.update(|workspace| {
                let change = TextDocumentContentChangeEvent {
                    range: Some(Range::new(position, position)),
                    range_length: None,
                    text: text.to_owned(),
                };
                workspace.change_document(&file, 1, &[change])
            });
            let edited = begin.elapsed();
            position = Position::new(position.line, position.character + text.len() as u32);
            let workspace = host.read();
            let parsed = workspace.parsed(unit, ParseDepth::Full);
            let elapsed = begin.elapsed();
            print_time(
                &format!(
                    "type {text:?} {what} ({:.3} ms to change the text), {} tokens",
                    edited.as_secs_f64() * 1000.0,
                    parsed.tokens.len(),
                ),
                elapsed,
            );
            let count = measure("ask for a value of each unit", || recomputed(&workspace))?;
            println!("{count:>10} values computed again");
        }
    }
    measure("look for changes on disk", || host.read().outdated_files());
    let text: Arc<str> = source.text.clone();
    host.update(|workspace| workspace.open_document(&file, 2, text));
    Ok(())
}
