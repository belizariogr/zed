; program Foo;
((program
  (kProgram)
  (moduleName) @run @_pascal_program)
  (#set! tag pascal-program))

; A program without a header
((root
  (block
    (kBegin) @run @_pascal_program)
  .
  (kEndDot))
  (#set! tag pascal-program))

; The published methods of an FPCUnit or DUnit test case
((declType
  name: (identifier) @_test_class
  type: (declClass
    parent: (typeref
      (identifier) @_test_parent)
    (declSection
      (visibility
        (kPublished))
      (declProc
        (kProcedure)
        name: (identifier) @run @_test_method))))
  (#match? @_test_parent "(?i:test)")
  (#set! tag pascal-test))

; DUnitX: [Test] procedure Foo;
((declType
  name: (identifier) @_test_class
  type: (declClass
    (declProc
      (rttiAttributes
        [
          (identifier) @_test_attribute
          (exprCall
            entity: (identifier) @_test_attribute)
        ])
      (kProcedure)
      name: (identifier) @run @_test_method)))
  (#match? @_test_attribute "^(?i:test|testcase)$")
  (#set! tag pascal-test))

((declType
  name: (identifier) @_test_class
  type: (declClass
    (declSection
      (declProc
        (rttiAttributes
          [
            (identifier) @_test_attribute
            (exprCall
              entity: (identifier) @_test_attribute)
          ])
        (kProcedure)
        name: (identifier) @run @_test_method))))
  (#match? @_test_attribute "^(?i:test|testcase)$")
  (#set! tag pascal-test))

; Their implementation, where the parent of the class is not known.
((defProc
  header: (declProc
    (kProcedure)
    name: (genericDot
      lhs: (identifier) @_test_class
      rhs: (identifier) @run @_test_method)))
  (#match? @_test_class "(?i:test)")
  (#match? @_test_method "^(?i:test)")
  (#set! tag pascal-test))
