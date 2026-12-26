//! `pascal-language-server fuzz`: a development tool which damages correct sources in the ways that
//! typing does, and checks that the parser keeps the rest of the file.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail};
use parking_lot::Mutex;
use pascal_language_server::syntax::{
    ParseOptions, ParsedUnit,
    ast::{
        ArenaId, DeclarationId, DeclarationKind, ParseDepth, Section, StatementKind, TypeKind,
    },
    dump::dump,
    lexer::{LexContext, LexItem, NameCache, Scanner},
    parse_unit,
    token::{FileIndex, TokenIndex},
    validation::validate,
};
use rayon::prelude::*;

use crate::parse_command::{Arguments, DirectoryResolver};

pub const USAGE: &str = "\
fuzz [options] <files and directories>
  accepts the options of parse, and
  --seed <n>       start of the random numbers
  --files <n>      size of the random sample of the files, 0 for all
  --mutations <n>  number of damaged versions of each file and kind
  --only <kind>    a single kind of damage
  --worst <n>      show this many of the worst results of each kind
  --below <n>      show the ones which keep less than n percent, 95 by default
  --information    print what correct files have outside of their tree";

struct Settings {
    seed: u64,
    files: usize,
    mutations: usize,
    only: Option<String>,
    worst: usize,
    below: f64,
    information: bool,
}

/// SplitMix64
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    fn below(&mut self, limit: usize) -> usize {
        (self.next() % limit.max(1) as u64) as usize
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> Option<&'a T> {
        items.get(self.below(items.len()))
    }
}

/// The replacement of a part of the source.
struct Mutation {
    start: usize,
    end: usize,
    text: String,
}

impl Mutation {
    fn apply(&self, text: &str) -> String {
        format!(
            "{}{}{}",
            text.get(..self.start).unwrap_or_default(),
            self.text,
            text.get(self.end..).unwrap_or_default()
        )
    }

    /// The part of a damaged source around the change.
    fn excerpt(&self, text: &str) -> String {
        let start = text.floor_char_boundary(self.start.saturating_sub(100));
        let end = text.ceil_char_boundary((self.end + 100).min(text.len()));
        format!(
            "{}<<<{}|||{}>>>{}",
            text.get(start..self.start).unwrap_or_default(),
            text.get(self.start..self.end).unwrap_or_default(),
            self.text,
            text.get(self.end..end).unwrap_or_default()
        )
    }
}

/// A declaration in the unit's own file.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Known {
    /// Position of the name.
    offset: usize,
    /// The names of the declaration and of everything around it.
    path: String,
}

/// What the undamaged version of a file contains.
struct Original {
    text: Arc<str>,
    /// Boundaries of all tokens, comments and directives.
    tokens: Vec<(usize, usize)>,
    declarations: Vec<Known>,
    /// Boundaries of the declarations at unit level.
    top_level: Vec<(usize, usize)>,
    /// Places where typing starts, by kind.
    statements: Vec<usize>,
    members: Vec<usize>,
    sections: Vec<usize>,
    parameters: Vec<usize>,
    used_units: Vec<usize>,
    expressions: Vec<usize>,
}

fn known_declarations(unit: &ParsedUnit) -> Vec<Known> {
    let mut paths: Vec<String> = Vec::with_capacity(unit.declarations.len());
    let mut known = Vec::new();
    for (_, declaration) in unit.declarations.iter() {
        let outer = declaration
            .parent
            .and_then(|parent| paths.get(parent.index()));
        let path = match outer {
            Some(outer) => format!("{outer}/{}", declaration.name),
            None => declaration.name.to_string(),
        };
        if let Some(token) = unit.token(declaration.name_token)
            && token.file == FileIndex::ROOT
            && !token.from_macro
            && !declaration.name.is_empty()
        {
            known.push(Known {
                offset: token.start as usize,
                path: path.clone(),
            });
        }
        paths.push(path);
    }
    known
}

impl Original {
    fn new(text: Arc<str>, unit: &ParsedUnit) -> Self {
        let mut tokens = Vec::new();
        let mut names = NameCache::default();
        let mut scanner = Scanner::new(&text, 0);
        loop {
            match scanner.next(&mut names, LexContext::default()) {
                LexItem::Token(token) => tokens.push((token.start, token.end)),
                LexItem::Comment { start, end, .. } | LexItem::Directive { start, end, .. } => {
                    tokens.push((start, end))
                }
                LexItem::EndOfFile => break,
            }
        }

        let offset = |token: TokenIndex| {
            unit.token(token)
                .filter(|token| token.file == FileIndex::ROOT && !token.from_macro)
                .map(|token| token.start as usize)
        };
        let end_offset = |token: TokenIndex| {
            let last = TokenIndex(token.0.checked_sub(1)?);
            unit.token(last)
                .filter(|token| token.file == FileIndex::ROOT && !token.from_macro)
                .map(|token| token.end as usize)
        };
        let all_sections: Vec<&Section> =
            unit.interface.iter().chain(&unit.implementation).collect();
        let mut top_level = Vec::new();
        let mut sections = Vec::new();
        let mut used_units = Vec::new();
        for section in &all_sections {
            for id in &section.declarations {
                let Some(declaration) = unit.declarations.get(*id) else {
                    continue;
                };
                let (start, end) = (declaration.span.start, declaration.span.end);
                if let (Some(start), Some(end)) = (offset(start), end_offset(end)) {
                    top_level.push((start, end));
                }
                if matches!(declaration.kind, DeclarationKind::Procedure(_)) {
                    sections.extend(offset(start));
                } else if let Some(previous) = start.0.checked_sub(1).map(TokenIndex)
                    && unit
                        .token(previous)
                        .is_some_and(|token| token.name.keyword().is_some())
                {
                    sections.extend(offset(previous));
                }
            }
            for clause in &section.uses {
                used_units.extend(
                    clause
                        .units
                        .iter()
                        .filter_map(|unit| end_offset(unit.span.end)),
                );
            }
        }
        let mut statements = Vec::new();
        for (_, statement) in unit.statements.iter() {
            if let StatementKind::Compound(children) = &statement.kind {
                statements.extend(
                    children
                        .iter()
                        .filter_map(|child| unit.statements.get(*child))
                        .filter_map(|child| offset(child.span.start)),
                );
            }
        }
        let mut members = Vec::new();
        for (_, node) in unit.types.iter() {
            if let TypeKind::Structure(structure) = &node.kind {
                members.extend(
                    structure
                        .members
                        .iter()
                        .filter_map(|member| unit.declarations.get(*member))
                        .filter_map(|member| offset(member.span.start)),
                );
            }
        }
        let parameters = unit
            .declarations
            .iter()
            .filter(|(_, declaration)| matches!(declaration.kind, DeclarationKind::Parameter(_)))
            .filter_map(|(_, declaration)| offset(declaration.span.start))
            .collect();
        let expressions = unit
            .expressions
            .iter()
            .filter_map(|(_, expression)| end_offset(expression.span.end))
            .collect();
        Self {
            declarations: known_declarations(unit),
            text,
            tokens,
            top_level,
            statements,
            members,
            sections,
            parameters,
            used_units,
            expressions,
        }
    }
}

const KINDS: &[&str] = &[
    "truncate",
    "delete-token",
    "delete-tokens",
    "duplicate-token",
    "insert-token",
    "type-statement",
    "type-expression",
    "type-member",
    "type-declaration",
    "type-uses",
    "type-parameter",
];

const TOKENS: &[&str] = &[
    "begin", "end", "end;", ";", ",", ":", ".", "(", ")", "[", "]", "=", ":=", "'", "{", "}", "if",
    "then", "else", "case", "of", "try", "except", "finally", "repeat", "until", "for", "do",
    "while", "with", "var", "const", "type", "class", "record", "procedure", "function", "Foo",
    "1", "@", "^", "<", ">", "not", "inherited", "uses", "property", "private", "..", "asm", "#",
    "(*", "//", "interface", "raise", "{$IFDEF FOO}", "{$ELSE}", "{$ENDIF}", "+", "in", "object",
];

const STATEMENTS: &[&str] = &[
    "if Foo.Bar(1, 'abc') and (Baz <> nil) then\n    Qux := [1, 2]\n  else\n    Qux := [];",
    "if Foo then\n  begin\n    Bar;\n  end;",
    "for Index := 0 to Foo.Count - 1 do\n  begin\n    Foo[Index].Free;\n  end;",
    "for Item in Items do Item.Bar;",
    "while not Foo.EOF do\n    Foo.Next;",
    "with Foo, Bar do\n    Baz;",
    "case Foo of\n    1: Bar;\n    2, 3..4: begin Baz; end;\n  else\n    Qux;\n  end;",
    "try\n    Foo;\n  except\n    on E: Exception do\n      raise;\n  end;",
    "try\n    Foo;\n  finally\n    Bar.Free;\n  end;",
    "repeat\n    Foo\n  until Bar;",
    "Foo := TBar.Create(Self, procedure(A: Integer) begin Baz end);",
    "Foo('it''s', #13#10, @Bar, not Baz);",
    "Foo.Bar[1, 2]^.Baz := (Qux as TFoo).Name + 'x';",
    "inherited Foo(Bar);",
    "raise Exception.Create('Foo');",
    "{ comment } Foo;",
    "{$IFDEF FOO}Bar{$ENDIF};",
    "// comment",
    "(* comment *) Foo;",
    "Foo := specialize TBar<Integer>.Create;",
    "var Foo: Integer := 5;",
    "goto Foo;",
    "asm\n    nop\n  end;",
];

const EXPRESSIONS: &[&str] = &[
    ".Foo(Bar, 'x')[1].Baz",
    " + Foo * (Bar - 1)",
    " as TFoo",
    "[Foo, 1]",
    "(Foo, Bar)",
    " and not Foo",
    ", Foo",
    " = 'x'",
];

const MEMBERS: &[&str] = &[
    "procedure Foo(const A: string; B: Integer = 5); virtual; abstract;",
    "class function Foo<T>(A: T): Boolean; static;",
    "constructor Create(AOwner: TComponent); override;",
    "property Foo: Integer read FFoo write SetFoo default 5;",
    "property Foos[Index: Integer]: TFoo read GetFoo; default;",
    "FFoo: array[0..5] of record A: Integer; end;",
    "FFoo, FBar: TList<Integer>;",
    "private\n    FBar: TObject;",
    "strict protected\n    FBar: TObject;",
    "const Foo = 5;",
    "type TFoo = class(TBar) A: Integer; end;",
    "class var FFoo: Integer;",
    "{ comment }",
    "[Foo('Bar')]",
];

const DECLARATIONS: &[&str] = &[
    "type\n  TFoo = class(TBar, IFoo)\n  private\n    FA: Integer;\n  public\n    \
     constructor Create(A: Integer); override;\n    property A: Integer read FA;\n  end;\n",
    "type\n  TFoo = record\n    A: Integer;\n  end;\n  PFoo = ^TFoo;\n",
    "type\n  TFoo = (fooA, fooB = 5);\n  TFoos = set of TFoo;\n",
    "type\n  TFoo = procedure(Sender: TObject) of object;\n",
    "const\n  Foo = 5;\n  Bar: array[0..1] of Integer = (1, 2);\n",
    "var\n  Foo, Bar: Integer;\n",
    "resourcestring\n  Foo = 'Bar';\n",
];

const PROCEDURES: &[&str] = &[
    "procedure TFoo.Bar(A: Integer);\nvar\n  I: Integer;\nbegin\n  Foo;\nend;\n",
    "function Foo(const A: string; var B): Integer; stdcall;\nconst\n  C = 5;\nbegin\n  \
     Result := 1;\nend;\n",
    "constructor TFoo.Create;\nbegin\n  inherited Create;\n  if Foo then\n    Bar;\nend;\n",
];

const USED_UNITS: &[&str] = &[", Foo.Bar", ", Foo in 'Foo.pas'", ",\n  Foo, Bar"];

const PARAMETERS: &[&str] = &[
    "const A: Integer = 5; ",
    "var B; ",
    "A, B: TList<Integer>; ",
    "out A: array of const; ",
];

fn prefix<'a>(random: &mut Random, snippets: &[&'a str]) -> &'a str {
    let snippet = random.pick(snippets).copied().unwrap_or_default();
    // Every place between two characters, or the whole snippet.
    let length = random.below(snippet.len()) + 1;
    snippet
        .get(..snippet.floor_char_boundary(length))
        .unwrap_or_default()
}

fn mutate(kind: &str, original: &Original, random: &mut Random) -> Option<Mutation> {
    let text = &original.text;
    let insert = |position: usize, text: String| Mutation {
        start: position,
        end: position,
        text,
    };
    Some(match kind {
        "truncate" => {
            let start = text.floor_char_boundary(random.below(text.len()));
            Mutation {
                start,
                end: text.len(),
                text: String::new(),
            }
        }
        "delete-token" | "delete-tokens" => {
            let index = random.below(original.tokens.len());
            let count = if kind == "delete-token" {
                0
            } else {
                random.below(10) + 1
            };
            let start = original.tokens.get(index)?.0;
            let last = (index + count).min(original.tokens.len() - 1);
            Mutation {
                start,
                end: original.tokens.get(last)?.1,
                text: String::new(),
            }
        }
        "duplicate-token" => {
            let (start, end) = *random.pick(&original.tokens)?;
            insert(end, format!(" {}", text.get(start..end)?))
        }
        "insert-token" => {
            let (_, end) = *random.pick(&original.tokens)?;
            insert(end, format!(" {} ", random.pick(TOKENS)?))
        }
        "type-statement" => {
            let position = *random.pick(&original.statements)?;
            insert(position, format!("{}\n  ", prefix(random, STATEMENTS)))
        }
        "type-expression" => {
            let position = *random.pick(&original.expressions)?;
            insert(position, prefix(random, EXPRESSIONS).to_string())
        }
        "type-member" => {
            let position = *random.pick(&original.members)?;
            insert(position, format!("{}\n    ", prefix(random, MEMBERS)))
        }
        "type-declaration" => {
            let position = *random.pick(&original.sections)?;
            let implementation = original.text.to_ascii_lowercase().find("\nimplementation");
            let snippets = if implementation.is_some_and(|start| start < position)
                && random.below(2) == 0
            {
                PROCEDURES
            } else {
                DECLARATIONS
            };
            insert(position, format!("{}\n\n", prefix(random, snippets)))
        }
        "type-uses" => {
            let position = *random.pick(&original.used_units)?;
            insert(position, prefix(random, USED_UNITS).to_string())
        }
        "type-parameter" => {
            let position = *random.pick(&original.parameters)?;
            insert(position, format!("{} ", prefix(random, PARAMETERS)))
        }
        _ => return None,
    })
}

/// How much of the declarations is left.
struct Retention {
    /// In front of the damage.
    head: f64,
    /// In the rest of the damaged declaration.
    near: f64,
    /// Behind the damaged declaration.
    tail: f64,
    lost: Vec<String>,
}

fn retention(original: &Original, mutation: &Mutation, damaged: &ParsedUnit) -> Retention {
    let found: HashSet<Known> = known_declarations(damaged).into_iter().collect();
    // The declaration being edited, or nothing in between two of them.
    let damaged_end = original
        .top_level
        .iter()
        .filter(|(start, _)| *start < mutation.end)
        .map(|(_, end)| *end)
        .max()
        .unwrap_or(0)
        .max(mutation.end);
    let mut counts = [(0usize, 0usize); 3];
    let mut lost = Vec::new();
    for known in &original.declarations {
        let is_head = known.offset < mutation.start;
        if !is_head && known.offset < mutation.end {
            continue;
        }
        let part = if is_head {
            0
        } else if known.offset < damaged_end {
            1
        } else {
            2
        };
        let offset = if is_head {
            known.offset
        } else {
            known.offset - mutation.end + mutation.start + mutation.text.len()
        };
        let is_found = found.contains(&Known {
            offset,
            path: known.path.clone(),
        });
        counts[part].0 += 1;
        if is_found {
            counts[part].1 += 1;
        } else if lost.len() < 8 {
            lost.push(known.path.clone());
        }
    }
    let ratio = |(total, found): (usize, usize)| {
        if total == 0 {
            1.0
        } else {
            found as f64 / total as f64
        }
    };
    let [head, near, tail] = counts;
    Retention {
        head: ratio(head),
        near: ratio(near),
        tail: ratio(tail),
        lost,
    }
}

/// Interface and full parses have to agree on everything in the interface.
fn interface_difference(full: &ParsedUnit, interface: &ParsedUnit) -> Option<String> {
    if interface.depth == ParseDepth::Full {
        return (dump(full) != dump(interface)).then(|| "the dumps differ".to_string());
    }
    let count = interface.tokens.len().saturating_sub(1);
    if full.tokens.get(..count) != interface.tokens.get(..count) {
        return Some("the tokens differ".into());
    }
    if format!("{:?}", full.interface) != format!("{:?}", interface.interface) {
        return Some("the sections differ".into());
    }
    fn differ<'a, Id: 'a, Node: std::fmt::Debug + 'a>(
        full: impl Iterator<Item = (Id, &'a Node)>,
        interface: impl Iterator<Item = (Id, &'a Node)>,
    ) -> bool {
        let mut full = full;
        interface
            .map(|(_, node)| format!("{node:?}"))
            .any(|node| full.next().map(|(_, other)| format!("{other:?}")) != Some(node))
    }
    if differ(full.declarations.iter(), interface.declarations.iter()) {
        return Some("the declarations differ".into());
    }
    if differ(full.types.iter(), interface.types.iter()) {
        return Some("the types differ".into());
    }
    if differ(full.expressions.iter(), interface.expressions.iter()) {
        return Some("the expressions differ".into());
    }
    None
}

struct Case {
    path: PathBuf,
    kind: &'static str,
    excerpt: String,
    result: std::result::Result<Retention, String>,
    duration: Duration,
}

impl Case {
    fn score(&self) -> f64 {
        match &self.result {
            Ok(retention) => retention.head.min(retention.tail),
            Err(_) => -1.0,
        }
    }

    fn print(&self) {
        println!("\n### {} {}", self.kind, self.path.display());
        match &self.result {
            Ok(retention) => println!(
                "head {:.1}% near {:.1}% tail {:.1}% lost: {}",
                retention.head * 100.0,
                retention.near * 100.0,
                retention.tail * 100.0,
                retention.lost.join(", ")
            ),
            Err(problem) => println!("{problem}"),
        }
        println!("{}", self.excerpt);
    }
}

fn check(
    path: &Path,
    text: &Arc<str>,
    options: &ParseOptions,
    resolver: &DirectoryResolver,
) -> std::result::Result<ParsedUnit, String> {
    let mut interface_options = options.clone();
    interface_options.depth = ParseDepth::Interface;
    let (full, interface) = catch_unwind(AssertUnwindSafe(|| {
        (
            parse_unit(path, text.clone(), options, resolver),
            parse_unit(path, text.clone(), &interface_options, resolver),
        )
    }))
    .map_err(|_| "the parser panicked".to_string())?;
    for unit in [&full, &interface] {
        if let Some(problem) = validate(unit).problems.first() {
            return Err(problem.clone());
        }
    }
    match interface_difference(&full, &interface) {
        Some(difference) => Err(format!("interface and full: {difference}")),
        None => Ok(full),
    }
}

/// Reports work that does not end, which the threads can not do themselves.
#[derive(Default)]
struct Watchdog {
    running: Mutex<HashMap<std::thread::ThreadId, (Instant, String)>>,
}

impl Watchdog {
    fn watch(self: Arc<Self>) {
        const LIMIT: Duration = Duration::from_secs(20);
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(1));
                for (start, description) in self.running.lock().values() {
                    if start.elapsed() > LIMIT {
                        println!("### hang\n{description}");
                        std::process::exit(1);
                    }
                }
            }
        });
    }

    fn start(&self, description: String) {
        self.running
            .lock()
            .insert(std::thread::current().id(), (Instant::now(), description));
    }

    fn stop(&self) {
        self.running.lock().remove(&std::thread::current().id());
    }
}

pub fn run(arguments: impl Iterator<Item = String>) -> Result<()> {
    let mut settings = Settings {
        seed: 1,
        files: 200,
        mutations: 20,
        only: None,
        worst: 3,
        below: 95.0,
        information: false,
    };
    let mut others = Vec::new();
    let mut arguments = arguments;
    while let Some(argument) = arguments.next() {
        let mut value = || {
            arguments
                .next()
                .with_context(|| format!("{argument} needs a value"))
        };
        match argument.as_str() {
            "--seed" => settings.seed = value()?.parse()?,
            "--files" => settings.files = value()?.parse()?,
            "--mutations" => settings.mutations = value()?.parse()?,
            "--only" => settings.only = Some(value()?),
            "--worst" => settings.worst = value()?.parse()?,
            "--below" => settings.below = value()?.parse()?,
            "--information" => settings.information = true,
            "" | "--help" => bail!("{USAGE}"),
            _ => others.push(argument),
        }
    }
    let arguments = Arguments::parse(others.into_iter())?;
    let resolver = DirectoryResolver::new(arguments.include_directories.clone());

    let mut files = arguments.files();
    if settings.files > 0 {
        let mut random = Random(settings.seed);
        while files.len() > settings.files {
            let index = random.below(files.len());
            files.swap_remove(index);
        }
        files.sort();
    }

    let watchdog = Arc::new(Watchdog::default());
    watchdog.clone().watch();
    let originals: Vec<_> = files
        .par_iter()
        .filter_map(|path| {
            let text = resolver.text(path)?;
            watchdog.start(path.display().to_string());
            let result = check(path, &text, &arguments.options, &resolver);
            watchdog.stop();
            match result {
                Ok(unit) => Some((path, unit)),
                Err(problem) => {
                    println!("### {}: {problem}", path.display());
                    None
                }
            }
        })
        .collect();
    println!("{} files, {} are fine", files.len(), originals.len());
    if settings.information {
        print_information(&originals);
    }

    let kinds = KINDS
        .iter()
        .filter(|kind| settings.only.as_deref().is_none_or(|only| only == **kind));
    let mut has_failed = false;
    for kind in kinds {
        let mut cases: Vec<Case> = originals
            .par_iter()
            .enumerate()
            // Damage only shows in files that are correct otherwise.
            .filter(|(_, (_, unit))| unit.errors.is_empty())
            .flat_map_iter(|(index, (path, unit))| {
                let mut random = Random(settings.seed ^ (index as u64) << 20);
                let original = Original::new(unit.files[0].text.clone(), unit);
                let (settings, options, resolver) = (&settings, &arguments.options, &resolver);
                let watchdog = &watchdog;
                (0..settings.mutations).filter_map(move |_| {
                    let mutation = mutate(kind, &original, &mut random)?;
                    let text: Arc<str> = mutation.apply(&original.text).into();
                    let excerpt = mutation.excerpt(&original.text);
                    watchdog.start(format!("{} {kind}\n{excerpt}", path.display()));
                    let start = Instant::now();
                    let result = check(path, &text, options, resolver);
                    let duration = start.elapsed();
                    watchdog.stop();
                    Some(Case {
                        path: path.to_path_buf(),
                        kind,
                        excerpt,
                        result: result.map(|unit| retention(&original, &mutation, &unit)),
                        duration,
                    })
                })
            })
            .collect();
        cases.sort_by(|left, right| left.score().total_cmp(&right.score()));

        let count = cases.len().max(1) as f64;
        let invalid = cases.iter().filter(|case| case.result.is_err()).count();
        has_failed |= invalid > 0;
        let mean = |value: fn(&Retention) -> f64| {
            let values = cases.iter().filter_map(|case| case.result.as_ref().ok());
            values.map(value).sum::<f64>() / count * 100.0
        };
        let limit = settings.below / 100.0;
        let below = |value: fn(&Retention) -> f64| {
            let values = cases.iter().filter_map(|case| case.result.as_ref().ok());
            values.filter(|case| value(case) < limit).count() as f64 / count * 100.0
        };
        let slowest = cases.iter().map(|case| case.duration).max();
        println!(
            "{kind:<18} {:>6} cases, {invalid} invalid, kept: head {:.2}% near {:.2}% tail {:.2}%, \
             below {}%: head {:.2}% near {:.2}% tail {:.2}%, slowest {:?}",
            cases.len(),
            mean(|case| case.head),
            mean(|case| case.near),
            mean(|case| case.tail),
            settings.below,
            below(|case| case.head),
            below(|case| case.near),
            below(|case| case.tail),
            slowest.unwrap_or_default(),
        );
        for case in cases.iter().take(settings.worst) {
            if case.score() < limit {
                case.print();
            }
        }
    }
    if has_failed {
        bail!("some of the trees are invalid");
    }
    Ok(())
}

/// Correct code has no unreachable nodes, and only words with a special meaning are not mentioned.
fn print_information(originals: &[(&PathBuf, ParsedUnit)]) {
    let mut words: BTreeMap<&'static str, (usize, String)> = BTreeMap::new();
    let mut unreachable = 0;
    for (path, unit) in originals {
        if !unit.errors.is_empty() {
            continue;
        }
        let place = |token: TokenIndex| {
            let Some(token) = unit.token(token) else {
                return String::new();
            };
            let file = unit.files.get(token.file.0 as usize);
            let text = file.map_or("", |file| &file.text);
            let line = text
                .get(..token.start as usize)
                .unwrap_or_default()
                .matches('\n')
                .count()
                + 1;
            let file_path = file.map_or(path.as_path(), |file| file.path.as_path());
            let content = text.lines().nth(line - 1).unwrap_or_default().trim();
            format!("{}:{line}: {content}", file_path.display())
        };
        let validation = validate(unit);
        for token in &validation.unmentioned_identifiers {
            let name = unit.token(*token).map_or("", |token| token.name.as_str());
            let entry = words
                .entry(name)
                .or_insert_with(|| (0, place(*token)));
            entry.0 += 1;
        }
        let declaration_start = |id: &DeclarationId| unit.declarations[*id].span.start;
        let starts = validation
            .unreachable_declarations
            .iter()
            .map(|id| ("declaration", declaration_start(id)))
            .chain(
                validation
                    .unreachable_types
                    .iter()
                    .map(|id| ("type", unit.types[*id].span.start)),
            )
            .chain(
                validation
                    .unreachable_expressions
                    .iter()
                    .map(|id| ("expression", unit.expressions[*id].span.start)),
            )
            .chain(
                validation
                    .unreachable_statements
                    .iter()
                    .map(|id| ("statement", unit.statements[*id].span.start)),
            );
        for (node, start) in starts {
            unreachable += 1;
            if unreachable <= 40 {
                println!("unreachable {node} at {}", place(start));
            }
        }
    }
    println!("{unreachable} unreachable nodes");
    let mut words: Vec<_> = words.into_iter().collect();
    words.sort_by_key(|(_, (count, _))| std::cmp::Reverse(*count));
    for (word, (count, example)) in words {
        println!("{count:>8} {word:<20} {example}");
    }
}
