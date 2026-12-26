//! Texts of open documents and of files on disk.

use std::{
    borrow::Cow,
    fs::{self, File},
    io::{self, ErrorKind, Read as _},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::SystemTime,
};

use parking_lot::RwLock;
use rayon::prelude::*;
use rustc_hash::FxHashMap;

use crate::{
    project::{
        files::{IGNORES_CASE, path_key},
        model::FileChange,
    },
    syntax::Name,
    text::SourceText,
};

/// A document the editor has opened. Its text wins over the file.
#[derive(Clone, Debug)]
pub struct Document {
    pub path: Arc<Path>,
    pub version: i32,
    pub source: Arc<SourceText>,
}

/// Equal for two spellings of one file. Borrowed where the file system distinguishes case.
pub(super) fn file_key(path: &Path) -> Cow<'_, Path> {
    if IGNORES_CASE {
        Cow::Owned(path_key(path))
    } else {
        Cow::Borrowed(path)
    }
}

/// What tells that a file has changed on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    modified: Option<SystemTime>,
    length: u64,
}

impl Stamp {
    fn new(metadata: &fs::Metadata) -> Self {
        Self {
            modified: metadata.modified().ok(),
            length: metadata.len(),
        }
    }

    fn read(path: &Path) -> Option<Self> {
        fs::metadata(path).ok().map(|metadata| Self::new(&metadata))
    }
}

#[derive(Clone, Debug)]
enum Content {
    /// `None` when the file is missing or can not be read.
    Loaded(Option<Arc<SourceText>>),
    /// The file has been read, but the text did not have to be kept.
    Unloaded,
}

#[derive(Clone, Debug)]
struct DiskFile {
    content: Content,
    stamp: Option<Stamp>,
    /// The file has changed since something was computed from it, which nobody has told yet.
    is_outdated: bool,
}

impl DiskFile {
    fn new(source: Option<Arc<SourceText>>, stamp: Option<Stamp>) -> Self {
        Self {
            content: Content::Loaded(source),
            stamp,
            is_outdated: false,
        }
    }

    fn unload(&mut self) {
        // That a file is missing takes no memory.
        if matches!(self.content, Content::Loaded(Some(_))) {
            self.content = Content::Unloaded;
        }
    }

    fn source(&self) -> Option<&Arc<SourceText>> {
        match &self.content {
            Content::Loaded(source) => source.as_ref(),
            Content::Unloaded => None,
        }
    }

    fn read(path: &Path) -> Self {
        match Self::try_read(path) {
            Ok(file) => file,
            Err(error) => {
                if error.kind() != ErrorKind::NotFound {
                    log::warn!("failed to read {}: {error}", path.display());
                }
                Self::new(None, Stamp::read(path))
            }
        }
    }

    fn try_read(path: &Path) -> io::Result<Self> {
        let mut file = File::open(path)?;
        // Taken before the content, so that a change in between is noticed later.
        let stamp = Stamp::new(&file.metadata()?);
        let mut bytes = Vec::with_capacity(stamp.length as usize + 1);
        file.read_to_end(&mut bytes)?;
        let source = Arc::new(SourceText::from_bytes(&bytes));
        Ok(Self::new(Some(source), Some(stamp)))
    }
}

/// What searches want to know about a file, without its text.
#[derive(Debug)]
pub(super) struct FileFacts {
    /// The arguments of all include directives as written, also those in inactive code.
    pub includes: Box<[Box<str>]>,
    words: OnceLock<Box<[u32]>>,
    stamp: Option<Stamp>,
}

impl FileFacts {
    fn new(text: &str, stamp: Option<Stamp>) -> Self {
        Self {
            includes: include_arguments(text),
            words: OnceLock::new(),
            stamp,
        }
    }

    /// For a text which is not kept.
    fn with_words(file: &DiskFile) -> Self {
        let text = file.source().map_or("", |source| &source.text);
        let facts = Self::new(text, file.stamp);
        facts.words.get_or_init(|| word_hashes(text));
        facts
    }
}

/// The current state of a file on disk, read before the workspace is changed.
pub(super) struct FileRefresh {
    key: Arc<Path>,
    file: Option<DiskFile>,
    facts: Option<FileFacts>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct FileEffects {
    /// Whether [`FileStore::source`] returns another text.
    pub text_changed: bool,
    pub includes_changed: bool,
}

#[derive(Default)]
pub(super) struct FileStore {
    documents: FxHashMap<Arc<Path>, Document>,
    disk: RwLock<FxHashMap<Arc<Path>, DiskFile>>,
    facts: RwLock<FxHashMap<Arc<Path>, Arc<FileFacts>>>,
}

impl FileStore {
    pub fn document(&self, path: &Path) -> Option<&Document> {
        self.documents.get(&*file_key(path))
    }

    /// Whether the text of this file is already in memory.
    pub fn is_known(&self, path: &Path) -> bool {
        let key = file_key(path);
        self.documents.contains_key(&*key) || self.disk.read().contains_key(&*key)
    }

    pub fn documents(&self) -> impl Iterator<Item = &Document> {
        self.documents.values()
    }

    pub fn source(&self, path: &Path) -> Option<Arc<SourceText>> {
        self.source_and_keep(path, u64::MAX)
    }

    /// Keeps the text in memory only if it is not longer than `maximum_length`.
    pub fn source_and_keep(&self, path: &Path, maximum_length: u64) -> Option<Arc<SourceText>> {
        let key = file_key(path);
        if let Some(document) = self.documents.get(&*key) {
            return Some(document.source.clone());
        }
        if let Some(file) = self.disk.read().get(&*key)
            && let Content::Loaded(source) = &file.content
        {
            return source.clone();
        }
        let mut file = DiskFile::read(path);
        let source = file.source().cloned();
        if file
            .stamp
            .is_some_and(|stamp| stamp.length > maximum_length)
        {
            file.unload();
        }
        let mut disk = self.disk.write();
        let Some(known) = disk.get_mut(&*key) else {
            disk.insert(Arc::from(&*key), file);
            return source;
        };
        if let Content::Loaded(known) = &known.content {
            return known.clone();
        }
        file.is_outdated = known.is_outdated || known.stamp != file.stamp;
        *known = file;
        source
    }

    fn cached_source(&self, key: &Path) -> Option<Arc<SourceText>> {
        if let Some(document) = self.documents.get(key) {
            return Some(document.source.clone());
        }
        self.disk.read().get(key)?.source().cloned()
    }

    /// Lets go of the texts which are not a part of any tree.
    pub fn unload_unused(&self) {
        let mut unused = Vec::new();
        for file in self.disk.write().values_mut() {
            let is_unused = file.source().is_some_and(|source| {
                Arc::strong_count(source) == 1 && Arc::strong_count(&source.text) == 1
            });
            if is_unused {
                unused.push(std::mem::replace(&mut file.content, Content::Unloaded));
            }
        }
    }

    /// Sets the text of an open document. Returns whether the text of the file has changed for the
    /// users of [`Self::source`].
    pub fn set_document(&mut self, path: &Path, version: i32, source: SourceText) -> bool {
        let key = file_key(path);
        let current = self.cached_source(&key);
        // Whoever keeps the old text keeps its tree and everything computed from it, so opening or
        // saving a file must not look like a change.
        let (source, is_changed) = match current {
            Some(current) if current.text == source.text => (current, false),
            _ => (Arc::new(source), true),
        };
        let document = Document {
            path: path.into(),
            version,
            source,
        };
        self.documents.insert(Arc::from(&*key), document);
        is_changed
    }

    /// Returns whether the file on disk differs from the document.
    pub fn close_document(&mut self, path: &Path) -> bool {
        let key = file_key(path);
        let Some(document) = self.documents.remove(&*key) else {
            return false;
        };
        let mut file = DiskFile::read(path);
        let is_same = file
            .source()
            .is_some_and(|source| source.text == document.source.text);
        if is_same {
            file.content = Content::Loaded(Some(document.source));
        }
        self.disk.get_mut().insert(Arc::from(&*key), file);
        !is_same
    }

    /// Reads a file again which may have changed on disk, as far as it is known at all.
    pub fn read_again(&self, path: &Path) -> FileRefresh {
        let key: Arc<Path> = Arc::from(&*file_key(path));
        let has_facts = self.facts.read().contains_key(&key) && !self.documents.contains_key(&key);
        let is_loaded = self
            .disk
            .read()
            .get(&key)
            .map(|file| matches!(file.content, Content::Loaded(_)));
        let file = match (is_loaded, has_facts) {
            (Some(true), _) | (_, true) => Some(DiskFile::read(path)),
            (Some(false), false) => Some(DiskFile {
                content: Content::Unloaded,
                stamp: Stamp::read(path),
                is_outdated: false,
            }),
            (None, false) => None,
        };
        let facts = file
            .as_ref()
            .filter(|_| has_facts)
            .map(FileFacts::with_words);
        FileRefresh { key, file, facts }
    }

    pub fn apply(&mut self, refresh: FileRefresh) -> FileEffects {
        let FileRefresh { key, file, facts } = refresh;
        let mut effects = FileEffects::default();
        if let Some(mut file) = file
            && let Some(known) = self.disk.get_mut().get_mut(&key)
        {
            let is_same = match (&known.content, &file.content) {
                (Content::Loaded(Some(old)), Content::Loaded(Some(new))) => old.text == new.text,
                (Content::Loaded(old), Content::Loaded(new)) => old.is_none() && new.is_none(),
                _ => known.stamp == file.stamp,
            };
            let is_changed = !is_same || known.is_outdated;
            if is_same || matches!(known.content, Content::Unloaded) {
                file.content = std::mem::replace(&mut known.content, Content::Unloaded);
            }
            if file.stamp.is_none() {
                file.content = Content::Loaded(None);
            }
            *known = file;
            effects.text_changed = is_changed && !self.documents.contains_key(&key);
        }
        if let Some(facts) = facts {
            let facts = Arc::new(facts);
            let old = self.facts.get_mut().insert(key, facts.clone());
            effects.includes_changed = old.is_none_or(|old| old.includes != facts.includes);
        }
        effects
    }

    /// The files in memory below a directory.
    pub fn known_files_below(&self, directory: &Path) -> Vec<PathBuf> {
        let key = file_key(directory);
        self.disk
            .read()
            .keys()
            .filter(|file| file.starts_with(&*key))
            .map(|file| file.to_path_buf())
            .collect()
    }

    /// Compares all files in memory with the disk, for systems without reliable notifications. The
    /// paths have the spelling of [`file_key`].
    pub fn outdated(&self) -> Vec<(PathBuf, FileChange)> {
        let mut known: FxHashMap<Arc<Path>, Option<Stamp>> = self
            .facts
            .read()
            .iter()
            .filter(|(path, _)| !self.documents.contains_key(*path))
            .map(|(path, facts)| (path.clone(), facts.stamp))
            .collect();
        for (path, file) in self.disk.read().iter() {
            // Nothing equals the stamp of a file which has changed already.
            let stamp = file.stamp.filter(|_| !file.is_outdated);
            known.insert(path.clone(), stamp);
        }
        known
            .into_par_iter()
            .filter_map(|(path, stamp)| {
                let current = Stamp::read(&path);
                let change = match (stamp, current) {
                    _ if stamp == current => return None,
                    (Some(_), None) => FileChange::Deleted,
                    (None, _) => FileChange::Created,
                    _ => FileChange::Changed,
                };
                Some((path.to_path_buf(), change))
            })
            .collect()
    }

    /// Returns whether the include directives of an open or just closed document are different from
    /// what was known. Has to be called after its text has changed.
    pub fn refresh_facts(&mut self, path: &Path) -> bool {
        let key = file_key(path);
        let Some(old) = self.facts.get_mut().remove(&*key) else {
            return false;
        };
        old.includes != self.facts(path).includes
    }

    /// Texts read only for this are not kept: a search visits every file of the workspace.
    pub fn facts(&self, path: &Path) -> Arc<FileFacts> {
        let key = file_key(path);
        if let Some(facts) = self.facts.read().get(&*key) {
            return facts.clone();
        }
        let facts = match self.cached_source(&key) {
            Some(source) => {
                let stamp = self.disk.read().get(&*key).and_then(|file| file.stamp);
                FileFacts::new(&source.text, stamp)
            }
            None => FileFacts::with_words(&DiskFile::read(path)),
        };
        self.facts
            .write()
            .entry(Arc::from(&*key))
            .or_insert_with(|| Arc::new(facts))
            .clone()
    }

    /// Whether the text contains one of the words. Comments, strings and inactive code count.
    pub fn contains_word(&self, path: &Path, words: &[u32]) -> bool {
        let facts = self.facts(path);
        let contained = facts.words.get_or_init(|| {
            self.source(path)
                .map(|source| word_hashes(&source.text))
                .unwrap_or_default()
        });
        words
            .iter()
            .any(|word| contained.binary_search(word).is_ok())
    }
}

/// 32 bits: with some thousand words in a file, one in a million files matches by accident, and those
/// who search look at the tokens anyway.
fn hash_word(lowercase: impl IntoIterator<Item = u8>) -> u32 {
    lowercase.into_iter().fold(0x811c_9dc5, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    })
}

pub(super) fn hash_name(name: Name) -> u32 {
    hash_word(name.as_str().bytes())
}

/// The hashes of all identifiers and words in a text, sorted.
fn word_hashes(text: &str) -> Box<[u32]> {
    let bytes = text.as_bytes();
    let is_start = |byte: u8| byte.is_ascii_alphabetic() || byte == b'_' || !byte.is_ascii();
    let mut hashes = Vec::with_capacity(bytes.len() / 8);
    let mut position = 0;
    while let Some(byte) = bytes.get(position) {
        if !is_start(*byte) {
            position += 1;
            continue;
        }
        let rest = bytes.get(position..).unwrap_or_default();
        let length = rest
            .iter()
            .position(|byte| !is_start(*byte) && !byte.is_ascii_digit())
            .unwrap_or(rest.len());
        let word = rest.get(..length).unwrap_or_default();
        hashes.push(match std::str::from_utf8(word) {
            Ok(word) if !word.is_ascii() => hash_word(word.to_lowercase().bytes()),
            _ => hash_word(word.iter().map(u8::to_ascii_lowercase)),
        });
        position += length;
    }
    hashes.sort_unstable();
    hashes.dedup();
    hashes.into_boxed_slice()
}

/// The arguments of `{$I name}` and `{$INCLUDE name}`, without those that insert the date and the
/// like or switch input/output checks.
fn include_arguments(text: &str) -> Box<[Box<str>]> {
    let mut result: Vec<Box<str>> = Vec::new();
    for (opening, closing) in [("{$", "}"), ("(*$", "*)")] {
        for (start, _) in text.match_indices(opening) {
            let rest = text.get(start + opening.len()..).unwrap_or_default();
            let length = rest
                .find(|character: char| !character.is_ascii_alphabetic())
                .unwrap_or(rest.len());
            let (name, argument) = rest.split_at(length);
            if !name.eq_ignore_ascii_case("i") && !name.eq_ignore_ascii_case("include") {
                continue;
            }
            let end = argument.find(closing).unwrap_or(argument.len());
            let argument = argument.get(..end).unwrap_or_default().trim();
            let argument = match argument.strip_prefix('\'') {
                Some(quoted) => quoted.split('\'').next().unwrap_or(quoted),
                None => argument.split_whitespace().next().unwrap_or_default(),
            };
            if !argument.is_empty()
                && !argument.starts_with(['%', '+', '-'])
                && !result.iter().any(|known| **known == *argument)
            {
                result.push(argument.into());
            }
        }
    }
    result.into_boxed_slice()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn include_directives_are_found() {
        let text = "{$I a.inc} {$i+} {$I-} {$INCLUDE 'b c.inc'} (*$I d*) {$I %DATE%} {$I a.inc}
            {$IFDEF X} {$include ../x/e.inc }{$ENDIF} {$R f.res} {$I";
        let includes: Vec<_> = include_arguments(text)
            .iter()
            .map(|i| i.to_string())
            .collect();
        assert_eq!(includes, ["a.inc", "b c.inc", "../x/e.inc", "d"]);
    }

    #[test]
    fn words_ignore_case_and_surroundings() {
        let words = word_hashes("procedure TFoo.Bar1(const Ação: string); { Baz }");
        let contains = |word: &str| words.binary_search(&hash_name(Name::new(word))).is_ok();
        for word in ["tfoo", "BAR1", "AÇÃO", "baz", "Procedure"] {
            assert!(contains(word), "{word}");
        }
        assert!(!contains("bar"));
        assert!(!contains("foo"));
    }
}
