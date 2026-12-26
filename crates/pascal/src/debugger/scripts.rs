use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash as _, Hasher as _},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result};
use fs::Fs;

pub const GDB_SCRIPT: &str = "pascal_gdb.py";
pub const LLDB_SCRIPT: &str = "pascal_lldb.py";

macro_rules! scripts {
    ($($name:literal),* $(,)?) => {
        &[$(($name, include_str!(concat!("scripts/", $name)))),*]
    };
}

const SCRIPTS: &[(&str, &str)] = scripts![
    "pascal_dap.py",
    "pascal_dap_breakpoints.py",
    "pascal_dap_exceptions.py",
    "pascal_dap_launch.py",
    "pascal_dap_server.py",
    "pascal_dap_stack.py",
    "pascal_dap_variables.py",
    "pascal_evaluator.py",
    "pascal_gdb.py",
    "pascal_gdb_backend.py",
    "pascal_gdb_calls.py",
    "pascal_gdb_symbols.py",
    "pascal_lldb.py",
    "pascal_reader.py",
    "pascal_sources.py",
    "pascal_types.py",
];

/// Writes the scripts for the debuggers below `parent` and returns their directory. Every version
/// has a directory of its own, because a running session can still load the scripts of another
/// version of the editor.
pub async fn install(fs: &Arc<dyn Fs>, parent: &Path) -> Result<PathBuf> {
    let mut hasher = DefaultHasher::new();
    SCRIPTS.hash(&mut hasher);
    let directory = parent.join(format!("scripts-{:016x}", hasher.finish()));
    fs.create_dir(&directory).await?;
    for (name, content) in SCRIPTS {
        let path = directory.join(name);
        if fs.load(&path).await.ok().as_deref() == Some(*content) {
            continue;
        }
        fs.atomic_write(path, (*content).to_owned())
            .await
            .with_context(|| format!("failed to write {name} to {}", directory.display()))?;
    }
    Ok(directory)
}

#[cfg(test)]
mod tests {
    use fs::FakeFs;
    use gpui::TestAppContext;
    use pretty_assertions::assert_eq;

    use super::*;

    #[gpui::test]
    async fn test_scripts_are_installed(cx: &mut TestAppContext) {
        let fake_fs = FakeFs::new(cx.executor());
        let fs: Arc<dyn Fs> = fake_fs.clone();
        let directory = install(&fs, Path::new("/adapters/Pascal")).await.unwrap();
        assert_eq!(directory.parent(), Some(Path::new("/adapters/Pascal")));
        for script in [GDB_SCRIPT, LLDB_SCRIPT] {
            assert!(fs.is_file(&directory.join(script)).await);
        }

        let damaged = directory.join("pascal_types.py");
        fs.atomic_write(damaged.clone(), "x".to_owned())
            .await
            .unwrap();
        assert_eq!(
            install(&fs, Path::new("/adapters/Pascal")).await.unwrap(),
            directory
        );
        assert!(fs.load(&damaged).await.unwrap().len() > 1);
    }

    #[test]
    fn every_script_is_embedded() {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/debugger/scripts");
        let mut files: Vec<String> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.ends_with(".py"))
            .collect();
        files.sort();
        let mut embedded: Vec<&str> = SCRIPTS.iter().map(|(name, _)| *name).collect();
        embedded.sort();
        assert_eq!(files, embedded);
    }
}
