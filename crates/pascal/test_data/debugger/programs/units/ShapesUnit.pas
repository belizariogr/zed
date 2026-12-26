unit ShapesUnit;

{$mode objfpc}{$H+}
{$modeswitch advancedrecords}

interface

uses
  Classes, SysUtils, fgl, Generics.Collections;

type
  TColor = (clRed, clGreen, clBlue, clNone);
  TColors = set of TColor;
  TCharSet = set of Char;
  TWeekDays = set of 1..31;

  TPointRec = record
    X, Y: Integer;
    Name: String;
  end;
  PPointRec = ^TPointRec;

  TVariantRec = record
    Kind: Byte;
    case Integer of
      0: (AsInt: Integer);
      1: (AsDouble: Double);
      2: (AsBytes: array[0..7] of Byte);
  end;

  TAdvRec = record
  private
    FValue: Integer;
  public
    function Doubled: Integer;
    property Value: Integer read FValue write FValue;
  end;

  IShape = interface
    ['{8D5D5F0C-8A0B-4C39-9E0F-6B1C2D3E4F50}']
    function Area: Double;
    function GetName: String;
  end;

  { TShape }

  TShape = class(TInterfacedObject, IShape)
  private
    FName: String;
    FColor: TColor;
    FTag: Int64;
    function GetDescription: String;
    procedure SetName(const AValue: String);
  protected
    FOrigin: TPointRec;
  public
    class var InstanceCount: Integer;
    constructor Create(const AName: String); virtual;
    function Area: Double; virtual;
    function GetName: String;
    procedure Scale(Factor: Double); virtual;
    property Name: String read FName write SetName;
    property Description: String read GetDescription;
    property Color: TColor read FColor write FColor;
    property Tag: Int64 read FTag write FTag;
  end;

  { TCircle }

  TCircle = class(TShape)
  private
    FRadius: Double;
    FNext: TCircle;
  public
    constructor Create(const AName: String); override;
    function Area: Double; override;
    procedure Scale(Factor: Double); override;
    property Radius: Double read FRadius write FRadius;
    property Next: TCircle read FNext write FNext;
  end;

  TShapeList = specialize TFPGObjectList<TShape>;
  TIntList = specialize TFPGList<Integer>;
  TStrIntMap = specialize TFPGMap<String, Integer>;
  TShapeDict = specialize TDictionary<String, TShape>;
  TGenList = specialize TList<Integer>;
  TGenObjList = specialize TObjectList<TShape>;

  TObj = object
    A, B: Integer;
    procedure Show;
  end;

  EMyError = class(Exception)
  public
    ErrorCodeX: Integer;
  end;

  generic TBox<T> = class
  private
    FItem: T;
  public
    constructor Create(AItem: T);
    property Item: T read FItem;
  end;
  TStringBox = specialize TBox<String>;

var
  GlobalShape: TShape;
  GlobalText: String = 'texto global';

procedure CallHelper;
function MakeCircle(const AName: String; ARadius: Double): TCircle;

implementation

{$I ../include/helpers.inc}

function TAdvRec.Doubled: Integer;
begin
  Result := FValue * 2;
end;

procedure TObj.Show;
begin
  WriteLn('TObj ', A, ' ', B);
end;

constructor TBox.Create(AItem: T);
begin
  FItem := AItem;
end;

function TShape.GetDescription: String;
begin
  Result := ClassName + ':' + FName;
end;

procedure TShape.SetName(const AValue: String);
begin
  if FName = AValue then Exit;
  FName := AValue;
end;

constructor TShape.Create(const AName: String);
begin
  inherited Create;
  FName := AName;
  FColor := clBlue;
  FTag := High(Int64);
  FOrigin.X := 10;
  FOrigin.Y := 20;
  FOrigin.Name := 'origem';
  Inc(InstanceCount);
end;

function TShape.Area: Double;
begin
  Result := 0;
end;

function TShape.GetName: String;
begin
  Result := FName;
end;

procedure TShape.Scale(Factor: Double);
begin
  WriteLn('scale base ', Factor:0:2);
end;

constructor TCircle.Create(const AName: String);
begin
  inherited Create(AName);
  FRadius := 1.5;
end;

function TCircle.Area: Double;
begin
  Result := Pi * FRadius * FRadius;
end;

procedure TCircle.Scale(Factor: Double);
var
  OldRadius: Double;
begin
  OldRadius := FRadius;
  inherited Scale(Factor); // BP_METHOD
  FRadius := OldRadius * Factor;
  FName := FName + '*';
end;

function MakeCircle(const AName: String; ARadius: Double): TCircle;
begin
  Result := TCircle.Create(AName);
  Result.Radius := ARadius;
end;

end.
