//! A workspace in a temporary directory in which nothing is installed.

use std::path::{Path, PathBuf};

use lsp_types::{
    PartialResultParams, Position, TextDocumentIdentifier, TextDocumentPositionParams, Uri,
    WorkDoneProgressParams,
};
use tempfile::TempDir;

use super::{FileView, uri_of_path};
use crate::{
    project::{
        model::ProjectModel,
        settings::{ServerSettings, SystemEnvironment},
    },
    workspace::Workspace,
};

pub struct TestWorkspace {
    pub workspace: Workspace,
    directory: TempDir,
}

impl TestWorkspace {
    /// `files` are paths relative to the root with their content.
    pub fn new(files: &[(&str, &str)]) -> Self {
        Self::with_settings(files, ServerSettings::default())
    }

    pub fn with_settings(files: &[(&str, &str)], settings: ServerSettings) -> Self {
        let directory = tempfile::tempdir().unwrap();
        for (name, content) in files {
            let path = directory.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        let model = ProjectModel::load(
            settings,
            vec![directory.path().to_path_buf()],
            SystemEnvironment::isolated(&directory.path().join("home")),
        );
        Self {
            workspace: Workspace::new(model),
            directory,
        }
    }

    pub fn root(&self) -> &Path {
        self.directory.path()
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.root().join(name)
    }

    pub fn uri(&self, name: &str) -> Uri {
        uri_of_path(&self.path(name)).unwrap()
    }

    pub fn view(&self, name: &str) -> FileView {
        FileView::of_path(&self.workspace, &self.path(name))
            .unwrap()
            .unwrap()
    }

    pub fn document(&self, name: &str) -> TextDocumentIdentifier {
        TextDocumentIdentifier::new(self.uri(name))
    }

    pub fn position(&self, name: &str, position: Position) -> TextDocumentPositionParams {
        TextDocumentPositionParams::new(self.document(name), position)
    }
}

pub fn no_progress() -> WorkDoneProgressParams {
    WorkDoneProgressParams::default()
}

pub fn no_partial_results() -> PartialResultParams {
    PartialResultParams::default()
}

/// Takes the `|` out of the text and returns where it was.
pub fn take_cursor(text: &str) -> (String, usize) {
    let offset = text.find('|').expect("the text has no cursor");
    let mut text = text.to_owned();
    text.remove(offset);
    (text, offset)
}

/// Files with named positions. `«name»` in the text of a file marks what follows it and is taken out.
pub struct Fixture {
    pub files: TestWorkspace,
    markers: Vec<(String, PathBuf, usize)>,
}

impl Fixture {
    pub fn new(files: &[(&str, &str)]) -> Self {
        Self::with_settings(files, ServerSettings::default())
    }

    pub fn with_settings(files: &[(&str, &str)], settings: ServerSettings) -> Self {
        let mut markers = Vec::new();
        let mut contents = Vec::new();
        for (file, text) in files {
            let mut content = String::new();
            let mut rest = *text;
            while let Some((before, after)) = rest.split_once('«') {
                let (name, after) = after.split_once('»').expect("the marker has no end");
                content.push_str(before);
                markers.push((name.to_owned(), PathBuf::from(file), content.len()));
                rest = after;
            }
            content.push_str(rest);
            contents.push((*file, content));
        }
        let contents: Vec<(&str, &str)> = contents
            .iter()
            .map(|(file, content)| (*file, content.as_str()))
            .collect();
        let files = TestWorkspace::with_settings(&contents, settings);
        for (_, path, _) in &mut markers {
            *path = files.root().join(&*path);
        }
        Self { files, markers }
    }

    pub fn workspace(&self) -> &Workspace {
        &self.files.workspace
    }

    fn source(&self, path: &Path) -> std::sync::Arc<crate::text::SourceText> {
        self.files.workspace.source(path).unwrap()
    }

    pub fn position(&self, marker: &str) -> TextDocumentPositionParams {
        let (_, path, offset) = self
            .markers
            .iter()
            .find(|(name, ..)| name == marker)
            .unwrap_or_else(|| panic!("there is no marker {marker}"));
        TextDocumentPositionParams::new(
            TextDocumentIdentifier::new(uri_of_path(path).unwrap()),
            self.source(path).position(*offset),
        )
    }

    /// The name of the marker at the start of a location, or else the file with the position.
    pub fn name_of(&self, uri: &Uri, position: Position) -> String {
        let path = uri.to_file_path().unwrap();
        let offset = self.source(&path).offset(position);
        let marker = self
            .markers
            .iter()
            .find(|(_, marked, start)| *marked == path && *start == offset);
        match marker {
            Some((name, ..)) => name.clone(),
            None => format!(
                "{}:{}:{}",
                path.strip_prefix(self.files.root())
                    .unwrap_or(&path)
                    .display(),
                position.line + 1,
                position.character + 1
            ),
        }
    }

    #[allow(dead_code)]
    pub fn names_of<'a>(
        &self,
        locations: impl IntoIterator<Item = &'a lsp_types::Location>,
    ) -> Vec<String> {
        locations
            .into_iter()
            .map(|location| self.name_of(&location.uri, location.range.start))
            .collect()
    }

    /// The text of a location.
    #[allow(dead_code)]
    pub fn text(&self, uri: &Uri, range: lsp_types::Range) -> String {
        let source = self.source(&uri.to_file_path().unwrap());
        let start = source.offset(range.start);
        let end = source.offset(range.end);
        source.text[start..end].to_owned()
    }
}
