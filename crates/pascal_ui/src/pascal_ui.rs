//! The part of the support for Pascal that needs the user interface: actions, the item in the status
//! bar, the choice of projects and of the Lazarus directory, and snippets. The language itself is in
//! the crate `pascal`, which the remote server uses, too.

mod commands;
mod lazarus_directory;
mod project_indicator;
mod project_selector;
#[cfg(test)]
mod tests;

use std::{
    any::TypeId,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use editor::{Addon, Editor, EditorEvent, MultiBuffer};
use gpui::{Action, App, Context, DispatchPhase, Entity, KeyContext, Subscription, Window, actions};
use language::Buffer;
use pascal::LANGUAGE_NAME;
use snippet_provider::SnippetRegistry;
use util::ResultExt as _;
use workspace::Workspace;

pub use project_indicator::ActiveProjectIndicator;

actions!(
    pascal,
    [
        /// Jumps from the declaration of a routine to its body and back.
        ToggleDeclarationImplementation,
        /// Completes the code at the cursor: missing bodies and declarations of routines, accessors
        /// of properties, local variables.
        CompleteCode,
        /// Selects the project, the build mode and the target that Pascal files are analyzed and
        /// built with.
        SelectProject,
        /// Selects the directory of Lazarus and saves it in the settings.
        SelectLazarusDirectory,
        /// Searches for Lazarus, Free Pascal, Delphi and the projects again.
        ReloadToolchain,
    ]
);

/// Has to be called after the editor and the snippet provider were initialized.
pub fn init(cx: &mut App) {
    register_snippets(cx);
    cx.on_action(|_: &SelectLazarusDirectory, cx| lazarus_directory::select_for_user(cx));
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &SelectLazarusDirectory, window, cx| {
            lazarus_directory::select(workspace, window, cx);
        });
    })
    .detach();
    cx.observe_new(register_editor).detach();
}

fn register_editor(editor: &mut Editor, _: Option<&mut Window>, cx: &mut Context<Editor>) {
    if !editor.mode().is_full() {
        return;
    }
    let active_is_pascal = Arc::new(AtomicBool::new(active_pascal_buffer(editor, cx).is_some()));
    let subscription = cx.subscribe(&cx.entity(), {
        let active_is_pascal = active_is_pascal.clone();
        move |editor, _, event, cx| {
            if matches!(
                event,
                EditorEvent::SelectionsChanged { .. }
                    | EditorEvent::Reparsed(_)
                    | EditorEvent::BuffersEdited { .. }
                    | EditorEvent::BufferEdited
            ) {
                active_is_pascal
                    .store(active_pascal_buffer(&editor, cx).is_some(), Ordering::Relaxed);
            }
        }
    });
    editor.register_addon(PascalAddon {
        buffer: editor.buffer().clone(),
        active_is_pascal,
        _subscription: subscription,
    });
    // Actions which are not available must not hide the bindings and the actions of other languages.
    editor
        .register_action_renderer(|editor, window, cx| {
            if active_pascal_buffer(editor, cx).is_none() {
                return;
            }
            handle::<ToggleDeclarationImplementation>(commands::toggle_declaration, window, cx);
            handle::<CompleteCode>(commands::complete_code, window, cx);
            handle::<ReloadToolchain>(commands::reload_toolchain, window, cx);
            handle::<SelectProject>(select_project, window, cx);
        })
        .detach();
}

fn handle<A: Action>(
    handler: fn(&mut Editor, &mut Window, &mut Context<Editor>),
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    let editor = cx.entity().downgrade();
    window.on_action(TypeId::of::<A>(), move |_, phase, window, cx| {
        if phase == DispatchPhase::Bubble {
            editor
                .update(cx, |editor, cx| handler(editor, window, cx))
                .log_err();
        }
    });
}

fn select_project(editor: &mut Editor, window: &mut Window, cx: &mut Context<Editor>) {
    if let Some(workspace) = editor.workspace()
        && let Some(buffer) = active_pascal_buffer(editor, cx)
    {
        // The modal takes the focus, which the editor must be free for.
        window.defer(cx, move |window, cx| {
            workspace.update(cx, |workspace, cx| {
                project_selector::toggle(workspace, buffer, window, cx);
            });
        });
    }
}

fn is_pascal(buffer: &Entity<Buffer>, cx: &App) -> bool {
    buffer
        .read(cx)
        .language()
        .is_some_and(|language| language.name().as_ref() == LANGUAGE_NAME)
}

/// The document at the cursor, if it is written in Pascal.
fn active_pascal_buffer(editor: &Editor, cx: &App) -> Option<Entity<Buffer>> {
    let buffer = match editor.buffer().read(cx).as_singleton() {
        Some(buffer) => buffer,
        None => editor.active_buffer(cx)?,
    };
    is_pascal(&buffer, cx).then_some(buffer)
}

/// Makes `pascal` available in the contexts of key bindings. Extensions do not suffice: which files
/// are Pascal depends on the settings, and includes often have extensions of their own.
struct PascalAddon {
    buffer: Entity<MultiBuffer>,
    active_is_pascal: Arc<AtomicBool>,
    _subscription: Subscription,
}

impl Addon for PascalAddon {
    fn extend_key_context(&self, key_context: &mut KeyContext, cx: &App) {
        let is_pascal_here = if let Some(buffer) = self.buffer.read(cx).as_singleton() {
            is_pascal(&buffer, cx)
        } else {
            self.active_is_pascal.load(Ordering::Relaxed)
        };
        if is_pascal_here {
            key_context.add("pascal");
        }
    }

    fn to_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// The registry takes the scope from the name of the file, which does not have to exist.
const SNIPPETS_PATH: &str = "built-in/pascal.json";
const SNIPPETS: &str = include_str!("../snippets/pascal.json");

fn register_snippets(cx: &App) {
    match SnippetRegistry::try_global(cx) {
        Some(registry) => {
            registry
                .register_snippets(Path::new(SNIPPETS_PATH), SNIPPETS)
                .log_err();
        }
        None => log::error!("there is no registry for the snippets of Pascal"),
    }
}
