function HelperInInclude(A, B: Integer): Integer;
var
  Temp: Integer;
begin
  Temp := A + B; // BP_INCLUDE
  Result := Temp * 2;
end;

procedure CallHelper;
begin
  WriteLn('helper ', HelperInInclude(3, 4));
end;
