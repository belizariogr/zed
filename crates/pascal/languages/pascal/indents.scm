(_
  "("
  ")" @end) @indent

(_
  "["
  "]" @end) @indent

; Sections
(declUses) @indent

(declTypes) @indent

(declConsts) @indent

(declLabels) @indent

(declExports) @indent

(initialization) @indent

(finalization) @indent

; A routine after the variables may be nested, and then it stays where it was typed.
(interface
  (declVars) @indent)

(implementation
  (declVars) @indent .)

(declClass
  (declVars) @indent)

(declSection
  (declVars) @indent)

(_
  (declVars) @indent
  .
  [
    (block)
    (declVars)
    (declTypes)
    (declConsts)
    (declLabels)
    (defProc
      header: (declProc
        name: (genericDot)))
  ])

; Classes: the visibility of a section is at the column of the class.
(declClass
  .
  (kPacked)?
  .
  (_) @start
  [
    (declField)
    (_member)
    (declVariant)
  ] @indent)

(declIntf
  .
  (_) @start
  [
    (guid)
    (_member)
  ] @indent)

(declHelper
  target: (_) @start
  [
    (declField)
    (_member)
  ] @indent)

(declSection) @indent

(declVariant) @indent

; Statements. The first pattern holds the comments before `end`, and the second one works while
; `end` is not written yet.
(block
  (kEnd) @end) @indent

(block
  (kBegin) @start
  [
    (_simpleStatement)
    (_compoundStatement)
    (if)
    (block)
  ] @indent)

(asm
  (kEnd) @end) @indent

(asm
  (kAsm) @start
  (asmBody) @indent)

(repeat
  (kUntil) @end) @indent

(try
  [
    (kExcept)
    (kFinally)
  ] @end) @indent

(try
  (kTry) @start
  try: (statements) @indent)

(try
  [
    (kExcept)
    (kFinally)
  ] @start
  (kEnd) @end) @indent

(try
  [
    (kExcept)
    (kFinally)
  ] @start
  [
    (statements)
    (exceptionHandler)
  ] @indent)

(exceptionElse) @indent

(case
  (kEnd) @end) @indent

; `else` is at the column of `case`.
(case
  (kOf) @start
  (caseCase) @indent)

(caseElse) @indent

(caseCase
  label: (_) @start
  body: (_) @indent)

; The statement after `then`, `else` and `do`, unless it is a block, whose `begin` is at the column
; of the keyword.
(if
  (kThen) @start
  then: [
    (_simpleStatement)
    (_compoundStatement)
    (if)
  ] @indent)

(if
  (kElse) @start
  else: [
    (_simpleStatement)
    (_compoundStatement)
  ] @indent)

(while
  (kDo) @start
  body: [
    (_simpleStatement)
    (_compoundStatement)
    (if)
  ] @indent)

(for
  (kDo) @start
  body: [
    (_simpleStatement)
    (_compoundStatement)
    (if)
  ] @indent)

(foreach
  (kDo) @start
  body: [
    (_simpleStatement)
    (_compoundStatement)
    (if)
  ] @indent)

(with
  (kDo) @start
  body: [
    (_simpleStatement)
    (_compoundStatement)
    (if)
  ] @indent)

(exceptionHandler
  (kDo) @start
  body: [
    (_simpleStatement)
    (_compoundStatement)
    (if)
  ] @indent)

; Continuation lines
(assignment) @indent

(statement) @indent
