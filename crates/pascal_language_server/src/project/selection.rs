//! The projects, build modes and targets which the user has chosen, kept between sessions. The
//! server writes them, and the editor's build tasks and debugger read them.

use std::{
    collections::BTreeMap,
    fs,
    io::{ErrorKind, Write as _},
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use super::{
    files::normalize_path, model::ProjectModel, projects::ProjectChoice,
    settings::SystemEnvironment, target::Target,
};

/// Set by the editor for the server. The editor can be started with another data directory, so the
/// server must not guess the location.
pub const STATE_DIRECTORY_VARIABLE: &str = "ZED_PASCAL_STATE_DIRECTORY";

const FILE_NAME: &str = "selected_projects.json";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StoredChoice {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_mode: Option<String>,
    /// `x86_64-linux`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// What the user has chosen in one workspace.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Selection {
    /// `None` means that every file belongs to the project which suits it best.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_file: Option<PathBuf>,
    /// By project file. The choices of a project remain when another one is selected.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub choices: BTreeMap<PathBuf, StoredChoice>,
}

impl Selection {
    /// Remembers the build mode and target of a project. `None` stands for those of the project.
    pub fn choose(&mut self, project_file: &Path, choice: StoredChoice) {
        let project_file = normalize_path(project_file);
        if choice == StoredChoice::default() {
            self.choices.remove(&project_file);
        } else {
            self.choices.insert(project_file, choice);
        }
    }

    /// Has to be called after loading a model. Returns whether contexts have changed.
    pub fn apply(&self, model: &mut ProjectModel) -> bool {
        let mut changed = model.select_project(self.project_file.as_deref());
        for (project_file, choice) in &self.choices {
            changed |= model.choose(
                project_file,
                ProjectChoice {
                    build_mode: choice.build_mode.clone(),
                    target: choice.target.as_deref().and_then(Target::parse),
                },
            );
        }
        changed
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct StateFile {
    /// By workspace root.
    workspaces: BTreeMap<PathBuf, Selection>,
}

/// The file with the selections of all workspaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectionStore {
    file: PathBuf,
}

impl SelectionStore {
    pub fn new(state_directory: &Path) -> Self {
        Self {
            file: state_directory.join(FILE_NAME),
        }
    }

    /// The store at the place the editor has told, or where the editor keeps it by default.
    pub fn from_environment(environment: &SystemEnvironment) -> Option<Self> {
        if let Some(directory) = environment.variable(STATE_DIRECTORY_VARIABLE) {
            return Some(Self::new(Path::new(directory)));
        }
        let data_directory = if cfg!(target_os = "macos") {
            environment
                .home_path("Library/Application Support")?
                .join("Zed")
        } else if cfg!(windows) {
            Path::new(environment.variable("LOCALAPPDATA")?).join("Zed")
        } else {
            environment
                .variable("XDG_DATA_HOME")
                .map(PathBuf::from)
                .or_else(|| environment.home_path(".local/share"))?
                .join("zed")
        };
        Some(Self::new(&data_directory.join("pascal")))
    }

    /// The selection for a workspace, which is identified by its first root. A file that cannot be
    /// read counts as empty: the user can always choose again.
    pub fn load(&self, workspace_root: &Path) -> Selection {
        self.read()
            .workspaces
            .remove(&normalize_path(workspace_root))
            .unwrap_or_default()
    }

    pub fn save(&self, workspace_root: &Path, selection: &Selection) -> Result<()> {
        // Every window has a server of its own, so the file may have changed since it was read.
        let mut state = self.read();
        let workspace_root = normalize_path(workspace_root);
        if *selection == Selection::default() {
            state.workspaces.remove(&workspace_root);
        } else {
            state.workspaces.insert(workspace_root, selection.clone());
        }
        self.write(&state)
            .with_context(|| format!("failed to write {}", self.file.display()))
    }

    fn read(&self) -> StateFile {
        let text = match fs::read(&self.file) {
            Ok(text) => text,
            Err(error) => {
                if error.kind() != ErrorKind::NotFound {
                    log::warn!("failed to read {}: {error}", self.file.display());
                }
                return StateFile::default();
            }
        };
        serde_json::from_slice(&text).unwrap_or_else(|error| {
            log::warn!("failed to parse {}: {error}", self.file.display());
            StateFile::default()
        })
    }

    fn write(&self, state: &StateFile) -> Result<()> {
        let directory = self
            .file
            .parent()
            .context("the file has no parent directory")?;
        fs::create_dir_all(directory)?;
        // Renamed into place, as others may be reading the file.
        let temporary_file = directory.join(format!("{FILE_NAME}.{}", std::process::id()));
        let mut file = fs::File::create(&temporary_file)?;
        file.write_all(&serde_json::to_vec_pretty(state)?)?;
        drop(file);
        fs::rename(&temporary_file, &self.file)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn selections_are_kept_per_workspace() {
        let directory = tempfile::tempdir().unwrap();
        let store = SelectionStore::new(&directory.path().join("state"));
        let first = Path::new("/work/first");
        let second = Path::new("/work/second");
        assert_eq!(store.load(first), Selection::default());

        let mut selection = Selection {
            project_file: Some("/work/first/app.lpi".into()),
            ..Selection::default()
        };
        selection.choose(
            Path::new("/work/first/./app.lpi"),
            StoredChoice {
                build_mode: Some("Release".to_owned()),
                target: None,
            },
        );
        store.save(first, &selection).unwrap();
        store
            .save(
                second,
                &Selection {
                    project_file: Some("/work/second/other.dproj".into()),
                    ..Selection::default()
                },
            )
            .unwrap();
        assert_eq!(store.load(Path::new("/work/first/")), selection);
        assert_eq!(
            store.load(second).project_file.as_deref(),
            Some(Path::new("/work/second/other.dproj"))
        );

        selection.choose(Path::new("/work/first/app.lpi"), StoredChoice::default());
        assert!(selection.choices.is_empty());
        store.save(first, &Selection::default()).unwrap();
        assert_eq!(store.load(first), Selection::default());
        assert!(store.load(second).project_file.is_some());
    }

    #[test]
    fn the_editor_tells_the_location() {
        let mut environment = SystemEnvironment::isolated(Path::new("/home/user"));
        environment.set_variable(STATE_DIRECTORY_VARIABLE, "/data/pascal");
        assert_eq!(
            SelectionStore::from_environment(&environment),
            Some(SelectionStore::new(Path::new("/data/pascal")))
        );
    }

    #[test]
    fn damaged_files_count_as_empty() {
        let directory = tempfile::tempdir().unwrap();
        let store = SelectionStore::new(directory.path());
        fs::write(directory.path().join(FILE_NAME), "{\"workspaces\": [").unwrap();
        let root = Path::new("/work");
        assert_eq!(store.load(root), Selection::default());
        let selection = Selection {
            project_file: Some("/work/app.lpi".into()),
            ..Selection::default()
        };
        store.save(root, &selection).unwrap();
        assert_eq!(store.load(root), selection);
    }
}
