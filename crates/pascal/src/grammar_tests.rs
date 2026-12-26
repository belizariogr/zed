use std::{
    collections::BTreeSet,
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::Arc,
};

use gpui::{App, AppContext as _, BorrowAppContext as _, Entity, HighlightStyle};
use indoc::indoc;
use language::{
    AutoindentMode, Buffer, BufferSnapshot, DebuggerTextObject, Language, LanguageAwareStyling,
    LanguageRegistry, TextObject, ToPoint as _, TreeSitterOptions,
};
use pretty_assertions::assert_eq;
use settings::SettingsStore;
use syntax_theme::SyntaxTheme;

use crate::{language, load_config, load_queries};

fn init(cx: &mut App) {
    let settings_store = SettingsStore::test(cx);
    cx.set_global(settings_store);
    cx.update_global::<SettingsStore, _>(|settings, cx| {
        settings.update_user_settings(cx, |content| {
            content.project.all_languages.defaults.tab_size = NonZeroU32::new(2);
        });
    });
}

fn pascal() -> Arc<Language> {
    Arc::new(
        Language::new(load_config().unwrap(), Some(language()))
            .with_queries(load_queries())
            .unwrap(),
    )
}

fn buffer(text: &str, language: Arc<Language>, cx: &mut App) -> Entity<Buffer> {
    let registry = Arc::new(LanguageRegistry::test(cx.background_executor().clone()));
    registry.add(language.clone());
    cx.new(|cx| {
        let mut buffer = Buffer::local(text, cx);
        buffer.set_language_registry(registry);
        buffer.set_language(Some(language), cx);
        buffer
    })
}

fn text_for_range(snapshot: &BufferSnapshot, range: std::ops::Range<usize>) -> String {
    snapshot.text_for_range(range).collect()
}

#[test]
fn test_queries_are_loaded() {
    let queries = load_queries();
    for query in [
        queries.highlights,
        queries.brackets,
        queries.indents,
        queries.outline,
        queries.text_objects,
        queries.runnables,
        queries.injections,
        queries.overrides,
        queries.debugger,
    ] {
        assert!(query.is_some());
    }
}

#[gpui::test]
fn test_file_names(cx: &mut App) {
    init(cx);
    let registry = Arc::new(LanguageRegistry::test(cx.background_executor().clone()));
    registry.add(pascal());
    for path in [
        "unit1.pas",
        "UNIT1.PAS",
        "system.pp",
        "project1.lpr",
        "Project1.dpr",
        "Package1.dpk",
    ] {
        assert!(
            registry.language_for_file_path(Path::new(path)).is_some(),
            "{path}"
        );
    }
    for path in ["unit1.lfm", "defines.inc", "macros.inc"] {
        assert!(
            registry.language_for_file_path(Path::new(path)).is_none(),
            "{path}"
        );
    }
    let first_line = pascal()
        .config()
        .matcher
        .first_line_pattern
        .clone()
        .expect("Pascal matches includes by their first line");
    assert!(first_line.is_match("{$I defines.inc}"));
    assert!(first_line.is_match("procedure Shared;"));
    assert!(first_line.is_match("{ shared declarations }"));
    assert!(!first_line.is_match("#include <stdio.h>"));
    assert!(!first_line.is_match("{ \"name\": \"not pascal\" }"));
    assert!(!first_line.is_match("{\n  \"foo\": 1\n}"));
}

/// Types `text` between `before` and `after` like the editor does: the line after enter gets its
/// indentation from `[on_enter]`, and the other characters may change the indentation of their line.
/// Returns the text up to the cursor.
fn type_text(before: &str, text: &str, after: &str, cx: &mut App) -> String {
    let buffer =
        cx.new(|cx| Buffer::local(format!("{before}{after}"), cx).with_language(pascal(), cx));
    buffer.update(cx, |buffer, cx| {
        let cursor = buffer.anchor_after(before.len());
        for character in text.chars() {
            let snapshot = buffer.snapshot();
            let position = cursor.to_point(&snapshot);
            if character == '\n' {
                let edit = snapshot
                    .on_enter_edit(position..position, NonZeroU32::new(2).unwrap(), false)
                    .unwrap();
                assert!(!edit.has_extra_line);
                buffer.edit([(position..edit.end, edit.text.as_str())], None, cx);
            } else {
                buffer.edit(
                    [(position..position, character.to_string())],
                    Some(AutoindentMode::EachLine),
                    cx,
                );
            }
        }
        let end: usize = buffer.summary_for_anchor(&cursor);
        buffer
            .text_for_range(0..end)
            .collect::<String>()
            .lines()
            .map(str::trim_end)
            .collect::<Vec<_>>()
            .join("\n")
    })
}

/// Types the lines of `expected` after `before`, without their indentation, and expects that they get
/// it back.
#[track_caller]
fn assert_typing(before: &str, expected: &str, after: &str, cx: &mut App) {
    let typed = expected
        .lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("\n");
    let before = if before.is_empty() {
        String::new()
    } else {
        format!("{before}\n")
    };
    let actual = if before.is_empty() {
        type_text("", &typed, after, cx)
    } else {
        type_text(before.trim_end(), &format!("\n{typed}"), after, cx)
    };
    assert_eq!(actual, format!("{before}{expected}"));
}

#[gpui::test]
fn test_typing_a_unit(cx: &mut App) {
    init(cx);
    let text = indoc! {"
        unit Foo;

        interface

        uses
          SysUtils, Classes;

        type
          TColor = (
            Red,
            Green
          );

          TPoint = packed record
            X, Y: Integer;
            case Boolean of
              True: (Z: Integer);
          end;

          TFoo = class(TObject)
            Field: Integer;
          private
            FName: string;
            procedure SetName(const Value: string);
          public
            constructor Create;
            property Name: string read FName write SetName;
          end;

          IFoo = interface
            ['{4D3BE6E5-2F2C-4C5B-9F8E-1B1C2D3E4F50}']
            procedure Run;
          end;

          TFooHelper = class helper for TFoo
            procedure Run;
          end;

        const
          Answer = 42;

        var
          Foo: TFoo;

        implementation

        uses
          Forms,
          Controls in 'controls.pas',
          Dialogs;

        procedure TFoo.SetName(const Value: string);
        var
          I: Integer;
        begin
          if Value = '' then
            Exit;
          if Value = 'begin' then
          begin
            for I := 0 to 10 do
              Run(I);
            while True do
            begin
              Run;
            end;
          end
          else if Value = 'x' then
            Run
          else
            Stop;
          try
            Run;
          except
            on E: Exception do
              Stop;
          end;
          try
            Run;
          finally
            Stop;
            Run;
          end;
          repeat
            Run;
          until Done;
          case I of
            1: Run;
            2:
              Stop;
            3: begin
              Run;
            end;
          else
            Stop;
          end;
          asm
            mov eax, ebx
          end;
          FName :=
            Value;
          Run;
        end;

        initialization
          Foo := TFoo.Create;
        finalization
          Foo.Free;
        end."};
    assert_typing("", text, "", cx);
    assert_typing("", text, "\n", cx);
}

#[gpui::test]
fn test_typing_inside_code(cx: &mut App) {
    init(cx);
    let method = |body: &str| format!("unit A;\ninterface\nimplementation\n{body}");
    let after_method = "\nend;\n\nprocedure Bar;\nbegin\nend;\n\nend.\n";
    let after_class = "\n\nimplementation\n\nend.\n";

    assert_typing(
        "unit A;\ninterface\ntype\n  TFoo = class",
        "  private\n    F: Integer;\n  public\n    procedure Bar;",
        "\n  end;\n\nimplementation\n\nend.\n",
        cx,
    );
    assert_typing(
        "unit A;\ninterface\ntype\n  TFoo = class",
        "    F: Integer;\n  end;\n\n  TBar = class(TFoo)\n  end;\n\nprocedure Glob;",
        after_class,
        cx,
    );
    assert_typing(
        &method("procedure Foo;\nbegin"),
        "  if A then\n  begin\n    B;\n  end\n  else\n  begin\n    C;\n  end;\n  D;",
        after_method,
        cx,
    );
    // The statement after the last branch is at the column of the first `if`.
    assert_typing(
        &method("procedure Foo;\nbegin"),
        "  if A then\n    if B then\n      C\n    else\n      D;\n  E;",
        after_method,
        cx,
    );
    // The `else` of a `case` may have several statements, unlike the one of an `if`.
    assert_typing(
        &method("procedure Foo;\nbegin\n  case A of\n    1: B;"),
        "  else\n    C;\n    D;\n  end;\n  if A then\n    B\n  else\n    C;\n  D;",
        after_method,
        cx,
    );
    assert_typing(
        &method("procedure Foo;"),
        indoc! {"
            var
              A: Integer;
              B: record
                C: Integer;
              end;
            const
              D = 1;
            begin
              A := 1;
            end;

            procedure TBar.Baz;
            var
              X: Integer;
            begin
            end;"},
        "\n\nprocedure Bar;\nbegin\nend;\n\nend.\n",
        cx,
    );
    // Nested routines stay where they are typed.
    assert_typing(
        &method("procedure Foo;\nvar"),
        "  A: Integer;\n\n  procedure Nested;\n  begin\n    B;\n  end;",
        "\n\nbegin\nend;\n\nend.\n",
        cx,
    );
    // Keywords in comments and strings do not count, and directives do not matter.
    assert_typing(
        &method("procedure Foo;\nbegin"),
        indoc! {"
            __A; // begin
            __B('begin'); { then }
            __if A then // comment
            ____B;
            __C;
            __{$IFDEF X}
            __D;
            __{$ENDIF}
            __E;"}
        .replace('_', " ")
        .as_str(),
        after_method,
        cx,
    );
    assert_typing(
        "",
        "IF A THEN\nBEGIN\n  B;\nEND\nELSE\n  C;\nREPEAT\n  D;\nUNTIL E;",
        "",
        cx,
    );
}

#[gpui::test]
fn test_enter_before_closing_parenthesis(cx: &mut App) {
    init(cx);
    let buffer = cx.new(|cx| {
        Buffer::local("procedure P;\nbegin\n  WriteLn(X);\nend;\n", cx).with_language(pascal(), cx)
    });
    buffer.update(cx, |buffer, cx| {
        let snapshot = buffer.snapshot();
        let position = "procedure P;\nbegin\n  WriteLn(X".len().to_point(&snapshot);
        let edit = snapshot
            .on_enter_edit(position..position, NonZeroU32::new(2).unwrap(), false)
            .unwrap();
        buffer.edit([(position..edit.end, edit.text.as_str())], None, cx);
        assert_eq!(
            buffer.text(),
            "procedure P;\nbegin\n  WriteLn(X\n  );\nend;\n"
        );
    });
}

#[gpui::test]
fn test_typing_anonymous_routine_and_continued_header(cx: &mut App) {
    init(cx);
    assert_typing(
        "procedure P;\nbegin\n  Run(",
        "    procedure\n    begin\n      A;\n    end);",
        "\nend;\n",
        cx,
    );
}

#[gpui::test]
fn test_typing_continued_header(cx: &mut App) {
    init(cx);
    assert_typing(
        "procedure P(",
        "  A: Integer;\n  B: Integer);\nvar\n  X: Integer;\nbegin\nend;",
        "",
        cx,
    );
}

#[gpui::test]
fn test_enter_between_pairs(cx: &mut App) {
    init(cx);
    for (before, after, expected) in [
        ("  begin", "end;", "\n    \n  "),
        ("  Foo(", ");", "\n    \n  "),
        ("  X := [", "];", "\n    \n  "),
    ] {
        let buffer =
            cx.new(|cx| Buffer::local(format!("{before}{after}"), cx).with_language(pascal(), cx));
        let snapshot = buffer.read(cx).snapshot();
        let position = before.len().to_point(&snapshot);
        let edit = snapshot
            .on_enter_edit(position..position, NonZeroU32::new(2).unwrap(), false)
            .unwrap();
        assert_eq!(edit.text, expected);
        assert!(edit.has_extra_line);
    }
}

#[gpui::test]
fn test_pairs_in_strings_and_comments(cx: &mut App) {
    init(cx);
    let text = "X := 'abc'; // abc\n{ abc } Y;";
    let snapshot = buffer(text, pascal(), cx).read(cx).snapshot();
    let closes = |offset: usize, start: &str| {
        snapshot
            .language_scope_at(offset)
            .unwrap()
            .brackets()
            .any(|(pair, enabled)| enabled && pair.close && pair.start == start)
    };
    let in_code = text.len();
    let in_string = text.find("bc'").unwrap();
    let in_line_comment = text.find("\n").unwrap();
    let in_block_comment = text.find("bc }").unwrap();
    for start in ["(", "[", "{", "'"] {
        assert!(closes(in_code, start), "{start}");
        assert!(!closes(in_line_comment, start), "{start}");
        assert!(!closes(in_block_comment, start), "{start}");
    }
    assert!(!closes(in_string, "'"));
    assert!(!closes(in_string, "{"));
}

/// The text with the captures of the highlights query as `text:capture`, where names that apply to
/// punctuation, operators and keywords are left out.
fn highlights(text: &str, cx: &mut App) -> String {
    highlight_captures(text, cx)
        .into_iter()
        .map(|(text, name)| {
            match name.filter(|name| {
                !["keyword", "operator", "punctuation"]
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
            }) {
                Some(name) => format!("{text}:{name}"),
                None => text,
            }
        })
        .collect()
}

fn highlight_captures(text: &str, cx: &mut App) -> Vec<(String, Option<String>)> {
    let language = pascal();
    let query = load_queries().highlights.unwrap();
    let capture_names = regex::Regex::new(r"@([a-z._]+)").unwrap();
    let theme = SyntaxTheme::new(
        capture_names
            .captures_iter(&query)
            .map(|captures| captures[1].to_string())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|name| (name, HighlightStyle::default())),
    );
    language.set_theme(&theme);

    let buffer = buffer(text, language, cx);
    let snapshot = buffer.read(cx).snapshot();
    let mut runs = Vec::<(String, Option<String>)>::new();
    for chunk in snapshot.chunks(
        0..snapshot.len(),
        LanguageAwareStyling {
            tree_sitter: true,
            diagnostics: false,
        },
    ) {
        let name = chunk
            .syntax_highlight_id
            .and_then(|id| theme.get_capture_name(id))
            .map(str::to_string);
        match runs.last_mut() {
            Some((text, last_name)) if *last_name == name => text.push_str(chunk.text),
            _ => runs.push((chunk.text.to_string(), name)),
        }
    }
    runs
}

#[gpui::test]
fn test_highlights(cx: &mut App) {
    init(cx);
    let text = indoc! {"
        unit Foo.Bar;
        {$mode objfpc}{$H+}
        interface
        uses SysUtils, Classes in 'x.pas';
        type
          TColor = (Red, Green = 2);
          generic TList<T: class> = class(TBase, IFoo)
          strict private
            FName, FOther: string;
            function GetItem(Index: Integer): Unit1.TFoo; virtual; abstract;
          published
            property Name: string read FName write SetName default nil;
            constructor Create; override;
          end;
          IFoo = interface
          ['{4D3BE6E5-2F2C-4C5B-9F8E-1B1C2D3E4F50}']
          end;
        const
          MAX_VALUE = $FF;
        resourcestring
          rsFoo = 'a''b'#13;
        var
          Read, Name: Integer;
        /// documentation
        procedure Glob(const A: string; var B: TFoo; C: PChar = nil); stdcall; external 'x' name 'y';
        implementation
        constructor TFoo.Create;
        label 1;
        begin
          inherited Create;
          Self.FName := TBar(Sender).Name + IntToStr(Length(A)) + SOME_CONST;
          Result := TList<Integer>.Create(nil);
          if not Assigned(X) and (Y in [1..2]) then Exit(True) else Run;
          Foo.Bar.Baz;
          Name.Text := Default(Double);
          Caption := Format('%d', [Integer(X)]);
          for var I := 0 to High(X) do goto 1;
          1: raise EFoo.Create('x') at Name;
          asm mov eax, 1 end;
          P^.Next := @Foo;
        end;
        {$IFDEF FOO}
        {$ELSE}
        procedure Bar(X: Integer); begin end;
        {$ENDIF}
        end."};
    let expected = indoc! {"
        unit Foo:namespace.Bar:namespace;
        {$mode objfpc}{$H+}:ignored
        interface
        uses SysUtils, Classes in 'x.pas':string;
        type
          TColor:type = (Red:constant, Green:constant = 2:number);
          generic TList:type<T:type: class> = class(TBase:type, IFoo:type)
          strict private
            FName:property, FOther:property: string:type.builtin;
            function GetItem:function(Index:variable.parameter: Integer:type.builtin): Unit1:namespace.TFoo:type; virtual; abstract;
          published
            property Name:property: string:type.builtin read FName:property write SetName:property default nil:constant.builtin;
            constructor Create:constructor; override;
          end;
          IFoo:type.interface = interface
          ['{4D3BE6E5-2F2C-4C5B-9F8E-1B1C2D3E4F50}':string]
          end;
        const
          MAX_VALUE:constant = $FF:number;
        resourcestring
          rsFoo:constant = 'a''b':string#13:string.escape;
        var
          Read:variable, Name:variable: Integer:type.builtin;
        /// documentation:comment.doc
        procedure Glob:function(const A:variable.parameter: string:type.builtin; var B:variable.parameter: TFoo:type; C:variable.parameter: PChar:type.builtin = nil:constant.builtin); stdcall; external 'x':string name 'y':string;
        implementation
        constructor TFoo:type.Create:constructor;
        label 1:label;
        begin
          inherited Create:function.method;
          Self:variable.special.FName:property := TBar:type(Sender:variable).Name:property + IntToStr:function(Length:function.builtin(A:variable)) + SOME_CONST:constant;
          Result:variable.special := TList:type<Integer:type.builtin>.Create:function.method(nil:constant.builtin);
          if not Assigned:function.builtin(X:variable) and (Y:variable in [1:number..2:number]) then Exit(True:boolean) else Run:function;
          Foo:variable.Bar:property.Baz:function.method;
          Name:variable.Text:property := Default:function.builtin(Double:type.builtin);
          Caption:variable := Format:function('%d':string, [Integer:type.builtin(X:variable)]);
          for var I:variable := 0:number to High:function.builtin(X:variable) do goto 1:label;
          1:label: raise EFoo:type.Create:function.method('x':string) at Name:variable;
          asm mov:variable eax:variable, 1:number end;
          P:variable^.Next:property := @Foo:variable;
        end;
        {$IFDEF FOO}:ignored
        {$ELSE}:ignored
        procedure Bar:function(X:variable.parameter: Integer:type.builtin); begin end;
        {$ENDIF}:ignored
        end."};
    assert_eq!(highlights(text, cx), expected);
}

#[gpui::test]
fn test_exit_and_halt_stand_out(cx: &mut App) {
    init(cx);
    let text = indoc! {"
        program Foo;
        procedure Exit; begin end;
        begin
          Exit;
          if X then exit else HALT;
          if X then Halt(1);
          while X do begin EXIT(Y) end;
          case X of 1: Exit; else Halt end;
          repeat Halt until Exit;
          Thread.Exit;
          Thread.Halt(1);
          Exit := Halt;
          Exits;
          Break;
          Exit
        end."};
    let captures = highlight_captures(text, cx);
    let found = captures
        .iter()
        .filter(|(name, _)| ["exit", "halt"].contains(&name.to_lowercase().as_str()))
        .filter_map(|(name, capture)| match capture.as_deref()? {
            "keyword.control" => Some(format!("{name}: control")),
            "error" => Some(format!("{name}: error")),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        found,
        [
            "Exit: control",
            "exit: control",
            "HALT: error",
            "Halt: error",
            "EXIT: control",
            "Exit: control",
            "Halt: error",
            "Halt: error",
            "Exit: control"
        ]
    );
}

#[gpui::test]
fn test_imports_and_try_end_are_control_keywords(cx: &mut App) {
    init(cx);
    let text = indoc! {"
        unit Foo;
        interface
        uses SysUtils, MissingUnit, System.Classes;
        implementation
        uses HiddenMissing;
        procedure Run;
        begin
          try
            Run;
          except
            Run;
          end;
          try
            Run;
          finally
            Run;
          end;
          begin
            Run;
          end;
        end;
        end."};
    let captures = highlight_captures(text, cx);
    for name in [
        "SysUtils",
        "MissingUnit",
        "System",
        "Classes",
        "HiddenMissing",
        "try",
        "except",
        "finally",
    ] {
        assert!(
            captures.iter().any(
                |(text, capture)| text == name && capture.as_deref() == Some("keyword.control")
            ),
            "{name} should be keyword.control, got {captures:?}"
        );
    }
    let try_ends = captures
        .iter()
        .filter(|(text, capture)| text == "end" && capture.as_deref() == Some("keyword.control"))
        .count();
    assert_eq!(try_ends, 2, "only the ends of except/finally: {captures:?}");
    assert!(
        captures
            .iter()
            .any(|(text, capture)| text == "end" && capture.as_deref() == Some("keyword")),
        "begin/end stays keyword: {captures:?}"
    );
    assert!(
        captures
            .iter()
            .any(|(text, capture)| text == "Foo" && capture.as_deref() == Some("namespace")),
        "the unit declaration stays a namespace: {captures:?}"
    );
}

#[gpui::test]
fn test_contextual_keywords(cx: &mut App) {
    init(cx);
    let language = pascal();
    let theme = SyntaxTheme::new([("keyword".to_string(), HighlightStyle::default())]);
    language.set_theme(&theme);
    let text = indoc! {"
        type
          TFoo = class
            Read, Name, Index: Integer;
            property Message: string read Read write Write; default;
            procedure Default; virtual;
          end;
        begin
          Read := Name;
          Virtual(Index, Message);
        end."};
    let snapshot = buffer(text, language, cx).read(cx).snapshot();
    let mut offset = 0;
    let mut keywords = Vec::new();
    for chunk in snapshot.chunks(
        0..snapshot.len(),
        LanguageAwareStyling {
            tree_sitter: true,
            diagnostics: false,
        },
    ) {
        if chunk.syntax_highlight_id.is_some() {
            keywords.push(chunk.text);
        }
        offset += chunk.text.len();
    }
    assert_eq!(offset, text.len());
    assert_eq!(
        keywords,
        [
            "type",
            "class",
            "property",
            "read",
            "write",
            "default",
            "procedure",
            "virtual",
            "end",
            "begin",
            "end",
        ]
    );
}

#[gpui::test]
fn test_outline(cx: &mut App) {
    init(cx);
    let text = indoc! {"
        unit Foo;
        interface
        uses
          SysUtils;
        type
          TColor = (Red, Green);
          { A list
            of things }
          TList<T> = class(TBase)
          private
            X, Y: Integer;
          public
            const Max = 10;
            // Creates it
            constructor Create(A: Integer);
            class function Make: TFoo; static;
            property Name: string read FName;
          end;
          IFoo = interface
            procedure Run;
          end;
          TPoint = packed record
            X: Integer;
            case Boolean of
              True: (Z: Integer);
          end;
          THelper = class helper for TFoo
          end;
          TForward = class;
          PFoo = ^TFoo;
          TEvent = procedure of object;
        const
          Answer = 42;
          Names: array[0..1] of string = (
            'a',
            'b');
        var
          A, B: Integer;
        procedure Glob;
        implementation
        const Other = 1;
        constructor TList<T>.Create(A: Integer);
        var
          Local: Integer;
          procedure Nested;
          begin
          end;
        begin
        end;
        class operator TPoint.+(A, B: TPoint): TPoint;
        begin
        end;
        function Assembler: Integer; assembler;
        asm
        end;
        initialization
          Run;
        finalization
          Run;
        end."};
    let snapshot = buffer(text, pascal(), cx).read(cx).snapshot();
    let outline = snapshot
        .outline(None)
        .items
        .into_iter()
        .map(|item| format!("{}{}\n", "  ".repeat(item.depth), item.text))
        .collect::<String>();
    assert_eq!(
        outline,
        indoc! {"
            unit Foo
            interface
            uses
            TColor
              Red
              Green
            TList<T> = class
              private
              X
              Y
              public
              Max
              constructor Create(A: Integer)
              class function Make
              property Name
            IFoo = interface
              procedure Run
            TPoint = record
              X
              Z
            THelper = class helper
            TForward = class
            PFoo
            TEvent
            Answer
            Names
            A
            B
            procedure Glob
            implementation
            Other
            constructor TList<T>.Create(A: Integer)
              procedure Nested
            class operator TPoint.+(A, B: TPoint)
            function Assembler
            initialization
            finalization
        "}
    );
}

#[gpui::test]
fn test_brackets(cx: &mut App) {
    init(cx);
    let text = indoc! {"
        type T = class A: record end; end;
        begin
          case A of 1: B(C[0]); end;
          try repeat until D; finally end;
          asm end;
        end."};
    let snapshot = buffer(text, pascal(), cx).read(cx).snapshot();
    let pairs = snapshot
        .all_bracket_ranges(0..snapshot.len())
        .map(|bracket| {
            (
                text_for_range(&snapshot, bracket.open_range),
                text_for_range(&snapshot, bracket.close_range),
                bracket.color_index.is_some(),
            )
        })
        .collect::<Vec<_>>();
    let pairs = pairs
        .iter()
        .map(|(open, close, has_color)| (open.as_str(), close.as_str(), *has_color))
        .collect::<Vec<_>>();
    assert_eq!(
        pairs,
        [
            ("class", "end", false),
            ("record", "end", false),
            ("begin", "end", false),
            ("case", "end", false),
            ("(", ")", true),
            ("[", "]", true),
            ("try", "end", false),
            ("repeat", "until", false),
            ("asm", "end", false),
        ]
    );
}

#[gpui::test]
fn test_text_objects(cx: &mut App) {
    init(cx);
    let text = indoc! {"
        unit A;
        interface
        type
          TFoo = class(TBar)
            X: Integer;
          end;
        implementation
        // One
        // Two
        procedure TFoo.Run;
        begin
          A;
          B;
        end;
        end."};
    let snapshot = buffer(text, pascal(), cx).read(cx).snapshot();
    let objects = snapshot
        .text_object_ranges(0..snapshot.len(), TreeSitterOptions::default())
        .map(|(range, object)| (object, text_for_range(&snapshot, range)))
        .collect::<Vec<_>>();
    for (object, text) in [
        (TextObject::InsideClass, "X: Integer;"),
        (
            TextObject::AroundClass,
            "TFoo = class(TBar)\n    X: Integer;\n  end;",
        ),
        (TextObject::InsideFunction, "A;\n  B;"),
        (
            TextObject::AroundFunction,
            "procedure TFoo.Run;\nbegin\n  A;\n  B;\nend;",
        ),
        (TextObject::AroundComment, "// One\n// Two"),
    ] {
        assert!(
            objects.contains(&(object, text.to_string())),
            "{object:?} {text:?} is not in {objects:?}"
        );
    }
}

#[gpui::test]
fn test_runnables(cx: &mut App) {
    init(cx);
    let mut runnables = |text: &str| {
        let snapshot = buffer(text, pascal(), cx).read(cx).snapshot();
        snapshot
            .runnable_ranges(0..snapshot.len())
            .map(|runnable| {
                let class = runnable
                    .extra_captures
                    .get("_test_class")
                    .cloned()
                    .unwrap_or_default();
                format!(
                    "{} {class}.{}",
                    runnable.runnable.tags[0].0,
                    text_for_range(&snapshot, runnable.run_range),
                )
            })
            .collect::<Vec<_>>()
    };

    assert_eq!(
        runnables("program Foo;\nbegin\nend."),
        ["pascal-program .Foo"]
    );
    assert_eq!(runnables("uses A;\nbegin\nend."), ["pascal-program .begin"]);
    assert_eq!(
        runnables(indoc! {"
            unit Foo;
            interface
            type
              TFooTest = class(TTestCase)
              private
                procedure Helper;
              published
                procedure TestFoo;
                procedure Bar;
              end;
              TOther = class
                [Test]
                procedure Foo;
              public
                [TestCase('A', '1,2')]
                procedure Bar(A, B: Integer);
              end;
              TNoTest = class(TObject)
              published
                procedure TestFoo;
              end;
            implementation
            procedure TFooTest.TestFoo;
            begin
            end;
            procedure TFooTest.Helper;
            begin
            end;
            end."}),
        [
            "pascal-test TFooTest.TestFoo",
            "pascal-test TFooTest.Bar",
            "pascal-test TOther.Foo",
            "pascal-test TOther.Bar",
            "pascal-test TFooTest.TestFoo",
        ]
    );
}

#[gpui::test]
fn test_debug_variables(cx: &mut App) {
    init(cx);
    let text = indoc! {"
        procedure TFoo.Run(Param: Integer);
        var
          Local: Integer;
        begin
          Local := Param + Other;
          Self.Items[Local].Name := TBar.Create(Local);
        end;"};
    let snapshot = buffer(text, pascal(), cx).read(cx).snapshot();
    let mut variables = BTreeSet::new();
    let mut scopes = Vec::new();
    for (range, object) in snapshot.debug_variables_query(0..snapshot.len()) {
        let text = text_for_range(&snapshot, range);
        match object {
            DebuggerTextObject::Variable => {
                variables.insert(text);
            }
            DebuggerTextObject::Scope => scopes.push(text),
        }
    }
    assert_eq!(
        variables.iter().map(String::as_str).collect::<Vec<_>>(),
        [
            "Local",
            "Other",
            "Param",
            "Self",
            "Self.Items",
            "Self.Items[Local]",
            "Self.Items[Local].Name",
            "TBar.Create",
        ]
    );
    assert_eq!(scopes, [text]);
}

/// Parses all the units in the directories of `PASCAL_CORPUS`, which are separated like in `PATH`.
#[test]
#[ignore = "needs PASCAL_CORPUS"]
fn test_corpus() {
    let corpus = std::env::var_os("PASCAL_CORPUS").expect("PASCAL_CORPUS is not set");
    let mut directories = std::env::split_paths(&corpus).collect::<Vec<PathBuf>>();
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&language()).unwrap();
    let mut file_count = 0;
    let mut failures = Vec::new();
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(&directory).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                directories.push(path);
                continue;
            }
            let extension = path
                .extension()
                .map(|extension| extension.to_ascii_lowercase());
            if !extension.is_some_and(|extension| {
                ["pas", "pp", "lpr", "dpr", "dpk"]
                    .iter()
                    .any(|name| extension == *name)
            }) {
                continue;
            }
            let bytes = std::fs::read(&path).unwrap();
            // Old units are in the encoding of Windows. The parser only looks at the ASCII part.
            let text = String::from_utf8(bytes)
                .unwrap_or_else(|error| error.into_bytes().into_iter().map(char::from).collect());
            file_count += 1;
            if parser.parse(&text, None).unwrap().root_node().has_error() {
                failures.push(path);
            }
        }
    }
    for path in &failures {
        println!("{}", path.display());
    }
    println!("{} of {file_count} files have errors", failures.len());
    assert!(failures.len() * 100 <= file_count * 3);
}
