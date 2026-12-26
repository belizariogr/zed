//! Search for declarations in all units of the workspace.

use lsp_types::{SymbolInformation, SymbolKind};

use super::{FeatureResult, location};
use crate::{
    syntax::ast::ParseDepth,
    workspace::{UnitSymbolKind, Workspace},
};

const MAX_WORKSPACE_SYMBOLS: usize = 200;

pub fn workspace_symbols(
    workspace: &Workspace,
    query: &str,
) -> FeatureResult<Vec<SymbolInformation>> {
    let symbols = workspace.search_symbols(query, MAX_WORKSPACE_SYMBOLS)?;
    let mut results = Vec::with_capacity(symbols.len());
    for symbol in symbols {
        workspace.check_cancelled()?;
        let mut parsed = workspace.parsed(symbol.unit, ParseDepth::Interface);
        if parsed.declarations.get(symbol.declaration).is_none() {
            parsed = workspace.parsed(symbol.unit, ParseDepth::Full);
        }
        let Some(declaration) = parsed.declarations.get(symbol.declaration) else {
            continue;
        };
        let Some(token) = parsed.token(declaration.name_token) else {
            continue;
        };
        let Some(symbol_location) = location(workspace, &parsed, token.range()) else {
            continue;
        };
        let kind = match symbol.kind {
            UnitSymbolKind::Type => SymbolKind::CLASS,
            UnitSymbolKind::Constant => SymbolKind::CONSTANT,
            UnitSymbolKind::Variable => SymbolKind::VARIABLE,
            UnitSymbolKind::EnumerationValue => SymbolKind::ENUM_MEMBER,
            UnitSymbolKind::Procedure => SymbolKind::FUNCTION,
            UnitSymbolKind::Method => SymbolKind::METHOD,
            UnitSymbolKind::Property => SymbolKind::PROPERTY,
        };
        #[allow(deprecated)]
        results.push(SymbolInformation {
            name: symbol.spelling.to_string(),
            kind,
            tags: None,
            deprecated: None,
            location: symbol_location,
            container_name: symbol
                .container
                .map(|name| name.to_string())
                .or_else(|| Some(workspace.unit_name(symbol.unit).to_string())),
        });
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::test_support::Fixture;

    #[test]
    fn searches_types_and_methods_across_units() {
        let unit_a = "\
unit Alpha;
interface
type
  TInvoiceService = class
  public
    procedure EmitDocument;
  end;
implementation
procedure TInvoiceService.EmitDocument;
begin
end;
end.
";
        let unit_b = "\
unit Beta;
interface
const
  DefaultTimeout = 30;
implementation
end.
";
        let fixture = Fixture::new(&[("Alpha.pas", unit_a), ("Beta.pas", unit_b)]);
        let found = workspace_symbols(fixture.workspace(), "Invoice").unwrap();
        assert!(
            found.iter().any(|symbol| symbol.name == "TInvoiceService"),
            "got {found:?}"
        );
        let emit = workspace_symbols(fixture.workspace(), "EmitDoc").unwrap();
        assert!(
            emit.iter().any(|symbol| symbol.name == "EmitDocument"),
            "got {emit:?}"
        );
    }

    #[test]
    fn finds_names_that_exist_only_in_the_implementation() {
        let unit = "\
unit Hidden;
interface
implementation
procedure OnlyHere;
begin
end;
end.
";
        let fixture = Fixture::new(&[("Hidden.pas", unit)]);
        let found = workspace_symbols(fixture.workspace(), "OnlyHere").unwrap();
        assert!(
            found.iter().any(|symbol| symbol.name == "OnlyHere"),
            "got {found:?}"
        );
    }
}
