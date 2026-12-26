//! Paths written for another operating system, legacy text encodings and cached directory listings.

use std::{
    fs, io,
    path::{Component, MAIN_SEPARATOR, MAIN_SEPARATOR_STR, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use parking_lot::RwLock;
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use crate::text::decode;

/// Extensions of files holding a unit, in the order in which Free Pascal tries them.
pub const UNIT_EXTENSIONS: [&str; 3] = ["pp", "pas", "p"];

/// Bounds every walk over directories, for file systems with directory cycles (bind mounts).
const MAXIMUM_DEPTH: usize = 32;

/// Removes `.` and `..` without asking the file system.
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match result.components().next_back() {
                Some(Component::Normal(_)) => {
                    result.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => result.push(".."),
            },
            other => result.push(other.as_os_str()),
        }
    }
    result
}

/// Resolves a path of a project file. Projects are shared between operating systems, so both
/// separators are accepted everywhere.
pub fn resolve_path(base: &Path, path: &str) -> PathBuf {
    let path = path.trim().replace(['\\', '/'], MAIN_SEPARATOR_STR);
    if has_drive(&path) {
        return normalize_path(Path::new(&path));
    }
    normalize_path(&base.join(path))
}

/// Whether this is an absolute path of a Windows system, which only Windows itself recognizes.
fn has_drive(path: &str) -> bool {
    let mut characters = path.chars();
    characters
        .next()
        .is_some_and(|drive| drive.is_ascii_alphabetic())
        && characters.next() == Some(':')
        && characters.next() == Some(MAIN_SEPARATOR)
}

/// Files are found under any spelling of their name.
pub const IGNORES_CASE: bool = cfg!(any(windows, target_os = "macos"));

/// The key under which two spellings of one file compare equal on this operating system.
pub fn path_key(path: &Path) -> PathBuf {
    if IGNORES_CASE {
        PathBuf::from(path.to_string_lossy().to_lowercase())
    } else {
        path.to_path_buf()
    }
}

pub fn starts_with(path: &Path, directory: &Path) -> bool {
    if IGNORES_CASE {
        path_key(path).starts_with(path_key(directory))
    } else {
        path.starts_with(directory)
    }
}

/// The lowercase extension without the dot.
pub fn extension(path: &Path) -> String {
    path.extension()
        .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

pub fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub fn file_stem(path: &Path) -> String {
    path.file_stem()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub fn parent_directory(path: &Path) -> PathBuf {
    path.parent().map(Path::to_path_buf).unwrap_or_default()
}

/// `foo.pas` -> `foo`, for file names which can hold a unit.
pub fn unit_name_of_file(file_name: &str) -> Option<&str> {
    let (stem, extension) = file_name.rsplit_once('.')?;
    (!stem.is_empty()
        && UNIT_EXTENSIONS
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(extension)))
    .then_some(stem)
}

pub fn read_text(path: &Path) -> io::Result<String> {
    Ok(decode(&fs::read(path)?).0.to_string())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectoryEntry {
    pub name: Box<str>,
    pub is_directory: bool,
}

/// The entries of one directory, found by name without regard to case.
#[derive(Debug, Default)]
pub struct DirectoryListing {
    exists: bool,
    entries: FxHashMap<Box<str>, SmallVec<[DirectoryEntry; 1]>>,
    units: FxHashMap<Box<str>, SmallVec<[Box<str>; 1]>>,
}

impl DirectoryListing {
    pub fn read(directory: &Path) -> Self {
        let mut names = match read_directory(directory) {
            Ok(names) => names,
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound {
                    log::debug!("failed to list {}: {error}", directory.display());
                }
                return Self::default();
            }
        };
        // Makes the choice between names which differ in case only independent of the disk order.
        names.sort_by(|left, right| left.name.cmp(&right.name));
        let mut listing = Self {
            exists: true,
            ..Self::default()
        };
        for extension in UNIT_EXTENSIONS {
            for entry in names.iter().filter(|entry| !entry.is_directory) {
                if let Some((stem, found)) = entry.name.rsplit_once('.')
                    && found.eq_ignore_ascii_case(extension)
                {
                    listing
                        .units
                        .entry(stem.to_lowercase().into_boxed_str())
                        .or_default()
                        .push(entry.name.clone());
                }
            }
        }
        for entry in names {
            listing
                .entries
                .entry(entry.name.to_lowercase().into_boxed_str())
                .or_default()
                .push(entry);
        }
        listing
    }

    pub fn exists(&self) -> bool {
        self.exists
    }

    pub fn entry(&self, name: &str) -> Option<&DirectoryEntry> {
        let candidates = self.entries.get(name.to_lowercase().as_str())?;
        candidates
            .iter()
            .find(|entry| &*entry.name == name)
            .or_else(|| candidates.first())
    }

    /// The file which holds the unit. `name` may contain dots.
    pub fn unit_file(&self, name: &str) -> Option<&str> {
        let candidates = self.units.get(name.to_lowercase().as_str())?;
        candidates
            .iter()
            .find(|file| unit_name_of_file(file) == Some(name))
            .or_else(|| candidates.first())
            .map(|file| &**file)
    }

    /// File names of all units, in no particular order.
    pub fn unit_files(&self) -> impl Iterator<Item = &str> {
        self.units
            .values()
            .filter_map(|files| files.first())
            .map(|file| &**file)
    }

    pub fn entries(&self) -> impl Iterator<Item = &DirectoryEntry> {
        self.entries.values().flatten()
    }
}

fn read_directory(directory: &Path) -> io::Result<Vec<DirectoryEntry>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(directory)? {
        // An entry can disappear while the directory is read; the others are still useful.
        let Ok(entry) = entry else { continue };
        let Ok(mut file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            match fs::metadata(entry.path()) {
                Ok(metadata) => file_type = metadata.file_type(),
                Err(_) => continue,
            }
        }
        entries.push(DirectoryEntry {
            name: entry
                .file_name()
                .to_string_lossy()
                .into_owned()
                .into_boxed_str(),
            is_directory: file_type.is_dir(),
        });
    }
    Ok(entries)
}

/// Listings of every directory asked for so far, shared by all compilation contexts.
#[derive(Debug, Default)]
pub struct DirectoryCache {
    listings: RwLock<FxHashMap<PathBuf, Arc<DirectoryListing>>>,
    generation: AtomicU64,
}

impl DirectoryCache {
    pub fn listing(&self, directory: &Path) -> Arc<DirectoryListing> {
        if let Some(listing) = self.listings.read().get(directory) {
            return listing.clone();
        }
        let listing = Arc::new(DirectoryListing::read(directory));
        self.listings
            .write()
            .entry(directory.to_path_buf())
            .or_insert(listing)
            .clone()
    }

    /// Whether the directory contained the file when it was listed. `None` if it was not listed yet.
    pub fn is_listed(&self, path: &Path) -> Option<bool> {
        let listings = self.listings.read();
        let listing = listings.get(path.parent()?)?;
        Some(
            listing
                .entry(&path.file_name()?.to_string_lossy())
                .is_some(),
        )
    }

    /// Changes whenever a listing has been dropped, so results computed from listings can be
    /// cached together with this number.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Forgets what is known about `path` and the directory containing it. Call this when a file or
    /// directory has been created, deleted or renamed.
    pub fn invalidate(&self, path: &Path) {
        let mut listings = self.listings.write();
        if IGNORES_CASE {
            // The listing may have been made for another spelling.
            let path = path_key(path);
            listings.retain(|directory, _| {
                let directory = path_key(directory);
                !directory.starts_with(&path) && path.parent() != Some(directory.as_path())
            });
        } else {
            listings.retain(|directory, _| !directory.starts_with(path));
            if let Some(parent) = path.parent() {
                listings.remove(parent);
            }
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    pub fn clear(&self) {
        self.listings.write().clear();
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    /// The directory with its spelling on disk, if it exists.
    pub fn find_directory(&self, path: &Path) -> Option<PathBuf> {
        let exists = self.listing(path).exists();
        if exists && !IGNORES_CASE {
            return Some(path.to_path_buf());
        }
        // Without regard to case a directory exists under any spelling, but the editor would take
        // the files of another spelling for files outside of the project.
        self.find_in_parent(path)
            .or_else(|| exists.then(|| path.to_path_buf()))
    }

    fn find_in_parent(&self, path: &Path) -> Option<PathBuf> {
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())?;
        let name = path.file_name()?.to_string_lossy();
        let parent = self.find_directory(parent)?;
        let listing = self.listing(&parent);
        let entry = listing.entry(&name).filter(|entry| entry.is_directory)?;
        let found = parent.join(&*entry.name);
        // A directory which exists but can not be read.
        self.listing(&found).exists().then_some(found)
    }

    /// The file with its spelling on disk, if it exists.
    pub fn find_file(&self, path: &Path) -> Option<PathBuf> {
        let parent = self.find_directory(path.parent()?)?;
        let name = path.file_name()?.to_string_lossy();
        let listing = self.listing(&parent);
        let entry = listing.entry(&name).filter(|entry| !entry.is_directory)?;
        Some(parent.join(&*entry.name))
    }

    pub fn find_unit(&self, directory: &Path, name: &str) -> Option<PathBuf> {
        let listing = self.listing(directory);
        Some(directory.join(listing.unit_file(name)?))
    }

    /// The directories a search path entry stands for. Lazarus accepts `dir/*` for all direct sub
    /// directories and `dir/**` for all below, Free Pascal's configuration files `dir/*/sub`.
    pub fn expand_directories(&self, pattern: &Path) -> Vec<PathBuf> {
        let mut directories = vec![PathBuf::new()];
        let mut is_pattern = false;
        for component in pattern.components() {
            let text = component.as_os_str().to_string_lossy();
            if text == "*" || text == "**" {
                is_pattern = true;
                let mut expanded = Vec::new();
                for directory in &directories {
                    self.collect_sub_directories(directory, text == "**", 0, &mut expanded);
                }
                directories = expanded;
            } else {
                for directory in &mut directories {
                    directory.push(component.as_os_str());
                }
            }
        }
        if is_pattern {
            directories.retain(|directory| self.listing(directory).exists());
        }
        directories
    }

    fn collect_sub_directories(
        &self,
        directory: &Path,
        recursive: bool,
        depth: usize,
        result: &mut Vec<PathBuf>,
    ) {
        if depth >= MAXIMUM_DEPTH {
            return;
        }
        let listing = self.listing(directory);
        let mut names: Vec<&str> = listing
            .entries()
            .filter(|entry| entry.is_directory)
            .map(|entry| &*entry.name)
            // The default of the IDE's option for star directories.
            .filter(|name| !name.starts_with('.') && !name.eq_ignore_ascii_case("backup"))
            .collect();
        names.sort_unstable();
        for name in names {
            let sub_directory = directory.join(name);
            result.push(sub_directory.clone());
            if recursive && !is_symbolic_link(&sub_directory) {
                self.collect_sub_directories(&sub_directory, recursive, depth + 1, result);
            }
        }
    }
}

fn is_symbolic_link(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink())
}

/// Like `par_iter().map().collect()`, but safe inside of a `OnceLock`: a thread of rayon that waits
/// for its own work runs other tasks meanwhile, and one of them could wait for the same lock.
pub fn map_in_parallel<Item: Sync, Output: Send>(
    items: &[Item],
    function: impl Fn(&Item) -> Output + Sync,
) -> Vec<Output> {
    const SMALLEST_CHUNK: usize = 8;
    const MAXIMUM_THREADS: usize = 8;
    let threads = std::thread::available_parallelism()
        .map_or(1, |count| count.get())
        .min(MAXIMUM_THREADS);
    let chunk_size = items.len().div_ceil(threads).max(SMALLEST_CHUNK);
    if items.len() <= chunk_size {
        return items.iter().map(function).collect();
    }
    let function = &function;
    std::thread::scope(|scope| {
        let workers: Vec<_> = items
            .chunks(chunk_size)
            .map(|chunk| scope.spawn(move || chunk.iter().map(function).collect::<Vec<_>>()))
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| match worker.join() {
                Ok(outputs) => outputs,
                Err(panic) => std::panic::resume_unwind(panic),
            })
            .collect()
    })
}

pub struct WalkOptions<'a> {
    pub maximum_depth: usize,
    /// Stops after this many directories, for someone who opens their home directory.
    pub maximum_directories: usize,
    pub enter_directory: &'a (dyn Fn(&str) -> bool + Sync),
    pub accept_file: &'a (dyn Fn(&str) -> bool + Sync),
}

#[derive(Debug, Default)]
pub struct WalkResult {
    /// Relative to the root and sorted, always with `/`.
    pub files: Vec<String>,
    pub truncated: bool,
}

/// Lists the files below `root`. Links to directories are not followed.
pub fn walk_files(root: &Path, options: &WalkOptions) -> WalkResult {
    let mut files = Vec::new();
    let mut level = vec![String::new()];
    let mut visited = 0;
    let mut truncated = false;
    for _ in 0..options.maximum_depth.max(1) {
        if level.is_empty() {
            break;
        }
        if visited + level.len() > options.maximum_directories {
            truncated = true;
            level.truncate(options.maximum_directories.saturating_sub(visited));
        }
        visited += level.len();
        let listed = map_in_parallel(&level, |relative| list_for_walk(root, relative, options));
        level = Vec::new();
        for (directory_files, directories) in listed {
            files.extend(directory_files);
            level.extend(directories);
        }
    }
    files.sort_unstable();
    WalkResult { files, truncated }
}

fn list_for_walk(root: &Path, relative: &str, options: &WalkOptions) -> (Vec<String>, Vec<String>) {
    let mut files = Vec::new();
    let mut directories = Vec::new();
    let entries = match fs::read_dir(root.join(relative)) {
        Ok(entries) => entries,
        Err(error) => {
            log::debug!("failed to list {relative} in {}: {error}", root.display());
            return (files, directories);
        }
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // Build tools like Cargo mark directories with generated files this way.
        if name == "CACHEDIR.TAG" {
            return (Vec::new(), Vec::new());
        }
        let path = if relative.is_empty() {
            name.to_string()
        } else {
            format!("{relative}/{name}")
        };
        if file_type.is_dir() {
            if (options.enter_directory)(&name) {
                directories.push(path);
            }
        } else if (options.accept_file)(&name) {
            files.push(path);
        }
    }
    (files, directories)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_of_other_systems_resolve() {
        let base = Path::new("/project/source");
        assert_eq!(
            resolve_path(base, r"..\libs\.\core\"),
            Path::new("/project/libs/core")
        );
        assert_eq!(resolve_path(base, "../../../.."), Path::new("/"));
        assert_eq!(resolve_path(base, ""), Path::new("/project/source"));
    }

    #[test]
    fn lookups_ignore_case() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let sources = directory.path().join("Sources");
        fs::create_dir(&sources)?;
        fs::write(sources.join("ACBrNFe.pas"), "")?;
        fs::write(sources.join("Vcl.Forms.PAS"), "")?;
        fs::write(sources.join("both.pas"), "")?;
        fs::write(sources.join("both.pp"), "")?;
        let cache = DirectoryCache::default();
        assert_eq!(
            cache.find_unit(&sources, "acbrnfe"),
            Some(sources.join("ACBrNFe.pas"))
        );
        assert_eq!(
            cache.find_unit(&sources, "vcl.forms"),
            Some(sources.join("Vcl.Forms.PAS"))
        );
        assert_eq!(
            cache.find_unit(&sources, "Both"),
            Some(sources.join("both.pp"))
        );
        let found = cache.find_file(&directory.path().join("SOURCES/acbrnfe.PAS"));
        assert!(found.is_some_and(|path| path.exists()));
        assert_eq!(
            cache.find_file(&directory.path().join("missing/a.pas")),
            None
        );
        Ok(())
    }

    #[test]
    fn invalidation_shows_new_files() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let cache = DirectoryCache::default();
        let path = directory.path().join("sub/new.pas");
        assert_eq!(cache.find_file(&path), None);
        let generation = cache.generation();
        fs::create_dir(directory.path().join("sub"))?;
        fs::write(&path, "")?;
        cache.invalidate(&directory.path().join("sub"));
        assert_eq!(cache.find_file(&path), Some(path));
        assert!(cache.generation() > generation);
        Ok(())
    }

    #[test]
    fn star_directories_expand() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        for path in ["a/b/c", "d", "backup/x", ".git/x"] {
            fs::create_dir_all(root.join(path))?;
        }
        let cache = DirectoryCache::default();
        assert_eq!(
            cache.expand_directories(&root.join("*")),
            [root.join("a"), root.join("d")]
        );
        assert_eq!(
            cache.expand_directories(&root.join("**")),
            [
                root.join("a"),
                root.join("a/b"),
                root.join("a/b/c"),
                root.join("d")
            ]
        );
        assert_eq!(
            cache.expand_directories(&root.join("*/b")),
            [root.join("a/b")]
        );
        assert_eq!(
            cache.expand_directories(&root.join("none")),
            [root.join("none")]
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn walking_survives_link_cycles_and_limits() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::create_dir_all(root.join("a/b"))?;
        fs::write(root.join("a/b/unit.pas"), "")?;
        std::os::unix::fs::symlink(root, root.join("a/loop"))?;
        let cache = DirectoryCache::default();
        assert_eq!(cache.expand_directories(&root.join("**")).len(), 3);

        let options = WalkOptions {
            maximum_depth: 10,
            maximum_directories: 100,
            enter_directory: &|_| true,
            accept_file: &|name| name.ends_with(".pas"),
        };
        let result = walk_files(root, &options);
        assert_eq!(result.files, ["a/b/unit.pas"]);
        assert!(!result.truncated);
        let result = walk_files(
            root,
            &WalkOptions {
                maximum_directories: 1,
                ..options
            },
        );
        assert!(result.truncated);
        assert!(result.files.is_empty());
        Ok(())
    }
}
