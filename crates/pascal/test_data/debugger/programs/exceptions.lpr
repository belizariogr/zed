program exceptions;

{$mode objfpc}{$H+}

uses
  SysUtils;

procedure Fail(IsFailing: Boolean);
begin
  if IsFailing then
    raise Exception.Create('from Fail'); // BP_RAISE
  WriteLn('not reached');
end;

procedure Caller;
begin
  WriteLn('before');
  Fail(True); // BP_CALLER
  WriteLn('not reached');
end;

procedure WithFinally;
begin
  try
    Caller;
  finally
    WriteLn('finally');
  end;
  WriteLn('not reached');
end;

procedure WithExcept;
begin
  try
    WithFinally; // BP_HANDLER
  except
    WriteLn('handled');
  end;
  WriteLn('end of the handler');
end;

procedure Unhandled;
begin
  raise EConvertError.Create('without a handler');
end;

begin
  WithExcept;
  WriteLn('between');
  WithExcept;
  if ParamStr(1) = 'unhandled' then
    Unhandled;
  if ParamStr(1) = 'finally' then
    WithFinally;
  WriteLn('end');
end.
