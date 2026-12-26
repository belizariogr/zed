use lsp_types::{CompletionContext, CompletionList, CompletionParams, CompletionTriggerKind};

use super::{CompletionSupport, completion, resolve_completion};
use crate::features::test_support::{Fixture, no_progress};

fn complete(
    files: &[(&str, &str)],
    trigger: Option<&str>,
    snippets: bool,
) -> (Fixture, CompletionList) {
    let fixture = Fixture::new(files);
    let parameters = CompletionParams {
        text_document_position: fixture.position("cursor"),
        work_done_progress_params: no_progress(),
        partial_result_params: Default::default(),
        context: trigger.map(|character| CompletionContext {
            trigger_kind: CompletionTriggerKind::TRIGGER_CHARACTER,
            trigger_character: Some(character.to_owned()),
        }),
    };
    let list = completion(
        fixture.workspace(),
        &parameters,
        CompletionSupport { snippets },
    )
    .unwrap();
    (fixture, list)
}

fn labels(list: &CompletionList) -> Vec<&str> {
    list.items.iter().map(|item| item.label.as_str()).collect()
}

#[test]
fn member_completion_on_class_and_record() {
    let source = "\
unit Demo;
{$mode objfpc}{$H+}
interface
type
  TPoint = record
    X, Y: Integer;
  end;
  TBox = class
  private
    FHidden: Integer;
  public
    Origin: TPoint;
    function Area(Scale: Integer): Integer;
  end;
implementation
procedure Test(Box: TBox);
begin
  Box.«cursor»
end;
end.
";
    let (_, list) = complete(&[("Demo.pas", source)], Some("."), true);
    let names = labels(&list);
    assert!(names.contains(&"Origin"), "got {names:?}");
    assert!(names.contains(&"Area"), "got {names:?}");
    let area = list.items.iter().find(|item| item.label == "Area").unwrap();
    let edit_text = match area.text_edit.as_ref().unwrap() {
        lsp_types::CompletionTextEdit::Edit(edit) => edit.new_text.as_str(),
        _ => "",
    };
    assert_eq!(edit_text, "Area($0)");
}

#[test]
fn directive_completion_names_and_values() {
    let (_, list) = complete(
        &[("a.pas", "unit a;\n{$MOD«cursor»}\ninterface\nend.\n")],
        None,
        false,
    );
    let names = labels(&list);
    assert!(names.contains(&"MODE"), "got {names:?}");
    assert!(names.contains(&"MODESWITCH"), "got {names:?}");

    let (_, list) = complete(
        &[("a.pas", "unit a;\n{$MODE Obj«cursor»}\ninterface\nend.\n")],
        None,
        false,
    );
    let names = labels(&list);
    assert!(names.contains(&"ObjFPC"), "got {names:?}");
}

#[test]
fn override_and_missing_body_completion() {
    let source = "\
unit a;
{$mode objfpc}{$H+}
interface
type
  TBase = class
  public
    procedure Run(Count: Integer); virtual;
  end;
  TChild = class(TBase)
  public
    «cursor»
  end;
implementation
end.
";
    let (_, list) = complete(&[("a.pas", source)], None, false);
    let run = list.items.iter().find(|item| item.label == "Run");
    assert!(
        run.is_some(),
        "expected Run override in {:?}",
        labels(&list)
    );
    let text = match run.unwrap().text_edit.as_ref().unwrap() {
        lsp_types::CompletionTextEdit::Edit(edit) => edit.new_text.as_str(),
        _ => "",
    };
    assert!(text.contains("override;"), "got {text}");

    let body_source = "\
unit a;
{$mode objfpc}{$H+}
interface
type
  TBox = class
  public
    procedure Paint(Width: Integer);
  end;
implementation
procedure TBox.Pa«cursor»
end.
";
    let (_, list) = complete(&[("a.pas", body_source)], None, true);
    let paint = list.items.iter().find(|item| item.label == "Paint");
    assert!(
        paint.is_some(),
        "expected Paint body in {:?}",
        labels(&list)
    );
}

#[test]
fn property_accessor_and_auto_import_resolve() {
    let accessor_source = "\
unit a;
{$mode objfpc}{$H+}
interface
type
  TFoo = class
  private
    FCount: Integer;
    function GetCount: Integer;
  public
    property Count: Integer read «cursor»;
  end;
implementation
end.
";
    let (_, list) = complete(&[("a.pas", accessor_source)], None, false);
    let names = labels(&list);
    assert!(names.contains(&"FCount"), "got {names:?}");
    assert!(names.contains(&"GetCount"), "got {names:?}");

    let helper = "\
unit Helpers;
interface
procedure HelperAction;
implementation
procedure HelperAction;
begin
end;
end.
";
    let main = "\
unit Main;
interface
implementation
procedure Go;
begin
  HelperAc«cursor»
end;
end.
";
    let fixture = Fixture::new(&[("Helpers.pas", helper), ("Main.pas", main)]);
    let main_unit = fixture.files.view("Main.pas").unit;
    fixture
        .workspace()
        .index_visible_symbols(main_unit)
        .unwrap();
    let parameters = CompletionParams {
        text_document_position: fixture.position("cursor"),
        work_done_progress_params: no_progress(),
        partial_result_params: Default::default(),
        context: None,
    };
    let list = completion(
        fixture.workspace(),
        &parameters,
        CompletionSupport { snippets: false },
    )
    .unwrap();
    let imported = list
        .items
        .iter()
        .find(|item| item.label == "HelperAction")
        .cloned()
        .expect("expected HelperAction import candidate");
    let resolved = resolve_completion(fixture.workspace(), imported).unwrap();
    let extra = resolved
        .additional_text_edits
        .expect("expected uses clause edit on resolve");
    assert!(
        extra.iter().any(|edit| edit.new_text.contains("Helpers")),
        "got {extra:?}"
    );
}
