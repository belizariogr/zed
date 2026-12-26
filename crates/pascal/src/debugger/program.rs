use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
};

use anyhow::{Context as _, Result, bail};
use fs::Fs;
use pascal_language_server::project::{
    model::ProjectModel,
    projects::{Project, ProjectChoice, ProjectLoader},
    selection::SelectionStore,
    settings::{ServerSettings, SystemEnvironment},
    xml::{XmlFile, attribute, boolean_value, child, list_items, number_value, value},
};
use regex::bytes::Regex;

/// What the project model needs to find a project.
pub struct ProjectRequest {
    pub root: PathBuf,
    pub settings: ServerSettings,
    pub system: SystemEnvironment,
    /// Where the projects selected in the editor are stored.
    pub state_directory: PathBuf,
    /// `None` for the active project.
    pub project_file: Option<PathBuf>,
    pub build_mode: Option<String>,
}

impl ProjectRequest {
    /// Takes up to some hundred milliseconds.
    pub fn load(&self) -> Result<Arc<Project>> {
        // A project outside of the worktree does not need the files of the worktree.
        let roots = vec![self.root.clone()];
        let mut model = ProjectModel::load(self.settings.clone(), roots, self.system.clone());
        SelectionStore::new(&self.state_directory)
            .load(&self.root)
            .apply(&mut model);
        let Some(project_file) = &self.project_file else {
            return active_project(&model);
        };
        if self.build_mode.is_none()
            && let Some(project) = model.project(project_file)
        {
            return Ok(project.clone());
        }
        let loader = ProjectLoader {
            installation: model.installation(),
            settings: &model.settings,
            workspace_root: &self.root,
        };
        let choice = ProjectChoice {
            build_mode: self.build_mode.clone(),
            target: None,
        };
        let project = loader
            .load(project_file, &choice)
            .with_context(|| format!("failed to load the project {}", project_file.display()))?;
        if let Some(build_mode) = &self.build_mode
            && !project.build_mode.eq_ignore_ascii_case(build_mode)
        {
            let names: Vec<&str> = project
                .build_modes
                .iter()
                .map(|mode| mode.name.as_str())
                .collect();
            bail!(
                "{} has no build mode \"{build_mode}\". Its modes are: {}",
                project.name,
                names.join(", ")
            );
        }
        Ok(Arc::new(project))
    }
}

fn active_project(model: &ProjectModel) -> Result<Arc<Project>> {
    if let Some(project) = model.selected_project() {
        return Ok(project.clone());
    }
    let programs: Vec<&Arc<Project>> = model
        .projects()
        .filter(|project| project.executable.is_some())
        .collect();
    match programs.as_slice() {
        [] => bail!("there is no project with a program here. Set `program` or `projectFile`"),
        [project] => Ok((*project).clone()),
        _ => {
            let names: Vec<&str> = programs
                .iter()
                .map(|project| project.name.as_str())
                .collect();
            bail!(
                "there are several projects ({}). Select one of them, or set `program` or `projectFile`",
                names.join(", ")
            )
        }
    }
}

/// The parts of a Lazarus project which only matter to a debugger.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ProjectDebuggerOptions {
    pub ignored_exceptions: Vec<String>,
    pub ignores_all_exceptions: bool,
    pub optimization_level: i64,
}

impl ProjectDebuggerOptions {
    pub fn read(project_file: &Path, build_mode: Option<&str>) -> Result<Self> {
        let file = XmlFile::read(project_file)?;
        let document = file.parse()?;
        let root = document.root_element();
        let exceptions = child(root, "Debugging").and_then(|node| child(node, "Exceptions"));
        let mode = child(root, "ProjectOptions")
            .and_then(|options| child(options, "BuildModes"))
            .into_iter()
            .flat_map(|modes| list_items(Some(modes), "Item"))
            .find(|item| build_mode.is_some() && attribute(*item, "Name").as_deref() == build_mode);
        // The default mode has the options of a project without modes.
        let compiler_options = mode
            .and_then(|mode| child(mode, "CompilerOptions"))
            .or_else(|| child(root, "CompilerOptions"));
        Ok(Self {
            ignored_exceptions: list_items(exceptions, "Item")
                .filter(|item| boolean_value(*item, "Enabled", true))
                .filter_map(|item| value(item, "Name"))
                // "External: SIGFPE" and "RunError(216)" are not classes.
                .filter(|name| {
                    name.chars()
                        .all(|character| character.is_alphanumeric() || "_.".contains(character))
                })
                .collect(),
            ignores_all_exceptions: exceptions
                .and_then(|node| attribute(node, "IgnoreAll"))
                .is_some_and(|text| text.eq_ignore_ascii_case("true")),
            optimization_level: compiler_options
                .and_then(|options| {
                    number_value(options, "CodeGeneration/Optimizations/OptimizationLevel")
                })
                .unwrap_or(1),
        })
    }
}

/// The sections of a program come before its debug information, which can be much bigger.
const MAXIMUM_SEARCHED_SIZE: u64 = 256 << 20;

/// Whether a program was compiled with Free Pascal, which writes its version into every program.
pub async fn is_free_pascal_program(fs: &Arc<dyn Fs>, path: &Path) -> Result<bool> {
    let file = fs.open_sync(path).await?;
    smol::unblock(move || contains_compiler_version(file.take(MAXIMUM_SEARCHED_SIZE))).await
}

fn contains_compiler_version(mut file: impl Read) -> Result<bool> {
    // "FPC 3.2.2 [2021/05/15] for x86_64 - Linux"
    static VERSION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?-u)FPC [0-9]\.[0-9][^\x00\n]{1,80}\[[0-9]{4}/[0-9]{2}/[0-9]{2}\]")
            .expect("the expression is valid")
    });
    const OVERLAP: usize = 128;
    let mut buffer = vec![0; 1 << 20];
    let mut kept = 0;
    loop {
        let read = file.read(buffer.get_mut(kept..).unwrap_or_default())?;
        if read == 0 {
            return Ok(false);
        }
        let length = kept + read;
        if VERSION.is_match(buffer.get(..length).unwrap_or_default()) {
            return Ok(true);
        }
        let start = length.saturating_sub(OVERLAP);
        buffer.copy_within(start..length, 0);
        kept = length - start;
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn debugger_options_of_a_project() {
        let directory = tempfile::tempdir().unwrap();
        let read = |text: &str, build_mode: Option<&str>| {
            let file = directory.path().join("app.lpi");
            std::fs::write(&file, text).unwrap();
            ProjectDebuggerOptions::read(&file, build_mode).unwrap()
        };
        let project = r#"<CONFIG>
              <ProjectOptions><BuildModes>
                <Item Name="Default" Default="True"/>
                <Item Name="Release"><CompilerOptions><CodeGeneration><Optimizations>
                  <OptimizationLevel Value="3"/>
                </Optimizations></CodeGeneration></CompilerOptions></Item>
              </BuildModes></ProjectOptions>
              <CompilerOptions/>
              <Debugging><Exceptions>
                <Item><Name Value="EAbort"/></Item>
                <Item><Name Value="EStopped"/><Enabled Value="False"/></Item>
                <Item><Name Value="External: SIGFPE"/></Item>
                <Item><Name Value="EFOpenError"/></Item>
              </Exceptions></Debugging>
            </CONFIG>"#;
        let options = read(project, Some("Default"));
        assert_eq!(
            options,
            ProjectDebuggerOptions {
                ignored_exceptions: vec!["EAbort".to_owned(), "EFOpenError".to_owned()],
                ignores_all_exceptions: false,
                optimization_level: 1,
            }
        );
        let release = read(project, Some("Release"));
        assert_eq!(release.optimization_level, 3);

        // The layout of older versions of Lazarus.
        let project = r#"<CONFIG><Debugging><Exceptions Count="1" IgnoreAll="True">
              <Item1><Name Value="EOld"/></Item1>
            </Exceptions></Debugging></CONFIG>"#;
        let options = read(project, None);
        assert_eq!(options.ignored_exceptions, ["EOld"]);
        assert!(options.ignores_all_exceptions);
    }

    #[test]
    fn programs_of_free_pascal() {
        for version in [
            "FPC 3.2.2 [2021/05/15] for x86_64 - Linux",
            "FPC 3.3.1-18382-gdbf18e9d29-dirty [2025/08/14] for x86_64 - Linux",
        ] {
            for padding in [0, 100, (1 << 20) - 10, (1 << 20) - 1, (2 << 20) + 5] {
                let mut data = vec![b'F'; padding];
                data.extend_from_slice(version.as_bytes());
                assert!(
                    contains_compiler_version(data.as_slice()).unwrap(),
                    "{padding}"
                );
            }
        }
        for other in [
            "",
            "FPC ",
            "the FPC compiler",
            "FPC 3",
            "FPC 3.2.2 or newer [x]",
        ] {
            assert!(!contains_compiler_version(other.as_bytes()).unwrap());
        }
    }
}
