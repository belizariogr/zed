program variables;

{$mode objfpc}{$H+}
{$codepage utf8}
{$modeswitch nestedprocvars}

uses
  {$IFDEF UNIX}cthreads, cwstring,{$ENDIF}
  Classes, SysUtils, Variants, fgl, Generics.Collections, ShapesUnit;

const
  MaxItems = 5;
  Greeting = 'Olá, constante';
  TypedConst: array[0..2] of String = ('um', 'dois', 'três');

type
  TLatin1String = type AnsiString(1252);
  TIntArray = array of Integer;
  TMatrix = array[1..2, 0..2] of Integer;
  TSmallRange = 10..20;
  TNotify = procedure(const Msg: String) of object;

  TWorker = class(TThread)
  protected
    procedure Execute; override;
  public
    Counter: Integer;
  end;

procedure TWorker.Execute;
var
  I: Integer;
begin
  for I := 1 to 3 do
  begin
    Inc(Counter);
    Sleep(5);
  end;
end;

procedure TestStrings;
var
  AnsiS: String;
  EmptyS: String;
  UniS: UnicodeString;
  WideS: WideString;
  ShortS: ShortString;
  Short10: String[10];
  Utf8S: UTF8String;
  RawS: RawByteString;
  Latin: TLatin1String;
  PC: PChar;
  Ch: Char;
  WCh: WideChar;
  LongS: String;
  CharArr: array[0..15] of Char;
begin
  AnsiS := 'Olá, São Paulo';
  EmptyS := '';
  UniS := 'Unicode: ação €';
  WideS := 'Wide: ñandú';
  ShortS := 'curta';
  Short10 := 'dez';
  Utf8S := 'utf8 é';
  RawS := 'raw';
  Latin := 'latin é ç';
  PC := PChar(AnsiS);
  Ch := 'x';
  WCh := 'ç';
  LongS := StringOfChar('a', 5000);
  CharArr := 'chars';
  WriteLn(AnsiS, EmptyS, ShortS, Short10, Utf8S, RawS, PC, Ch, Length(LongS), Length(UniS), Length(WideS), Length(Latin), Ord(WCh), CharArr[0]); // BP_STRINGS
end;

procedure TestArrays(const Open: array of Integer; const Strs: array of String; const Mixed: array of const);
var
  Dyn: array of Integer;
  DynT: TIntArray;
  EmptyDyn: array of String;
  DynStr: array of String;
  Dyn2: array of array of Integer;
  DynRec: array of TPointRec;
  DynObj: array of TShape;
  Stat: array[1..5] of Integer;
  Matrix: TMatrix;
  EnumArr: array[TColor] of Integer;
  Bytes: TBytes;
  I: Integer;
begin
  SetLength(Dyn, 4);
  for I := 0 to High(Dyn) do Dyn[I] := I * 10;
  DynT := Copy(Dyn, 1, 2);
  EmptyDyn := nil;
  SetLength(DynStr, 3);
  DynStr[0] := 'zero'; DynStr[1] := 'um'; DynStr[2] := 'dois';
  SetLength(Dyn2, 2, 3);
  Dyn2[1][2] := 42;
  SetLength(DynRec, 2);
  DynRec[1].X := 7; DynRec[1].Name := 'rec1';
  SetLength(DynObj, 2);
  DynObj[0] := MakeCircle('dyn', 3);
  for I := 1 to 5 do Stat[I] := I * I;
  FillChar(Matrix, SizeOf(Matrix), 0);
  Matrix[2, 1] := 99;
  EnumArr[clRed] := 1; EnumArr[clGreen] := 2; EnumArr[clBlue] := 3; EnumArr[clNone] := 4;
  Bytes := TBytes.Create(1, 2, 255);
  WriteLn(Length(Open), Length(Strs), Length(Mixed), Length(Dyn), Length(DynT), Length(EmptyDyn), Length(DynStr), Length(Dyn2), Length(DynRec), Stat[1], Matrix[2,1], EnumArr[clRed], Length(Bytes)); // BP_ARRAYS
  DynObj[0].Free;
end;

procedure TestScalars;
var
  B: Boolean;
  LB: LongBool;
  By: Byte;
  Sh: ShortInt;
  W: Word;
  I: Integer;
  C: Cardinal;
  I64: Int64;
  Q: QWord;
  Si: Single;
  D: Double;
  E: Extended;
  Cur: Currency;
  DT: TDateTime;
  Dat: TDate;
  Tim: TTime;
  Col: TColor;
  Cols: TColors;
  EmptyCols: TColors;
  Chars: TCharSet;
  Days: TWeekDays;
  R: TSmallRange;
  P: Pointer;
  PI: PInteger;
  G: TGUID;
  V: Variant;
  VI, VD, VN, VA: Variant;
  M: TMethod;
  Proc: TProcedure;
begin
  B := True; LB := True; By := 200; Sh := -5; W := 65000; I := -123456; C := 4000000000;
  I64 := -9000000000; Q := High(QWord); Si := 1.25; D := 3.14159; E := 2.71828;
  Cur := 1234.5678; DT := EncodeDate(2026, 12, 25) + EncodeTime(13, 45, 30, 0);
  Dat := EncodeDate(2026, 1, 2); Tim := EncodeTime(8, 9, 10, 0);
  Col := clGreen; Cols := [clRed, clBlue]; EmptyCols := []; Chars := ['a'..'e', '0', #13]; Days := [1, 15, 31];
  R := 15; P := @I; PI := @I; G := StringToGUID('{8D5D5F0C-8A0B-4C39-9E0F-6B1C2D3E4F50}');
  V := 'texto variant'; VI := 42; VD := 1.5; VN := Null; VA := VarArrayOf([1, 'dois', 3.0]);
  M.Code := nil; M.Data := nil; Proc := @CallHelper;
  WriteLn(B, LB, By, Sh, W, I, C, I64, Q, Si:0:2, D:0:2, Double(E):0:2, Cur:0:4, DT:0:4, Dat:0:1, Tim:0:3, Ord(Col), clRed in Cols, clRed in EmptyCols, 'a' in Chars, 1 in Days, R, P = nil, PI^, GUIDToString(G), string(V), Integer(VI), Double(VD), VarIsNull(VN), VarIsArray(VA), M.Code = nil, Assigned(Proc)); // BP_SCALARS
end;

procedure TestObjects;
var
  Shape: TShape;
  Circle: TCircle;
  NilShape: TShape;
  Intf: IShape;
  NilIntf: IShape;
  Obj: TObject;
  SL: TStringList;
  Strs: TStrings;
  L: Classes.TList;
  Shapes: TShapeList;
  Ints: TIntList;
  Map: TStrIntMap;
  Dict: TShapeDict;
  GL: TGenList;
  GOL: TGenObjList;
  Rec: TPointRec;
  PRec: PPointRec;
  VRec: TVariantRec;
  Adv: TAdvRec;
  OldObj: TObj;
  Box: TStringBox;
  Cls: TClass;
  ShapeCls: class of TShape;
  Ev: TNotifyEvent;
  Stream: TMemoryStream;
begin
  Circle := MakeCircle('Círculo', 2.5);
  Circle.Next := MakeCircle('próximo', 1);
  Shape := Circle;
  NilShape := nil;
  NilIntf := nil;
  Intf := MakeCircle('interface', 9);
  Obj := Circle;
  SL := TStringList.Create;
  SL.Add('primeira linha'); SL.AddObject('segunda', Circle); SL.Values['chave'] := 'valor';
  Strs := SL;
  L := Classes.TList.Create; L.Add(Circle); L.Add(nil);
  Shapes := TShapeList.Create(False); Shapes.Add(Circle);
  Ints := TIntList.Create; Ints.Add(5); Ints.Add(6);
  Map := TStrIntMap.Create; Map.Add('a', 1); Map.Add('b', 2);
  Dict := TShapeDict.Create; Dict.Add('c1', Circle); Dict.Add('c2', nil);
  GL := TGenList.Create; GL.Add(100); GL.Add(200);
  GOL := TGenObjList.Create(False); GOL.Add(Circle);
  Rec.X := 1; Rec.Y := 2; Rec.Name := 'registro';
  PRec := @Rec;
  VRec.Kind := 1; VRec.AsDouble := 1.5;
  Adv.Value := 21;
  OldObj.A := 3; OldObj.B := 4;
  Box := TStringBox.Create('caixa');
  Cls := TCircle; ShapeCls := TCircle; Ev := nil;
  Stream := TMemoryStream.Create; Stream.WriteByte(65);
  GlobalShape := Shape;
  WriteLn(Shape.Name, Circle.Radius:0:1, NilShape = nil, Intf.Area:0:1, NilIntf = nil, Obj.ClassName, SL.Count, Strs.Count, L.Count, Shapes.Count, Ints.Count, Map.Count, Dict.Count, GL.Count, GOL.Count, Rec.Name, PRec^.X, VRec.Kind, Adv.Doubled, OldObj.A, Box.Item, Cls.ClassName, ShapeCls.ClassName, Assigned(Ev), Stream.Size); // BP_OBJECTS
  Shape.Scale(2); // BP_VIRTUAL
  WriteLn(Shape.Description);
  SL.Free; L.Free; Shapes.Free; Ints.Free; Map.Free; Dict.Free; GL.Free; GOL.Free; Box.Free; Stream.Free;
  Circle.Next.Free; Circle.Free;
end;

function OuterProc(Param: Integer): String;
var
  OuterLocal: Integer;
  OuterText: String;

  procedure Inner(X: Integer);
  var
    InnerLocal: Integer;
  begin
    InnerLocal := X + OuterLocal;
    OuterText := OuterText + IntToStr(InnerLocal);
    WriteLn('inner ', InnerLocal); // BP_NESTED
  end;

begin
  OuterLocal := Param * 2;
  OuterText := 'outer';
  Inner(5);
  Result := OuterText;
  WriteLn(Result); // BP_RESULT
end;

procedure VarParams(var A: Integer; out B: String; const C: TPointRec; constref D: TShape);
begin
  A := A + 1;
  B := 'saída';
  WriteLn(A, B, C.X, D.Name); // BP_VARPARAMS
end;

procedure TestExceptions;
var
  E2: EMyError;
begin
  E2 := nil;
  try
    raise Exception.Create('Falha número 1');
  except
    on E: Exception do
      WriteLn('capturada: ', E.ClassName, ' ', E.Message); // BP_EXCEPT
  end;
  try
    E2 := EMyError.Create('Meu erro');
    E2.ErrorCodeX := 77;
    raise E2;
  except
    on E: EMyError do
      WriteLn('my error ', E.ErrorCodeX);
  end;
  try
    StrToInt('abc');
  except
    on E: EConvertError do
      WriteLn(E.Message);
  end;
end;

procedure TestThread;
var
  T: TWorker;
begin
  T := TWorker.Create(False);
  T.WaitFor;
  WriteLn('thread ', T.Counter); // BP_THREAD
  T.Free;
end;

var
  N: Integer;
  S: String;
  Pt: TPointRec;
  Sh: TShape;
  I: Integer;
begin
  WriteLn('Início do programa'); // BP_MAIN
  TestStrings;
  TestArrays([1, 2, 3], ['a', 'b'], [1, 'x', 2.5, True]);
  TestScalars;
  TestObjects;
  S := OuterProc(21);
  N := 10;
  Pt.X := 3;
  Sh := MakeCircle('param', 1);
  VarParams(N, S, Pt, Sh);
  Sh.Free;
  TestExceptions;
  TestThread;
  CallHelper;
  if ParamCount > 0 then
  begin
    if ParamStr(1) = 'loop' then
      for I := 1 to 200 do
      begin
        Sleep(100);
        N := N + 1; // BP_LOOP
      end;
    if ParamStr(1) = 'raise' then
      raise EMyError.Create('não tratada');
    if ParamStr(1) = 'av' then
      PInteger(nil)^ := 1;
    if ParamStr(1) = 'read' then
    begin
      Write('nome? '); ReadLn(S); WriteLn('lido: ', S);
    end;
  end;
  WriteLn('fim');
end.
