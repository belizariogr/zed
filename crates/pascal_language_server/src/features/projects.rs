//! What the editor shows about the projects of the workspace, for the command `pascal.projects`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{
    project::{
        files::path_key,
        model::{AssociationReason, ProjectModel},
        projects::{Project, ProjectKind},
        target::format_compiler_version,
    },
    workspace::Workspace,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReportedKind {
    Lazarus,
    Package,
    Delphi,
    /// A main source without a project file.
    Program,
    /// The project file can not be read.
    None,
}

impl From<ProjectKind> for ReportedKind {
    fn from(kind: ProjectKind) -> Self {
        match kind {
            ProjectKind::Lazarus => Self::Lazarus,
            ProjectKind::LazarusPackage => Self::Package,
            ProjectKind::Delphi => Self::Delphi,
            ProjectKind::Program => Self::Program,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveProject {
    pub project_file: PathBuf,
    pub name: String,
    pub kind: ReportedKind,
    /// Empty for projects without build modes.
    pub build_mode: String,
    pub target: String,
    /// Whether the project was found for the file instead of being chosen by the user.
    pub automatic: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectCandidate {
    pub project_file: PathBuf,
    pub name: String,
    pub kind: ReportedKind,
    pub build_modes: Vec<String>,
    /// The platforms which can be chosen, for Delphi projects.
    pub platforms: Vec<String>,
    /// Relative to the workspace root, with `/` on all systems.
    pub relative_path: String,
    pub problems: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportedToolchain {
    pub lazarus_directory: Option<PathBuf>,
    pub lazarus_version: Option<String>,
    pub compiler: Option<PathBuf>,
    pub fpc_version: Option<String>,
    pub fpc_source_directory: Option<PathBuf>,
    pub delphi_directory: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportedProblem {
    pub message: String,
    /// The key in the settings which solves the problem.
    pub setting: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectsReport {
    pub active: Option<ActiveProject>,
    /// The projects which contain the file come first.
    pub candidates: Vec<ProjectCandidate>,
    pub toolchain: ReportedToolchain,
    pub problems: Vec<ReportedProblem>,
}

/// `file` is the document the user is looking at, if any.
pub fn projects_report(workspace: &Workspace, file: Option<&Path>) -> ProjectsReport {
    let model = workspace.model();
    let association = file.map(|file| model.associate(file));
    let is_selected = |project: &Project| {
        model
            .selected_project()
            .is_some_and(|selected| selected.file == project.file)
    };
    let mut problems = problems_of_installation(workspace);
    let project = association
        .as_ref()
        .and_then(|association| association.project.clone())
        // Units of the libraries belong to no project, but the user still works on one.
        .or_else(|| model.selected_project().cloned());
    let active = project.map(|project| {
        let without_setting = |message: &String| ReportedProblem {
            message: message.clone(),
            setting: None,
        };
        problems.extend(project.problems.iter().map(without_setting));
        ActiveProject {
            automatic: !is_selected(&project)
                && association
                    .as_ref()
                    .is_none_or(|association| association.reason != AssociationReason::Selected),
            project_file: project.file.clone(),
            name: project.name.clone(),
            kind: project.kind.into(),
            build_mode: project.build_mode.clone(),
            target: project.target.to_string(),
        }
    });

    let mut candidates: Vec<ProjectCandidate> = model
        .summaries()
        .into_iter()
        .map(|summary| ProjectCandidate {
            relative_path: relative_path(model, &summary.file),
            project_file: summary.file,
            name: summary.name,
            kind: summary.kind.map_or(ReportedKind::None, Into::into),
            build_modes: summary
                .build_modes
                .into_iter()
                .map(|build_mode| build_mode.name)
                .collect(),
            platforms: summary.platforms,
            problems: summary.problems,
        })
        .collect();
    if let Some(association) = &association {
        candidates.sort_by_key(|candidate| {
            association
                .candidates
                .iter()
                .position(|other| other.project.file == candidate.project_file)
                .unwrap_or(usize::MAX)
        });
    }

    let toolchain = model.toolchain();
    ProjectsReport {
        active,
        candidates,
        toolchain: ReportedToolchain {
            lazarus_directory: toolchain.lazarus_directory.clone(),
            lazarus_version: toolchain.lazarus_version.clone(),
            compiler: toolchain.compiler.clone(),
            fpc_version: toolchain.fpc_version.map(format_compiler_version),
            fpc_source_directory: toolchain.fpc_source_directory.clone(),
            delphi_directory: toolchain
                .delphi
                .as_ref()
                .map(|installation| installation.directory.clone()),
        },
        problems,
    }
}

/// What is wrong independent of the file the user looks at.
pub fn problems_of_installation(workspace: &Workspace) -> Vec<ReportedProblem> {
    let model = workspace.model();
    let toolchain_problems =
        model
            .toolchain_problems()
            .into_iter()
            .map(|problem| ReportedProblem {
                message: problem.message.clone(),
                setting: Some(problem.setting.to_owned()).filter(|setting| !setting.is_empty()),
            });
    let other_problems = model.problems().into_iter().map(|message| ReportedProblem {
        message,
        setting: None,
    });
    toolchain_problems.chain(other_problems).collect()
}

fn relative_path(model: &ProjectModel, file: &Path) -> String {
    let relative = model
        .roots
        .iter()
        .filter_map(|root| {
            path_key(file)
                .strip_prefix(path_key(root))
                .ok()
                .map(|relative| {
                    // The key can differ from the path in case only, not in its components.
                    relative.components().count()
                })
        })
        .min();
    let components: Vec<_> = file.components().collect();
    let skipped = relative.map_or(0, |count| components.len().saturating_sub(count));
    let path: PathBuf = components.into_iter().skip(skipped).collect();
    path.to_string_lossy().replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::features::test_support::TestWorkspace;

    #[test]
    fn projects_of_a_file() {
        let project = |name: &str| {
            format!(
                r#"<CONFIG><ProjectOptions><General><Title Value="{name}"/></General>
                <Units Count="1"><Unit0><Filename Value="{name}.lpr"/><IsPartOfProject Value="True"/>
                </Unit0></Units></ProjectOptions></CONFIG>"#
            )
        };
        let workspace = TestWorkspace::new(&[
            ("one/first.lpi", &project("first")),
            ("one/first.lpr", "program first; begin end."),
            ("two/second.lpi", &project("second")),
            ("two/second.lpr", "program second; begin end."),
        ]);
        let report = projects_report(
            &workspace.workspace,
            Some(&workspace.path("two/second.lpr")),
        );
        let active = report.active.unwrap();
        assert_eq!(active.project_file, workspace.path("two/second.lpi"));
        assert_eq!(active.kind, ReportedKind::Lazarus);
        assert!(active.automatic);
        let paths: Vec<&str> = report
            .candidates
            .iter()
            .map(|candidate| candidate.relative_path.as_str())
            .collect();
        assert_eq!(paths, ["two/second.lpi", "one/first.lpi"]);
        assert!(!report.problems.is_empty());
        assert_eq!(report.toolchain.lazarus_directory, None);

        let report = projects_report(&workspace.workspace, None);
        assert_eq!(report.active, None);
        assert_eq!(report.candidates.len(), 2);
    }
}
