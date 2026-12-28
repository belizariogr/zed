use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use collections::{BTreeSet, HashMap};
use editor::{Editor, SelectionEffects};
use fs::FakeFs;
use futures::StreamExt as _;
use gpui::{
    AppContext as _, BorrowAppContext as _, Entity, KeyBinding, SharedString, TestAppContext,
    VisualTestContext,
};
use indoc::indoc;
use language::Point;
use lsp::FakeLanguageServer;
use pascal::{LANGUAGE_NAME, SERVER_NAME};
use pascal_language_server::{
    features::projects::{
        ActiveProject, ProjectCandidate, ProjectsReport, ReportedKind, ReportedProblem,
        ReportedToolchain,
    },
    server::capabilities::{
        COMMANDS, COMPLETE_CODE, PROJECTS, RELOAD, SELECT_PROJECT, TOGGLE_DECLARATION,
    },
};
use pretty_assertions::assert_eq;
use project::Project;
use serde_json::{Value, json};
use settings::SettingsStore;
use snippet_provider::SnippetRegistry;
use util::{path, rel_path::rel_path};
use workspace::{AppState, MultiWorkspace, Workspace, notifications::NotificationId};

use crate::{
    ActiveProjectIndicator, CompleteCode, ReloadToolchain, SelectLazarusDirectory, SelectProject,
    ToggleDeclarationImplementation,
    commands::{CommandHint, ToolchainReloaded},
    project_indicator::Indication,
    project_selector::{ProjectSelector, choices},
};

const UNIT: &str = indoc! {"
    unit Unit1;

    interface

    procedure First;

    implementation

    { A distance of more than ten lines, so that the navigation history has both positions.











    }

    procedure First;
    begin
    end;

    end.
"};

type Answer = Result<Value, String>;

struct Test {
    project: Entity<Project>,
    workspace: Entity<Workspace>,
    indicator: Entity<ActiveProjectIndicator>,
    requests: Arc<Mutex<Vec<(String, Value)>>>,
    answers: Arc<Mutex<HashMap<&'static str, Answer>>>,
    server: FakeLanguageServer,
}

impl Test {
    /// Opens a project with `unit1.pas` and a running language server.
    async fn new(
        files: Value,
        cx: &mut TestAppContext,
    ) -> (Self, Entity<Editor>, &mut VisualTestContext) {
        cx.update(|cx| {
            AppState::test(cx);
            release_channel::init(semver::Version::new(0, 0, 0), cx);
            editor::init(cx);
            snippet_provider::init(cx);
            crate::init(cx);
            cx.bind_keys([KeyBinding::new(
                "ctrl-shift-c",
                CompleteCode,
                Some("Editor && mode == full && pascal"),
            )]);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/work"), files).await;
        let project = Project::test(fs, [path!("/work").as_ref()], cx).await;
        let languages = project.read_with(cx, |project, _| project.languages().clone());
        cx.update(|cx| pascal::init(languages.clone(), cx));

        let requests = Arc::new(Mutex::new(Vec::new()));
        let answers: HashMap<&'static str, Answer> =
            HashMap::from_iter([(PROJECTS, Ok(json!(report())))]);
        let answers = Arc::new(Mutex::new(answers));
        let mut servers = languages.register_fake_lsp_server(
            SERVER_NAME,
            lsp::ServerCapabilities {
                execute_command_provider: Some(lsp::ExecuteCommandOptions {
                    commands: COMMANDS.iter().map(|name| name.to_string()).collect(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            Some(Box::new({
                let requests = requests.clone();
                let answers = answers.clone();
                move |server| {
                    let requests = requests.clone();
                    let answers = answers.clone();
                    server.set_request_handler::<lsp::request::ExecuteCommand, _, _>(
                        move |params, _| {
                            let argument = params.arguments.into_iter().next().unwrap();
                            let answer = answers.lock().unwrap().get(&*params.command).cloned();
                            requests.lock().unwrap().push((params.command, argument));
                            async move {
                                match answer {
                                    Some(Ok(answer)) => Ok(Some(answer)),
                                    Some(Err(message)) => anyhow::bail!(message),
                                    None => Ok(None),
                                }
                            }
                        },
                    );
                }
            })),
        );

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |this, _| this.workspace().clone());
        let indicator = workspace.update_in(cx, |workspace, window, cx| {
            let indicator = cx.new(|cx| ActiveProjectIndicator::new(workspace, cx));
            workspace.status_bar().update(cx, |status_bar, cx| {
                status_bar.add_right_item(indicator.clone(), window, cx);
            });
            indicator
        });
        let editor = open(&workspace, "unit1.pas", cx).await;
        let server = servers.next().await.unwrap();
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        let test = Self {
            project,
            workspace,
            indicator,
            requests,
            answers,
            server,
        };
        (test, editor, cx)
    }

    fn answer(&self, command: &'static str, answer: Answer) {
        self.answers.lock().unwrap().insert(command, answer);
    }

    fn take_requests(&self, command: &str) -> Vec<Value> {
        self.requests
            .lock()
            .unwrap()
            .extract_if(.., |(name, _)| name == command)
            .map(|(_, argument)| argument)
            .collect()
    }

    fn label(&self, cx: &VisualTestContext) -> Option<SharedString> {
        self.indicator.read_with(cx, |indicator, _| {
            indicator
                .indication()
                .map(|indication| indication.label.clone())
        })
    }

    fn notifications(&self, cx: &VisualTestContext) -> Vec<NotificationId> {
        self.workspace
            .read_with(cx, |workspace, _| workspace.notification_ids())
    }
}

async fn open(
    workspace: &Entity<Workspace>,
    path: &str,
    cx: &mut VisualTestContext,
) -> Entity<Editor> {
    let item = workspace
        .update_in(cx, |workspace, window, cx| {
            let worktree = workspace.worktrees(cx).next().unwrap();
            let worktree_id = worktree.read(cx).id();
            workspace.open_path((worktree_id, rel_path(path)), None, true, window, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    item.downcast::<Editor>().unwrap()
}

fn set_cursor(editor: &Entity<Editor>, cursor: Point, cx: &mut VisualTestContext) {
    editor.update_in(cx, |editor, window, cx| {
        editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
            selections.select_ranges([cursor..cursor]);
        });
    });
}

fn selection(editor: &Entity<Editor>, cx: &mut VisualTestContext) -> std::ops::Range<Point> {
    editor.update(cx, |editor, cx| {
        let snapshot = editor.display_snapshot(cx);
        editor.selections.newest::<Point>(&snapshot).range()
    })
}

fn text(editor: &Entity<Editor>, cx: &VisualTestContext) -> String {
    editor.read_with(cx, |editor, cx| editor.text(cx))
}

fn uri(path: &str) -> lsp::Uri {
    lsp::Uri::from_file_path(path).unwrap()
}

fn range(start: (u32, u32), end: (u32, u32)) -> lsp::Range {
    lsp::Range::new(
        lsp::Position::new(start.0, start.1),
        lsp::Position::new(end.0, end.1),
    )
}

fn toolchain() -> ReportedToolchain {
    ReportedToolchain {
        lazarus_directory: Some(PathBuf::from("/opt/lazarus")),
        lazarus_version: Some("4.2".into()),
        compiler: Some(PathBuf::from("/opt/fpc/bin/fpc")),
        fpc_version: Some("3.2.2".into()),
        fpc_source_directory: Some(PathBuf::from("/opt/fpc/source")),
        delphi_directory: None,
    }
}

fn candidate(name: &str, kind: ReportedKind, build_modes: &[&str]) -> ProjectCandidate {
    ProjectCandidate {
        project_file: PathBuf::from(format!("/work/{name}")),
        name: name.split('.').next().unwrap().to_string(),
        kind,
        build_modes: build_modes.iter().map(|name| name.to_string()).collect(),
        platforms: Vec::new(),
        relative_path: name.into(),
        problems: Vec::new(),
    }
}

fn report() -> ProjectsReport {
    ProjectsReport {
        active: Some(ActiveProject {
            project_file: PathBuf::from("/work/app.lpi"),
            name: "app".into(),
            kind: ReportedKind::Lazarus,
            build_mode: "Debug".into(),
            target: "x86_64-linux".into(),
            automatic: true,
        }),
        candidates: vec![
            candidate("app.lpi", ReportedKind::Lazarus, &["Debug", "Release"]),
            ProjectCandidate {
                platforms: vec!["Win32".into(), "Win64".into()],
                ..candidate("other.dproj", ReportedKind::Delphi, &["Debug"])
            },
            candidate("lib.lpk", ReportedKind::Package, &[]),
        ],
        toolchain: toolchain(),
        problems: Vec::new(),
    }
}

#[gpui::test]
async fn test_toggle_declaration(cx: &mut TestAppContext) {
    let (test, editor, cx) = Test::new(
        json!({ "unit1.pas": UNIT, "unit1.inc": "procedure Second;\n" }),
        cx,
    )
    .await;

    set_cursor(&editor, Point::new(4, 3), cx);
    test.answer(
        TOGGLE_DECLARATION,
        Ok(json!({
            "uri": uri(path!("/work/unit1.pas")),
            "range": range((22, 10), (22, 15)),
        })),
    );
    cx.dispatch_action(ToggleDeclarationImplementation);
    cx.run_until_parked();
    assert_eq!(
        test.take_requests(TOGGLE_DECLARATION),
        [json!({
            "uri": uri(path!("/work/unit1.pas")),
            "position": { "line": 4, "character": 3 },
        })]
    );
    assert_eq!(selection(&editor, cx).start, Point::new(22, 10));

    let back = test.workspace.update_in(cx, |workspace, window, cx| {
        workspace.go_back(workspace.active_pane().downgrade(), window, cx)
    });
    back.await.unwrap();
    assert_eq!(selection(&editor, cx).start, Point::new(4, 3));

    // The other one may be in an include.
    test.answer(
        TOGGLE_DECLARATION,
        Ok(json!({
            "uri": uri(path!("/work/unit1.inc")),
            "range": range((0, 10), (0, 16)),
        })),
    );
    cx.dispatch_action(ToggleDeclarationImplementation);
    cx.run_until_parked();
    let active = test.workspace.update(cx, |workspace, cx| {
        workspace.active_item_as::<Editor>(cx).unwrap()
    });
    assert_eq!(text(&active, cx), "procedure Second;\n");
    assert_eq!(selection(&active, cx).start, Point::new(0, 10));
}

#[gpui::test]
async fn test_toggle_declaration_without_result(cx: &mut TestAppContext) {
    let (test, editor, cx) = Test::new(json!({ "unit1.pas": UNIT }), cx).await;
    set_cursor(&editor, Point::new(0, 3), cx);

    cx.dispatch_action(ToggleDeclarationImplementation);
    cx.run_until_parked();
    assert_eq!(
        test.notifications(cx),
        [NotificationId::unique::<CommandHint>()]
    );
    cx.executor().advance_clock(Duration::from_secs(6));
    cx.run_until_parked();
    assert_eq!(test.notifications(cx), []);

    test.answer(TOGGLE_DECLARATION, Err("The unit is not indexed.".into()));
    cx.dispatch_action(ToggleDeclarationImplementation);
    cx.run_until_parked();
    assert_eq!(test.notifications(cx).len(), 1);
    assert_eq!(selection(&editor, cx).start, Point::new(0, 3));
}

#[gpui::test]
async fn test_complete_code(cx: &mut TestAppContext) {
    const SOURCE: &str = "procedure Second;\n\nend.\n";
    let (test, editor, cx) = Test::new(json!({ "unit1.pas": SOURCE }), cx).await;

    set_cursor(&editor, Point::new(0, 12), cx);
    test.answer(
        COMPLETE_CODE,
        Ok(json!({
            "edit": {
                "changes": {
                    uri(path!("/work/unit1.pas")).as_str(): [
                        { "range": range((2, 0), (2, 0)), "newText": "begin\r\n" },
                        { "range": range((2, 0), (2, 0)), "newText": "  \r\nend;\r\n\r\n" },
                        { "range": range((0, 0), (0, 9)), "newText": "function" },
                    ],
                },
            },
            "selection": range((3, 2), (3, 2)),
        })),
    );
    // The binding also proves that the context is there.
    cx.simulate_keystrokes("ctrl-shift-c");
    assert_eq!(
        test.take_requests(COMPLETE_CODE),
        [json!({
            "uri": uri(path!("/work/unit1.pas")),
            "position": { "line": 0, "character": 12 },
        })]
    );
    assert_eq!(
        text(&editor, cx),
        "function Second;\n\nbegin\n  \nend;\n\nend.\n"
    );
    assert_eq!(selection(&editor, cx), Point::new(3, 2)..Point::new(3, 2));

    cx.dispatch_action(editor::actions::Undo);
    assert_eq!(text(&editor, cx), SOURCE);
    assert_eq!(selection(&editor, cx).start, Point::new(0, 12));

    test.answer(COMPLETE_CODE, Ok(Value::Null));
    cx.dispatch_action(CompleteCode);
    cx.run_until_parked();
    assert_eq!(text(&editor, cx), SOURCE);
    assert_eq!(
        test.notifications(cx),
        [NotificationId::unique::<CommandHint>()]
    );
}

#[gpui::test]
async fn test_complete_code_in_several_documents(cx: &mut TestAppContext) {
    let (test, editor, cx) = Test::new(
        json!({ "unit1.pas": "{$I unit1.inc}\n", "unit1.inc": "{ include }\n" }),
        cx,
    )
    .await;
    test.answer(
        COMPLETE_CODE,
        Ok(json!({
            "edit": {
                "documentChanges": [
                    {
                        "textDocument": { "uri": uri(path!("/work/unit1.pas")), "version": null },
                        "edits": [{ "range": range((1, 0), (1, 0)), "newText": "// here\n" }],
                    },
                    {
                        "textDocument": { "uri": uri(path!("/work/unit1.inc")), "version": null },
                        "edits": [{ "range": range((1, 0), (1, 0)), "newText": "// there\n" }],
                    },
                ],
            },
        })),
    );
    cx.dispatch_action(CompleteCode);
    cx.run_until_parked();
    assert_eq!(text(&editor, cx), "{$I unit1.inc}\n// here\n");
    // The other document is shown, since it has unsaved changes.
    let active = test.workspace.update(cx, |workspace, cx| {
        workspace.active_item_as::<Editor>(cx).unwrap()
    });
    assert!(active != editor);
    assert!(text(&active, cx).contains("// there"));
    assert_eq!(test.notifications(cx), []);
}

#[gpui::test]
async fn test_complete_code_after_edit(cx: &mut TestAppContext) {
    let (test, editor, cx) = Test::new(json!({ "unit1.pas": "end.\n" }), cx).await;
    test.answer(
        COMPLETE_CODE,
        Ok(json!({
            "edit": {
                "changes": {
                    uri(path!("/work/unit1.pas")).as_str(): [
                        { "range": range((0, 0), (0, 0)), "newText": "begin\n" },
                    ],
                },
            },
        })),
    );
    editor.update_in(cx, |editor, window, cx| {
        crate::commands::complete_code(editor, window, cx);
        editor.insert("x", window, cx);
    });
    cx.run_until_parked();
    assert_eq!(text(&editor, cx), "xend.\n");
    assert_eq!(test.notifications(cx).len(), 1);
}

#[gpui::test]
async fn test_other_languages(cx: &mut TestAppContext) {
    let (test, editor, cx) = Test::new(
        json!({ "unit1.pas": UNIT, "notes.txt": "procedure First;\n" }),
        cx,
    )
    .await;
    let is_available = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        cx.update(|window, cx| {
            let actions = window.available_actions(cx);
            let is_available = |name: &str| actions.iter().any(|action| action.name() == name);
            (
                is_available("pascal::CompleteCode"),
                is_available("pascal::SelectLazarusDirectory"),
            )
        })
    };
    assert_eq!(is_available(cx), (true, true));
    assert_eq!(test.label(cx).as_deref(), Some("app · Debug"));

    let notes = open(&test.workspace, "notes.txt", cx).await;
    assert_eq!(is_available(cx), (false, true));
    assert_eq!(test.label(cx), None);
    cx.simulate_keystrokes("ctrl-shift-c");
    cx.dispatch_action(ToggleDeclarationImplementation);
    cx.run_until_parked();
    assert_eq!(test.take_requests(COMPLETE_CODE), [] as [Value; 0]);
    assert_eq!(test.take_requests(TOGGLE_DECLARATION), [] as [Value; 0]);
    assert_eq!(text(&notes, cx), "procedure First;\n");

    // The language decides, not the name of the file.
    let pascal = editor.read_with(cx, |editor, cx| {
        let buffer = editor.buffer().read(cx).as_singleton().unwrap();
        buffer.read(cx).language().cloned()
    });
    assert!(pascal.is_some());
    notes.update(cx, |notes, cx| {
        let buffer = notes.buffer().read(cx).as_singleton().unwrap();
        test.project.update(cx, |project, cx| {
            project.set_language_for_buffer(&buffer, pascal.unwrap(), cx);
        });
    });
    assert_eq!(is_available(cx), (true, true));
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(test.label(cx).as_deref(), Some("app · Debug"));
}

#[gpui::test]
async fn test_indicator_asks_once(cx: &mut TestAppContext) {
    let (test, editor, cx) = Test::new(
        json!({ "unit1.pas": UNIT, "unit2.pas": "unit Unit2;\n", "unit3.pas": "unit Unit3;\n" }),
        cx,
    )
    .await;
    let settle = |cx: &mut VisualTestContext| {
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
    };
    assert_eq!(test.label(cx).as_deref(), Some("app · Debug"));
    assert_eq!(
        test.take_requests(PROJECTS),
        [json!({ "uri": uri(path!("/work/unit1.pas")) })]
    );

    for _ in 0..20 {
        editor.update_in(cx, |editor, window, cx| editor.insert("x", window, cx));
        cx.run_until_parked();
    }
    settle(cx);
    assert_eq!(test.take_requests(PROJECTS), [] as [Value; 0]);

    // Tabs that are only passed do not count, and the ones which are known do not either.
    let unit2 = open(&test.workspace, "unit2.pas", cx).await;
    open(&test.workspace, "unit3.pas", cx).await;
    settle(cx);
    assert_eq!(
        test.take_requests(PROJECTS),
        [json!({ "uri": uri(path!("/work/unit3.pas")) })]
    );
    test.workspace.update_in(cx, |workspace, window, cx| {
        workspace.activate_item(&editor, true, true, window, cx);
    });
    settle(cx);
    assert_eq!(test.take_requests(PROJECTS), [] as [Value; 0]);
    assert_eq!(test.label(cx).as_deref(), Some("app · Debug"));

    // The server tells that files, settings or projects have changed, often several times in a row.
    let mut changed = report();
    changed.active.as_mut().unwrap().build_mode = "Release".into();
    test.answer(PROJECTS, Ok(json!(changed)));
    for _ in 0..3 {
        test.server
            .request::<lsp::request::SemanticTokensRefresh>((), Duration::from_secs(1))
            .await
            .into_response()
            .unwrap();
    }
    assert_eq!(test.label(cx).as_deref(), Some("app · Debug"));
    settle(cx);
    assert_eq!(test.take_requests(PROJECTS).len(), 1);
    assert_eq!(test.label(cx).as_deref(), Some("app · Release"));

    test.workspace.update_in(cx, |workspace, window, cx| {
        workspace.activate_item(&unit2, true, true, window, cx);
    });
    settle(cx);
    assert_eq!(test.take_requests(PROJECTS).len(), 1);

    test.server.start_progress("load").await;
    test.server.end_progress("load");
    settle(cx);
    assert_eq!(test.take_requests(PROJECTS).len(), 1);
}

#[test]
fn test_indication() {
    let labelled = |report: &ProjectsReport| {
        Indication::new(report).map(|indication| indication.label.to_string())
    };
    let indication = Indication::new(&report()).unwrap();
    assert_eq!(
        indication.details,
        indoc! {"
            /work/app.lpi
            Target: x86_64-linux
            Lazarus 4.2: /opt/lazarus
            Free Pascal 3.2.2: /opt/fpc/bin/fpc"}
    );
    assert!(!indication.has_problems);

    let without_active = ProjectsReport {
        active: None,
        ..report()
    };
    assert_eq!(labelled(&without_active), Some("No Pascal project".into()));
    let without_projects = ProjectsReport {
        candidates: Vec::new(),
        ..without_active
    };
    assert_eq!(labelled(&without_projects), None);

    // Those who have not installed anything are not bothered with it.
    let without_toolchain = ProjectsReport {
        toolchain: ReportedToolchain {
            lazarus_directory: None,
            lazarus_version: None,
            compiler: None,
            fpc_version: None,
            fpc_source_directory: None,
            delphi_directory: None,
        },
        ..report()
    };
    let indication = Indication::new(&without_toolchain).unwrap();
    assert_eq!(indication.label, "app · Debug");
    assert_eq!(indication.details, "/work/app.lpi\nTarget: x86_64-linux");
    assert!(!indication.has_problems);

    let with_problem = ProjectsReport {
        problems: vec![ReportedProblem {
            message: "The folder does not exist.".into(),
            setting: Some("lazarus_directory".into()),
        }],
        ..report()
    };
    let indication = Indication::new(&with_problem).unwrap();
    assert!(indication.has_problems);
    assert!(indication.details.contains("The folder does not exist."));
}

#[gpui::test]
async fn test_select_project(cx: &mut TestAppContext) {
    let (test, _editor, cx) = Test::new(json!({ "unit1.pas": UNIT }), cx).await;
    test.take_requests(PROJECTS);

    cx.dispatch_action(SelectProject);
    cx.run_until_parked();
    assert_eq!(test.take_requests(PROJECTS).len(), 1);
    let picker = test.workspace.update(cx, |workspace, cx| {
        let selector = workspace.active_modal::<ProjectSelector>(cx).unwrap();
        selector.read(cx).picker.clone()
    });
    picker.read_with(cx, |picker, _| {
        let choices = picker.delegate.choices.iter();
        assert_eq!(
            choices
                .map(|choice| (choice.label.as_ref(), choice.is_active))
                .collect::<Vec<_>>(),
            [
                ("Automatic", true),
                ("app · Debug", false),
                ("app · Release", false),
                ("other · Debug · Win32", false),
                ("other · Debug · Win64", false),
                ("lib", false),
            ]
        );
    });

    let mut selected = report();
    selected.active = Some(ActiveProject {
        project_file: PathBuf::from("/work/other.dproj"),
        name: "other".into(),
        kind: ReportedKind::Delphi,
        build_mode: "Debug".into(),
        target: "x86_64-win64".into(),
        automatic: false,
    });
    test.answer(SELECT_PROJECT, Ok(json!(selected)));
    cx.simulate_input("other win64");
    cx.run_until_parked();
    picker.read_with(cx, |picker, _| {
        assert_eq!(picker.delegate.matches.len(), 1);
    });
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    assert_eq!(
        test.take_requests(SELECT_PROJECT),
        [json!({
            "uri": uri(path!("/work/unit1.pas")),
            "projectFile": "/work/other.dproj",
            "buildMode": "Debug",
            "target": "Win64",
        })]
    );
    test.workspace.update(cx, |workspace, cx| {
        assert!(workspace.active_modal::<ProjectSelector>(cx).is_none());
    });
    // The answer is shown without asking again.
    assert_eq!(test.label(cx).as_deref(), Some("other · Debug"));
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(test.take_requests(PROJECTS), [] as [Value; 0]);

    let active = choices(&selected)
        .into_iter()
        .filter(|choice| choice.is_active)
        .map(|choice| choice.label)
        .collect::<Vec<_>>();
    assert_eq!(active, ["other · Debug · Win64"]);
}

#[gpui::test]
async fn test_select_automatic_project(cx: &mut TestAppContext) {
    let (test, _editor, cx) = Test::new(json!({ "unit1.pas": UNIT }), cx).await;
    test.answer(SELECT_PROJECT, Err("The project cannot be read.".into()));
    cx.dispatch_action(SelectProject);
    cx.run_until_parked();
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    assert_eq!(
        test.take_requests(SELECT_PROJECT),
        [json!({
            "uri": uri(path!("/work/unit1.pas")),
            "projectFile": null,
            "buildMode": null,
            "target": null,
        })]
    );
    assert_eq!(test.notifications(cx).len(), 1);
    assert_eq!(test.label(cx).as_deref(), Some("app · Debug"));
}

#[gpui::test]
async fn test_reload_toolchain(cx: &mut TestAppContext) {
    let (test, _editor, cx) = Test::new(json!({ "unit1.pas": UNIT }), cx).await;
    test.take_requests(PROJECTS);
    test.answer(RELOAD, Ok(json!(report())));
    cx.dispatch_action(ReloadToolchain);
    cx.run_until_parked();
    assert_eq!(test.take_requests(RELOAD), [json!({})]);
    assert_eq!(
        test.notifications(cx),
        [NotificationId::unique::<ToolchainReloaded>()]
    );
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(test.take_requests(PROJECTS).len(), 1);
}

#[gpui::test]
async fn test_select_lazarus_directory(cx: &mut TestAppContext) {
    let (test, _editor, cx) = Test::new(json!({ "unit1.pas": UNIT }), cx).await;
    let fs = test
        .workspace
        .read_with(cx, |workspace, _| workspace.app_state().fs.clone());
    fs.create_dir(paths::config_dir()).await.unwrap();
    fs.atomic_write(
        paths::settings_file().clone(),
        "{\n  // Mine\n  \"tab_size\": 3\n}\n".into(),
    )
    .await
    .unwrap();

    cx.dispatch_action(SelectLazarusDirectory);
    cx.run_until_parked();
    cx.simulate_path_prompt_response(|options| {
        assert!(options.directories && !options.files && !options.multiple);
        Some(vec![PathBuf::from("/opt/lazarus")])
    });
    cx.run_until_parked();
    let settings = fs.load(paths::settings_file()).await.unwrap();
    assert!(settings.contains("// Mine"), "{settings}");
    cx.update(|_, cx| {
        cx.update_global(|store: &mut SettingsStore, cx| {
            store.set_user_settings(&settings, cx).unwrap();
            let pascal = store.merged_settings().project.pascal.as_ref();
            assert_eq!(
                pascal.and_then(|pascal| pascal.lazarus_directory.as_deref()),
                Some("/opt/lazarus")
            );
        })
    });
}

#[gpui::test]
fn test_snippets(cx: &mut TestAppContext) {
    let registry = cx.update(|cx| {
        AppState::test(cx);
        snippet_provider::init(cx);
        crate::init(cx);
        SnippetRegistry::global(cx)
    });
    // The registry drops snippets that cannot be parsed.
    let definitions: HashMap<String, Value> = serde_json::from_str(crate::SNIPPETS).unwrap();
    let snippets = registry.get_snippets(&Some(LANGUAGE_NAME.to_lowercase()));
    assert_eq!(snippets.len(), definitions.len());

    let expand = |prefix: &str| {
        let snippet = snippets
            .iter()
            .find(|snippet| snippet.prefix.iter().any(|candidate| candidate == prefix))
            .unwrap_or_else(|| panic!("there is no snippet {prefix}"));
        snippet::Snippet::parse(&snippet.body).unwrap().text
    };
    for prefix in [
        "begin",
        "class",
        "for",
        "fori",
        "if",
        "ife",
        "case",
        "tryf",
        "trye",
        "while",
        "repeat",
        "with",
        "procedure",
        "function",
        "constructor",
        "destructor",
        "unit",
        "program",
        "record",
        "intf",
        "property",
        "uses",
        "region",
        "ifdef",
        "writeln",
    ] {
        assert!(!expand(prefix).contains("${"), "{prefix}");
    }
    assert_eq!(expand("ifdef"), "{$IFDEF FPC}\n\n{$ENDIF}");
    assert_eq!(expand("region"), "{$REGION 'Name'}\n\n{$ENDREGION}");
    assert!(expand("unit").contains("{$mode objfpc}{$H+}"));
    assert_eq!(expand("tryf"), "try\n  \nfinally\n  Instance.Free;\nend;");

    let prefixes = snippets
        .iter()
        .flat_map(|snippet| snippet.prefix.iter())
        .collect::<BTreeSet<_>>();
    assert_eq!(prefixes.len(), snippets.len());
}
