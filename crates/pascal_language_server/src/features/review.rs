use lsp_types::*;

use super::{
    code_actions, code_completion, completion, on_type,
    test_support::{Fixture, no_progress},
};

fn applied(fixture: &Fixture, name: &str, mut edits: Vec<TextEdit>) -> String {
    let source = fixture.files.view(name).source;
    edits.sort_by_key(|edit| (edit.range.start, edit.range.end));
    for pair in edits.windows(2) {
        assert!(
            pair[0].range.end <= pair[1].range.start,
            "overlap: {pair:?}"
        );
    }
    let mut text = source.text.to_string();
    for edit in edits.into_iter().rev() {
        text.replace_range(
            source.offset(edit.range.start)..source.offset(edit.range.end),
            &edit.new_text,
        );
    }
    text
}

fn edits(edit: WorkspaceEdit) -> Vec<TextEdit> {
    let Some(DocumentChanges::Edits(documents)) = edit.document_changes else {
        panic!("no edits");
    };
    documents
        .into_iter()
        .flat_map(|document| document.edits)
        .map(|edit| match edit {
            Edit::Plain(edit) => edit,
            _ => panic!("unexpected edit"),
        })
        .collect()
}

/// The text after `pascal.completeCode`, with `|` where the cursor goes.
fn completed(source: &str) -> String {
    let fixture = Fixture::new(&[("Demo.pas", source)]);
    let result = code_completion::complete_code(fixture.workspace(), &fixture.position("cursor"))
        .unwrap()
        .expect("nothing is completed");
    let mut text = applied(&fixture, "Demo.pas", edits(result.edit));
    if let Some(selection) = result.selection {
        let offset = crate::text::SourceText::new(text.clone()).offset(selection.start);
        text.insert(offset, '|');
    }
    text
}

fn acted(files: &[(&str, &str)], title: &str, end: Option<Position>) -> String {
    let fixture = Fixture::new(files);
    let start = fixture.position("cursor").position;
    let params = CodeActionParams {
        text_document: TextDocumentIdentifier::new(fixture.files.uri("Demo.pas")),
        range: Range::new(start, end.unwrap_or(start)),
        context: CodeActionContext::default(),
        work_done_progress_params: no_progress(),
        partial_result_params: Default::default(),
    };
    let action = code_actions::code_actions(fixture.workspace(), &params)
        .unwrap()
        .into_iter()
        .find_map(|action| match action {
            CodeActionOrCommand::CodeAction(action) if action.title.contains(title) => Some(action),
            _ => None,
        })
        .expect("no such action");
    let action = code_actions::resolve_code_action(fixture.workspace(), action).unwrap();
    applied(&fixture, "Demo.pas", edits(action.edit.expect("no edit")))
}

fn inserted(source: &str, label: &str) -> String {
    let fixture = Fixture::new(&[("Demo.pas", source)]);
    let list = completion::completion(
        fixture.workspace(),
        &CompletionParams {
            text_document_position: fixture.position("cursor"),
            work_done_progress_params: no_progress(),
            partial_result_params: Default::default(),
            context: None,
        },
        completion::CompletionSupport { snippets: true },
    )
    .unwrap();
    let item = list
        .items
        .iter()
        .find(|item| item.label == label)
        .expect("no such item");
    match item.text_edit.as_ref().unwrap() {
        CompletionTextEdit::Edit(edit) => edit.new_text.clone(),
        _ => panic!("unexpected edit"),
    }
}

const HEAD: &str = "unit Demo;\n{$mode objfpc}{$H+}\ninterface\n";
const DELPHI: &str = "unit Demo;\n{$mode delphi}\ninterface\n";

#[test]
fn override_header() {
    let source = format!(
        "{HEAD}type\n  TBase = class\n    procedure Run(Count: Integer); virtual;\n  end;\n  TChild = class(TBase)\n  public\n    «cursor»\n  end;\nimplementation\nend.\n"
    );
    assert_eq!(
        inserted(&source, "Run"),
        "procedure Run(Count: Integer); override;"
    );
}

#[test]
fn missing_body() {
    let source = format!(
        "{HEAD}type\n  TBox = class\n    procedure Paint(Color: Integer = $FF);\n  end;\nimplementation\nprocedure TBox.Pa«cursor»\nend.\n"
    );
    assert_eq!(
        inserted(&source, "Paint"),
        "Paint(Color: Integer);\nbegin\n  $0\nend;"
    );
}

#[test]
fn break_has_no_parentheses() {
    let source = format!(
        "{HEAD}implementation\nprocedure P;\nbegin\n  while True do\n    Brea«cursor»\nend;\nend.\n"
    );
    assert_eq!(inserted(&source, "Break"), "Break");
}

#[test]
fn second_property() {
    let text = completed(&format!(
        "{HEAD}type\n  TFoo = class\n  private\n    FCount: Integer;\n    procedure SetCount(AValue: Integer);\n  public\n    property Count: Integer read FCount write SetCount;\n    property Name: string read FName;«cursor»\n  end;\nimplementation\nprocedure TFoo.SetCount(AValue: Integer);\nbegin\nend;\nend.\n"
    ));
    assert!(
        text.contains(
            "    FCount: Integer;\n    FName: string;\n    procedure SetCount(AValue: Integer);\n"
        ),
        "{text}"
    );
}

#[test]
fn class_without_visibility() {
    let text = completed(&format!(
        "{HEAD}type\n  TFoo = class\n    procedure Go;\n    property Name: string read FName;«cursor»\n  end;\nimplementation\nprocedure TFoo.Go;\nbegin\nend;\nend.\n"
    ));
    assert!(!text.contains("published"), "{text}");
}

#[test]
fn empty_private_section() {
    let text = completed(&format!(
        "{HEAD}uses Classes;\ntype\n  TForm1 = class(TComponent)\n    Button1: TComponent;\n  private\n    {{ private declarations }}\n  public\n    property Title: string read FTitle;«cursor»\n  end;\nimplementation\nend.\n"
    ));
    assert_eq!(text.matches("private\n").count(), 1, "{text}");
    assert!(!text.contains("published"), "{text}");
}

#[test]
fn default_property() {
    let text = completed(&format!(
        "{HEAD}type\n  TFoo = class\n  public\n    property Items[Index: Integer]: string; default;«cursor»\n  end;\nimplementation\nend.\n"
    ));
    assert!(
        text.contains(
            "property Items[Index: Integer]: string read GetItems write SetItems; default;"
        ),
        "{text}"
    );
}

#[test]
fn default_value() {
    let text = completed(&format!(
        "{HEAD}type\n  TFoo = class\n  public\n    property Count: Integer default 0;«cursor»\n  end;\nimplementation\nend.\n"
    ));
    assert!(
        text.contains("property Count: Integer read FCount write SetCount default 0;"),
        "{text}"
    );
}

#[test]
fn generic_and_nested_headers() {
    let text = completed(&format!(
        "{DELPHI}type\n  TList<T> = class\n    procedure Add(A: T);«cursor»\n    function Cast<U>(A: T): U;\n  end;\nimplementation\nend.\n"
    ));
    assert!(text.contains("procedure TList<T>.Add(A: T);"), "{text}");
    assert!(
        text.contains("function TList<T>.Cast<U>(A: T): U;"),
        "{text}"
    );
}

#[test]
fn nested_class_header() {
    let text = completed(&format!(
        "{HEAD}type\n  TOuter = class\n  public type\n    TInner = class\n      procedure Go;«cursor»\n    end;\n  end;\nimplementation\nend.\n"
    ));
    assert!(text.contains("procedure TOuter.TInner.Go;"), "{text}");
}

#[test]
fn body_in_front_of_initialization() {
    let text = completed(&format!(
        "{HEAD}type\n  TFoo = class\n    procedure Go;«cursor»\n  end;\nimplementation\n\ninitialization\n  WriteLn;\nend.\n"
    ));
    assert!(
        text.find("procedure TFoo.Go").unwrap() < text.find("initialization").unwrap(),
        "{text}"
    );
}

#[test]
fn body_outside_of_condition() {
    let text = completed(&format!(
        "{HEAD}{{$DEFINE X}}\ntype\n  TFoo = class\n    procedure Go;«cursor»\n  end;\nimplementation\n{{$IFDEF X}}\nprocedure Helper;\nbegin\nend;\n{{$ENDIF}}\nend.\n"
    ));
    assert!(
        text.find("procedure TFoo.Go").unwrap() > text.find("{$ENDIF}").unwrap(),
        "{text}"
    );
}

#[test]
fn cursor_in_first_body() {
    let text = completed(&format!(
        "{HEAD}type\n  TFoo = class\n    procedure Go;«cursor»\n  end;\n\nimplementation\n\nend.\n"
    ));
    assert!(text.contains("begin\n  |\nend;"), "{text}");
}

#[test]
fn handler_with_address_operator() {
    let text = completed(&format!(
        "{HEAD}uses Classes;\ntype\n  TThing = class\n    OnClick: TNotifyEvent;\n    procedure Init;\n  end;\nimplementation\nprocedure TThing.Init;\nbegin\n  OnClick := @Handle«cursor»Click;\nend;\nend.\n"
    ));
    assert!(
        text.contains("procedure TThing.HandleClick(Sender: TObject);"),
        "{text}"
    );
}

#[test]
fn start_of_line_of_routine() {
    let text = completed(&format!(
        "{HEAD}procedure A;\n«cursor»procedure B;\nimplementation\nprocedure A;\nbegin\nend;\nend.\n"
    ));
    assert!(text.contains("procedure B;\nbegin"), "{text}");
}

#[test]
fn method_of_forward_declared_class() {
    let text = completed(&format!(
        "{HEAD}type\n  TFoo = class;\n  TBar = class\n    Foo: TFoo;\n  end;\n  TFoo = class\n    A: Integer;\n  end;\nimplementation\nprocedure TFoo.Add«cursor»ed;\nbegin\nend;\nend.\n"
    ));
    assert!(text.contains("procedure Added;"), "{text}");
}

#[test]
fn comment_behind_private_member() {
    let text = completed(&format!(
        "{HEAD}type\n  TFoo = class\n  private\n    FCount: Integer; // number of things\n  public\n    property Name: string read FName;«cursor»\n  end;\nimplementation\nend.\n"
    ));
    assert!(
        text.contains("FCount: Integer; // number of things\n    FName: string;\n"),
        "{text}"
    );
}

#[test]
fn comment_behind_local_variable() {
    let text = completed(&format!(
        "{HEAD}implementation\nprocedure P;\nvar\n  A: Integer; // the first\nbegin\n  B«cursor» := 1;\nend;\nend.\n"
    ));
    assert!(
        text.contains("A: Integer; // the first\n  B: Integer;\n"),
        "{text}"
    );
}

fn unit(name: &str) -> String {
    format!(
        "unit {name};\ninterface\nprocedure P{name};\nimplementation\nprocedure P{name};\nbegin\nend;\nend.\n"
    )
}

fn removed(uses: &str, body: &str) -> String {
    let (one, two, three) = (unit("One"), unit("Two"), unit("Three"));
    let main = format!("{HEAD}{uses}\nimplementation\n{body}end.\n");
    acted(
        &[
            ("One.pas", &one),
            ("Two.pas", &two),
            ("Three.pas", &three),
            ("Demo.pas", &main),
        ],
        "unused unit",
        None,
    )
}

#[test]
fn remove_all_units() {
    let text = removed("uses «cursor»One, Two, Three;", "");
    assert!(!text.contains("uses"), "{text}");
}

#[test]
fn remove_unit_in_front_of_condition() {
    let text = removed(
        "{$DEFINE X}\nuses «cursor»One{$IFDEF X}, Two{$ENDIF}, Three;",
        "procedure Q;\nbegin\n  PTwo;\n  PThree;\nend;\n",
    );
    assert!(
        text.contains("{$IFDEF X}") || !text.contains("{$ENDIF}"),
        "{text}"
    );
}

#[test]
fn remove_last_active_unit() {
    let text = removed("uses «cursor»{$IFDEF MSWINDOWS}Windows, {$ENDIF}One;", "");
    assert!(text.contains("Windows"), "{text}");
}

#[test]
fn extract_from_branch() {
    let source = format!(
        "{HEAD}implementation\nprocedure Foo(A: Integer);\nbegin\nend;\nprocedure P(A: Integer);\nbegin\n  if A <> 0 then\n    Foo(«cursor»10 div A)\n  else\n    Foo(0);\nend;\nend.\n"
    );
    let text = acted(
        &[("Demo.pas", &source)],
        "Extract",
        Some(Position::new(10, 16)),
    );
    assert!(text.contains("then\n  begin\n    Extracted"), "{text}");
}

#[test]
fn enter_in_last_routine() {
    let source =
        "unit Demo;\ninterface\nimplementation\n\nprocedure A;\nbegin\n  «cursor»\n\nend.\n";
    let fixture = Fixture::new(&[("Demo.pas", source)]);
    let edits = on_type::on_type_formatting(
        fixture.workspace(),
        &DocumentOnTypeFormattingParams {
            text_document_position: fixture.position("cursor"),
            ch: "\n".to_owned(),
            options: FormattingOptions {
                tab_size: 2,
                insert_spaces: true,
                ..Default::default()
            },
        },
    )
    .unwrap();
    let text = applied(&fixture, "Demo.pas", edits);
    assert!(text.contains("end;\n\nend."), "{text}");
}
