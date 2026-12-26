//! `pascal-language-server format`: a development tool which checks the formatter and the completion
//! of blocks with existing sources. It never writes files.

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use anyhow::Result;
use lsp_types::FormattingOptions;
use pascal_language_server::{
    features::{
        formatting::{apply, apply_edits, edits_of_file},
        on_type::block_completion,
    },
    project::settings::{FormattingSettings, KeywordCase, Spacing},
    syntax::{
        ParsedUnit, parse_unit,
        token::{FileIndex, Keyword, TokenKind},
    },
    text::SourceText,
};
use rayon::prelude::*;

use crate::parse_command::{Arguments, DirectoryResolver};

pub const USAGE: &str = "\
format [options] <files and directories>
  Prints what the formatter changes, and errors if that changes tokens or is not stable.
  --normalize      also change blanks, trailing blanks and the case of keywords
  --enter <n>      instead press Enter behind the first word of n blocks per file, once in the
                   unchanged file and once without the line with their `end`
  and the options of `parse`";

/// How many lines around a change are printed.
const CONTEXT: usize = 2;

#[derive(Default)]
struct Counters {
    files: AtomicUsize,
    lines: AtomicUsize,
    changed_files: AtomicUsize,
    changed_lines: AtomicUsize,
    failures: AtomicUsize,
    blocks: AtomicUsize,
    completed: AtomicUsize,
}

fn add(counter: &AtomicUsize, count: usize) {
    counter.fetch_add(count, Ordering::Relaxed);
}

fn get(counter: &AtomicUsize) -> usize {
    counter.load(Ordering::Relaxed)
}

pub fn run(arguments: impl Iterator<Item = String>) -> Result<()> {
    let mut settings = FormattingSettings::default();
    let mut blocks = None;
    let mut others = Vec::new();
    let mut arguments = arguments;
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--normalize" => {
                settings.spacing = Spacing::Normalize;
                settings.keyword_case = KeywordCase::Lower;
            }
            "--enter" => blocks = arguments.next().and_then(|count| count.parse().ok()),
            _ => others.push(argument),
        }
    }
    let arguments = Arguments::parse(others.into_iter())?;
    rayon::ThreadPoolBuilder::new()
        .stack_size(32 * 1024 * 1024)
        .build_global()?;
    let checker = Checker {
        resolver: DirectoryResolver::new(arguments.include_directories.clone()),
        settings,
        counters: Counters::default(),
        arguments,
    };
    checker
        .arguments
        .files()
        .par_iter()
        .for_each(|path| match blocks {
            Some(count) => checker.press_enter(path, count),
            None => checker.format(path),
        });
    let counters = &checker.counters;
    if blocks.is_some() {
        println!(
            "{} blocks in {} files, {} completed as before, {} failures",
            get(&counters.blocks),
            get(&counters.files),
            get(&counters.completed),
            get(&counters.failures)
        );
    } else {
        println!(
            "{} of {} files changed, {} of {} lines, {} failures",
            get(&counters.changed_files),
            get(&counters.files),
            get(&counters.changed_lines),
            get(&counters.lines),
            get(&counters.failures)
        );
    }
    Ok(())
}

struct Checker {
    arguments: Arguments,
    resolver: DirectoryResolver,
    settings: FormattingSettings,
    counters: Counters,
}

impl Checker {
    fn parse(&self, path: &Path, text: &Arc<str>) -> ParsedUnit {
        parse_unit(path, text.clone(), &self.arguments.options, &self.resolver)
    }

    fn options(&self) -> FormattingOptions {
        FormattingOptions {
            tab_size: 2,
            insert_spaces: true,
            trim_trailing_whitespace: Some(self.settings.spacing == Spacing::Normalize),
            insert_final_newline: Some(self.settings.spacing == Spacing::Normalize),
            ..FormattingOptions::default()
        }
    }

    fn formatted(&self, path: &Path, text: &Arc<str>) -> (ParsedUnit, String) {
        let parsed = self.parse(path, text);
        let source = SourceText::new(text.clone());
        let edits = edits_of_file(
            &parsed,
            FileIndex::ROOT,
            &source,
            &self.options(),
            &self.settings,
            None,
        );
        let result = apply(text, &edits);
        (parsed, result)
    }

    fn fail(&self, path: &Path, message: &str) {
        add(&self.counters.failures, 1);
        println!("FAILURE {}: {message}", path.display());
    }

    fn format(&self, path: &Path) {
        let Some(text) = self.resolver.text(path) else {
            return;
        };
        let (before, result) = self.formatted(path, &text);
        let result: Arc<str> = result.into();
        let (after, again) = self.formatted(path, &result);
        if let Some(difference) = difference(&before, &after) {
            self.fail(path, &difference);
        }
        let mut report = String::new();
        if again != *result {
            self.fail(path, "formatting twice has another result");
            changes(&result, &again, &mut report);
        }
        add(&self.counters.files, 1);
        add(&self.counters.lines, text.lines().count());
        let changed = if again == *result {
            changes(&text, &result, &mut report)
        } else {
            0
        };
        add(&self.counters.changed_files, usize::from(changed > 0));
        add(&self.counters.changed_lines, changed);
        if !self.arguments.quiet && !report.is_empty() {
            println!("=== {}\n{report}", path.display());
        }
    }

    fn press_enter(&self, path: &Path, count: usize) {
        let Some(text) = self.resolver.text(path) else {
            return;
        };
        let parsed = self.parse(path, &text);
        if !parsed.errors.is_empty() {
            return;
        }
        let source = SourceText::new(text.clone());
        add(&self.counters.files, 1);
        // The position behind the opener and the line of the end.
        let mut blocks: Vec<(usize, usize)> = Vec::new();
        for (_, statement) in parsed.statements.iter() {
            let (Some(first), Some(last)) = (
                parsed.token(statement.span.start),
                statement
                    .span
                    .end
                    .0
                    .checked_sub(1)
                    .and_then(|index| parsed.tokens.get(index as usize)),
            ) else {
                continue;
            };
            if first.file != FileIndex::ROOT
                || last.file != FileIndex::ROOT
                || first.kind != TokenKind::Keyword(Keyword::Begin)
            {
                continue;
            }
            let line = |offset: u32| source.line_index.line(offset as usize);
            let content = |line: usize| source.line_index.line_text(&source.text, line).trim();
            let is_last_on_line = text
                .get(first.end as usize..source.line_index.line_start(line(first.end) + 1))
                .is_some_and(|rest| rest.trim().is_empty());
            let end_line = line(last.start);
            let end = content(end_line).to_ascii_lowercase();
            if is_last_on_line && end_line > line(first.start) && matches!(&*end, "end" | "end;") {
                blocks.push((first.end as usize, end_line));
            }
        }
        let step = (blocks.len() / count.max(1)).max(1);
        for (offset, end_line) in blocks.into_iter().step_by(step).take(count) {
            add(&self.counters.blocks, 1);
            let position = source.position(offset);
            if let Some(result) = self.enter(path, &text, offset) {
                self.fail(path, &format!("line {} was complete", position.line + 1));
                self.print(&text, &result);
                continue;
            }
            let end_start = source.line_index.line_start(end_line);
            let end_end = source.line_index.line_start(end_line + 1);
            let incomplete = [&text[..end_start], &text[end_end..]].concat();
            let result = self.enter(path, &incomplete, offset);
            let as_before = |result: &String| {
                let content = |text: &str| -> Vec<String> {
                    text.lines()
                        .map(str::trim_end)
                        .filter(|line| !line.is_empty())
                        .map(str::to_ascii_lowercase)
                        .collect()
                };
                content(result) == content(&text)
            };
            match result {
                Some(result) if as_before(&result) => add(&self.counters.completed, 1),
                Some(result) => {
                    println!("other result: {}:{}", path.display(), position.line + 1);
                    self.print(&text, &result);
                }
                None => println!("no result: {}:{}", path.display(), position.line + 1),
            }
        }
    }

    /// `None` when nothing is inserted.
    fn enter(&self, path: &Path, text: &str, offset: usize) -> Option<String> {
        let typed = "\n  ";
        let text: Arc<str> = [&text[..offset], typed, &text[offset..]].concat().into();
        let parsed = self.parse(path, &text);
        let source = SourceText::new(text);
        let edits = block_completion(
            &parsed,
            FileIndex::ROOT,
            &source,
            source.position(offset + typed.len()),
            &self.options(),
        );
        (!edits.is_empty()).then(|| apply_edits(&source, &edits))
    }

    fn print(&self, old: &str, new: &str) {
        if !self.arguments.quiet {
            let mut report = String::new();
            let content = |text: &str| -> String {
                text.lines()
                    .filter(|line| !line.trim().is_empty())
                    .map(|line| format!("{line}\n"))
                    .collect()
            };
            changes(&content(old), &content(new), &mut report);
            println!("{report}");
        }
    }
}

fn difference(before: &ParsedUnit, after: &ParsedUnit) -> Option<String> {
    let tokens = |unit: &ParsedUnit| -> Vec<(TokenKind, String)> {
        unit.tokens
            .iter()
            .filter(|token| token.file == FileIndex::ROOT)
            .map(|token| {
                let text = unit.text(token.range());
                let text = match token.kind {
                    TokenKind::Keyword(_) => text.to_ascii_lowercase(),
                    // One token stands for the rest of the line.
                    TokenKind::AsmText => text.trim_end().to_owned(),
                    _ => text.to_owned(),
                };
                (token.kind, text)
            })
            .collect()
    };
    let comments = |unit: &ParsedUnit| -> Vec<String> {
        let comments = unit.comments.iter().map(|comment| comment.range);
        let directives = unit.directives.iter().map(|directive| directive.range);
        comments
            .chain(directives)
            .filter(|range| range.file == FileIndex::ROOT)
            .map(|range| unit.text(range).to_owned())
            .collect()
    };
    let (old, new) = (tokens(before), tokens(after));
    if old != new {
        let position = old.iter().zip(&new).position(|(old, new)| old != new);
        return Some(match position {
            Some(index) => format!("{:?} became {:?}", old.get(index), new.get(index)),
            None => format!("{} tokens became {}", old.len(), new.len()),
        });
    }
    if comments(before) != comments(after) {
        return Some("comments are different".to_owned());
    }
    (before.errors.len() != after.errors.len()).then(|| "the errors are different".to_owned())
}

/// Appends the changed lines and returns their number. Lines are only added by [`Checker::enter`].
fn changes(old: &str, new: &str, report: &mut String) -> usize {
    let old: Vec<&str> = old.lines().collect();
    let new: Vec<&str> = new.lines().collect();
    if old.len() != new.len() {
        let start = old
            .iter()
            .zip(&new)
            .take_while(|(old, new)| old == new)
            .count();
        for (sign, lines) in [('-', &old), ('+', &new)] {
            for line in lines.iter().skip(start.saturating_sub(CONTEXT)).take(12) {
                report.push_str(&format!("{sign}{line}\n"));
            }
        }
        return old.len().abs_diff(new.len());
    }
    let is_changed = |line: usize| old.get(line) != new.get(line);
    let mut count = 0;
    for line in 0..old.len() {
        let is_near = (line.saturating_sub(CONTEXT)..=line + CONTEXT).any(is_changed);
        let (Some(before), Some(after)) = (old.get(line), new.get(line)) else {
            continue;
        };
        if is_changed(line) {
            count += 1;
            report.push_str(&format!("{:5}-{before}\n     +{after}\n", line + 1));
        } else if is_near {
            report.push_str(&format!("{:5} {before}\n", line + 1));
        }
    }
    count
}
