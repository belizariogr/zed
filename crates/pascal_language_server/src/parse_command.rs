//! `pascal-language-server parse`: a development tool which parses files and prints the errors.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use anyhow::{Context as _, Result, bail};
use parking_lot::Mutex;
use pascal_language_server::{
    syntax::{
        Defines, Dialect, IncludeResolver, ParseOptions, ParsedUnit,
        ast::{CompilerMode, ParseDepth},
        dump, mode_from_name, parse_unit,
    },
    text::{LineIndex, decode},
};
use rayon::prelude::*;
use walkdir::WalkDir;

pub const USAGE: &str = "\
parse [options] <files and directories>
  -I<dir>          search include files in this directory (repeatable)
  -d<name>[:=v]    define a symbol
  -u<name>         undefine a symbol
  -M<mode>         compiler mode: fpc, objfpc, delphi, ...
  --delphi <n>     use the Delphi dialect, n is ten times the CompilerVersion (185, 360)
  --platform <p>   Delphi platform, Win32 by default, or Free Pascal target, x86_64-linux by default
  --interface      stop at the implementation keyword
  --dump           print the syntax trees
  --includes       parse .inc files on their own too
  --quiet          print the summary only
  --repeat <n>     parse everything n times, to measure the speed
  --threads <n>";

pub struct Arguments {
    paths: Vec<PathBuf>,
    pub include_directories: Vec<PathBuf>,
    pub options: ParseOptions,
    dump: bool,
    pub includes: bool,
    pub quiet: bool,
    repeat: usize,
    threads: Option<usize>,
}

impl Arguments {
    pub fn parse(arguments: impl Iterator<Item = String>) -> Result<Self> {
        let mut paths = Vec::new();
        let mut include_directories = Vec::new();
        let mut defines = Vec::new();
        let mut undefines = Vec::new();
        let mut mode = None;
        let mut delphi_version = None;
        let mut platform = None;
        let mut depth = ParseDepth::Full;
        let mut dump = false;
        let mut includes = false;
        let mut quiet = false;
        let mut repeat = 1;
        let mut threads = None;

        let mut arguments = arguments;
        while let Some(argument) = arguments.next() {
            let mut value = || {
                arguments
                    .next()
                    .with_context(|| format!("{argument} needs a value"))
            };
            match argument.as_str() {
                "--interface" => depth = ParseDepth::Interface,
                "--dump" => dump = true,
                "--includes" => includes = true,
                "--quiet" => quiet = true,
                "--delphi" => delphi_version = Some(value()?.parse()?),
                "--platform" => platform = Some(value()?),
                "--repeat" => repeat = value()?.parse()?,
                "--threads" => threads = Some(value()?.parse()?),
                _ => {
                    if let Some(directory) = argument.strip_prefix("-I") {
                        include_directories.push(PathBuf::from(directory));
                    } else if let Some(define) = argument.strip_prefix("-d") {
                        defines.push(define.to_string());
                    } else if let Some(name) = argument.strip_prefix("-u") {
                        undefines.push(name.to_string());
                    } else if let Some(name) = argument.strip_prefix("-M") {
                        mode = Some(name.to_string());
                    } else if argument.starts_with('-') {
                        bail!("unknown option {argument}\n{USAGE}");
                    } else {
                        paths.push(PathBuf::from(&argument));
                    }
                }
            }
        }
        if paths.is_empty() {
            bail!("{USAGE}");
        }

        let (dialect, mut symbols) = match delphi_version {
            Some(compiler_version) => (
                Dialect::Delphi { compiler_version },
                Defines::delphi(compiler_version, platform.as_deref().unwrap_or("Win32")),
            ),
            None => {
                let target = platform.as_deref().unwrap_or("x86_64-linux");
                let (cpu, os) = target
                    .split_once('-')
                    .context("the target has the form cpu-os")?;
                (Dialect::default(), Defines::free_pascal(30301, os, cpu))
            }
        };
        for define in defines {
            match define.split_once(":=") {
                Some((name, value)) => symbols.define_value(name, value),
                None => symbols.define(&define),
            }
        }
        for name in undefines {
            symbols.undefine(&name);
        }
        let default_mode = match dialect {
            Dialect::Delphi { .. } => dialect.default_mode(),
            Dialect::FreePascal { .. } => CompilerMode::ObjFpc,
        };
        let mode = match mode {
            Some(name) => mode_from_name(&name, dialect.default_mode())
                .with_context(|| format!("unknown mode {name}"))?,
            None => default_mode,
        };
        let mut options = ParseOptions::new(dialect, mode, Arc::new(symbols));
        options.depth = depth;
        Ok(Self {
            paths,
            include_directories,
            options,
            dump,
            includes,
            quiet,
            repeat,
            threads,
        })
    }

    /// All source files below the given paths.
    pub fn files(&self) -> Vec<PathBuf> {
        let mut files = Vec::new();
        for path in &self.paths {
            for entry in WalkDir::new(path) {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        eprintln!("{error}");
                        continue;
                    }
                };
                let extension = entry
                    .path()
                    .extension()
                    .map(|extension| extension.to_string_lossy().to_lowercase());
                let is_source = matches!(
                    extension.as_deref(),
                    Some("pas" | "pp" | "p" | "lpr" | "dpr" | "dpk")
                ) || (self.includes && extension.as_deref() == Some("inc"));
                if entry.file_type().is_file() && (is_source || entry.depth() == 0) {
                    files.push(entry.into_path());
                }
            }
        }
        files.sort();
        files
    }
}

/// Finds include files next to the including file and in the given directories, ignoring case.
#[derive(Default)]
pub struct DirectoryResolver {
    include_directories: Vec<PathBuf>,
    listings: Mutex<HashMap<PathBuf, Arc<HashMap<String, PathBuf>>>>,
    texts: Mutex<HashMap<PathBuf, Arc<OnceLock<Option<Arc<str>>>>>>,
}

impl DirectoryResolver {
    pub fn new(include_directories: Vec<PathBuf>) -> Self {
        Self {
            include_directories,
            ..Self::default()
        }
    }

    fn listing(&self, directory: &Path) -> Arc<HashMap<String, PathBuf>> {
        if let Some(listing) = self.listings.lock().get(directory) {
            return listing.clone();
        }
        let listing: HashMap<_, _> = std::fs::read_dir(directory)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| {
                let name = entry.file_name().to_string_lossy().to_lowercase();
                (name, entry.path())
            })
            .collect();
        let listing = Arc::new(listing);
        self.listings
            .lock()
            .insert(directory.to_path_buf(), listing.clone());
        listing
    }

    fn find_in(&self, directory: &Path, name: &str) -> Option<PathBuf> {
        let mut directory = directory.to_path_buf();
        let mut parts = name
            .split(['/', '\\'])
            .filter(|part| !part.is_empty())
            .peekable();
        while let Some(part) = parts.next() {
            match part {
                "." => {}
                ".." => {
                    directory = directory.parent()?.to_path_buf();
                }
                _ => {
                    let path = self
                        .listing(&directory)
                        .get(&part.to_lowercase())
                        .cloned()?;
                    if parts.peek().is_none() {
                        return path.is_file().then_some(path);
                    }
                    directory = path;
                }
            }
        }
        None
    }

    fn find(&self, including_file: &Path, name: &str) -> Option<PathBuf> {
        let own_directory = including_file.parent()?;
        std::iter::once(own_directory)
            .chain(self.include_directories.iter().map(PathBuf::as_path))
            .find_map(|directory| self.find_in(directory, name))
    }

    pub fn text(&self, path: &Path) -> Option<Arc<str>> {
        let slot = self
            .texts
            .lock()
            .entry(path.to_path_buf())
            .or_default()
            .clone();
        slot.get_or_init(|| std::fs::read(path).ok().map(|bytes| decode(&bytes).0))
            .clone()
    }
}

impl IncludeResolver for DirectoryResolver {
    fn resolve_include(&self, including_file: &Path, name: &str) -> Option<(PathBuf, Arc<str>)> {
        let path = self.find(including_file, name)?;
        let text = self.text(&path)?;
        Some((path, text))
    }

    fn resolve_resource(&self, including_file: &Path, name: &str) -> Option<PathBuf> {
        self.find(including_file, name)
    }
}

pub fn run(arguments: impl Iterator<Item = String>) -> Result<()> {
    let arguments = Arguments::parse(arguments)?;
    if let Some(threads) = arguments.threads {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build_global()?;
    }
    let files = arguments.files();

    let resolver = DirectoryResolver::new(arguments.include_directories.clone());
    let sources: Vec<_> = files
        .par_iter()
        .filter_map(|path| Some((path, resolver.text(path)?)))
        .collect();

    let parse = |(path, text): &(&PathBuf, Arc<str>)| {
        parse_unit(path, text.clone(), &arguments.options, &resolver)
    };
    // The include files are read by the first run.
    let mut units: Vec<ParsedUnit> = Vec::new();
    let bytes = AtomicU64::new(0);
    let mut seconds = f64::MAX;
    for _ in 0..arguments.repeat.max(1) {
        bytes.store(0, Ordering::Relaxed);
        let start = Instant::now();
        units = sources
            .par_iter()
            .map(|source| {
                let unit = parse(source);
                let length: usize = unit.files.iter().map(|file| file.text.len()).sum();
                bytes.fetch_add(length as u64, Ordering::Relaxed);
                unit
            })
            .collect();
        seconds = seconds.min(start.elapsed().as_secs_f64());
    }

    let mut error_count = 0;
    let mut files_with_errors = 0;
    for ((path, _), unit) in sources.iter().zip(&units) {
        if !unit.errors.is_empty() {
            files_with_errors += 1;
            error_count += unit.errors.len();
        }
        if !arguments.quiet {
            for error in &unit.errors {
                let file = unit.files.get(error.range.file.0 as usize);
                let (file_path, position) = match file {
                    Some(file) => (
                        file.path.as_path(),
                        LineIndex::new(&file.text).position(&file.text, error.range.start as usize),
                    ),
                    None => (path.as_path(), Default::default()),
                };
                println!(
                    "{}:{}:{}: {}",
                    file_path.display(),
                    position.line + 1,
                    position.character + 1,
                    error.message
                );
            }
        }
        if arguments.dump {
            println!("--- {}", path.display());
            print!("{}", dump::dump(unit));
        }
    }
    let megabytes = bytes.load(Ordering::Relaxed) as f64 / 1e6;
    println!(
        "{} files, {megabytes:.1} MB in {seconds:.2} s ({:.1} MB/s), {error_count} errors in \
         {files_with_errors} files",
        units.len(),
        megabytes / seconds,
    );
    Ok(())
}
