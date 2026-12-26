use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use collections::HashMap;
use futures::{FutureExt as _, lock::OwnedMutexGuard};
use gpui::AsyncApp;
use language::{
    CodeLabel, DynLspInstaller, HighlightId, Language, LanguageName, LanguageServerBinaryLocations,
    LspAdapter, LspAdapterDelegate, Symbol, SymbolKind, Toolchain,
};
use lsp::{
    CompletionItem, CompletionItemKind, DiagnosticSeverity, DiagnosticTag, LanguageServerBinary,
    LanguageServerBinaryOptions, LanguageServerName, Uri,
};
use pascal_language_server::project::selection::STATE_DIRECTORY_VARIABLE;
use serde_json::{Value, json};
use settings::PascalSettingsContent;
use util::ResultExt as _;

use crate::{LANGUAGE_NAME, server_settings_json};

pub const SERVER_NAME: LanguageServerName =
    LanguageServerName::new_static("pascal-language-server");

/// The hidden argument of the editor and of the remote server with which they become the language
/// server.
pub const SERVER_ARGUMENT: &str = "--pascal-language-server";

/// Where the language server and the tasks keep what the user has selected.
pub fn state_directory() -> PathBuf {
    paths::data_dir().join("pascal")
}

/// The server is part of the editor and of the remote server, so there is nothing to install.
pub struct PascalLspAdapter;

fn server_binary() -> Result<LanguageServerBinary> {
    let executable =
        std::env::current_exe().context("failed to find the executable of the editor")?;
    Ok(LanguageServerBinary {
        path: replaced_executable(&executable).unwrap_or(executable),
        arguments: vec![SERVER_ARGUMENT.into()],
        env: Some(HashMap::from_iter([(
            STATE_DIRECTORY_VARIABLE.to_owned(),
            state_directory().to_string_lossy().into_owned(),
        )])),
    })
}

/// Linux marks the executable of a running program like this once an update has replaced it.
fn replaced_executable(executable: &Path) -> Option<PathBuf> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let path = Path::new(executable.to_str()?.strip_suffix(" (deleted)")?);
    // Leads to the version which is running, while the path may lead to a newer one.
    let running_executable = PathBuf::from(format!("/proc/{}/exe", std::process::id()));
    if running_executable.exists() {
        Some(running_executable)
    } else {
        path.exists().then(|| path.to_path_buf())
    }
}

#[async_trait(?Send)]
impl DynLspInstaller for PascalLspAdapter {
    fn get_language_server_command(
        self: Arc<Self>,
        _: Arc<dyn LspAdapterDelegate>,
        _: Option<Toolchain>,
        _: LanguageServerBinaryOptions,
        _: OwnedMutexGuard<Option<(bool, LanguageServerBinary)>>,
        _: AsyncApp,
    ) -> LanguageServerBinaryLocations {
        async move { (server_binary(), None) }.boxed_local()
    }

    async fn try_fetch_server_binary(
        &self,
        _: &Arc<dyn LspAdapterDelegate>,
        _: PathBuf,
        _: bool,
        _: &mut AsyncApp,
    ) -> Result<LanguageServerBinary> {
        bail!("the language server for Pascal is part of the editor and is not downloaded")
    }
}

fn settings_schema() -> Option<Value> {
    serde_json::to_value(schemars::schema_for!(PascalSettingsContent)).log_err()
}

#[async_trait(?Send)]
impl LspAdapter for PascalLspAdapter {
    fn name(&self) -> LanguageServerName {
        SERVER_NAME
    }

    fn language_ids(&self) -> HashMap<LanguageName, String> {
        HashMap::from_iter([(LanguageName::new_static(LANGUAGE_NAME), "pascal".to_owned())])
    }

    async fn initialization_options(
        self: Arc<Self>,
        delegate: &Arc<dyn LspAdapterDelegate>,
        cx: &mut AsyncApp,
    ) -> Result<Option<Value>> {
        let settings = cx.update(|cx| server_settings_json(Some(delegate.worktree_id()), cx))?;
        Ok(Some(settings))
    }

    async fn workspace_configuration(
        self: Arc<Self>,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _: Option<Toolchain>,
        _: Option<Uri>,
        cx: &mut AsyncApp,
    ) -> Result<Value> {
        let settings = cx.update(|cx| server_settings_json(Some(delegate.worktree_id()), cx))?;
        Ok(json!({ "pascal": settings }))
    }

    async fn initialization_options_schema(
        self: Arc<Self>,
        _: &Arc<dyn LspAdapterDelegate>,
        _: OwnedMutexGuard<Option<(bool, LanguageServerBinary)>>,
        _: &mut AsyncApp,
    ) -> Option<Value> {
        settings_schema()
    }

    async fn settings_schema(
        self: Arc<Self>,
        _: &Arc<dyn LspAdapterDelegate>,
        _: OwnedMutexGuard<Option<(bool, LanguageServerBinary)>>,
        _: &mut AsyncApp,
    ) -> Option<Value> {
        settings_schema()
    }

    fn underline_diagnostic(&self, diagnostic: &lsp::Diagnostic) -> bool {
        let is_faded = diagnostic
            .tags
            .as_ref()
            .is_some_and(|tags| tags.contains(&DiagnosticTag::UNNECESSARY));
        !(is_faded && diagnostic.severity == Some(DiagnosticSeverity::HINT))
    }

    async fn label_for_completion(
        &self,
        completion: &CompletionItem,
        language: &Arc<Language>,
    ) -> Option<CodeLabel> {
        Some(completion_label(completion, language))
    }

    async fn label_for_symbol(
        &self,
        symbol: &Symbol,
        language: &Arc<Language>,
    ) -> Option<CodeLabel> {
        symbol_label(symbol, language)
    }
}

/// `Create(AOwner: TComponent): TForm  Forms`: the name, the signature or type, and where the
/// identifier comes from.
fn completion_label(completion: &CompletionItem, language: &Language) -> CodeLabel {
    let highlight = |names: &[&str]| highlight_id(language, names);
    let mut text = completion.label.clone();
    let mut runs = Vec::new();
    if let Some(highlight_id) = completion
        .kind
        .and_then(|kind| highlight(completion_highlights(kind)))
    {
        runs.push((0..text.len(), highlight_id));
    }

    let details = completion.label_details.as_ref();
    let signature = details
        .and_then(|details| details.detail.as_deref())
        .or(completion.detail.as_deref())
        .map(join_lines)
        .filter(|signature| !signature.is_empty());
    if let Some(signature) = signature {
        let is_type = signature.starts_with(|character: char| character.is_alphanumeric())
            && completion.kind.is_some_and(has_type);
        if is_type {
            text.push_str(": ");
        } else if !signature.starts_with(['(', '[', ':', ';', '<']) {
            text.push(' ');
        }
        let start = text.len();
        text.push_str(&signature);
        runs.extend(signature_runs(&signature, start, is_type, highlight));
    }

    if let Some(origin) = details
        .and_then(|details| details.description.as_deref())
        .map(join_lines)
        .filter(|origin| !origin.is_empty())
    {
        text.push_str("  ");
        let start = text.len();
        text.push_str(&origin);
        if let Some(highlight_id) = highlight(&["comment"]) {
            runs.push((start..text.len(), highlight_id));
        }
    }

    CodeLabel::filtered(
        text,
        completion.label.len(),
        completion.filter_text.as_deref(),
        runs,
    )
}

fn completion_highlights(kind: CompletionItemKind) -> &'static [&'static str] {
    match kind {
        CompletionItemKind::CLASS => &["type.class", "type"],
        CompletionItemKind::INTERFACE => &["type.interface", "type"],
        CompletionItemKind::STRUCT
        | CompletionItemKind::ENUM
        | CompletionItemKind::TYPE_PARAMETER => &["type"],
        CompletionItemKind::FUNCTION => &["function"],
        CompletionItemKind::METHOD => &["function.method", "function"],
        CompletionItemKind::CONSTRUCTOR => &["constructor", "function"],
        CompletionItemKind::FIELD | CompletionItemKind::PROPERTY | CompletionItemKind::EVENT => {
            &["property"]
        }
        CompletionItemKind::VARIABLE => &["variable"],
        CompletionItemKind::CONSTANT
        | CompletionItemKind::ENUM_MEMBER
        | CompletionItemKind::VALUE => &["constant"],
        CompletionItemKind::KEYWORD => &["keyword"],
        CompletionItemKind::MODULE => &["namespace"],
        _ => &[],
    }
}

fn has_type(kind: CompletionItemKind) -> bool {
    matches!(
        kind,
        CompletionItemKind::VARIABLE
            | CompletionItemKind::FIELD
            | CompletionItemKind::PROPERTY
            | CompletionItemKind::EVENT
            | CompletionItemKind::CONSTANT
            | CompletionItemKind::ENUM_MEMBER
            | CompletionItemKind::VALUE
    )
}

/// `class TForm1`, `TForm1.Button1Click`, `const MaxCount`
fn symbol_label(symbol: &Symbol, language: &Language) -> Option<CodeLabel> {
    let (keyword, highlights): (&str, &[&str]) = match symbol.kind {
        SymbolKind::File | SymbolKind::Module | SymbolKind::Namespace | SymbolKind::Package => {
            ("unit ", &["namespace"])
        }
        SymbolKind::Class => ("class ", &["type.class", "type"]),
        SymbolKind::Interface => ("interface ", &["type.interface", "type"]),
        SymbolKind::Struct => ("record ", &["type"]),
        SymbolKind::Enum | SymbolKind::TypeParameter => ("type ", &["type"]),
        SymbolKind::Constant => ("const ", &["constant"]),
        SymbolKind::Variable => ("var ", &["variable"]),
        SymbolKind::Property => ("property ", &["property"]),
        SymbolKind::Constructor => ("constructor ", &["constructor", "function"]),
        SymbolKind::Field => ("", &["property"]),
        SymbolKind::EnumMember => ("", &["constant"]),
        SymbolKind::Method => ("", &["function.method", "function"]),
        SymbolKind::Function => ("", &["function"]),
        _ => return None,
    };
    let is_member = matches!(
        symbol.kind,
        SymbolKind::Method | SymbolKind::Constructor | SymbolKind::Field | SymbolKind::Property
    );
    let container = symbol
        .container_name
        .as_deref()
        .filter(|container| is_member && !container.is_empty() && !symbol.name.contains('.'));

    let mut text = keyword.to_owned();
    let mut runs = Vec::new();
    if !keyword.is_empty()
        && let Some(highlight_id) = highlight_id(language, &["keyword"])
    {
        runs.push((0..keyword.trim_end().len(), highlight_id));
    }
    let start = text.len();
    if let Some(container) = container {
        text.push_str(container);
        text.push('.');
    }
    text.push_str(&symbol.name);
    // The names of units contain dots, too.
    let name_start = if is_member {
        text.rfind('.')
            .map_or(start, |separator| (separator + 1).max(start))
    } else {
        start
    };
    if name_start > start
        && let Some(highlight_id) = highlight_id(language, &["type"])
    {
        runs.push((start..name_start - 1, highlight_id));
    }
    if let Some(highlight_id) = highlight_id(language, highlights) {
        runs.push((name_start..text.len(), highlight_id));
    }
    let filter_range = start..text.len();
    Some(CodeLabel::new(text, filter_range, runs))
}

fn highlight_id(language: &Language, names: &[&str]) -> Option<HighlightId> {
    let grammar = language.grammar()?;
    names
        .iter()
        .find_map(|name| grammar.highlight_id_for_name(name))
}

fn join_lines(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let trimmed = text.trim_end();
    if trimmed.contains(['\n', '\t']) {
        for word in trimmed.split_whitespace() {
            if !result.is_empty() {
                result.push(' ');
            }
            result.push_str(word);
        }
    } else {
        result.push_str(trimmed);
    }
    result
}

const SIGNATURE_KEYWORDS: &[&str] = &[
    "array",
    "class",
    "const",
    "constref",
    "constructor",
    "destructor",
    "file",
    "function",
    "interface",
    "nil",
    "object",
    "of",
    "operator",
    "out",
    "packed",
    "procedure",
    "property",
    "record",
    "reference",
    "set",
    "to",
    "type",
    "unit",
    "var",
];

/// Parsing every label of a long completion list with tree-sitter would be slow, and signatures are
/// not valid source code on their own.
fn signature_runs(
    signature: &str,
    offset: usize,
    starts_with_type: bool,
    highlight: impl Fn(&[&str]) -> Option<HighlightId>,
) -> Vec<(Range<usize>, HighlightId)> {
    let mut runs = Vec::new();
    let mut expects_type = starts_with_type;
    let mut expects_value = false;
    let mut depth = 0_usize;
    let mut characters = signature.char_indices().peekable();
    while let Some((start, character)) = characters.next() {
        let mut token_end = |accepts: &dyn Fn(char) -> bool| {
            let mut end = start + character.len_utf8();
            while let Some((index, next)) = characters.next_if(|(_, next)| accepts(*next)) {
                end = index + next.len_utf8();
            }
            end
        };
        let (end, names): (usize, &[&str]) = match character {
            '\'' => {
                let end = token_end(&|next| next != '\'');
                let end = characters.next().map_or(end, |(index, _)| index + 1);
                (end, &["string"])
            }
            '0'..='9' | '$' | '%' | '#' => (
                token_end(&|next| next.is_ascii_alphanumeric()),
                &["number", "constant"],
            ),
            _ if character.is_alphabetic() || character == '_' => {
                let end = token_end(&|next| next.is_alphanumeric() || next == '_');
                let word = signature.get(start..end).unwrap_or_default();
                if SIGNATURE_KEYWORDS
                    .iter()
                    .any(|keyword| keyword.eq_ignore_ascii_case(word))
                {
                    if word.eq_ignore_ascii_case("of") {
                        expects_type = true;
                    }
                    (end, &["keyword"])
                } else if expects_type {
                    (end, &["type"])
                } else if expects_value {
                    (end, &["constant"])
                } else if depth > 0 {
                    (end, &["variable.parameter", "variable"])
                } else {
                    continue;
                }
            }
            _ => {
                match character {
                    '(' | '[' => {
                        depth += 1;
                        expects_type = false;
                        expects_value = false;
                    }
                    ')' | ']' => {
                        depth = depth.saturating_sub(1);
                        expects_type = false;
                        expects_value = false;
                    }
                    ';' => {
                        expects_type = false;
                        expects_value = false;
                    }
                    ':' => expects_type = true,
                    '=' => {
                        expects_type = false;
                        expects_value = true;
                    }
                    _ => {}
                }
                continue;
            }
        };
        if let Some(highlight_id) = highlight(names) {
            runs.push((offset + start..offset + end, highlight_id));
        }
    }
    runs
}

#[cfg(test)]
mod tests {
    use gpui::HighlightStyle;
    use lsp::CompletionItemLabelDetails;
    use pretty_assertions::assert_eq;
    use syntax_theme::SyntaxTheme;

    use super::*;

    const HIGHLIGHTS: &[&str] = &[
        "comment",
        "constant",
        "constructor",
        "function",
        "keyword",
        "namespace",
        "property",
        "string",
        "type",
        "variable",
        "variable.parameter",
    ];

    fn pascal() -> Language {
        let language = Language::new(crate::load_config().unwrap(), Some(crate::language()))
            .with_queries(crate::load_queries())
            .unwrap();
        language.set_theme(&SyntaxTheme::new(
            HIGHLIGHTS
                .iter()
                .map(|name| ((*name).to_owned(), HighlightStyle::default())),
        ));
        language
    }

    /// The text, the part which is matched against what the user types, and the highlighted parts.
    fn describe(label: &CodeLabel) -> (String, String, Vec<String>) {
        let highlights = label
            .runs
            .iter()
            .map(|(range, highlight)| {
                format!(
                    "{}: {}",
                    &label.text[range.clone()],
                    HIGHLIGHTS[usize::from(*highlight)]
                )
            })
            .collect();
        (
            label.text.clone(),
            label.filter_text().to_owned(),
            highlights,
        )
    }

    fn completion(
        label: &str,
        kind: CompletionItemKind,
        signature: &str,
        origin: Option<&str>,
    ) -> (String, String, Vec<String>) {
        let item = CompletionItem {
            label: label.to_owned(),
            kind: Some(kind),
            label_details: Some(CompletionItemLabelDetails {
                detail: Some(signature.to_owned()),
                description: origin.map(str::to_owned),
            }),
            ..CompletionItem::default()
        };
        describe(&completion_label(&item, &pascal()))
    }

    fn strings(strings: &[&str]) -> Vec<String> {
        strings.iter().map(|string| (*string).to_owned()).collect()
    }

    #[test]
    fn completions_show_signatures() {
        assert_eq!(
            completion(
                "Create",
                CompletionItemKind::CONSTRUCTOR,
                "(const AOwner: TComponent;\n  ACount: Integer = 5; AName: string = 'a b'): TForm",
                Some("Forms"),
            ),
            (
                "Create(const AOwner: TComponent; ACount: Integer = 5; AName: string = 'a b'): \
                 TForm  Forms"
                    .to_owned(),
                "Create".to_owned(),
                strings(&[
                    "Create: constructor",
                    "const: keyword",
                    "AOwner: variable.parameter",
                    "TComponent: type",
                    "ACount: variable.parameter",
                    "Integer: type",
                    "5: constant",
                    "AName: variable.parameter",
                    "string: type",
                    "'a b': string",
                    "TForm: type",
                    "Forms: comment",
                ])
            )
        );
        assert_eq!(
            completion(
                "Items",
                CompletionItemKind::PROPERTY,
                "TList<Integer>",
                None
            ),
            (
                "Items: TList<Integer>".to_owned(),
                "Items".to_owned(),
                strings(&["Items: property", "TList: type", "Integer: type"])
            )
        );
        assert_eq!(
            completion(
                "Values",
                CompletionItemKind::VARIABLE,
                ": array[0..Max] of TFoo",
                None
            ),
            (
                "Values: array[0..Max] of TFoo".to_owned(),
                "Values".to_owned(),
                strings(&[
                    "Values: variable",
                    "array: keyword",
                    "0: constant",
                    "Max: variable.parameter",
                    "of: keyword",
                    "TFoo: type"
                ])
            )
        );
        assert_eq!(
            completion("begin", CompletionItemKind::KEYWORD, "", None),
            (
                "begin".to_owned(),
                "begin".to_owned(),
                strings(&["begin: keyword"])
            )
        );
        // Unfinished text and characters of several bytes must not panic.
        completion("Ação", CompletionItemKind::METHOD, "('ação", Some("Ünit"));
    }

    #[test]
    fn symbols_show_their_kind() {
        let label = |name: &str, kind: SymbolKind, container: Option<&str>| {
            let symbol = Symbol {
                name: name.to_owned(),
                kind,
                container_name: container.map(str::to_owned),
            };
            symbol_label(&symbol, &pascal()).map(|label| describe(&label))
        };
        assert_eq!(
            label("TForm1", SymbolKind::Class, Some("Unit1")),
            Some((
                "class TForm1".to_owned(),
                "TForm1".to_owned(),
                strings(&["class: keyword", "TForm1: type"])
            ))
        );
        for (name, container) in [("Click", Some("TForm1")), ("TForm1.Click", None)] {
            assert_eq!(
                label(name, SymbolKind::Method, container),
                Some((
                    "TForm1.Click".to_owned(),
                    "TForm1.Click".to_owned(),
                    strings(&["TForm1: type", "Click: function"])
                ))
            );
        }
        assert_eq!(
            label("System.SysUtils", SymbolKind::Module, None),
            Some((
                "unit System.SysUtils".to_owned(),
                "System.SysUtils".to_owned(),
                strings(&["unit: keyword", "System.SysUtils: namespace"])
            ))
        );
    }

    #[test]
    fn the_editor_is_the_server() {
        let binary = server_binary().unwrap();
        assert_eq!(binary.path, std::env::current_exe().unwrap());
        assert_eq!(binary.arguments, [SERVER_ARGUMENT]);
        assert!(
            binary
                .env
                .unwrap_or_default()
                .contains_key(STATE_DIRECTORY_VARIABLE)
        );
        assert_eq!(replaced_executable(Path::new("/usr/bin/zed")), None);
        if cfg!(target_os = "linux") {
            let executable = replaced_executable(Path::new("/usr/bin/zed (deleted)")).unwrap();
            assert!(executable.exists());
        }
    }
}
