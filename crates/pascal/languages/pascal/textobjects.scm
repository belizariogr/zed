(defProc
  body: (block
    (kBegin)
    [
      (_)
      ";"
    ]* @function.inside
    (kEnd))) @function.around

(defProc
  body: (asm
    (asmBody) @function.inside)) @function.around

(lambda
  body: (block
    (kBegin)
    [
      (_)
      ";"
    ]* @function.inside
    (kEnd))) @function.around

(interface
  (declProc) @function.around)

(declClass
  (declProc) @function.around)

(declSection
  (declProc) @function.around)

(declIntf
  (declProc) @function.around)

(declHelper
  (declProc) @function.around)

(declType
  type: (declClass
    [
      (declField)
      (declProc)
      (declProp)
      (declTypes)
      (declVars)
      (declConsts)
      (declSection)
      (declVariant)
      (lineComment)
      (blockComment)
    ]* @class.inside
    (kEnd))) @class.around

(declType
  type: (declIntf
    [
      (guid)
      (declProc)
      (declProp)
      (lineComment)
      (blockComment)
    ]* @class.inside
    (kEnd))) @class.around

(declType
  type: (declHelper
    [
      (declField)
      (declProc)
      (declProp)
      (declTypes)
      (declVars)
      (declConsts)
      (declSection)
      (lineComment)
      (blockComment)
    ]* @class.inside
    (kEnd))) @class.around

(lineComment)+ @comment.around

(blockComment) @comment.around
