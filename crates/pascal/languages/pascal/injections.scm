; The text of the conditional branches that the parser left out.
((ppInactive) @injection.content
  (#set! injection.language "Pascal"))

([
  (lineComment)
  (blockComment)
] @injection.content
  (#set! injection.language "comment"))
