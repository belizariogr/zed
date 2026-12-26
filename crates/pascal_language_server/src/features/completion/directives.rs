//! Compiler directives inside `{$...}` and `(*$...*)`.

use lsp_types::{CompletionItem, CompletionItemKind};
use rustc_hash::FxHashSet;

use super::{
    Completer,
    candidates::{Candidate, Quality, Source, rank},
};
use crate::{features::FeatureResult, syntax::Name};

struct DirectiveSpec {
    name: &'static str,
    takes_argument: bool,
    detail: &'static str,
}

const DIRECTIVES: &[DirectiveSpec] = &[
    DirectiveSpec {
        name: "IFDEF",
        takes_argument: true,
        detail: "Conditional compilation if symbol is defined",
    },
    DirectiveSpec {
        name: "IFNDEF",
        takes_argument: true,
        detail: "Conditional compilation if symbol is not defined",
    },
    DirectiveSpec {
        name: "IF",
        takes_argument: true,
        detail: "Conditional compilation on expression",
    },
    DirectiveSpec {
        name: "IFOPT",
        takes_argument: true,
        detail: "Conditional compilation on compiler switch",
    },
    DirectiveSpec {
        name: "ELSE",
        takes_argument: false,
        detail: "Alternative conditional branch",
    },
    DirectiveSpec {
        name: "ELSEIF",
        takes_argument: true,
        detail: "Alternative conditional expression",
    },
    DirectiveSpec {
        name: "ENDIF",
        takes_argument: false,
        detail: "End conditional block",
    },
    DirectiveSpec {
        name: "IFEND",
        takes_argument: false,
        detail: "End {$IF} block",
    },
    DirectiveSpec {
        name: "DEFINE",
        takes_argument: true,
        detail: "Define conditional symbol",
    },
    DirectiveSpec {
        name: "UNDEF",
        takes_argument: true,
        detail: "Undefine conditional symbol",
    },
    DirectiveSpec {
        name: "MODE",
        takes_argument: true,
        detail: "Compiler compatibility mode",
    },
    DirectiveSpec {
        name: "MODESWITCH",
        takes_argument: true,
        detail: "Enable or disable a mode switch",
    },
    DirectiveSpec {
        name: "INCLUDE",
        takes_argument: true,
        detail: "Include source file",
    },
    DirectiveSpec {
        name: "I",
        takes_argument: true,
        detail: "Include source file or toggle I/O checks",
    },
    DirectiveSpec {
        name: "R",
        takes_argument: true,
        detail: "Include resource file or toggle range checks",
    },
    DirectiveSpec {
        name: "RESOURCE",
        takes_argument: true,
        detail: "Include resource file",
    },
    DirectiveSpec {
        name: "H+",
        takes_argument: false,
        detail: "Enable AnsiString (long strings)",
    },
    DirectiveSpec {
        name: "H-",
        takes_argument: false,
        detail: "Disable AnsiString (short strings)",
    },
    DirectiveSpec {
        name: "Q+",
        takes_argument: false,
        detail: "Enable overflow checks",
    },
    DirectiveSpec {
        name: "Q-",
        takes_argument: false,
        detail: "Disable overflow checks",
    },
    DirectiveSpec {
        name: "R+",
        takes_argument: false,
        detail: "Enable range checks",
    },
    DirectiveSpec {
        name: "R-",
        takes_argument: false,
        detail: "Disable range checks",
    },
    DirectiveSpec {
        name: "I+",
        takes_argument: false,
        detail: "Enable I/O checks",
    },
    DirectiveSpec {
        name: "I-",
        takes_argument: false,
        detail: "Disable I/O checks",
    },
    DirectiveSpec {
        name: "M+",
        takes_argument: false,
        detail: "Generate RTTI (TYPEINFO ON)",
    },
    DirectiveSpec {
        name: "M-",
        takes_argument: false,
        detail: "Disable RTTI (TYPEINFO OFF)",
    },
    DirectiveSpec {
        name: "B+",
        takes_argument: false,
        detail: "Complete boolean evaluation",
    },
    DirectiveSpec {
        name: "B-",
        takes_argument: false,
        detail: "Short-circuit boolean evaluation",
    },
    DirectiveSpec {
        name: "C+",
        takes_argument: false,
        detail: "Enable assertions",
    },
    DirectiveSpec {
        name: "C-",
        takes_argument: false,
        detail: "Disable assertions",
    },
    DirectiveSpec {
        name: "J+",
        takes_argument: false,
        detail: "Enable writeable typed constants",
    },
    DirectiveSpec {
        name: "J-",
        takes_argument: false,
        detail: "Disable writeable typed constants",
    },
    DirectiveSpec {
        name: "T+",
        takes_argument: false,
        detail: "Enable typed @ operator",
    },
    DirectiveSpec {
        name: "T-",
        takes_argument: false,
        detail: "Disable typed @ operator",
    },
    DirectiveSpec {
        name: "V+",
        takes_argument: false,
        detail: "Strict var-string checking",
    },
    DirectiveSpec {
        name: "V-",
        takes_argument: false,
        detail: "Relaxed var-string checking",
    },
    DirectiveSpec {
        name: "X+",
        takes_argument: false,
        detail: "Enable extended syntax",
    },
    DirectiveSpec {
        name: "X-",
        takes_argument: false,
        detail: "Disable extended syntax",
    },
    DirectiveSpec {
        name: "Z1",
        takes_argument: false,
        detail: "Minimum enum size 1 byte",
    },
    DirectiveSpec {
        name: "Z2",
        takes_argument: false,
        detail: "Minimum enum size 2 bytes",
    },
    DirectiveSpec {
        name: "Z4",
        takes_argument: false,
        detail: "Minimum enum size 4 bytes",
    },
    DirectiveSpec {
        name: "APPTYPE",
        takes_argument: true,
        detail: "Application type (CONSOLE / GUI)",
    },
    DirectiveSpec {
        name: "ASSERTIONS",
        takes_argument: true,
        detail: "Enable or disable assertions",
    },
    DirectiveSpec {
        name: "ALIGN",
        takes_argument: true,
        detail: "Field alignment",
    },
    DirectiveSpec {
        name: "BOOLEVAL",
        takes_argument: true,
        detail: "Complete boolean evaluation",
    },
    DirectiveSpec {
        name: "CALLING",
        takes_argument: true,
        detail: "Default calling convention",
    },
    DirectiveSpec {
        name: "CODEPAGE",
        takes_argument: true,
        detail: "Source file codepage",
    },
    DirectiveSpec {
        name: "DESCRIPTION",
        takes_argument: true,
        detail: "Module description",
    },
    DirectiveSpec {
        name: "ERROR",
        takes_argument: true,
        detail: "Emit compile-time error",
    },
    DirectiveSpec {
        name: "EXTENDEDSYNTAX",
        takes_argument: true,
        detail: "Extended syntax",
    },
    DirectiveSpec {
        name: "FATAL",
        takes_argument: true,
        detail: "Emit fatal compile-time error",
    },
    DirectiveSpec {
        name: "FRAMEWORKPATH",
        takes_argument: true,
        detail: "Add macOS framework path",
    },
    DirectiveSpec {
        name: "HINT",
        takes_argument: true,
        detail: "Emit compile-time hint",
    },
    DirectiveSpec {
        name: "HINTS",
        takes_argument: true,
        detail: "Enable or disable compiler hints",
    },
    DirectiveSpec {
        name: "INCLUDEPATH",
        takes_argument: true,
        detail: "Add include search path",
    },
    DirectiveSpec {
        name: "INLINE",
        takes_argument: true,
        detail: "Allow inline routines",
    },
    DirectiveSpec {
        name: "INTERFACES",
        takes_argument: true,
        detail: "Interface kind (COM / CORBA)",
    },
    DirectiveSpec {
        name: "IOCHECKS",
        takes_argument: true,
        detail: "I/O checking",
    },
    DirectiveSpec {
        name: "LEGACYIFEND",
        takes_argument: true,
        detail: "Delphi legacy {$IFEND}",
    },
    DirectiveSpec {
        name: "LIBRARYPATH",
        takes_argument: true,
        detail: "Add library search path",
    },
    DirectiveSpec {
        name: "LINK",
        takes_argument: true,
        detail: "Link object file",
    },
    DirectiveSpec {
        name: "LINKLIB",
        takes_argument: true,
        detail: "Link external library",
    },
    DirectiveSpec {
        name: "LONGSTRINGS",
        takes_argument: true,
        detail: "Enable or disable AnsiString",
    },
    DirectiveSpec {
        name: "MACRO",
        takes_argument: true,
        detail: "Enable or disable preprocessor macros",
    },
    DirectiveSpec {
        name: "MESSAGE",
        takes_argument: true,
        detail: "Emit compile-time message",
    },
    DirectiveSpec {
        name: "MINENUMSIZE",
        takes_argument: true,
        detail: "Minimum enumeration size",
    },
    DirectiveSpec {
        name: "NOTE",
        takes_argument: true,
        detail: "Emit compile-time note",
    },
    DirectiveSpec {
        name: "NOTES",
        takes_argument: true,
        detail: "Enable or disable compiler notes",
    },
    DirectiveSpec {
        name: "OBJECTCHECKS",
        takes_argument: true,
        detail: "Verify Self in method calls",
    },
    DirectiveSpec {
        name: "OPTIMIZATION",
        takes_argument: true,
        detail: "Compiler optimizations",
    },
    DirectiveSpec {
        name: "OVERFLOWCHECKS",
        takes_argument: true,
        detail: "Overflow checking",
    },
    DirectiveSpec {
        name: "PACKENUM",
        takes_argument: true,
        detail: "Enumeration packing",
    },
    DirectiveSpec {
        name: "PACKRECORDS",
        takes_argument: true,
        detail: "Record field packing",
    },
    DirectiveSpec {
        name: "PACKSET",
        takes_argument: true,
        detail: "Set packing",
    },
    DirectiveSpec {
        name: "POINTERMATH",
        takes_argument: true,
        detail: "Allow pointer arithmetic",
    },
    DirectiveSpec {
        name: "POP",
        takes_argument: false,
        detail: "Restore saved compiler settings",
    },
    DirectiveSpec {
        name: "PUSH",
        takes_argument: false,
        detail: "Save current compiler settings",
    },
    DirectiveSpec {
        name: "RANGECHECKS",
        takes_argument: true,
        detail: "Range checking",
    },
    DirectiveSpec {
        name: "REGION",
        takes_argument: true,
        detail: "Start foldable code region",
    },
    DirectiveSpec {
        name: "ENDREGION",
        takes_argument: false,
        detail: "End foldable code region",
    },
    DirectiveSpec {
        name: "SCOPEDENUMS",
        takes_argument: true,
        detail: "Require enum type prefix",
    },
    DirectiveSpec {
        name: "SMARTLINK",
        takes_argument: true,
        detail: "Smart linking",
    },
    DirectiveSpec {
        name: "STACKFRAMES",
        takes_argument: true,
        detail: "Generate stack frames",
    },
    DirectiveSpec {
        name: "TYPEDADDRESS",
        takes_argument: true,
        detail: "Typed @ operator",
    },
    DirectiveSpec {
        name: "TYPEINFO",
        takes_argument: true,
        detail: "Generate RTTI",
    },
    DirectiveSpec {
        name: "UNITPATH",
        takes_argument: true,
        detail: "Add unit search path",
    },
    DirectiveSpec {
        name: "VARSTRINGCHECKS",
        takes_argument: true,
        detail: "Strict var-string checking",
    },
    DirectiveSpec {
        name: "WARN",
        takes_argument: true,
        detail: "Configure a specific compiler warning",
    },
    DirectiveSpec {
        name: "WARNING",
        takes_argument: true,
        detail: "Emit compile-time warning",
    },
    DirectiveSpec {
        name: "WARNINGS",
        takes_argument: true,
        detail: "Enable or disable compiler warnings",
    },
    DirectiveSpec {
        name: "WEAKPACKAGEUNIT",
        takes_argument: true,
        detail: "Mark unit as weak package unit",
    },
    DirectiveSpec {
        name: "WRITEABLECONST",
        takes_argument: true,
        detail: "Writeable typed constants",
    },
    DirectiveSpec {
        name: "ZEROBASEDSTRINGS",
        takes_argument: true,
        detail: "0-based string indexing",
    },
];

const MODES: &[&str] = &[
    "ObjFPC",
    "Delphi",
    "DelphiUnicode",
    "FPC",
    "TP",
    "MacPas",
    "ISO",
    "ExtendedPascal",
];

const MODE_SWITCHES: &[&str] = &[
    "AdvancedRecords",
    "AnonymousFunctions",
    "ArrayOperators",
    "Class",
    "ClassicProcVars",
    "DefaultParameters",
    "DuplicateLocals",
    "Exceptions",
    "FunctionReferences",
    "ImplicitFunctionSpecialization",
    "InitFinal",
    "InlineVariables",
    "MultiLineStrings",
    "NestedComments",
    "NestedProcVars",
    "ObjPas",
    "Out",
    "PCharToString",
    "PointerToProcVar",
    "PrefixedAttributes",
    "Properties",
    "Result",
    "TypeHelpers",
    "UnicodeStrings",
];

const INCLUDE_MACROS: &[&str] = &[
    "%DATE%",
    "%TIME%",
    "%FPCTARGET%",
    "%FPCTARGETOS%",
    "%FPCTARGETCPU%",
    "%FPCVERSION%",
    "%CURRENTROUTINE%",
    "%FILE%",
    "%LINE%",
];

const WARNING_IDS: &[&str] = &[
    "implicit_string_cast",
    "implicit_string_cast_loss",
    "explicit_string_cast",
    "explicit_string_cast_loss",
    "symbol_deprecated",
    "symbol_experimental",
    "symbol_library",
    "symbol_platform",
    "symbol_unimplemented",
    "no_retval",
    "unreachable_code",
    "constructing_abstract",
    "case_label_range",
    "comparison_always_true",
    "comparison_always_false",
];

const CODEPAGES: &[&str] = &["UTF8", "UTF-8", "CP1252", "ISO-8859-1", "ASCII"];

const BOOLEAN_DIRECTIVES: &[&str] = &[
    "assertions",
    "booleval",
    "extendedsyntax",
    "hints",
    "inline",
    "iochecks",
    "legacyifend",
    "longstrings",
    "macro",
    "notes",
    "objectchecks",
    "overflowchecks",
    "pointermath",
    "rangechecks",
    "scopedenums",
    "smartlink",
    "stackframes",
    "typedaddress",
    "typeinfo",
    "varstringchecks",
    "warnings",
    "weakpackageunit",
    "writeableconst",
    "zerobasedstrings",
];

impl Completer<'_, '_> {
    pub(super) fn collect_directives(&mut self, start: u32) -> FeatureResult<()> {
        let Some(before) = self
            .context
            .text
            .get(start as usize..self.context.offset as usize)
        else {
            return Ok(());
        };
        let trimmed = before.trim_start();
        let Some((directive_word, rest)) = trimmed.split_once(char::is_whitespace) else {
            let prefer_lower = !trimmed.is_empty()
                && trimmed
                    .chars()
                    .all(|character| !character.is_ascii_uppercase());
            for (index, spec) in DIRECTIVES.iter().enumerate() {
                let label = if prefer_lower {
                    spec.name.to_lowercase()
                } else {
                    spec.name.to_owned()
                };
                let Some(quality) = self.quality(&spec.name.to_lowercase(), &label) else {
                    continue;
                };
                if quality > Quality::Substring {
                    continue;
                }
                let insertion = if spec.takes_argument && !self.is_followed_by(" ") {
                    Some(format!("{label} "))
                } else {
                    None
                };
                self.add_directive_item(
                    &label,
                    insertion,
                    Some(spec.detail),
                    quality,
                    index as i32,
                );
            }
            return Ok(());
        };

        let directive = directive_word.to_ascii_lowercase();
        let has_more_arguments = rest.trim_start().contains(char::is_whitespace);
        match directive.as_str() {
            "mode" => self.add_directive_values(MODES, "Compiler mode"),
            "modeswitch" => self.add_directive_values(MODE_SWITCHES, "Mode switch"),
            "apptype" => self.add_directive_values(&["CONSOLE", "GUI"], "Application type"),
            "interfaces" => self.add_directive_values(&["COM", "CORBA"], "Interface kind"),
            "codepage" => self.add_directive_values(CODEPAGES, "Codepage"),
            "warn" => {
                if has_more_arguments {
                    self.add_directive_values(&["ON", "OFF", "ERROR", "DEFAULT"], "Warning state");
                } else {
                    self.add_directive_values(WARNING_IDS, "Warning identifier");
                    self.add_directive_values(&["ON", "OFF", "ERROR"], "Warning state");
                }
            }
            "optimization" => self.add_directive_values(
                &[
                    "ON",
                    "OFF",
                    "DEFAULT",
                    "REGVAR",
                    "UNCERTAIN",
                    "LEVEL1",
                    "LEVEL2",
                    "LEVEL3",
                    "LEVEL4",
                    "NOFORLOOP",
                    "DEADSTORE",
                    "DEADVALUES",
                    "CSE",
                    "DFA",
                    "FAST",
                    "SMALL",
                ],
                "Optimization",
            ),
            "ifdef" | "ifndef" | "undef" | "define" | "if" | "elseif" => {
                if matches!(directive.as_str(), "if" | "elseif") {
                    self.add_directive_values(
                        &[
                            "DEFINED",
                            "UNDEFINED",
                            "DECLARED",
                            "SIZEOF",
                            "AND",
                            "OR",
                            "NOT",
                            "CompilerVersion",
                            "FPC_FULLVERSION",
                        ],
                        "Conditional operator",
                    );
                }
                self.collect_defined_symbols();
            }
            "i" | "include" => {
                self.add_directive_values(INCLUDE_MACROS, "Compiler macro");
                self.collect_include_files();
            }
            name if BOOLEAN_DIRECTIVES.contains(&name) => {
                self.add_directive_values(&["ON", "OFF"], "Switch value");
            }
            _ => {}
        }
        Ok(())
    }

    fn collect_defined_symbols(&mut self) {
        let context = self.cursor.workspace.context(self.cursor.unit());
        let mut seen = FxHashSet::default();
        let mut rank_offset = 0;
        for (name, _) in context.settings.defines.iter() {
            let label = name.as_str().to_ascii_uppercase();
            if seen.insert(name)
                && let Some(quality) = self.quality(name.as_str(), &label)
                && quality <= Quality::Substring
            {
                self.add_directive_item(&label, None, Some("Defined symbol"), quality, rank_offset);
                rank_offset += 1;
            }
        }
        for directive in &self.context.tree.directives {
            if !matches!(
                directive.name.as_str(),
                "define" | "ifdef" | "ifndef" | "undef"
            ) {
                continue;
            }
            let Some(argument) = self
                .context
                .tree
                .text(directive.argument)
                .split_whitespace()
                .next()
            else {
                continue;
            };
            let name = Name::new(argument);
            if !name.is_empty()
                && seen.insert(name)
                && let Some(quality) = self.quality(name.as_str(), argument)
                && quality <= Quality::Substring
            {
                self.add_directive_item(
                    argument,
                    None,
                    Some("Symbol in unit"),
                    quality,
                    rank_offset,
                );
                rank_offset += 1;
            }
        }
    }

    fn collect_include_files(&mut self) {
        let context = self.cursor.workspace.context(self.cursor.unit());
        let directories = &context.installation().directories;
        let mut folders = Vec::new();
        if let Some(parent) = self.cursor.view.path.parent() {
            folders.push(parent.to_path_buf());
        }
        folders.extend(context.settings.include_directories.iter().cloned());

        let mut seen = FxHashSet::default();
        let mut rank_offset = 100;
        for folder in folders {
            let listing = directories.listing(&folder);
            for entry in listing.entries() {
                if entry.is_directory {
                    continue;
                }
                let lower = entry.name.to_ascii_lowercase();
                if !lower.ends_with(".inc")
                    && !lower.ends_with(".pas")
                    && !lower.ends_with(".pp")
                    && !lower.ends_with(".h")
                {
                    continue;
                }
                if !seen.insert(lower.clone()) {
                    continue;
                }
                if let Some(quality) = self.quality(&lower, &entry.name)
                    && quality <= Quality::Substring
                {
                    self.add_directive_item(
                        &entry.name,
                        None,
                        Some("Include file"),
                        quality,
                        rank_offset,
                    );
                    rank_offset += 1;
                }
            }
        }
    }

    fn add_directive_values(&mut self, values: &[&str], detail: &'static str) {
        for (index, value) in values.iter().enumerate() {
            let lower = value.to_ascii_lowercase();
            if let Some(quality) = self.quality(&lower, value)
                && quality <= Quality::Substring
            {
                self.add_directive_item(value, None, Some(detail), quality, index as i32);
            }
        }
    }

    fn add_directive_item(
        &mut self,
        label: &str,
        insertion: Option<String>,
        detail: Option<&str>,
        quality: Quality,
        offset: i32,
    ) {
        let item = CompletionItem {
            label: label.to_owned(),
            kind: Some(CompletionItemKind::KEYWORD),
            detail: detail.map(str::to_owned),
            ..CompletionItem::default()
        };
        self.add(Candidate {
            name: Name::new(label),
            label: Some(label.to_owned()),
            insertion,
            quality,
            rank: rank::KEYWORD + offset,
            overloads: 0,
            source: Source::Ready(Box::new(item)),
        });
    }
}
