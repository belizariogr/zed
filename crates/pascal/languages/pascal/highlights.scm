(identifier) @variable

; Naming conventions, for what is only known after looking at the declarations.
((identifier) @type
  (#match? @type "^[TEIP][A-Z][a-z]\\w*$"))

((identifier) @constant
  (#match? @constant "^_*[A-Z][A-Z\\d]*_[A-Z\\d_]*$"))

; Expressions
(exprDot
  rhs: (identifier) @property)

(exprDot
  rhs: (identifier) @type
  (#match? @type "^[TEIP][A-Z][a-z]\\w*$"))

(exprDot
  rhs: (identifier) @constant
  (#match? @constant "^_*[A-Z][A-Z\\d]*_[A-Z\\d_]*$"))

(exprCall
  entity: [
    (identifier) @function
    (exprDot
      rhs: (identifier) @function.method)
    (exprTpl
      entity: (identifier) @function)
    (exprTpl
      entity: (exprDot
        rhs: (identifier) @function.method))
  ])

; Calls without arguments
(statement
  [
    (identifier) @function
    (exprDot
      rhs: (identifier) @function.method)
  ])

(inherited
  (identifier) @function.method)

; A call with the name of a type is a cast.
(exprCall
  entity: (identifier) @type
  (#match? @type "^[TEIP][A-Z][a-z]\\w*$"))

(exprCall
  entity: (exprDot
    rhs: (identifier) @type)
  (#match? @type "^[TEIP][A-Z][a-z]\\w*$"))

(exprTpl
  entity: (identifier) @type
  (#match? @type "^[TEIP][A-Z][a-z]\\w*$"))

((identifier) @variable.special
  (#match? @variable.special "^(?i:self|result)$"))

; Types
(typeref
  (identifier) @type)

(typerefDot
  (identifier) @namespace
  (kDot)
  (identifier) @type)

(typerefDot
  (typerefDot
    (identifier) @namespace))

(typerefTpl
  entity: (identifier) @type)

(declString
  (identifier) @type.builtin)

(typeref
  [
    (kString)
    (kFile)
  ] @type.builtin)

(typerefTpl
  entity: (kString) @type.builtin)

(declString
  (kString) @type.builtin)

((identifier) @type.builtin
  (#match? @type.builtin
    "^(?i:u?int(8|16|32|64|ptr)|native(int|uint)|(small|short|long|large)?int|integer|cardinal|byte|word|(long|d|q)word|longword|fixed(int|uint)|sizeint|sizeuint|ptr(int|uint)|codeptr(int|uint)|real(48)?|single|double|extended|comp|currency|boolean(8|16|32|64)?|byte(bool)|(word|long|qword)bool|(ansi|wide|unicode|utf8)?char|(ansi|wide|unicode|utf8|short|rawbyte)string|p(ansi|wide|unicode)?char|(code)?pointer|variant|olevariant|text(file)?|tdatetime|tobject|tclass|iinterface|iunknown)$"))

; Not a type in these places.
(exprDot
  rhs: (identifier) @property
  (#match? @property "^(?i:text|single|double|currency|variant|pointer|word|byte|real|comp|char)$"))

((exprDot
  rhs: (identifier) @function.method) @_call
  (#match? @function.method "^(?i:text|single|double|currency|variant|pointer|word|byte|real|comp|char)$")
  (#match? @_call "\\($"))

; Declarations
(moduleName
  (identifier) @namespace)

; Unit names in `uses`, `requires` and `contains` are imports, found or not.
[
  (declUses
    (moduleName
      (identifier) @keyword.control))
  (declRequires
    (moduleName
      (identifier) @keyword.control))
  (declContains
    (moduleName
      (identifier) @keyword.control))
]

(declType
  name: [
    (identifier) @type
    (genericTpl
      entity: (identifier) @type)
  ])

(declType
  name: (identifier) @type.interface
  type: (declIntf))

(declType
  name: (identifier) @type.class
  type: [
    (declClass)
    (declHelper)
  ])

(genericArg
  name: (identifier) @type)

(genericArg
  type: (typeref
    (identifier) @type))

(declEnumValue
  name: (identifier) @constant)

(declConst
  name: (identifier) @constant)

(declVar
  name: (identifier) @variable)

(varDef
  name: (identifier) @variable)

(declField
  name: (identifier) @property)

(recInitializerField
  name: (identifier) @property)

(declVariant
  name: (identifier) @property)

(declProp
  name: (identifier) @property)

(declProp
  getter: (identifier) @property)

(declProp
  setter: (identifier) @property)

(declArg
  name: (identifier) @variable.parameter)

(exceptionHandler
  variable: (identifier) @variable)

(declProc
  name: [
    (identifier) @function
    (genericTpl
      entity: (identifier) @function)
  ])

(declProc
  assign: (identifier) @function)

(declProc
  name: [
    (genericDot
      lhs: (identifier) @type
      rhs: (identifier) @function)
    (genericDot
      lhs: (genericTpl
        entity: (identifier) @type)
      rhs: (identifier) @function)
    (genericTpl
      entity: (genericDot
        lhs: (identifier) @type
        rhs: (identifier) @function))
  ])

(genericDot
  lhs: (genericDot
    [
      (identifier) @type
      (genericTpl
        entity: (identifier) @type)
    ]))

(declProc
  [
    (kConstructor)
    (kDestructor)
  ]
  name: [
    (identifier) @constructor
    (genericDot
      rhs: (identifier) @constructor)
  ])

(declExport
  (identifier) @function)

; Functions of the compiler and of the System unit
(exprCall
  entity: (identifier) @function.builtin
  (#match? @function.builtin
    "^(?i:abs|addr|append|assert|assign(ed|file)?|blockread|blockwrite|break|chr|close(file)?|concat|continue|copy|dec|default|delete|dispose|eof|eoln|exclude|fail|fillchar|finalize|flush|frac|freemem|getmem|hi|high|inc|include|initialize|insert|int|ioresult|length|lo|low|move|new|odd|ofs|ord|paramcount|paramstr|pi|pos|pred|random|randomize|read(ln|str)?|reallocmem|reset|rewrite|round|runerror|seek|setlength|setstring|sizeof|bitsizeof|sqr|sqrt|str|succ|swap|trunc|typeinfo|getypekind|typeof|uniquestring|val|write(ln|str)?|arctan|cos|exp|ln|sin)$"))

(statement
  (identifier) @function.builtin
  (#match? @function.builtin
    "^(?i:break|continue|fail|randomize|read(ln)?|runerror|write(ln)?)$"))

; Looks like the other statements which direct the flow.
([
  (exprCall
    entity: (identifier) @keyword.control)
  (statement
    (identifier) @keyword.control)
]
  (#match? @keyword.control "^(?i:exit)$"))

; Ends the whole program. The theme's color for errors, see `status_syntax_styles`.
([
  (exprCall
    entity: (identifier) @error)
  (statement
    (identifier) @error)
]
  (#match? @error "^(?i:halt)$"))

; Literals
(literalNumber) @number

[
  (literalString)
  (guid)
] @string

(literalString
  (literalChar) @string.escape)

[
  (kTrue)
  (kFalse)
] @boolean

(kNil) @constant.builtin

; Labels
(declLabel
  name: [
    (identifier)
    (literalNumber)
  ] @label)

(label
  [
    (identifier)
    (literalNumber)
  ] @label)

(goto
  [
    (identifier)
    (literalNumber)
  ] @label)

; Punctuation
[
  "("
  ")"
  "["
  "]"
] @punctuation.bracket

(genericTpl
  [
    (kLt)
    (kGt)
  ] @punctuation.bracket)

(typerefTpl
  [
    (kLt)
    (kGt)
  ] @punctuation.bracket)

(exprTpl
  [
    (kLt)
    (kGt)
  ] @punctuation.bracket)

[
  ";"
  ","
  ":"
  (kDot)
  (kEndDot)
] @punctuation.delimiter

[
  (kAssign)
  (kAssignAdd)
  (kAssignSub)
  (kAssignMul)
  (kAssignDiv)
  (kEq)
  (kNeq)
  (kLte)
  (kGte)
  (kAdd)
  (kSub)
  (kMul)
  (kFdiv)
  (kPower)
  (kSymmetricDifference)
  (kAt)
  (kHat)
  (kRange)
] @operator

(exprBinary
  operator: [
    (kLt)
    (kGt)
  ] @operator)

(operatorName
  [
    (kLt)
    (kGt)
  ] @operator)

; Keywords
[
  (kAnd)
  (kOr)
  (kXor)
  (kNot)
  (kDiv)
  (kMod)
  (kShl)
  (kShr)
  (kIn)
  (kNotIn)
  (kIs)
  (kIsNot)
  (kAs)
] @keyword.operator

[
  (kIf)
  (kThen)
  (kElse)
  (kCase)
  (kOtherwise)
  (kFor)
  (kTo)
  (kDownto)
  (kDo)
  (kWhile)
  (kRepeat)
  (kUntil)
  (kGoto)
  (kTry)
  (kExcept)
  (kFinally)
  (kOn)
  (kRaise)
  (kRaiseAt)
] @keyword.control

[
  (kProgram)
  (kLibrary)
  (kUnit)
  (kPackage)
  (kRequires)
  (kContains)
  (kUses)
  (kInterface)
  (kImplementation)
  (kInitialization)
  (kFinalization)
  (kExports)
  (kBegin)
  (kEnd)
  (kAsm)
  (kWith)
  (kInherited)
  (kType)
  (kVar)
  (kConst)
  (kConstref)
  (kOut)
  (kThreadvar)
  (kResourcestring)
  (kLabel)
  (kProcedure)
  (kFunction)
  (kConstructor)
  (kDestructor)
  (kOperator)
  (kProperty)
  (kClass)
  (kRecord)
  (kObject)
  (kObjcclass)
  (kObjccategory)
  (kObjcprotocol)
  (kCppclass)
  (kDispInterface)
  (kHelper)
  (kPacked)
  (kBitpacked)
  (kAlign)
  (kArray)
  (kSet)
  (kOf)
  (kReference)
  (kNested)
  (kGeneric)
  (kSpecialize)
  (kAbstract)
  (kSealed)
  (kAbsolute)
  (kStrict)
  (kPrivate)
  (kProtected)
  (kPublic)
  (kPublished)
  (kRequired)
  (kOptional)
  (kRead)
  (kWrite)
  (kReadonly)
  (kWriteonly)
  (kDefault)
  (kNodefault)
  (kStored)
  (kIndex)
  (kDispId)
  (kImplements)
  (kForward)
  (kExternal)
  (kWeakexternal)
  (kDelayed)
  (kName)
  (kCvar)
  (kExport)
  (kLocation)
  (kCallingConvention)
  (kDeprecated)
  (kPlatform)
  (kExperimental)
  (kUnimplemented)
] @keyword

(declFile
  (kFile) @keyword)

(declProcRef
  (kTo) @keyword)

(caseElse
  (kElse) @keyword.control)

; The `end` that closes `try`/`except`/`finally`.
(try
  (kEnd) @keyword.control)

; `virtual`, `override`, `message`...
(procAttribute
  .
  (identifier) @keyword)

(rttiAttributes
  [
    (identifier) @attribute
    (exprCall
      entity: (identifier) @attribute)
  ])

(asmBody
  (identifier) @variable)

; Comments and directives
[
  (lineComment)
  (blockComment)
] @comment

((lineComment) @comment.doc
  (#match? @comment.doc "^///"))

; The theme's color for ignored files, see `status_syntax_styles`.
(pp) @ignored
