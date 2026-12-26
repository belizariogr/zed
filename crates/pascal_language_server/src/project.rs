//! Finds the installed tools, the projects of a workspace and everything a project depends on.
//!
//! [`model::ProjectModel`] is the entry point. It associates each file with a
//! [`context::CompilationContext`], which knows how the file is compiled and where to find the units
//! it uses. All code is synchronous and has to run on background threads.

pub mod compiler_options;
pub mod context;
pub mod delphi;
pub mod delphi_names;
pub mod evaluation;
pub mod files;
pub mod fpc_config;
pub mod fpc_sources;
pub mod lazarus;
pub mod macros;
pub mod model;
pub mod packages;
pub mod projects;
pub mod selection;
pub mod settings;
pub mod target;
pub mod tasks;
pub mod toolchain;
pub mod xml;

#[cfg(test)]
mod tests;
