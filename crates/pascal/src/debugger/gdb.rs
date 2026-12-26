use std::{ffi::OsStr, fmt, path::PathBuf};

use collections::HashMap;
use dap::adapters::DapDelegate;

/// Older versions have no debug adapter, or one without the requests which the scripts extend.
const MINIMUM_VERSION: u32 = 15;
const PYTHON_MARKER: &str = "pascal-debugger-python";

/// Why GDB can not be used.
#[derive(Debug, PartialEq, Eq)]
pub enum GdbProblem {
    NotFound(String),
    DoesNotStart(String, String),
    TooOld(String, String),
    WithoutPython(String),
}

impl fmt::Display for GdbProblem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(path) => write!(formatter, "GDB was not found ({path})")?,
            Self::DoesNotStart(path, error) => {
                write!(formatter, "GDB does not start ({path}): {error}")?
            }
            Self::TooOld(path, version) => write!(
                formatter,
                "GDB {version} is too old ({path}): version {MINIMUM_VERSION} or newer is needed"
            )?,
            Self::WithoutPython(path) => write!(
                formatter,
                "GDB was built without Python, which is needed to show Pascal values ({path})"
            )?,
        }
        write!(formatter, ". {}", installation_help())
    }
}

impl std::error::Error for GdbProblem {}

fn installation_help() -> &'static str {
    if cfg!(target_os = "macos") {
        "GDB does not support this system well: remove `engine` and `gdb_path` to use CodeLLDB."
    } else if cfg!(windows) {
        "Install MSYS2 (https://www.msys2.org), run `pacman -S mingw-w64-ucrt-x86_64-gdb` in it, and set \
         `gdb_path` to C:\\msys64\\ucrt64\\bin\\gdb.exe. The GDB which comes with Lazarus is too old."
    } else {
        "Install it with the package manager (`sudo apt install gdb`, `sudo dnf install gdb`, \
         `sudo pacman -S gdb`). If the version of your distribution is too old, build a newer one \
         and set `gdb_path`, or set `engine` to \"lldb\"."
    }
}

/// Finds GDB and makes sure that it can run the scripts.
pub async fn find(
    configured: Option<String>,
    delegate: &dyn DapDelegate,
    environment: &HashMap<String, String>,
) -> Result<PathBuf, GdbProblem> {
    let name = configured.unwrap_or_else(|| "gdb".to_owned());
    let path = match delegate.which(OsStr::new(&name)).await {
        Some(path) => path,
        None if PathBuf::from(&name).is_absolute() => PathBuf::from(&name),
        None => return Err(GdbProblem::NotFound(name)),
    };
    let name = path.to_string_lossy().into_owned();
    let output = util::command::new_command(&path)
        .args(["-nx", "-q", "-batch", "-ex", "show version", "-ex"])
        .arg(format!("python print('{PYTHON_MARKER}')"))
        .envs(environment)
        .output()
        .await
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => GdbProblem::NotFound(name.clone()),
            _ => GdbProblem::DoesNotStart(name.clone(), error.to_string()),
        })?;
    check_output(
        &name,
        &String::from_utf8_lossy(&output.stdout),
        &String::from_utf8_lossy(&output.stderr),
    )?;
    Ok(path)
}

fn check_output(path: &str, output: &str, errors: &str) -> Result<(), GdbProblem> {
    // "GNU gdb (Ubuntu 15.0.50.20240403-0ubuntu1) 15.0.50.20240403-git"
    let version = output
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().last())
        .filter(|version| version.starts_with(|character: char| character.is_ascii_digit()));
    let Some(version) = version else {
        let message = errors
            .lines()
            .next()
            .unwrap_or("it does not tell its version");
        return Err(GdbProblem::DoesNotStart(
            path.to_owned(),
            message.to_owned(),
        ));
    };
    let major = version.split('.').next().and_then(|part| part.parse().ok());
    if major.is_none_or(|major: u32| major < MINIMUM_VERSION) {
        return Err(GdbProblem::TooOld(path.to_owned(), version.to_owned()));
    }
    if !output.contains(PYTHON_MARKER) {
        return Err(GdbProblem::WithoutPython(path.to_owned()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_and_python() {
        let check = |first_line: &str, has_python: bool| {
            let python = if has_python { PYTHON_MARKER } else { "" };
            check_output(
                "/usr/bin/gdb",
                &format!("{first_line}\nCopyright (C) 2025\n{python}\n"),
                "Python scripting is not supported in this copy of GDB.\n",
            )
        };
        for line in [
            "GNU gdb (GDB) 18.1",
            "GNU gdb (Ubuntu 15.0.50.20240403-0ubuntu1) 15.0.50.20240403-git",
            "GNU gdb (Fedora Linux) 16.3-1.fc42",
        ] {
            assert_eq!(check(line, true), Ok(()), "{line}");
        }
        assert_eq!(
            check("GNU gdb (GDB) 18.1", false),
            Err(GdbProblem::WithoutPython("/usr/bin/gdb".to_owned()))
        );
        assert_eq!(
            check("GNU gdb (Debian 13.1-3) 13.1", true),
            Err(GdbProblem::TooOld(
                "/usr/bin/gdb".to_owned(),
                "13.1".to_owned()
            ))
        );
        let problem = check_output("gdb", "", "gdb: error while loading shared libraries\n");
        let message = problem.unwrap_err().to_string();
        assert!(message.starts_with("GDB does not start (gdb): gdb: error while"));
    }
}
