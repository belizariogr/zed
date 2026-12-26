//! Where the units of Delphi's own libraries are: in the sources of RAD Studio when it is
//! installed, otherwise the units of Free Pascal and the LCL which play the same role.

use std::path::{Path, PathBuf};

use rustc_hash::FxHashMap;

use super::{
    delphi::{BuildFile, Properties},
    evaluation::push_unique,
    files::{DirectoryCache, WalkOptions, resolve_path, unit_name_of_file, walk_files},
    fpc_sources::FreePascalSources,
    settings::SystemEnvironment,
    target::Target,
    toolchain::DelphiInstallation,
};

/// The scopes the IDE writes into new projects, for projects without any.
pub const DEFAULT_UNIT_SCOPES: &[&str] = &[
    "Winapi",
    "System.Win",
    "Data.Win",
    "Datasnap.Win",
    "Web.Win",
    "Soap.Win",
    "Xml.Win",
    "Bde",
    "System",
    "Xml",
    "Data",
    "Datasnap",
    "Web",
    "Soap",
];
pub const VCL_UNIT_SCOPES: &[&str] = &[
    "Vcl",
    "Vcl.Imaging",
    "Vcl.Touch",
    "Vcl.Samples",
    "Vcl.Shell",
];

/// Aliases built into the build rules of RAD Studio.
pub const DEFAULT_UNIT_ALIASES: &[(&str, &str)] = &[
    ("Generics.Collections", "System.Generics.Collections"),
    ("Generics.Defaults", "System.Generics.Defaults"),
    ("WinTypes", "Winapi.Windows"),
    ("WinProcs", "Winapi.Windows"),
    ("DbiTypes", "BDE"),
    ("DbiProcs", "BDE"),
    ("DbiErrs", "BDE"),
];

/// Packages of Free Pascal with units that share nothing but the name with those of Delphi: the
/// interfaces of macOS contain `Controls`, Free Vision contains `Dialogs` and `Menus`.
const UNRELATED_SOURCES: &[&str] = &[
    "packages/univint/",
    "packages/fv/",
    "packages/ide/",
    "packages/amunits/",
    "packages/ami-extra/",
    "packages/palmunits/",
    "packages/arosunits/",
    "packages/morphunits/",
    "packages/os2units/",
    "packages/os4units/",
    "packages/tosunits/",
    "packages/qlunits/",
    "packages/winceunits/",
    "packages/libc/",
    "packages/cocoaint/",
    "packages/iosxlocale/",
    "packages/libogcfpc/",
    "packages/libndsfpc/",
    "rtl/netwlibc/",
    "rtl/amicommon/",
    "utils/",
    "tests/",
    "installer/",
    "compiler/",
];

pub fn is_related_source(file: &str) -> bool {
    !UNRELATED_SOURCES
        .iter()
        .any(|prefix| file.starts_with(prefix))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Library {
    FreePascal,
    Lcl,
}

use Library::{FreePascal, Lcl};

/// Units with another name or without a counterpart (`None`), by lowercase name. The last value
/// tells whether the unit declares only a part of what the original does.
const EXPLICIT: &[(&str, Option<(Library, &str)>, bool)] = &[
    ("actnman", Some((Lcl, "actnlist")), true),
    ("appevnts", Some((Lcl, "forms")), true),
    ("athreads", None, false),
    ("data.sqlexpr", None, false),
    ("datasnap.dbclient", Some((FreePascal, "bufdataset")), true),
    ("dbclient", Some((FreePascal, "bufdataset")), true),
    ("gifimg", Some((Lcl, "graphics")), true),
    ("jpeg", Some((Lcl, "graphics")), true),
    ("json", Some((FreePascal, "system.json")), false),
    ("libc", None, false),
    ("mask", Some((Lcl, "maskedit")), true),
    (
        "netencoding",
        Some((FreePascal, "system.netencoding")),
        false,
    ),
    ("pngimage", Some((Lcl, "graphics")), true),
    ("psapi", Some((FreePascal, "jwapsapi")), true),
    ("system.sharemem", None, false),
    ("system.widestrings", None, false),
    ("system.zip", Some((FreePascal, "zipper")), true),
    ("tlhelp32", Some((FreePascal, "jwatlhelp32")), true),
    ("vcl.actnman", Some((Lcl, "actnlist")), true),
    ("vcl.appevnts", Some((Lcl, "forms")), true),
    ("vcl.dbcgrids", None, false),
    ("vcl.imagecollection", Some((Lcl, "imglist")), true),
    ("vcl.imaging.gifimg", Some((Lcl, "graphics")), true),
    ("vcl.imaging.jpeg", Some((Lcl, "graphics")), true),
    ("vcl.imaging.pngimage", Some((Lcl, "graphics")), true),
    ("vcl.mask", Some((Lcl, "maskedit")), true),
    ("vcl.styles", Some((Lcl, "themes")), true),
    ("vcl.virtualimagelist", Some((Lcl, "imglist")), true),
    ("vcl.xpman", None, false),
    ("widestrings", None, false),
    ("winapi.psapi", Some((FreePascal, "jwapsapi")), true),
    ("winapi.tlhelp32", Some((FreePascal, "jwatlhelp32")), true),
    ("winapi.winsvc", Some((FreePascal, "jwawinsvc")), true),
    ("winsvc", Some((FreePascal, "jwawinsvc")), true),
    ("xml.xmlintf", None, false),
    ("zip", Some((FreePascal, "zipper")), true),
];

/// Scopes whose units belong to the run-time library, the longer ones first.
const LIBRARY_SCOPES: &[&str] = &[
    "system.win",
    "data.win",
    "datasnap.win",
    "web.win",
    "soap.win",
    "xml.win",
    "system",
    "xml",
    "data",
    "datasnap",
    "web",
    "soap",
    "winapi",
];

/// The units offered in `uses` clauses, with the names Delphi gives them.
const KNOWN_UNITS: &[&str] = &[
    "Data.DB",
    "Data.FMTBcd",
    "Datasnap.DBClient",
    "System.Actions",
    "System.Character",
    "System.Classes",
    "System.Contnrs",
    "System.ConvUtils",
    "System.DateUtils",
    "System.Diagnostics",
    "System.Generics.Collections",
    "System.Generics.Defaults",
    "System.Hash",
    "System.IOUtils",
    "System.ImageList",
    "System.IniFiles",
    "System.JSON",
    "System.MaskUtils",
    "System.Math",
    "System.Messaging",
    "System.NetEncoding",
    "System.RegularExpressions",
    "System.Rtti",
    "System.StrUtils",
    "System.SyncObjs",
    "System.SysConst",
    "System.SysUtils",
    "System.Threading",
    "System.TimeSpan",
    "System.TypInfo",
    "System.Types",
    "System.UITypes",
    "System.VarUtils",
    "System.Variants",
    "System.Win.ComObj",
    "System.Win.Registry",
    "System.ZLib",
    "System.Zip",
    "Vcl.ActnList",
    "Vcl.AppEvnts",
    "Vcl.Buttons",
    "Vcl.CheckLst",
    "Vcl.Clipbrd",
    "Vcl.ComCtrls",
    "Vcl.Controls",
    "Vcl.DBCtrls",
    "Vcl.DBGrids",
    "Vcl.Dialogs",
    "Vcl.ExtCtrls",
    "Vcl.ExtDlgs",
    "Vcl.FileCtrl",
    "Vcl.Forms",
    "Vcl.GraphUtil",
    "Vcl.Graphics",
    "Vcl.Grids",
    "Vcl.Imaging.jpeg",
    "Vcl.Imaging.pngimage",
    "Vcl.ImgList",
    "Vcl.Mask",
    "Vcl.Menus",
    "Vcl.Printers",
    "Vcl.Samples.Spin",
    "Vcl.StdActns",
    "Vcl.StdCtrls",
    "Vcl.Themes",
    "Vcl.ToolWin",
    "Vcl.ValEdit",
    "Winapi.ActiveX",
    "Winapi.CommCtrl",
    "Winapi.CommDlg",
    "Winapi.Messages",
    "Winapi.MultiMon",
    "Winapi.PsAPI",
    "Winapi.RichEdit",
    "Winapi.ShellAPI",
    "Winapi.ShlObj",
    "Winapi.TlHelp32",
    "Winapi.UxTheme",
    "Winapi.WinInet",
    "Winapi.WinSpool",
    "Winapi.WinSvc",
    "Winapi.WinSock",
    "Winapi.Windows",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StandInOwner {
    FreePascal,
    /// Index of the package in the list given to [`StandIns::find`].
    Package(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StandIn {
    pub file: PathBuf,
    pub owner: StandInOwner,
    /// The unit has another name or declares only a part of the original.
    pub is_approximate: bool,
}

/// Finds replacements for the units of RAD Studio.
pub struct StandIns<'a> {
    /// Built from [`is_related_source`]s for the platform of the project.
    pub free_pascal: Option<&'a FreePascalSources>,
    /// Looks a unit up in the packages of Lazarus.
    pub packages: &'a dyn Fn(&str) -> Option<(usize, PathBuf)>,
}

impl StandIns<'_> {
    pub fn find(&self, name: &str) -> Option<StandIn> {
        let name = name.to_lowercase();
        // Some projects contain `Winapi.Winapi.Windows`, the result of replacing `Windows` twice.
        let mut name = name.as_str();
        while let Some(rest) = name.strip_prefix("winapi.")
            && rest.starts_with("winapi.")
        {
            name = rest;
        }
        if let Ok(index) = EXPLICIT.binary_search_by_key(&name, |(name, ..)| name) {
            let (_, unit, is_approximate) = EXPLICIT.get(index)?;
            let (library, unit) = (*unit)?;
            let found = match library {
                Library::FreePascal => self.in_free_pascal(unit),
                Library::Lcl => self.in_packages(unit),
            }?;
            return Some(StandIn {
                is_approximate: *is_approximate,
                ..found
            });
        }
        if name.starts_with("vcl.") {
            return self.in_packages(name.rsplit('.').next()?);
        }
        for scope in LIBRARY_SCOPES {
            if let Some(unit) = name
                .strip_prefix(scope)
                .and_then(|rest| rest.strip_prefix('.'))
            {
                return self
                    .in_free_pascal(name)
                    .or_else(|| self.in_free_pascal(unit));
            }
        }
        self.in_rtl(name).or_else(|| self.in_packages(name))
    }

    /// Includes the packages of Free Pascal, many of whose names are common words. Units of the
    /// workspace with the same name are more likely.
    pub fn find_in_all_packages(&self, name: &str) -> Option<StandIn> {
        self.find(name)
            .or_else(|| self.in_free_pascal(name))
            .or_else(|| {
                LIBRARY_SCOPES
                    .iter()
                    .find_map(|scope| self.in_free_pascal(&format!("{scope}.{name}")))
            })
    }

    fn in_free_pascal(&self, name: &str) -> Option<StandIn> {
        self.accepted_source(name, |_| true)
    }

    fn in_rtl(&self, name: &str) -> Option<StandIn> {
        self.accepted_source(name, |file| file.starts_with("rtl/"))
    }

    fn accepted_source(&self, name: &str, accept: impl Fn(&str) -> bool) -> Option<StandIn> {
        self.free_pascal?
            .unit_matching(name, accept)
            .filter(|unit| unit.is_available)
            .map(|unit| StandIn {
                file: unit.file,
                owner: StandInOwner::FreePascal,
                is_approximate: false,
            })
    }

    fn in_packages(&self, name: &str) -> Option<StandIn> {
        (self.packages)(name).map(|(package, file)| StandIn {
            file,
            owner: StandInOwner::Package(package),
            is_approximate: false,
        })
    }

    /// The units which have a stand-in, with the names used by Delphi.
    pub fn known_units(&self) -> Vec<(&'static str, StandIn)> {
        KNOWN_UNITS
            .iter()
            .filter_map(|name| Some((*name, self.find(name)?)))
            .collect()
    }
}

/// The sources of RAD Studio and of the libraries in its library path.
#[derive(Debug)]
pub struct DelphiSources {
    pub root: PathBuf,
    units: FxHashMap<String, PathBuf>,
    pub include_directories: Vec<PathBuf>,
    /// Directories of installed components.
    pub library_directories: Vec<PathBuf>,
}

/// Directories for platforms other than Windows.
const PLATFORM_DIRECTORIES: &[&str] = &[
    "android", "ios", "iosapi", "linux", "mac", "macos", "osx", "posix",
];

impl DelphiSources {
    pub fn read(
        installation: &DelphiInstallation,
        target: &Target,
        system: &SystemEnvironment,
        cache: &DirectoryCache,
    ) -> Option<Self> {
        let root = installation.source_directory.clone()?;
        let result = walk_files(
            &root,
            &WalkOptions {
                maximum_depth: 12,
                maximum_directories: 10_000,
                enter_directory: &|name| {
                    !name.starts_with('.') && !name.eq_ignore_ascii_case("__history")
                },
                accept_file: &|name| unit_name_of_file(name).is_some(),
            },
        );
        let mut best: FxHashMap<String, (usize, usize, String)> = FxHashMap::default();
        for file in result.files {
            let (directory, name) = file.rsplit_once('/').unwrap_or(("", &file));
            let Some(unit) = unit_name_of_file(name) else {
                continue;
            };
            let foreign = directory
                .split('/')
                .filter(|part| {
                    let part = part.to_ascii_lowercase();
                    let is_for_platform = PLATFORM_DIRECTORIES.contains(&part.as_str());
                    (is_for_platform && target.is_windows())
                        || (part == "win" && !target.is_windows())
                })
                .count();
            let key = unit.to_lowercase();
            let candidate = (foreign, directory.len(), file);
            best.entry(key)
                .and_modify(|current| {
                    if candidate < *current {
                        current.clone_from(&candidate);
                    }
                })
                .or_insert(candidate);
        }
        let units = best
            .into_iter()
            .map(|(name, (_, _, file))| (name, resolve_path(&root, &file)))
            .collect();
        let include_directories = ["rtl/sys", "rtl/common", "rtl/win", "vcl", "fmx"]
            .iter()
            .filter_map(|directory| cache.find_directory(&resolve_path(&root, directory)))
            .collect();
        Some(Self {
            units,
            include_directories,
            library_directories: library_directories(installation, target, system, cache),
            root,
        })
    }

    pub fn unit(&self, name: &str) -> Option<&PathBuf> {
        self.units.get(&name.to_lowercase())
    }

    pub fn units(&self) -> impl Iterator<Item = (&str, &PathBuf)> {
        self.units.values().filter_map(|file| {
            let name = file.file_name()?.to_str()?;
            Some((unit_name_of_file(name)?, file))
        })
    }
}

/// The library and browsing paths of the IDE's options.
fn library_directories(
    installation: &DelphiInstallation,
    target: &Target,
    system: &SystemEnvironment,
    cache: &DirectoryCache,
) -> Vec<PathBuf> {
    let (Some(application_data), Some(version)) = (
        system.variable("APPDATA"),
        installation.product_version.as_deref(),
    ) else {
        return Vec::new();
    };
    let options = Path::new(application_data)
        .join("Embarcadero/BDS")
        .join(version)
        .join("EnvOptions.proj");
    if !options.is_file() {
        return Vec::new();
    }
    let build = match BuildFile::read(&options) {
        Ok(build) => build,
        Err(error) => {
            log::warn!("failed to read the options of RAD Studio: {error:#}");
            return Vec::new();
        }
    };
    let mut properties = Properties::default();
    for (name, value) in system.variables() {
        properties.set_environment(name, value);
    }
    for (name, value) in delphi_variables(installation, system) {
        properties.set(name, value);
    }
    properties.set("Platform", target.delphi_platform());
    build.evaluate(&mut properties);
    let mut directories = Vec::new();
    for property in ["DelphiLibraryPath", "DelphiBrowsingPath"] {
        for path in super::compiler_options::split_paths(properties.get(property)) {
            if let Some(directory) =
                cache.find_directory(&resolve_path(&installation.directory, &path))
            {
                // Most entries lead to compiled units.
                if cache.listing(&directory).unit_files().next().is_some() {
                    push_unique(&mut directories, directory);
                }
            }
        }
    }
    directories
}

/// Properties that projects and options refer to.
pub fn delphi_variables(
    installation: &DelphiInstallation,
    system: &SystemEnvironment,
) -> Vec<(&'static str, String)> {
    let directory = installation.directory.display().to_string();
    let version = installation.product_version.clone().unwrap_or_default();
    let user_directory = |variable: &str| {
        system
            .variable(variable)
            .map(|directory| {
                Path::new(directory)
                    .join("Documents/Embarcadero/Studio")
                    .join(&version)
                    .display()
                    .to_string()
            })
            .unwrap_or_default()
    };
    vec![
        ("BDSLIB", format!("{directory}/lib")),
        ("BDSBIN", format!("{directory}/bin")),
        (
            "BDSCOMMONDIR",
            system
                .variable("BDSCOMMONDIR")
                .map(str::to_owned)
                .unwrap_or_else(|| user_directory("PUBLIC")),
        ),
        ("BDSUSERDIR", user_directory("USERPROFILE")),
        ("PRODUCTVERSION", version),
        ("DELPHI", directory.clone()),
        ("BDS", directory),
    ]
}

#[cfg(test)]
mod tests {
    use std::{fs, sync::Arc};

    use super::{super::fpc_config::InstalledUnits, super::fpc_sources::FreePascalFiles, *};

    #[test]
    fn explicit_names_are_sorted() {
        assert!(EXPLICIT.is_sorted_by_key(|(name, ..)| *name));
    }

    #[test]
    fn units_of_delphi_have_stand_ins() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        for file in [
            "rtl/win32/windows.pp",
            "rtl/win/sysutils.pp",
            "packages/univint/src/Controls.pas",
            "packages/fv/src/dialogs.pas",
            "packages/vcl-compat/src/system.json.pp",
            "packages/fcl-db/src/base/bufdataset.pas",
        ] {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap_or(root))?;
            fs::write(path, "")?;
        }
        let sources = FreePascalSources::filtered(
            Arc::new(FreePascalFiles::read(root)),
            Target::parse("win32").unwrap_or_default(),
            InstalledUnits::default(),
            &is_related_source,
        );
        let packages = |name: &str| {
            ["forms", "controls", "graphics"]
                .contains(&name)
                .then(|| (3, PathBuf::from(format!("/lcl/{name}.pp"))))
        };
        let stand_ins = StandIns {
            free_pascal: Some(&sources),
            packages: &packages,
        };
        for (name, expected) in [
            ("Winapi.Windows", Some("windows.pp")),
            ("Winapi.Winapi.Windows", Some("windows.pp")),
            ("SysUtils", Some("sysutils.pp")),
            ("System.SysUtils", Some("sysutils.pp")),
            ("Vcl.Forms", Some("forms.pp")),
            ("Vcl.Dialogs", None),
            ("Dialogs", None),
            ("Controls", Some("controls.pp")),
            ("System.Controls", None),
            ("System.JSON", Some("system.json.pp")),
            ("JSON", Some("system.json.pp")),
            ("Vcl.Imaging.jpeg", Some("graphics.pp")),
            ("Datasnap.DBClient", Some("bufdataset.pas")),
            ("Data.SqlExpr", None),
        ] {
            let found = stand_ins.find_in_all_packages(name);
            let file = found
                .as_ref()
                .and_then(|stand_in| stand_in.file.file_name())
                .map(|file| file.to_string_lossy().into_owned());
            assert_eq!(file.as_deref(), expected, "{name}");
        }
        assert!(
            stand_ins
                .known_units()
                .iter()
                .any(|(name, _)| *name == "Vcl.Forms")
        );
        Ok(())
    }

    #[test]
    fn sources_of_rad_studio_are_indexed() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        for file in [
            "source/rtl/sys/System.SysUtils.pas",
            "source/rtl/win/Winapi.Windows.pas",
            "source/rtl/common/System.IOUtils.pas",
            "source/rtl/posix/linux/System.IOUtils.pas",
            "lib/MyComponent.pas",
        ] {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap_or(root))?;
            fs::write(path, "")?;
        }
        let options = root.join("Embarcadero/BDS/23.0");
        fs::create_dir_all(&options)?;
        fs::write(
            options.join("EnvOptions.proj"),
            "<Project><PropertyGroup Condition=\"'$(Platform)'=='Win32'\">\
             <DelphiLibraryPath>$(BDSLIB);$(BDS)\\none</DelphiLibraryPath></PropertyGroup></Project>",
        )?;
        let mut system = SystemEnvironment::isolated(root);
        system.set_variable("APPDATA", root.display().to_string());
        let installation = DelphiInstallation {
            directory: root.to_path_buf(),
            source_directory: Some(root.join("source")),
            compiler_version: 360,
            product_version: Some("23.0".to_owned()),
        };
        let cache = DirectoryCache::default();
        let sources = DelphiSources::read(
            &installation,
            &Target::parse("win32").unwrap_or_default(),
            &system,
            &cache,
        );
        let Some(sources) = sources else {
            return Err(std::io::Error::other("no sources"));
        };
        assert_eq!(
            sources.unit("system.ioutils"),
            Some(&root.join("source/rtl/common/System.IOUtils.pas"))
        );
        assert_eq!(sources.library_directories, [root.join("lib")]);
        assert_eq!(sources.units().count(), 3);
        Ok(())
    }
}
