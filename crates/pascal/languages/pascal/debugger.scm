(declArg
  name: (identifier) @debug-variable)

(declVar
  name: (identifier) @debug-variable)

(varDef
  name: (identifier) @debug-variable)

(exceptionHandler
  variable: (identifier) @debug-variable)

((identifier) @debug-variable
  (#match? @debug-variable "^(?i:self|result)$"))

(assignment
  lhs: (identifier) @debug-variable)

(assignment
  rhs: (identifier) @debug-variable)

(foreach
  iterator: (identifier) @debug-variable)

(foreach
  iterable: (identifier) @debug-variable)

(for
  end: (identifier) @debug-variable)

(if
  condition: (identifier) @debug-variable)

(while
  condition: (identifier) @debug-variable)

(repeat
  condition: (identifier) @debug-variable)

(case
  selector: (identifier) @debug-variable)

(with
  entity: (identifier) @debug-variable)

(exprBinary
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[TEIP][A-Z][a-z]"))

(exprUnary
  operand: (identifier) @debug-variable)

(exprParens
  (identifier) @debug-variable)

(exprArgs
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[TEIP][A-Z][a-z]"))

(range
  (identifier) @debug-variable)

(exprDot
  lhs: (identifier) @debug-variable
  (#not-match? @debug-variable "^[TEIP][A-Z][a-z]"))

(exprSubscript
  entity: (identifier) @debug-variable)

(exprDeref
  operand: (identifier) @debug-variable)

; Whole designators are what the hover evaluates.
[
  (exprDot)
  (exprSubscript)
  (exprDeref)
] @debug-variable

[
  (defProc)
  (lambda)
] @debug-scope
