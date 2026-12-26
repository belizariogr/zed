use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use indoc::indoc;
use pretty_assertions::assert_eq;
use rayon::prelude::*;

use super::{
    Defines, Dialect, NoIncludes, ParseOptions, ParsedUnit,
    ast::{CompilerMode, ParseDepth},
    dump::dump,
    parse_unit,
    token::TokenKind,
};
use crate::text::{LineIndex, decode};

fn free_pascal() -> ParseOptions {
    ParseOptions::new(
        Dialect::default(),
        CompilerMode::ObjFpc,
        Arc::new(Defines::free_pascal(30301, "linux", "x86_64")),
    )
}

fn delphi() -> ParseOptions {
    let dialect = Dialect::Delphi {
        compiler_version: 360,
    };
    ParseOptions::new(
        dialect,
        dialect.default_mode(),
        Arc::new(Defines::delphi(360, "Win32")),
    )
}

fn parse(options: &ParseOptions, text: &str) -> ParsedUnit {
    parse_unit(Path::new("test.pas"), Arc::from(text), options, &NoIncludes)
}

/// `line:column: message` for each error, not counting the first `skipped_lines` lines.
fn errors(unit: &ParsedUnit, skipped_lines: u32) -> Vec<String> {
    unit.errors
        .iter()
        .filter_map(|error| {
            let file = unit.files.get(error.range.file.0 as usize)?;
            let position =
                LineIndex::new(&file.text).position(&file.text, error.range.start as usize);
            Some(format!(
                "{}:{}: {}",
                (position.line + 1).saturating_sub(skipped_lines),
                position.character + 1,
                error.message
            ))
        })
        .collect()
}

fn dedent(text: &str, columns: usize) -> String {
    let mut output = String::new();
    for line in text.lines() {
        output.push_str(line.get(columns..).unwrap_or_default());
        output.push('\n');
    }
    output
}

/// The part of a dump between two markers.
fn excerpt(dump: &str, start: &str, end: &str, columns: usize) -> String {
    let content = dump
        .split_once(start)
        .and_then(|(_, rest)| rest.rsplit_once(end))
        .map(|(content, _)| content);
    match content {
        Some(content) => dedent(content, columns),
        None => dump.to_string(),
    }
}

fn check(options: &ParseOptions, text: &str, expected: &str) {
    let unit = parse(options, text);
    assert_eq!(errors(&unit, 0), Vec::<String>::new());
    assert_eq!(dump(&unit), expected);
}

fn check_declarations(options: &ParseOptions, text: &str, expected: &str) {
    let unit = parse(
        options,
        &format!("unit Test;\ninterface\n{text}implementation\nend.\n"),
    );
    assert_eq!(errors(&unit, 2), Vec::<String>::new());
    assert_eq!(
        excerpt(&dump(&unit), "interface\n", "implementation\n", 2),
        expected
    );
}

fn check_statements(options: &ParseOptions, text: &str, expected: &str) {
    let unit = parse(options, &format!("program Test;\nbegin\n{text}end.\n"));
    assert_eq!(errors(&unit, 2), Vec::<String>::new());
    let start = "initialization\n  begin\n";
    assert_eq!(excerpt(&dump(&unit), start, "  end\n", 4), expected);
}

/// Checks the errors and the tree of statements inside of a procedure, which must not affect the
/// procedure behind it. The columns of the errors include the indentation in the procedure.
fn check_broken_statements(text: &str, expected_errors: &[&str], expected: &str) {
    let mut source = "unit Test;\ninterface\nimplementation\nprocedure First;\nbegin\n".to_string();
    for line in text.lines() {
        source.push_str("  ");
        source.push_str(line);
        source.push('\n');
    }
    source.push_str("end;\nprocedure Last;\nbegin\nend;\nend.\n");
    let unit = parse(&free_pascal(), &source);
    assert_eq!(errors(&unit, 5), expected_errors);
    let start = "  procedure First\n    begin\n";
    let end = "    end\n  procedure Last\n    begin\n    end\n";
    assert_eq!(excerpt(&dump(&unit), start, end, 6), expected);
}

fn check_broken_unit(text: &str, expected_errors: &[&str], expected: &str) {
    let unit = parse(&free_pascal(), &format!("unit Test;\ninterface\n{text}"));
    assert_eq!(errors(&unit, 2), expected_errors);
    let dump = dump(&unit);
    let sections = dump.split_once("interface\n").map(|(_, sections)| sections);
    assert_eq!(sections, Some(expected));
}

#[test]
fn unit_structure() {
    check(
        &free_pascal(),
        indoc! {"
            unit Foo.Bar platform deprecated 'use Baz';
            interface
            uses SysUtils, System.Classes;
            resourcestring
              Hello = 'Hello';
            threadvar
              Counter: Integer;
            label 1, Done;
            property Version: Integer read GetVersion;
            procedure Run;
            implementation
            uses Baz in '../baz.pas';
            procedure Run;
            begin
            end;
            exports Run name 'run', Foo.Stop index 2;
            initialization
              Run;
            finalization
              Stop;
            end.
            ignored text { behind the end
        "},
        indoc! {"
            unit Foo.Bar; platform; deprecated 'use Baz'
            interface
              uses SysUtils, System.Classes
              resourcestring Hello = 'Hello'
              threadvar Counter: Integer
              label 1
              label Done
              property Version: Integer read GetVersion
              procedure Run
            implementation
              uses Baz in '../baz.pas'
              procedure Run
                begin
                end
              exports Run, Foo.Stop
            initialization
              begin
                Run
              end
            finalization
              begin
                Stop
              end
        "},
    );
}

#[test]
fn programs() {
    check(
        &free_pascal(),
        indoc! {"
            program Hello(Input, Output);
            uses Foo;
            const
              A = 1;
            var
              B: Integer;
            begin
              Writeln(A);
            end.
        "},
        indoc! {"
            program Hello
            implementation
              uses Foo
              const A = 1
              var B: Integer
            initialization
              begin
                Writeln(A)
              end
        "},
    );
}

#[test]
fn delphi_packages() {
    check(
        &delphi(),
        indoc! {"
            package MyPackage;
            {$R *.res}
            requires
              rtl,
              vcl;
            contains
              Foo in 'Foo.pas',
              Bar.Baz in 'Bar.Baz.pas';
            end.
        "},
        indoc! {"
            package MyPackage
            implementation
              requires rtl, vcl
              contains Foo in 'Foo.pas', Bar.Baz in 'Bar.Baz.pas'
        "},
    );
}

#[test]
fn classes() {
    check_declarations(
        &free_pascal(),
        indoc! {"
            type
              TForward = class;
              TFoo = class abstract(TObject, IFoo, specialize IBar<Integer>)
                Published1: Integer;
              strict private
                FItems: array of TFoo;
                class var FCount: Integer;
              type
                TInner = record X: Integer end;
                TOther = Integer;
              const
                Max = 10;
                Names: array[0..1] of string = ('a', 'b');
              var
                A, B: Byte;
              protected
                constructor Create(AOwner: TComponent = nil); virtual; overload;
                class constructor Init;
                destructor Destroy; override;
                procedure Paint(var Message: TMessage); message WM_PAINT;
                procedure Old; deprecated 'no'; platform;
                procedure IFoo.Run = DoRun;
                class function Make: TFoo; static; inline;
              public
                property Count: Integer read FCount write SetCount stored True default 5; deprecated;
                property Items[Index: Integer; const Name: string]: TFoo index 3 read Get.Foo; default;
                property Intf: IFoo read FIntf implements IFoo, IBar;
                property OnClick;
                class property Total: Integer read FCount;
              end;
              TFooClass = class of TFoo;
              TEmpty = class(TFoo);
              TOld = object(TBase) A: Integer; procedure B; end;
        "},
        indoc! {"
            type TForward = class forward
            type TFoo = class abstract(TObject, IFoo, IBar<Integer>)
              field Published1: Integer
              strict private
              field FItems: array of TFoo
              class var FCount: Integer
              type TInner = record
                field X: Integer
              type TOther = Integer
              const Max = 10
              const Names: array[0..1] of string = array('a', 'b')
              field A: Byte
              field B: Byte
              protected
              constructor Create(AOwner: TComponent = nil); virtual; overload
              class constructor Init
              destructor Destroy; override
              procedure Paint(var Message: TMessage); message WM_PAINT
              procedure Old; deprecated 'no'; platform
              procedure IFoo.Run = DoRun
              class function Make: TFoo; static; inline
              public
              property Count: Integer read FCount write SetCount stored True default 5; deprecated
              property Items[Index: Integer; const Name: string]: TFoo index 3 read Get.Foo; default
              property Intf: IFoo read FIntf implements IFoo, IBar
              property OnClick
              class property Total: Integer read FCount
            type TFooClass = class of TFoo
            type TEmpty = class(TFoo)
            type TOld = object(TBase)
              field A: Integer
              procedure B
        "},
    );
}

#[test]
fn interfaces() {
    check_declarations(
        &free_pascal(),
        indoc! {"
            type
              IFoo = interface;
              IFoo = interface(IUnknown)
                ['{00000000-0000-0000-C000-000000000046}']
                function GetCount: Integer; stdcall;
                property Count: Integer read GetCount;
              end;
              IDisp = dispinterface
                ['{00000000-0000-0000-C000-000000000047}']
                procedure Quit; dispid 1;
                property Name: WideString readonly dispid 2;
              end;
        "},
        indoc! {"
            type IFoo = interface forward
            type IFoo = interface(IUnknown) '{00000000-0000-0000-C000-000000000046}'
              function GetCount: Integer; stdcall
              property Count: Integer read GetCount
            type IDisp = dispinterface '{00000000-0000-0000-C000-000000000047}'
              procedure Quit; dispid 1
              property Name: WideString; readonly; dispid 2
        "},
    );
}

#[test]
fn records() {
    check_declarations(
        &delphi(),
        indoc! {"
            type
              TVariant = packed record
                A: Byte;
                case Kind: TKind of
                  kA, kB: (X, Y: Integer; case Byte of 0: (Z: Byte));
                  kC..kD: ();
              end;
              TPoint = record
              private
                FX: Integer;
              public
                class operator Implicit(const Value: Integer): TPoint;
                class operator Add(A, B: TPoint): TPoint;
                class operator Initialize(out Dest: TPoint);
                constructor Create(X: Integer);
                property X: Integer read FX;
              end;
              TPointHelper = record helper for TPoint
                procedure Move;
              end;
              TFooHelper = class helper(TBaseHelper) for TFoo
                procedure Move;
              end;
        "},
        indoc! {"
            type TVariant = packed record case TKind, Byte of kA, kB, 0, kC..kD
              field A: Byte
              field Kind: TKind
              field X: Integer
              field Y: Integer
              field Z: Byte
            type TPoint = record
              private
              field FX: Integer
              public
              class operator implicit(const Value: Integer): TPoint
              class operator add(A: TPoint; B: TPoint): TPoint
              class operator initialize(out Dest: TPoint)
              constructor Create(X: Integer)
              property X: Integer read FX
            type TPointHelper = record helper for TPoint
              procedure Move
            type TFooHelper = class helper(TBaseHelper) for TFoo
              procedure Move
        "},
    );
}

#[test]
fn free_pascal_generics() {
    check_declarations(
        &free_pascal(),
        indoc! {"
            type
              generic TList<T: TObject, IFoo; K: class; const N: Integer> = class(specialize TBase<T>)
                procedure Add(Item: T);
              end;
              TIntList = specialize TList<Integer, TFoo, 5>;
              TNested = array of specialize TPair<Integer, specialize TList<string>>;
            generic function Max<T>(A, B: T): T;
        "},
        indoc! {"
            type TList<T: TObject + IFoo, K: class, const N: Integer> = class(TBase<T>)
              procedure Add(Item: T)
            type TIntList = TList<Integer, TFoo, 5>
            type TNested = array of TPair<Integer, TList<string>>
            generic function Max<T>(A: T; B: T): T
        "},
    );
}

#[test]
fn delphi_generics() {
    check_declarations(
        &delphi(),
        indoc! {"
            type
              TList<T: class, constructor; K> = class(TBase<T>)
                procedure Map<R>(const Func: TFunc<T, R>);
              end;
              TNested = TList<TPair<Integer, TList<string>>, Integer>;
              TInner = TList<Integer>.TItem;
              TProxy<T: interface; U: unmanaged>=record end;
        "},
        indoc! {"
            type TList<T: class + constructor, K> = class(TBase<T>)
              procedure Map<R>(const Func: TFunc<T, R>)
            type TNested = TList<TPair<Integer, TList<string>>, Integer>
            type TInner = TList<Integer>.TItem
            type TProxy<T: interface, U: unmanaged> = record
        "},
    );
}

#[test]
fn simple_types() {
    check_declarations(
        &free_pascal(),
        indoc! {"
            type
              TColor = (Red, Green = 5, Blue := 7);
              TRange = 1..10;
              TChars = 'a'..'z';
              TNegative = -5..Max - 1;
              TSet = set of (A, B);
              TMatrix = packed array[0..3, TColor] of array of Byte;
              TName = string[80];
              TAnsi = type AnsiString(1252);
              PFoo = ^TFoo;
              TText = file of Byte;
              TRaw = file;
              TInt = type Integer;
              TProc = procedure(A: Integer; var B) of object; stdcall;
              TNestedProc = function: Integer is nested;
              TReference = reference to function(const S: string): Boolean;
              TOpen = procedure(Args: array of const);
        "},
        indoc! {"
            type TColor = (Red, Green = 5, Blue = 7)
            type TRange = 1..10
            type TChars = 'a'..'z'
            type TNegative = -5..(Max - 1)
            type TSet = set of (A, B)
            type TMatrix = packed array[0..3, TColor] of array of Byte
            type TName = string[80]
            type TAnsi = type string[1252]
            type PFoo = ^TFoo
            type TText = file of Byte
            type TRaw = file
            type TInt = type Integer
            type TProc = procedure(A: Integer; var B) of object; stdcall
            type TNestedProc = function: Integer is nested
            type TReference = reference to function(const S: string): Boolean
            type TOpen = procedure(Args: array of const)
        "},
    );
}

#[test]
fn procedures() {
    check(
        &free_pascal(),
        indoc! {"
            unit Test;
            interface
            function A(X: Integer; var Y, Z; const S: string = 'a'; out R: array of Byte; constref Q: TFoo): Integer; cdecl; varargs; external 'lib' name 'a' delayed;
            procedure B; external;
            procedure C; overload; inline; deprecated;
            operator + (const L, R: TFoo) Sum: TFoo;
            operator := (A: Integer): TFoo;
            operator in (A: Integer; B: TFoo): Boolean;
            implementation
            procedure B; [public, alias: 'B_ALIAS'];
            label 1;
            const K = 1;
            type T = Integer;
            var X: T;
              procedure Nested; forward;
              function Nested2: Integer;
              begin
              end;
            begin
            end;
            function TFoo.TInner.C: Integer; assembler; nostackframe;
            asm
              mov eax, 1
            end;
            end.
        "},
        indoc! {"
            unit Test
            interface
              function A(X: Integer; var Y; var Z; const S: string = 'a'; out R: array of Byte; constref Q: TFoo): Integer; cdecl; varargs; external 'lib'; name 'a'; delayed
              procedure B; external
              procedure C; overload; inline; deprecated
              operator +(const L: TFoo; const R: TFoo): sum: TFoo
              operator :=(A: Integer): TFoo
              operator in(A: Integer; B: TFoo): Boolean
            implementation
              procedure B; public; alias 'B_ALIAS'
                label 1
                const K = 1
                type T = Integer
                var X: T
                procedure Nested; forward
                function Nested2: Integer
                  begin
                  end
                begin
                end
              function TFoo.TInner.C: Integer; assembler; nostackframe
                asm
        "},
    );
}

#[test]
fn variables() {
    check_declarations(
        &free_pascal(),
        indoc! {"
            var
              A, B: Integer;
              C: Integer = 5;
              D: Integer absolute A;
              E: Integer; cvar; external;
              F: Integer; external 'lib' name 'f';
              G: procedure(X: Integer); cdecl = nil;
              H: record X, Y: Integer end = (X: 1; Y: 2);
            const
              I: array[0..1, 0..1] of Integer = ((1, 2), (3, 4));
              J: TPoint = (X: 1; Y: (A: 1));
              K: TProc = @Foo;
              L = [1, 3..5];
              M = 'a'#13#10'b';
        "},
        indoc! {"
            var A: Integer
            var B: Integer
            var C: Integer = 5
            var D: Integer absolute A
            var E: Integer; cvar; external
            var F: Integer; external 'lib'; name 'f'
            var G: procedure(X: Integer); cdecl = nil
            var H: record = record(X: 1; Y: 2)
              field X: Integer
              field Y: Integer
            const I: array[0..1, 0..1] of Integer = array(array(1, 2), array(3, 4))
            const J: TPoint = record(X: 1; Y: record(A: 1))
            const K: TProc = @Foo
            const L = [1, 3..5]
            const M = 'a'#13#10'b'
        "},
    );
}

#[test]
fn statements() {
    check_statements(
        &free_pascal(),
        indoc! {"
            if A then B else C;
            if A then begin end else if B then C;
            while A do B;
            repeat A; B; until C;
            for I := 1 to 10 do A;
            for I := 10 downto 1 do A;
            for Item in List do A;
            case A of
              1: B;
              2, 3..5: C;
              'a': ;
            else
              D;
              E;
            end;
            case A of 1: B; otherwise C; end;
            with A, B.C do D;
            try A; finally B; end;
            try
              A;
            except
              on E: Exception do B;
              on EFoo do C;
              else D;
            end;
            try A; except B; end;
            raise;
            raise Foo.Create('a') at Address, Frame;
            goto Done;
            Done: A;
            1: B;
            Foo.Bar(1)^.Baz[2, 3] := 4;
            Foo += 1; Foo -= 1; Foo *= 2; Foo /= 2;
            inherited;
            inherited Create(A);
            asm nop end;
            Writeln(X:10:2, Y);
            (A as TFoo).Bar;
            @A := nil;
        "},
        indoc! {"
            if A then
              B
            else
              C
            if A then
              begin
              end
            else if B then
              C
            while A do
              B
            repeat
              begin
                A
                B
              end
            until C
            for I := 1 to 10 do
              A
            for I := 10 downto 1 do
              A
            for Item in List do
              A
            case A of
              1:
                B
              2, 3..5:
                C
              'a':
                ;
              else
                begin
                  D
                  E
                end
            case A of
              1:
                B
              else
                begin
                  C
                end
            with A, B.C do
              D
            try
              begin
                A
              end
            finally
              begin
                B
              end
            try
              begin
                A
              end
            except
              on E: Exception do
                B
              on EFoo do
                C
              else
                begin
                  D
                end
            try
              begin
                A
              end
            except
              else
                begin
                  B
                end
            raise
            raise Foo.Create('a') at Address, Frame
            goto Done
            Done:
              A
            1:
              B
            Foo.Bar(1)^.Baz[2, 3] := 4
            Foo += 1
            Foo -= 1
            Foo *= 2
            Foo /= 2
            inherited
            inherited Create(A)
            asm
            Writeln(X:10:2, Y)
            ((A as TFoo)).Bar
            @A := nil
        "},
    );
}

#[test]
fn generic_calls() {
    check_statements(
        &delphi(),
        indoc! {"
            Foo<Integer>(X);
            Bar := A < B;
            Bar := TList<Integer>.Create;
            Bar := TList<TPair<Integer, string>>.Create(A);
            Foo(A < B, C > (D));
            Foo(A < B, C > D);
            Map<string>;
            Bar := (A < B) or (C > D);
            X := Foo<Integer>;
        "},
        indoc! {"
            Foo<Integer>(X)
            Bar := (A < B)
            Bar := TList<Integer>.Create
            Bar := TList<TPair<Integer, string>>.Create(A)
            Foo(A<B, C>(D))
            Foo((A < B), (C > D))
            Map<string>
            Bar := (((A < B)) or ((C > D)))
            X := Foo<Integer>
        "},
    );
}

#[test]
fn delphi_statements() {
    check_statements(
        &delphi(),
        indoc! {"
            var X: Integer := 5;
            var Y := Foo;
            var A, B: Byte;
            const C = 1;
            for var I := 0 to 10 do Foo;
            for var S: string in List do Foo;
            Run(procedure begin Foo; end);
            Add := function(A, B: Integer): Integer
              var
                C: Integer;
              begin
                Result := A;
              end;
            Excel.Range(What := 'a', After := 1);
        "},
        indoc! {"
            inline var X: Integer = 5
            inline var Y = Foo
            inline var A: Byte
            inline var B: Byte
            inline const C = 1
            for var I := 0 to 10 do
              Foo
            for var S: string in List do
              Foo
            Run({procedure anonymous begin Foo end})
            Add := {function anonymous(A: Integer; B: Integer): Integer var C: Integer begin Result := A end}
            Excel.Range(What := 'a', After := 1)
        "},
    );
}

#[test]
fn delphi_attributes() {
    check_declarations(
        &delphi(),
        indoc! {"
            type
              [Table('foo'), Entity]
              TFoo = class
                [Column('id', [cpRequired])]
                [Id]
                FId: Integer;
                [Weak] FOwner: TFoo;
                [Test]
                procedure Run([Ref] const A: Integer);
              end;
        "},
        indoc! {"
            [Table('foo'), Entity]
            type TFoo = class
              [Column('id', [cpRequired]), Id]
              field FId: Integer
              [Weak]
              field FOwner: TFoo
              [Test]
              procedure Run([Ref] const A: Integer)
        "},
    );
}

#[test]
fn contextual_names() {
    check(
        &free_pascal(),
        indoc! {"
            unit Test;
            interface
            type
              TFoo = class
                Name, Index, Message: string;
                Read: Integer;
                Default: Integer;
                procedure Write(Out: Integer; Platform: Integer);
                function Private1: Integer;
                property Stored: Integer read Read write Read;
              end;
              Generic = Integer;
            var
              Public, Operator, Helper: Integer;
              &Type, &begin: Integer;
            implementation
            procedure TFoo.Write(Out: Integer; Platform: Integer);
            var
              Forward, Abstract, Absolute: Integer;
            begin
              Name := Message;
              &begin := Self.&End + Read;
              On := Specialize;
              At(Out);
            end;
            end.
        "},
        indoc! {"
            unit Test
            interface
              type TFoo = class
                field Name: string
                field Index: string
                field Message: string
                field Read: Integer
                field Default: Integer
                procedure Write(Out: Integer; Platform: Integer)
                function Private1: Integer
                property Stored: Integer read Read write Read
              type Generic = Integer
              var Public: Integer
              var Operator: Integer
              var Helper: Integer
              var &Type: Integer
              var &begin: Integer
            implementation
              procedure TFoo.Write(Out: Integer; Platform: Integer)
                var Forward: Integer
                var Abstract: Integer
                var Absolute: Integer
                begin
                  Name := Message
                  &begin := (Self.&End + Read)
                  On := Specialize
                  At(Out)
                end
        "},
    );
}

#[test]
fn objective_c() {
    check_declarations(
        &free_pascal(),
        indoc! {"
            {$modeswitch objectivec1}
            type
              NSFoo = objcclass external (NSObject)
                procedure setFoo(a: Integer); message 'setFoo:';
              end;
              NSBar = objccategory(NSFoo)
                procedure bar; message 'bar';
              end;
              NSProtocol = objcprotocol
              required
                procedure a; message 'a';
              optional
                procedure b; message 'b';
              end;
        "},
        indoc! {"
            type NSFoo = objcclass(NSObject); external
              procedure setFoo(a: Integer); message 'setFoo:'
            type NSBar = objccategory(NSFoo)
              procedure bar; message 'bar'
            type NSProtocol = objcprotocol
              required
              procedure a; message 'a'
              optional
              procedure b; message 'b'
        "},
    );
}

#[test]
fn member_without_name() {
    check_broken_statements(
        indoc! {"
            Foo.
        "},
        &[r#"2:1: Syntax error, "identifier" expected but "END" found"#],
        indoc! {"
            Foo.<missing>
        "},
    );
}

#[test]
fn member_without_name_in_front_of_an_assignment() {
    check_broken_statements(
        indoc! {"
            Foo.Bar.
            Baz := 1;
        "},
        &[r#"2:3: Syntax error, "identifier" expected but "identifier Baz" found"#],
        indoc! {"
            Foo.Bar.<missing>
            Baz := 1
        "},
    );
}

#[test]
fn member_without_name_in_front_of_a_call() {
    check_broken_statements(
        indoc! {"
            X := Foo.
            Baz(1);
            Qux;
        "},
        &[],
        indoc! {"
            X := Foo.<missing>
            Baz(1)
            Qux
        "},
    );
}

#[test]
fn member_without_name_in_front_of_a_keyword() {
    check_broken_statements(
        indoc! {"
            if Foo. then
              Bar;
            Foo.Bar.
            if X then Exit;
        "},
        &[
            r#"1:11: Syntax error, "identifier" expected but "THEN" found"#,
            r#"4:3: Syntax error, "identifier" expected but "IF" found"#,
        ],
        indoc! {"
            if Foo.<missing> then
              Bar
            Foo.Bar.<missing>
            if X then
              Exit
        "},
    );
}

#[test]
fn member_without_name_inside_of_parentheses() {
    check_broken_statements(
        indoc! {"
            Foo(Bar.);
            Baz(X., 1);
        "},
        &[
            r#"1:11: Syntax error, "identifier" expected but ")" found"#,
            r#"2:9: Syntax error, "identifier" expected but "," found"#,
        ],
        indoc! {"
            Foo(Bar.<missing>)
            Baz(X.<missing>, 1)
        "},
    );
}

#[test]
fn call_without_closing_parenthesis() {
    check_broken_statements(
        indoc! {"
            Foo(a, b
            Bar(
            Baz := 1;
        "},
        &[
            r#"2:3: Syntax error, ")" expected but "identifier Bar" found"#,
            r#"3:3: Illegal expression"#,
        ],
        indoc! {"
            Foo(a, b)
            Bar(<error>)
            Baz := 1
        "},
    );
}

#[test]
fn call_with_an_unfinished_argument() {
    check_broken_statements(
        indoc! {"
            Foo(a,
            Baz := 1;
        "},
        &[r#"2:3: Illegal expression"#],
        indoc! {"
            Foo(a, <error>)
            Baz := 1
        "},
    );
}

#[test]
fn call_at_the_end_of_the_block() {
    check_broken_statements(
        indoc! {"
            Foo(
        "},
        &[r#"2:1: Syntax error, ")" expected but "END" found"#],
        indoc! {"
            Foo()
        "},
    );
}

#[test]
fn assignment_without_value() {
    check_broken_statements(
        indoc! {"
            X :=
            Y := A +
            Baz := 1;
        "},
        &[r#"2:3: Illegal expression"#, r#"3:3: Illegal expression"#],
        indoc! {"
            X := <error>
            Y := (A + <error>)
            Baz := 1
        "},
    );
}

#[test]
fn missing_semicolon() {
    check_broken_statements(
        indoc! {"
            if A then
              Foo
              Bar;
            Baz;
        "},
        &[r#"3:5: Syntax error, ";" expected but "identifier Bar" found"#],
        indoc! {"
            if A then
              Foo
            Bar
            Baz
        "},
    );
}

#[test]
fn missing_end_of_a_block() {
    check_broken_statements(
        indoc! {"
            if A then begin
              Foo;
            Baz;
        "},
        &[r#"5:1: Syntax error, "END" expected but "PROCEDURE" found"#],
        indoc! {"
            if A then
              begin
                Foo
                Baz
              end
        "},
    );
}

#[test]
fn try_without_except() {
    check_broken_statements(
        indoc! {"
            try
              Foo;
            Baz;
        "},
        &[r#"4:1: Syntax error, "EXCEPT" expected but "END" found"#],
        indoc! {"
            try
              begin
                Foo
                Baz
              end
            except
        "},
    );
}

#[test]
fn unterminated_string() {
    check_broken_statements(
        indoc! {"
            S := 'abc;
            Baz;
        "},
        &[r#"1:8: String exceeds line"#],
        indoc! {"
            S := 'abc;
            Baz
        "},
    );
}

#[test]
fn unfinished_loops() {
    check_broken_statements(
        indoc! {"
            while do
              Foo;
            for I := 0 to
            Bar;
            repeat
              Baz;
        "},
        &[
            r#"1:9: Illegal expression"#,
            r#"4:6: Syntax error, "DO" expected but ";" found"#,
            r#"7:1: Syntax error, "UNTIL" expected but "END" found"#,
        ],
        indoc! {"
            while <error> do
              Foo
            for I := 0 to Bar do
              ;
            repeat
              begin
                Baz
              end
            until <error>
        "},
    );
}

#[test]
fn unfinished_case() {
    check_broken_statements(
        indoc! {"
            case X of
              1: Foo;
              2
            end;
            Baz;
        "},
        &[r#"4:3: Syntax error, ":" expected but "END" found"#],
        indoc! {"
            case X of
              1:
                Foo
              2:
                <error>
            Baz
        "},
    );
}

#[test]
fn stray_keyword() {
    check_broken_statements(
        indoc! {"
            Foo;
            else
            Baz;
        "},
        &[r#"2:3: Syntax error, "END" expected but "ELSE" found"#],
        indoc! {"
            Foo
            Baz
        "},
    );
}

#[test]
fn class_without_end() {
    check_broken_unit(
        indoc! {"
            type
              TFoo = class
                A: Integer;
                procedure Bar;

              TBaz = class
                B: Integer;
                procedure Bar;

            implementation

            procedure TFoo.Bar;
            begin
            end;

            end.
        "},
        &[
            r#"6:3: Syntax error, "END" expected but "identifier TBaz" found"#,
            r#"10:1: Syntax error, "END" expected but "IMPLEMENTATION" found"#,
        ],
        indoc! {"
              type TFoo = class
                field A: Integer
                procedure Bar
              type TBaz = class
                field B: Integer
                procedure Bar
            implementation
              procedure TFoo.Bar
                begin
                end
        "},
    );
}

#[test]
fn unfinished_members() {
    check_broken_unit(
        indoc! {"
            type
              TFoo = class
                A:
                B: Integer;
                procedure
                procedure Baz(X: ; Y: Integer);
                procedure Qux(
                C: Integer;
              public
                property P:
                property Q: Integer read
              end;
            implementation
            end.
        "},
        &[
            r#"4:5: Syntax error, "identifier" expected but "identifier B" found"#,
            r#"6:5: Syntax error, "identifier" expected but "PROCEDURE" found"#,
            r#"6:22: Syntax error, "identifier" expected but ";" found"#,
            r#"9:3: Syntax error, ")" expected but "identifier public" found"#,
            r#"11:5: Syntax error, "identifier" expected but "PROPERTY" found"#,
            r#"12:3: Syntax error, "identifier" expected but "END" found"#,
        ],
        indoc! {"
              type TFoo = class
                field A
                field B: Integer
                procedure <missing>
                procedure Baz(X: <error>; Y: Integer)
                procedure Qux(C: Integer)
                public
                property P
                property Q: Integer
            implementation
        "},
    );
}

#[test]
fn uses_without_semicolon() {
    check_broken_unit(
        indoc! {"
            uses SysUtils, Classes

            type
              TFoo = Integer;
            implementation
            uses Foo.
            var X: Integer;
            end.
        "},
        &[
            r#"3:1: Syntax error, ";" expected but "TYPE" found"#,
            r#"7:1: Syntax error, "identifier" expected but "VAR" found"#,
        ],
        indoc! {"
              uses SysUtils, Classes
              type TFoo = Integer
            implementation
              uses Foo
              var X: Integer
        "},
    );
}

#[test]
fn unfinished_declarations() {
    check_broken_unit(
        indoc! {"
            const
              A =
              B = 2;
            type
              TFoo =
              TBar = (a, b
              TList = specialize TBase<
              TBaz = array[
            var
              C: Integer
              D
              E: Integer;
            procedure F(X: Integer
            function G(
            function H:
            procedure I;
            implementation
            end.
        "},
        &[
            r#"3:3: Illegal expression"#,
            r#"6:3: Syntax error, "identifier" expected but "identifier TBar" found"#,
            r#"7:3: Syntax error, ")" expected but "identifier TList" found"#,
            r#"8:3: Syntax error, "identifier" expected but "identifier TBaz" found"#,
            r#"9:1: Syntax error, "identifier" expected but "VAR" found"#,
            r#"11:3: Syntax error, ";" expected but "identifier D" found"#,
            r#"12:3: Syntax error, ":" expected but "identifier E" found"#,
            r#"14:1: Syntax error, ")" expected but "FUNCTION" found"#,
            r#"15:1: Syntax error, ")" expected but "FUNCTION" found"#,
            r#"16:1: Syntax error, "identifier" expected but "PROCEDURE" found"#,
        ],
        indoc! {"
              const A
              const B = 2
              type TFoo = <missing>
              type TBar = (a, b)
              type TList = TBase<<error>>
              type TBaz = array[<error>] of <error>
              var C: Integer
              var D
              var E: Integer
              procedure F(X: Integer)
              function G
              function H
              procedure I
            implementation
        "},
    );
}

#[test]
fn procedure_without_end() {
    check_broken_unit(
        indoc! {"
            implementation

            procedure A;
            begin
              if X then begin
                Foo;

            function TFoo.B: Integer;
            var
              X: Integer
            begin
              Foo;
            end;
            end;

            procedure C;

            procedure D;
            begin
            end;

            initialization
              Foo;
            end.
        "},
        &[
            r#"8:1: Syntax error, "END" expected but "FUNCTION" found"#,
            r#"11:1: Syntax error, ";" expected but "BEGIN" found"#,
            r#"14:4: Syntax error, "." expected but ";" found"#,
            r#"18:1: Syntax error, "BEGIN" expected but "PROCEDURE" found"#,
        ],
        indoc! {"
            implementation
              procedure A
                begin
                  if X then
                    begin
                      Foo
                    end
                end
              function TFoo.B: Integer
                var X: Integer
                begin
                  Foo
                end
              procedure C
              procedure D
                begin
                end
            initialization
              begin
                Foo
              end
        "},
    );
}

#[test]
fn conditional_without_end() {
    check_broken_unit(
        indoc! {"
            var A: Integer;
            implementation
            {$IFDEF FOO}
            end.
        "},
        &[r#"3:1: $ENDIF expected for $IFDEF FOO"#],
        indoc! {"
              var A: Integer
            implementation
        "},
    );
}

#[test]
fn operator_precedence() {
    let expressions = [
        ("A + B * C - D", "((A + (B * C)) - D)"),
        ("A = B + 1", "(A = (B + 1))"),
        ("not A and B or C", "((not A and B) or C)"),
        ("-A * B", "(-A * B)"),
        ("-A ** B", "-(A ** B)"),
        ("A - -B", "(A - -B)"),
        ("A shl 2 + B", "((A shl 2) + B)"),
        ("A in [1..2, B]", "(A in [1..2, B])"),
        ("(A as TFoo).B", "((A as TFoo)).B"),
        ("@A.B^", "@A.B^"),
        ("A.B[1]^.C(2)", "A.B[1]^.C(2)"),
        ("inherited Foo(1) + 2", "(inherited Foo(1) + 2)"),
        ("'a' + #13#10", "('a' + #13#10)"),
        (
            "$FF + %101 + &17 + 1.5e-3",
            "((($FF + %101) + &17) + 1.5e-3)",
        ),
        ("A >< B", "(A >< B)"),
        ("string(A)[1]", "string(A)[1]"),
        ("specialize Foo<Integer>(1)", "Foo<Integer>(1)"),
        ("A < B", "(A < B)"),
    ];
    for (source, expected) in expressions {
        check_statements(
            &free_pascal(),
            &format!("X := {source};\n"),
            &format!("X := {expected}\n"),
        );
    }
}

#[test]
fn delphi_only_expressions() {
    let expressions = [
        ("if A then B else C", "(if A then B else C)"),
        ("A is not TFoo", "(A is not TFoo)"),
        ("A not in [1]", "(A not in [1])"),
        ("1_000 + $FF_FF", "(1_000 + $FF_FF)"),
    ];
    for (source, expected) in expressions {
        check_statements(
            &delphi(),
            &format!("X := {source};\n"),
            &format!("X := {expected}\n"),
        );
    }
}

#[test]
fn spans_cover_the_source() {
    let unit = parse(
        &free_pascal(),
        "unit Test;\ninterface\ntype\n  TFoo = class\n    A, B: Integer;\n  end;\nimplementation\nend.\n",
    );
    let texts: Vec<String> = unit
        .declarations
        .iter()
        .map(|(_, declaration)| {
            let tokens =
                &unit.tokens[declaration.span.start.0 as usize..declaration.span.end.0 as usize];
            let start = tokens.first().map_or(0, |token| token.start as usize);
            let end = tokens.last().map_or(0, |token| token.end as usize);
            unit.files[0].text[start..end].to_string()
        })
        .collect();
    assert_eq!(
        texts,
        [
            "TFoo = class\n    A, B: Integer;\n  end;",
            "A, B: Integer;",
            "B: Integer;",
        ]
    );
    let class = unit.declarations.iter().next().map(|(id, _)| id);
    for (_, declaration) in unit.declarations.iter().skip(1) {
        assert_eq!(declaration.parent, class);
    }
}

#[test]
fn fragments() {
    let fragment = |text: &str| {
        let path = Path::new("test.inc");
        let unit = parse_unit(path, Arc::from(text), &free_pascal(), &NoIncludes);
        assert_eq!(errors(&unit, 0), Vec::<String>::new());
        dump(&unit)
    };
    assert_eq!(
        fragment("  TFoo = class\n    A: Integer;\n  end;\n  X = 5;\nprocedure P; begin end;\n"),
        indoc! {"
            fragment
            implementation
              type TFoo = class
                field A: Integer
              const X = 5
              procedure P
                begin
                end
        "}
    );
    assert_eq!(
        fragment("  if A then\n    B;\n  C := 1;\n"),
        indoc! {"
            fragment
            implementation
            initialization
              begin
                if A then
                  B
                C := 1
              end
        "}
    );
}

const SAMPLE: &str = indoc! {"
    unit Test;
    {$mode objfpc}{$H+}{$macro on}
    {$define twice := 2 *}
    interface
    uses SysUtils, Foo.Bar in 'bar.pas';
    type
      generic TList<T: class> = class(TBase, IFoo)
      private type
        TItem = record case Byte of 0: (A: Integer); 1: (B: string[5]); end;
      public
        property Items[Index: Integer]: T read GetItem write SetItem; default;
        procedure Run(const A, B: Integer = 5; out C); virtual; abstract;
      end;
      TProc = reference to function(A: Integer): Boolean;
    {$ifdef FOO}
    const Hidden = 1;
    {$else}
    const Visible: array[0..1] of Byte = (1, 2);
    {$endif}
    implementation
    procedure TList.Run(const A, B: Integer; out C);
    var
      I: Integer;
    begin
      for I := twice A to Max(B, 5) do
        if (I < B) and not C then
          raise Exception.Create('a'#13 + ^M) at Foo
        else
          case I of 1, 2..3: Foo^.Bar[1]; else ; end;
      try Foo; except on E: Exception do Writeln(E:5:2); end;
      repeat Bar(@A); until A = $FF;
      asm mov eax, 'end' end;
      Foo := specialize TList<TList<Integer>>.Create;
    end;
    initialization
      Foo;
    end.
"};

/// What has to hold for any input.
fn check_invariants(unit: &ParsedUnit) {
    let token_count = unit.tokens.len() as u32;
    assert_eq!(
        unit.tokens.last().map(|token| token.kind),
        Some(TokenKind::EndOfFile)
    );
    for token in &unit.tokens {
        let text = unit
            .files
            .get(token.file.0 as usize)
            .and_then(|file| file.text.get(token.start as usize..token.end as usize));
        assert!(text.is_some());
    }
    for (id, declaration) in unit.declarations.iter() {
        assert!(declaration.span.start <= declaration.span.end);
        assert!(declaration.span.end.0 <= token_count);
        assert!(declaration.name_token.0 < token_count);
        assert!(declaration.parent.is_none_or(|parent| parent < id));
    }
    for (_, expression) in unit.expressions.iter() {
        assert!(expression.span.start <= expression.span.end);
        assert!(expression.span.end.0 <= token_count);
    }
    for (_, statement) in unit.statements.iter() {
        assert!(statement.span.start <= statement.span.end);
        assert!(statement.span.end.0 <= token_count);
    }
}

#[test]
fn survives_missing_text() {
    for options in [free_pascal(), delphi()] {
        for position in 0..SAMPLE.len() {
            check_invariants(&parse(&options, &SAMPLE[..position]));
            check_invariants(&parse(&options, &SAMPLE[position..]));
            for length in [1, 7, 40] {
                let end = (position + length).min(SAMPLE.len());
                let text = format!("{}{}", &SAMPLE[..position], &SAMPLE[end..]);
                check_invariants(&parse(&options, &text));
            }
        }
    }
}

#[test]
fn survives_shuffled_text() {
    let words: Vec<&str> = SAMPLE.split_inclusive([' ', '\n', ';', '(', '.']).collect();
    let mut state = 12345u64;
    for _ in 0..500 {
        let mut text = String::new();
        for _ in 0..60 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            text.push_str(words[(state >> 33) as usize % words.len()]);
        }
        check_invariants(&parse(&free_pascal(), &text));
        let text = format!("unit A; interface\nimplementation\nprocedure B;\nbegin\n{text}");
        check_invariants(&parse(&delphi(), &text));
    }
}

#[test]
fn nesting_is_limited() {
    const DEPTH: usize = 5_000;
    let repeated = |text: &str| text.repeat(DEPTH);
    let statements = [
        format!("X := {}1", repeated("(")),
        format!("X := {}1", repeated("-")),
        format!("X := {}1", repeated("not ")),
        format!("X := {}1", repeated("@")),
        format!("X := {}1", repeated("[")),
        format!("X := {}", repeated("Foo(")),
        format!("X := {}", repeated("Foo<")),
        format!("X := 1{}", repeated(" + 1")),
        format!("X := 1{}", repeated(" ** 1")),
        format!("X := A{}", repeated(".A")),
        format!("X := A{}", repeated("^")),
        repeated("begin "),
        repeated("if A then "),
        repeated("if A then B else "),
        repeated("case A of 1: "),
        repeated("try "),
        repeated("try except on E: Foo do "),
        repeated("repeat "),
        repeated("with A do "),
        repeated("1: "),
        repeated("procedure begin "),
        repeated("Foo("),
        repeated("Foo(procedure begin "),
    ];
    for text in statements {
        let unit = parse(&free_pascal(), &format!("program A;\nbegin\n{text}"));
        check_invariants(&unit);
        dump(&unit);
    }
    let declarations = [
        repeated("type A = record B: record "),
        format!("type A = {}", repeated("record B: ")),
        format!("type A = {}", repeated("array of ")),
        format!("type A = {}", repeated("^")),
        format!("type A = {}", repeated("class type B = ")),
        format!("type A = {}", repeated("procedure(A: ")),
        format!("type A = {}", repeated("TFoo<")),
        format!("type A = record {}", repeated("case Byte of 0: (")),
        format!("const A: B = {}", repeated("(")),
        repeated("procedure A; "),
        repeated("procedure A("),
        repeated("{$ifdef A}"),
        repeated("{$push}"),
        repeated("["),
        format!(
            "{{$macro on}}{{$define A:={}}} {}",
            "B ".repeat(100),
            repeated("A ")
        ),
        repeated("{$if declared(A)}{$endif} A := B;"),
        repeated("type A<T>=class end;"),
    ];
    for text in declarations {
        let unit = parse(
            &free_pascal(),
            &format!("unit A;\ninterface\nimplementation\n{text}"),
        );
        check_invariants(&unit);
        dump(&unit);
    }
}

/// Interface and full parses have to agree on the ids of everything in the interface.
fn check_interface_equivalence(full: &ParsedUnit, interface: &ParsedUnit) {
    if interface.depth == ParseDepth::Full {
        assert_eq!(dump(full), dump(interface));
        return;
    }
    assert!(interface.implementation.is_none());
    let tokens = interface.tokens.len() - 1;
    assert_eq!(full.tokens[..tokens], interface.tokens[..tokens]);
    assert_eq!(
        format!("{:?}", full.interface),
        format!("{:?}", interface.interface)
    );
    let is_equal = interface
        .declarations
        .iter()
        .zip(full.declarations.iter())
        .all(|(left, right)| format!("{left:?}") == format!("{right:?}"))
        && interface
            .types
            .iter()
            .zip(full.types.iter())
            .all(|(left, right)| format!("{left:?}") == format!("{right:?}"))
        && interface
            .expressions
            .iter()
            .zip(full.expressions.iter())
            .all(|(left, right)| format!("{left:?}") == format!("{right:?}"));
    assert!(is_equal);
    assert!(interface.declarations.len() <= full.declarations.len());
    assert!(interface.types.len() <= full.types.len());
    assert!(interface.expressions.len() <= full.expressions.len());
}

#[test]
fn interface_depth_keeps_the_ids() {
    let full_options = free_pascal();
    let mut interface_options = free_pascal();
    interface_options.depth = ParseDepth::Interface;

    let interface = parse(&interface_options, SAMPLE);
    assert_eq!(errors(&interface, 0), Vec::<String>::new());
    assert_eq!(interface.depth, ParseDepth::Interface);
    for position in 0..SAMPLE.len() {
        let text = format!("{}{}", &SAMPLE[..position], &SAMPLE[position + 1..]);
        check_interface_equivalence(
            &parse(&full_options, &text),
            &parse(&interface_options, &text),
        );
    }
}

/// Parses all sources below the directories in `PASCAL_CORPUS`, which is separated like `PATH`.
#[test]
#[ignore = "needs a corpus"]
fn corpus() {
    let corpus = std::env::var_os("PASCAL_CORPUS").expect("PASCAL_CORPUS is not set");
    let mut paths = Vec::new();
    for directory in std::env::split_paths(&corpus) {
        for entry in walkdir::WalkDir::new(directory) {
            let Ok(entry) = entry else { continue };
            let is_source = entry.path().extension().is_some_and(|extension| {
                ["pas", "pp", "lpr", "dpr", "inc"]
                    .iter()
                    .any(|name| extension.eq_ignore_ascii_case(name))
            });
            if is_source && entry.file_type().is_file() {
                paths.push(entry.into_path());
            }
        }
    }
    assert!(!paths.is_empty());
    let is_correct = |path: &PathBuf| {
        std::panic::catch_unwind(|| {
            let bytes = std::fs::read(path).expect("unreadable file");
            let text = decode(&bytes).0;
            for text in [
                text.clone(),
                without_part(&text, text.len() * 2 / 5, usize::MAX),
                without_part(&text, text.len() / 5, 40),
                without_part(&text, text.len() * 3 / 5, 200),
            ] {
                for mut options in [free_pascal(), delphi()] {
                    let full = parse_unit(path, text.clone(), &options, &NoIncludes);
                    check_invariants(&full);
                    options.depth = ParseDepth::Interface;
                    let interface = parse_unit(path, text.clone(), &options, &NoIncludes);
                    check_invariants(&interface);
                    check_interface_equivalence(&full, &interface);
                }
            }
        })
        .is_ok()
    };
    let failures: Vec<_> = paths.par_iter().filter(|path| !is_correct(path)).collect();
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn review_syntax_cases_parse_without_errors() {
    let options = free_pascal();
    for text in [
        "program Test;\nbegin\n  v.Sort(\n    Key1 := 1,\n    Key2 := 2);\nend.\n",
        "program Test;\nbegin\n  for\n    i := 0 to 10 do\n    WriteLn(i);\nend.\n",
        "unit Test;\ninterface\ntype\n  TFoo =\n  class\n    procedure X;\n  end;\nimplementation\nprocedure TFoo.X;\nbegin\nend;\nend.\n",
        "program Test;\nconst\n  Major = 1;\n  Version = Major * 100 + 5;\n{$IF Version = 105}\nbegin\nend.\n{$ELSE}\nthis is not pascal\n{$ENDIF}\n",
        "program Test;\nbegin\n  case X of\n    1: ;\n    ^H: ;\n    ^M: ;\n    ^[: ;\n    ^Z: ;\n  end;\nend.\n",
    ] {
        let unit = parse(&options, text);
        assert_eq!(errors(&unit, 0), Vec::<String>::new(), "{text}");
    }

    let mut macros = free_pascal();
    macros
        .switches
        .insert(crate::syntax::ast::ModeSwitches::MACROS);
    let unit = parse(&macros, "program Test;\n{$define Foo := 1}\nbegin\nend.\n");
    assert_eq!(errors(&unit, 0), Vec::<String>::new());

    let unit = parse(
        &delphi(),
        "unit Test;\n{$A8,B-,C+,D+,H+,I+,L+,M-,O+,P+,Q-,R+,T-,U-,V+,W-,X+,Y+}\ninterface\nimplementation\nend.\n",
    );
    assert_eq!(errors(&unit, 0), Vec::<String>::new());

    let mut ranged = free_pascal();
    ranged.letter_switches.push(('R', true));
    let unit = parse(
        &ranged,
        "program Test;\n{$IFOPT R+}begin{$ELSE}this is not pascal{$ENDIF}\nend.\n",
    );
    assert_eq!(errors(&unit, 0), Vec::<String>::new());
}

fn without_part(text: &str, start: usize, length: usize) -> Arc<str> {
    let start = text.floor_char_boundary(start);
    let end = text.ceil_char_boundary(start.saturating_add(length));
    Arc::from(format!("{}{}", &text[..start], &text[end..]))
}
