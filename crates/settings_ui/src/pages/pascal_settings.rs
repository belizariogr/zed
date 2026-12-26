use std::sync::Arc;

use gpui::{App, ReadGlobal as _, Window};
use settings::{PascalSettingsContent, SettingsContent, SettingsStore};
use ui::{AnyElement, IntoElement as _};
use util::ResultExt as _;

use crate::{
    ActionLink, PROJECT, SettingField, SettingItem, SettingsFieldMetadata, SettingsPageItem,
    SettingsUiFile, USER, components::SettingsInputField, update_settings_file,
};

/// The action is known by its name only, so that this crate does not depend on that of the language.
const SELECT_LAZARUS_DIRECTORY: &str = "pascal::SelectLazarusDirectory";

/// Lazarus and Delphi separate the directories of their search paths like this on all systems.
const LIST_SEPARATOR: char = ';';

macro_rules! setting {
    ($field:ident, $title:literal, $description:literal, $placeholder:expr) => {
        SettingsPageItem::SettingItem(SettingItem {
            title: $title,
            description: $description,
            field: Box::new(SettingField {
                organization_override: None,
                json_path: Some(concat!("pascal.", stringify!($field))),
                pick: |content| content.project.pascal.as_ref()?.$field.as_ref(),
                write: |content, value, cx| {
                    write(
                        content,
                        value,
                        cx,
                        |pascal| pascal.$field.as_ref(),
                        |pascal| &mut pascal.$field,
                    )
                },
            }),
            metadata: Some(Box::new(SettingsFieldMetadata {
                placeholder: $placeholder,
                display_confirm_button: true,
                display_clear_button: true,
                confirm_on_focus_out: true,
                treat_missing_text_as_empty: true,
                ..Default::default()
            })),
            files: USER | PROJECT,
        })
    };
}

pub(crate) fn pascal_section() -> [SettingsPageItem; 14] {
    [
        SettingsPageItem::SectionHeader("Pascal"),
        SettingsPageItem::ActionLink(ActionLink {
            title: "Choose Lazarus Directory".into(),
            description: Some(
                "Select the directory where Lazarus is installed. Free Pascal and its sources are found through it."
                    .into(),
            ),
            button_text: "Choose Folder…".into(),
            on_click: Arc::new(|_, window, cx| {
                if let Some(action) = cx.build_action(SELECT_LAZARUS_DIRECTORY, None).log_err() {
                    window.dispatch_action(action, cx);
                }
            }),
            files: USER,
        }),
        setting!(
            lazarus_directory,
            "Lazarus Directory",
            "The directory of Lazarus which contains lcl and lazbuild. Leave it empty to search in the usual places.",
            Some("e.g. ~/lazarus")
        ),
        setting!(
            lazarus_config_directory,
            "Lazarus Config Directory",
            "The configuration directory of the Lazarus IDE, like its --primary-config-path option.",
            Some("e.g. ~/.lazarus")
        ),
        setting!(
            fpc_compiler,
            "FPC Compiler",
            "The path of the Free Pascal compiler. Leave it empty to use the one chosen in Lazarus or the one in PATH.",
            Some("e.g. /usr/bin/fpc")
        ),
        setting!(
            fpc_source_directory,
            "FPC Source Directory",
            "The directory of the Free Pascal sources, which contains rtl and packages.",
            Some("e.g. /usr/share/fpcsrc")
        ),
        setting!(
            delphi_directory,
            "RAD Studio Directory",
            "The directory of Delphi, which contains bin and source. On Linux and macOS, a copy of source is enough.",
            Some("e.g. ~/delphi")
        ),
        setting!(
            project_file,
            "Pascal Project File",
            "The Lazarus or Delphi project all files belong to. Leave it empty to use the selected project, or else the one each file belongs to.",
            Some("e.g. app.lpi, app.dproj")
        ),
        setting!(
            build_mode,
            "Pascal Build Mode",
            "The Lazarus build mode or Delphi build configuration, unless one was selected in the editor.",
            Some("e.g. Debug")
        ),
        setting!(
            target,
            "Pascal Target",
            "The target system, unless one was selected in the editor. Leave it empty for the target of the project.",
            Some("e.g. x86_64-linux, win64")
        ),
        setting!(
            widget_set,
            "Lazarus Widget Set",
            "The widget set of the LCL. Leave it empty for the default of Lazarus.",
            Some("e.g. gtk2, qt6, win32, cocoa")
        ),
        setting!(
            unit_search_paths,
            "Pascal Unit Search Paths",
            "Directories searched for units after those of the project, separated by semicolons. End one with /** to include its subdirectories.",
            Some("e.g. lib/**;~/components/src")
        ),
        setting!(
            include_search_paths,
            "Pascal Include Search Paths",
            "Directories searched for include files after those of the project, separated by semicolons.",
            Some("e.g. include;~/components/inc")
        ),
        setting!(
            defines,
            "Pascal Defines",
            "Conditional symbols in addition to those of the project, separated by semicolons.",
            Some("e.g. DEBUG;LEVEL=2")
        ),
    ]
}

/// The fields are also confirmed when they lose the focus. Without the check, a visit to the fields
/// of a project would copy the settings of the user into those of the project.
fn write<T: PartialEq>(
    content: &mut SettingsContent,
    value: Option<T>,
    cx: &App,
    pick: fn(&PascalSettingsContent) -> Option<&T>,
    pick_mut: fn(&mut PascalSettingsContent) -> &mut Option<T>,
) {
    let is_set = content
        .project
        .pascal
        .as_ref()
        .is_some_and(|pascal| pick(pascal).is_some());
    if !is_set {
        let inherited = SettingsStore::global(cx)
            .merged_settings()
            .project
            .pascal
            .as_ref()
            .and_then(pick);
        if value.is_none() || value.as_ref() == inherited {
            return;
        }
    }
    *pick_mut(content.project.pascal.get_or_insert_default()) = value;
}

fn parse_list(text: &str) -> Vec<String> {
    text.split(LIST_SEPARATOR)
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_string)
        .collect()
}

pub(crate) fn render_list_field(
    field: SettingField<Vec<String>>,
    file: SettingsUiFile,
    metadata: Option<&SettingsFieldMetadata>,
    title: &'static str,
    description: &'static str,
    _window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let (_, entries) =
        SettingsStore::global(cx).get_value_from_file(file.to_settings(), field.pick);
    let text = entries
        .map(|entries| entries.join(&LIST_SEPARATOR.to_string()))
        .unwrap_or_default();
    let mut input = SettingsInputField::new(field.json_path.unwrap_or("settings-list-field"))
        .tab_index(0)
        .aria_label(title)
        .aria_description(description)
        .with_initial_text(text)
        .display_confirm_button()
        .display_clear_button()
        .confirm_on_focus_out();
    if let Some(placeholder) = metadata.and_then(|metadata| metadata.placeholder) {
        input = input.with_placeholder(placeholder);
    }
    input
        .on_confirm(move |text, window, cx| {
            let entries = text.map(|text| parse_list(&text));
            update_settings_file(
                file.clone(),
                field.json_path,
                window,
                cx,
                move |content, cx| (field.write)(content, entries, cx),
            )
            .log_err();
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use gpui::UpdateGlobal as _;
    use settings::PascalSettingsContent;

    use super::*;

    fn find_field<T: 'static>(json_path: &str) -> SettingField<T> {
        pascal_section()
            .into_iter()
            .find_map(|item| match item {
                SettingsPageItem::SettingItem(item) => item
                    .field
                    .as_any()
                    .downcast_ref::<SettingField<T>>()
                    .filter(|field| field.json_path == Some(json_path))
                    .copied(),
                _ => None,
            })
            .expect("the field exists")
    }

    #[gpui::test]
    fn test_fields_only_write_changes(cx: &mut App) {
        settings::init(cx);
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |content| {
                content
                    .project
                    .pascal
                    .get_or_insert_default()
                    .lazarus_directory = Some("/opt/lazarus".into());
            });
        });

        let field = find_field::<String>("pascal.lazarus_directory");
        let mut project = SettingsContent::default();
        (field.write)(&mut project, Some("/opt/lazarus".into()), cx);
        assert_eq!(project, SettingsContent::default());
        (field.write)(&mut project, None, cx);
        assert_eq!(project, SettingsContent::default());

        (field.write)(&mut project, Some(String::new()), cx);
        assert_eq!((field.pick)(&project), Some(&String::new()));
        (field.write)(&mut project, Some("/opt/lazarus".into()), cx);
        assert_eq!((field.pick)(&project), Some(&"/opt/lazarus".into()));
        (field.write)(&mut project, None, cx);
        assert_eq!((field.pick)(&project), None);

        let field = find_field::<Vec<String>>("pascal.unit_search_paths");
        let mut project = SettingsContent::default();
        (field.write)(&mut project, Some(Vec::new()), cx);
        assert_eq!(project, SettingsContent::default());
        (field.write)(&mut project, Some(parse_list("lib/**; ;~/units ;")), cx);
        assert_eq!(
            project.project.pascal,
            Some(PascalSettingsContent {
                unit_search_paths: Some(vec!["lib/**".into(), "~/units".into()]),
                ..Default::default()
            })
        );
    }
}
