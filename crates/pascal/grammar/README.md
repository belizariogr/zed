# tree-sitter grammar for Object Pascal

Free Pascal, Lazarus and Delphi. Derived from
[tree-sitter-pascal](https://github.com/Isopod/tree-sitter-pascal) 0.10.2 by Philip Zander (MIT, see
`LICENSE`); the node names are mostly the same.

## Regenerating

`src/parser.c`, `src/grammar.json`, `src/node-types.json` and `src/tree_sitter/` are generated from
`grammar.js`. `src/scanner.c` is written by hand, and its token enum has to follow the order of
`externals` in `grammar.js`.

```sh
cd crates/pascal/grammar
tree-sitter generate   # tree-sitter CLI 0.26
tree-sitter test       # test/corpus
```

`src/parser.c` is compiled into Zed, so watch its size when a rule is added: a rule that can be at
the start of an expression costs a copy of its states for every place that has an expression.

## Differences with the original

- **Conditional compilation.** The original parses all the branches of `{$IFDEF}` as if they were
  one text, which fails when a branch holds half of a construct. Here the scanner picks one branch.
  Directives are `pp` nodes, and the text of the branches that were not picked is one `ppInactive`
  node, to be highlighted by injecting the language into it. The first use of a symbol decides
  whether it is defined, `{$DEFINE}` and `{$UNDEF}` are followed, and the same choice is made for
  the rest of the file. `FPC` is always defined. The choices are part of the serialized state of the
  scanner, so an incremental parse makes the same ones as a full parse.
- **Reserved words** are never identifiers, so `Foo.` does not take the `end` of the next line.
- **Unfinished code.** The scanner has zero-width tokens for the usual gaps: a member after a dot, a
  value, a type, a statement, a `)`, the `end` of a block or of a class. They leave no node in the
  tree. Semicolons are optional where the start of the next item is clear. A declaration may stop
  after its name and a routine header before its semicolon, so half a word does not close the
  constructs around it, which is what the indentation while typing depends on.
- **Supertypes** `_simpleStatement`, `_compoundStatement` and `_member` keep the queries of the
  editor under its limit of matches in progress. Use them instead of a list of node kinds.
- **Headers without body** in the implementation (`forward` left out in an include file, interface
  text in a fragment) are told apart from routines by pairing headers with bodies ahead.
- **Fragments.** Include files and `ppInactive` text can hold any part of a unit.
- **Comments** are `lineComment` and `blockComment`. Nested comments follow `{$mode}` and
  `{$modeswitch nestedcomments}`.
- **Anonymous routines, inline variables, multiline strings, generic calls, attributes, `asm`** with
  the syntax of both compilers, Objective Pascal classes and the external declarations of the FPC
  units.
- Keywords are case-insensitive without a list of spellings.
