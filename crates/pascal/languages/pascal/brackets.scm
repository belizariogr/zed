("(" @open
  ")" @close)

("[" @open
  "]" @close)

(genericTpl
  (kLt) @open
  (kGt) @close)

(typerefTpl
  (kLt) @open
  (kGt) @close)

(exprTpl
  (kLt) @open
  (kGt) @close)

((block
  (kBegin) @open
  (kEnd) @close)
  (#set! rainbow.exclude))

((asm
  (kAsm) @open
  (kEnd) @close)
  (#set! rainbow.exclude))

((case
  (kCase) @open
  (kEnd) @close)
  (#set! rainbow.exclude))

((try
  (kTry) @open
  (kEnd) @close)
  (#set! rainbow.exclude))

((repeat
  (kRepeat) @open
  (kUntil) @close)
  (#set! rainbow.exclude))

((declClass
  [
    (kClass)
    (kRecord)
    (kObject)
    (kObjcclass)
    (kObjccategory)
    (kObjcprotocol)
    (kCppclass)
  ] @open
  (kEnd) @close)
  (#set! rainbow.exclude))

((declIntf
  [
    (kInterface)
    (kDispInterface)
  ] @open
  (kEnd) @close)
  (#set! rainbow.exclude))

((declHelper
  [
    (kClass)
    (kRecord)
    (kType)
  ] @open
  (kEnd) @close)
  (#set! rainbow.exclude))
