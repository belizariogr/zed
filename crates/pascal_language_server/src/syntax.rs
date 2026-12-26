//! Turns Pascal source text into a [`ast::ParsedUnit`]: scanner, preprocessor and parser.

pub mod ast;
pub mod dump;
pub mod expression_evaluator;
pub mod lexer;
pub mod name;
mod parser;
pub mod preprocessor;
#[cfg(test)]
mod tests;
pub mod token;
pub mod validation;

use std::{path::Path, sync::Arc};

pub use ast::ParsedUnit;
pub use name::{Name, names};
pub use preprocessor::{
    Defines, Dialect, IncludeResolver, NoIncludes, ParseOptions, mode_from_name, set_mode_switch,
    switches_for_mode,
};

/// Parses a file. `path` is only used to resolve include files and to recognize fragments by their
/// extension. Never fails: problems end up in [`ParsedUnit::errors`].
pub fn parse_unit(
    path: &Path,
    text: Arc<str>,
    options: &ParseOptions,
    includes: &dyn IncludeResolver,
) -> ParsedUnit {
    let stream = preprocessor::preprocess(path, text, options, includes);
    parser::parse(stream, path, options.depth)
}
