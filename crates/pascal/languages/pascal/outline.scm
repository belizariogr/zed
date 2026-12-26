[
  (lineComment)
  (blockComment)
] @annotation

(unit
  (kUnit) @context
  (moduleName) @name @item)

(program
  (kProgram) @context
  (moduleName) @name @item)

(library
  (kLibrary) @context
  (moduleName) @name @item)

(package
  (kPackage) @context
  (moduleName) @name @item)

; Only the keyword is the item, so that the section is not a level of the tree.
(interface
  (kInterface) @name @item)

(implementation
  (kImplementation) @name @item)

(initialization
  (kInitialization) @name) @item

(finalization
  (kFinalization) @name) @item

(program
  (block
    (kBegin) @name) @item)

(library
  (block
    (kBegin) @name) @item)

(declUses
  (kUses) @name) @item

(declSection
  (visibility) @name @item)

; Types
(declType
  name: (_) @name
  (kEq) @context
  type: [
    (declClass
      [
        (kClass)
        (kRecord)
        (kObject)
        (kObjcclass)
        (kObjccategory)
        (kObjcprotocol)
        (kCppclass)
      ] @context)
    (declIntf
      [
        (kInterface)
        (kDispInterface)
      ] @context)
    (declHelper
      [
        (kClass)
        (kRecord)
        (kType)
      ] @context
      (kHelper) @context)
  ]) @item

(declType
  name: (_) @name
  type: [
    (typeref)
    (declEnum)
    (declSet)
    (declArray)
    (declFile)
    (declString)
    (declMetaClass)
    (declProcRef)
    (range)
  ]) @item

(declEnumValue
  name: (identifier) @name) @item

; A declaration may have several names, which have to be different items.
(declField
  name: (identifier) @name @item)

(declProp
  (kClass)? @context
  (kProperty) @context
  name: (identifier) @name) @item

; Constants and variables. The parents are listed to leave out the ones of routines.
(interface
  (declConsts
    (declConst
      name: (identifier) @name) @item))

(implementation
  (declConsts
    (declConst
      name: (identifier) @name) @item))

(program
  (declConsts
    (declConst
      name: (identifier) @name) @item))

(library
  (declConsts
    (declConst
      name: (identifier) @name) @item))

(root
  (declConsts
    (declConst
      name: (identifier) @name) @item))

(declClass
  (declConsts
    (declConst
      name: (identifier) @name) @item))

(declSection
  (declConsts
    (declConst
      name: (identifier) @name) @item))

(declHelper
  (declConsts
    (declConst
      name: (identifier) @name) @item))

(interface
  (declVars
    (declVar
      name: (identifier) @name @item)))

(implementation
  (declVars
    (declVar
      name: (identifier) @name @item)))

(program
  (declVars
    (declVar
      name: (identifier) @name @item)))

(library
  (declVars
    (declVar
      name: (identifier) @name @item)))

(root
  (declVars
    (declVar
      name: (identifier) @name @item)))

(declClass
  (declVars
    (declVar
      name: (identifier) @name @item)))

(declSection
  (declVars
    (declVar
      name: (identifier) @name @item)))

(declHelper
  (declVars
    (declVar
      name: (identifier) @name @item)))

; Routines. The headers of the ones that have a body are not items of their own.
(interface
  (declProc
    (kClass)? @context
    [
      (kProcedure)
      (kFunction)
      (kConstructor)
      (kDestructor)
      (kOperator)
    ] @context
    name: (_) @name
    args: (declArgs)? @context.extra) @item)

(implementation
  (declProc
    (kClass)? @context
    [
      (kProcedure)
      (kFunction)
      (kConstructor)
      (kDestructor)
      (kOperator)
    ] @context
    name: (_) @name
    args: (declArgs)? @context.extra) @item)

(program
  (declProc
    (kClass)? @context
    [
      (kProcedure)
      (kFunction)
      (kConstructor)
      (kDestructor)
      (kOperator)
    ] @context
    name: (_) @name
    args: (declArgs)? @context.extra) @item)

(library
  (declProc
    (kClass)? @context
    [
      (kProcedure)
      (kFunction)
      (kConstructor)
      (kDestructor)
      (kOperator)
    ] @context
    name: (_) @name
    args: (declArgs)? @context.extra) @item)

(root
  (declProc
    (kClass)? @context
    [
      (kProcedure)
      (kFunction)
      (kConstructor)
      (kDestructor)
      (kOperator)
    ] @context
    name: (_) @name
    args: (declArgs)? @context.extra) @item)

(declClass
  (declProc
    (kClass)? @context
    [
      (kProcedure)
      (kFunction)
      (kConstructor)
      (kDestructor)
      (kOperator)
    ] @context
    name: (_) @name
    args: (declArgs)? @context.extra) @item)

(declSection
  (declProc
    (kClass)? @context
    [
      (kProcedure)
      (kFunction)
      (kConstructor)
      (kDestructor)
      (kOperator)
    ] @context
    name: (_) @name
    args: (declArgs)? @context.extra) @item)

(declHelper
  (declProc
    (kClass)? @context
    [
      (kProcedure)
      (kFunction)
      (kConstructor)
      (kDestructor)
      (kOperator)
    ] @context
    name: (_) @name
    args: (declArgs)? @context.extra) @item)

(declIntf
  (declProc
    (kClass)? @context
    [
      (kProcedure)
      (kFunction)
      (kConstructor)
      (kDestructor)
      (kOperator)
    ] @context
    name: (_) @name
    args: (declArgs)? @context.extra) @item)

(defProc
  header: (declProc
    (kClass)? @context
    [
      (kProcedure)
      (kFunction)
      (kConstructor)
      (kDestructor)
      (kOperator)
    ] @context
    name: (_) @name
    args: (declArgs)? @context.extra)
  body: (_
    .
    (_) @open
    (kEnd) @close .)) @item
