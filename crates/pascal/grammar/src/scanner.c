// External scanner of the Object Pascal grammar.
//
// It handles everything that needs unbounded lookahead or state:
// * Conditional compilation. The tree is built from one consistent set of branches; the text of
//   the other branches becomes a single `ppInactive` token that editors highlight through an
//   injection. The decisions taken for each symbol are remembered, so that `{$IFDEF X}` and a
//   later `{$IFNDEF X}` are never both part of the tree.
// * Comments, which nest in the FPC modes and do not in the Delphi ones.
// * Zero-width tokens that close blocks and classes left open while typing.

#include "tree_sitter/alloc.h"
#include "tree_sitter/parser.h"

#include <stdbool.h>
#include <stdint.h>
#include <string.h>

enum TokenType {
    DIRECTIVE,
    INACTIVE,
    INCLUDED_EXPRESSION,
    LINE_COMMENT,
    BLOCK_COMMENT,
    MULTILINE_STRING,
    GENERIC_OPEN,
    ROUTINE_ATTRIBUTES_OPEN,
    EXTERNAL_ATTRIBUTES_OPEN,
    PUBLIC_LINKAGE,
    NO_BODY,
    MISSING_END,
    MISSING_CLASS_END,
    MISSING_MEMBER,
    MISSING_TYPE,
    MISSING_VALUE,
    MISSING_OPERAND,
    MISSING_STATEMENT,
    MISSING_LAMBDA_BODY,
    MISSING_CLOSE,
    UNFINISHED,
    UNFINISHED_HEADER,
    TYPE_SECTION_MARKER,
    TRAILING_TEXT,
    ERROR_SENTINEL,
};

enum {
    MAX_SYMBOLS = 200,
    MAX_WORD = 32,
    MAX_DIRECTIVE = 400,
    // How far to look for the body of a routine. Enough for the nested routines of real code,
    // small enough to not make long lists of headers slow.
    MAX_BODY_LOOKAHEAD = 24 * 1024,
};

enum Skip {
    SKIP_NOTHING,
    // The active branch has ended: skip to the end of the conditional.
    SKIP_TO_END,
    // The condition was false: skip to the next branch or the end of the conditional.
    SKIP_TO_BRANCH,
};

typedef struct {
    uint8_t skip;
    uint8_t nested_comments;
    uint16_t symbol_count;
    // The low bit tells if the symbol is defined, the others are a hash of its name.
    uint16_t symbols[MAX_SYMBOLS];
} Scanner;

typedef enum { UNKNOWN = -1, NO = 0, YES = 1 } Ternary;

static inline bool is_space(int32_t c) {
    return c == ' ' || (c >= '\t' && c <= '\r') || c == 0xFEFF || c == 0xA0;
}

static inline bool is_word_start(int32_t c) {
    return (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || c == '_' || c > 0xA0;
}

static inline bool is_digit(int32_t c) { return c >= '0' && c <= '9'; }

static inline bool is_word_character(int32_t c) { return is_word_start(c) || is_digit(c); }

static inline char lowercase(int32_t c) {
    if (c >= 'A' && c <= 'Z') return (char)(c + ('a' - 'A'));
    return c < 0x80 ? (char)c : '?';
}

static inline void advance(TSLexer *lexer) { lexer->advance(lexer, false); }

static inline bool at_line_end(TSLexer *lexer) {
    return lexer->lookahead == '\n' || lexer->lookahead == '\r' || lexer->eof(lexer);
}

// CONDITIONAL SYMBOLS

static uint16_t hash_symbol(const char *name, size_t length) {
    uint32_t hash = 2166136261u;
    for (size_t i = 0; i < length; i++) hash = (hash ^ (uint8_t)name[i]) * 16777619u;
    return (uint16_t)((hash ^ (hash >> 16)) & 0xFFFE);
}

static bool word_is(const char *word, size_t length, const char *expected) {
    return strlen(expected) == length && memcmp(word, expected, length) == 0;
}

static Ternary symbol_value(const Scanner *scanner, const char *name, size_t length) {
    uint16_t hash = hash_symbol(name, length);
    for (unsigned i = 0; i < scanner->symbol_count; i++) {
        if ((scanner->symbols[i] & 0xFFFE) == hash) return scanner->symbols[i] & 1 ? YES : NO;
    }
    if (word_is(name, length, "fpc")) return YES;
    // Every unit of the FPC packages has two headers depending on this one; the plain names
    // are what a distribution is built with.
    if (word_is(name, length, "fpc_dottedunits")) return NO;
    // The code for .NET has its own syntax.
    if (word_is(name, length, "cil") || word_is(name, length, "clr") || word_is(name, length, "dotnet")) return NO;
    if (length > 0 && is_digit(name[0])) return word_is(name, length, "0") ? NO : YES;
    return UNKNOWN;
}

static void set_symbol(Scanner *scanner, const char *name, size_t length, bool defined) {
    if (length == 0) return;
    uint16_t hash = hash_symbol(name, length);
    uint16_t entry = hash | (defined ? 1 : 0);
    for (unsigned i = 0; i < scanner->symbol_count; i++) {
        if ((scanner->symbols[i] & 0xFFFE) == hash) {
            scanner->symbols[i] = entry;
            return;
        }
    }
    if (scanner->symbol_count < MAX_SYMBOLS) scanner->symbols[scanner->symbol_count++] = entry;
}

// {$IF} EXPRESSIONS

typedef struct {
    bool known;
    int64_t value;
} Value;

typedef struct {
    const Scanner *scanner;
    const char *text;
    size_t length;
    size_t position;
    unsigned depth;
} Expression;

static const Value UNKNOWN_VALUE = {false, 0};

static Value known(int64_t value) { return (Value){true, value}; }

static void expression_skip_space(Expression *e) {
    while (e->position < e->length && is_space(e->text[e->position])) e->position++;
}

static bool expression_accept(Expression *e, const char *text) {
    expression_skip_space(e);
    size_t length = strlen(text);
    if (e->length - e->position < length || memcmp(e->text + e->position, text, length) != 0) return false;
    if (is_word_character(text[length - 1]) && e->position + length < e->length &&
        is_word_character(e->text[e->position + length])) {
        return false;
    }
    e->position += length;
    return true;
}

static size_t expression_word(Expression *e, const char **word) {
    expression_skip_space(e);
    *word = e->text + e->position;
    size_t start = e->position;
    while (e->position < e->length && is_word_character(e->text[e->position])) e->position++;
    return e->position - start;
}

static void expression_skip_arguments(Expression *e) {
    unsigned depth = 0;
    while (e->position < e->length) {
        char c = e->text[e->position++];
        if (c == '(') depth++;
        if (c == ')' && --depth == 0) return;
    }
}

static Value parse_relation(Expression *e);

static Value parse_operand(Expression *e) {
    expression_skip_space(e);
    if (e->position >= e->length || e->depth > 20) {
        e->position = e->length;
        return UNKNOWN_VALUE;
    }
    e->depth++;
    Value result = UNKNOWN_VALUE;
    char c = e->text[e->position];
    if (c == '(') {
        e->position++;
        result = parse_relation(e);
        expression_accept(e, ")");
    } else if (is_digit(c)) {
        int64_t number = 0;
        while (e->position < e->length && is_digit(e->text[e->position])) {
            if (number < INT64_MAX / 100) number = number * 10 + (e->text[e->position] - '0');
            e->position++;
        }
        // The version numbers of Delphi have decimals.
        if (e->position < e->length && e->text[e->position] == '.') {
            e->position++;
            while (e->position < e->length && is_digit(e->text[e->position])) e->position++;
        }
        result = known(number);
    } else if (expression_accept(e, "not")) {
        Value operand = parse_operand(e);
        result = operand.known ? known(!operand.value) : UNKNOWN_VALUE;
    } else if (is_word_start(c)) {
        const char *word;
        size_t length = expression_word(e, &word);
        if (word_is(word, length, "defined") || word_is(word, length, "undefined")) {
            bool inverted = word[0] == 'u';
            bool parenthesis = expression_accept(e, "(");
            const char *name;
            size_t name_length = expression_word(e, &name);
            if (parenthesis) expression_accept(e, ")");
            Ternary value = symbol_value(e->scanner, name, name_length);
            result = value == UNKNOWN ? UNKNOWN_VALUE : known((value == YES) != inverted);
        } else if (word_is(word, length, "true")) {
            result = known(1);
        } else if (word_is(word, length, "false")) {
            result = known(0);
        } else if (word_is(word, length, "fpc_fullversion")) {
            result = known(30301);
        } else if (word_is(word, length, "fpc_version")) {
            result = known(3);
        } else if (word_is(word, length, "compilerversion") || word_is(word, length, "rtlversion")) {
            result = known(36);
        } else {
            expression_skip_space(e);
            if (e->position < e->length && e->text[e->position] == '(') expression_skip_arguments(e);
        }
    } else {
        // Strings, sets and anything else: give up on the rest of the condition.
        e->position = e->length;
    }
    e->depth--;
    return result;
}

static Value parse_conjunction(Expression *e) {
    Value left = parse_operand(e);
    while (expression_accept(e, "and")) {
        Value right = parse_operand(e);
        if ((left.known && !left.value) || (right.known && !right.value)) {
            left = known(0);
        } else {
            left = left.known && right.known ? known(1) : UNKNOWN_VALUE;
        }
    }
    return left;
}

static Value parse_disjunction(Expression *e) {
    Value left = parse_conjunction(e);
    while (expression_accept(e, "or")) {
        Value right = parse_conjunction(e);
        if ((left.known && left.value) || (right.known && right.value)) {
            left = known(1);
        } else {
            left = left.known && right.known ? known(0) : UNKNOWN_VALUE;
        }
    }
    return left;
}

static Value parse_relation(Expression *e) {
    static const char *const operators[] = {"<>", "<=", ">=", "<", ">", "="};
    Value left = parse_disjunction(e);
    for (unsigned i = 0; i < sizeof(operators) / sizeof(operators[0]); i++) {
        if (!expression_accept(e, operators[i])) continue;
        Value right = parse_disjunction(e);
        if (!left.known || !right.known) return UNKNOWN_VALUE;
        switch (i) {
            case 0: return known(left.value != right.value);
            case 1: return known(left.value <= right.value);
            case 2: return known(left.value >= right.value);
            case 3: return known(left.value < right.value);
            case 4: return known(left.value > right.value);
            default: return known(left.value == right.value);
        }
    }
    return left;
}

// DIRECTIVES

typedef struct {
    char text[MAX_DIRECTIVE];
    size_t length;
    size_t name_length;
} Directive;

typedef enum {
    DIRECTIVE_OTHER,
    DIRECTIVE_IF,
    DIRECTIVE_ELSE,
    DIRECTIVE_ELSE_IF,
    DIRECTIVE_END,
} DirectiveKind;

static bool directive_name_is(const Directive *directive, const char *name) {
    return word_is(directive->text, directive->name_length, name);
}

static DirectiveKind directive_kind(const Directive *directive) {
    static const struct {
        const char *name;
        DirectiveKind kind;
    } kinds[] = {
        {"ifdef", DIRECTIVE_IF},     {"ifndef", DIRECTIVE_IF},     {"if", DIRECTIVE_IF},
        {"ifopt", DIRECTIVE_IF},     {"ifc", DIRECTIVE_IF},        {"else", DIRECTIVE_ELSE},
        {"elsec", DIRECTIVE_ELSE},   {"elseif", DIRECTIVE_ELSE_IF}, {"elifc", DIRECTIVE_ELSE_IF},
        {"elseifdef", DIRECTIVE_ELSE_IF}, {"elseifndef", DIRECTIVE_ELSE_IF},
        {"endif", DIRECTIVE_END},    {"ifend", DIRECTIVE_END},     {"endc", DIRECTIVE_END},
    };
    for (unsigned i = 0; i < sizeof(kinds) / sizeof(kinds[0]); i++) {
        if (directive_name_is(directive, kinds[i].name)) return kinds[i].kind;
    }
    return DIRECTIVE_OTHER;
}

static size_t directive_argument(const Directive *directive, const char **argument) {
    size_t start = directive->name_length;
    while (start < directive->length && is_space(directive->text[start])) start++;
    size_t end = start;
    while (end < directive->length && is_word_character(directive->text[end])) end++;
    *argument = directive->text + start;
    return end - start;
}

// Whether the branch that starts with the directive is part of the tree.
static bool directive_condition(Scanner *scanner, const Directive *directive) {
    const char *symbol;
    size_t length = directive_argument(directive, &symbol);
    bool is_ifdef = directive_name_is(directive, "ifdef") || directive_name_is(directive, "elseifdef");
    bool is_ifndef = directive_name_is(directive, "ifndef") || directive_name_is(directive, "elseifndef");
    if (is_ifdef || is_ifndef) {
        Ternary value = symbol_value(scanner, symbol, length);
        if (value != UNKNOWN) return (value == YES) == is_ifdef;
        set_symbol(scanner, symbol, length, is_ifdef);
        return true;
    }
    if (directive_name_is(directive, "ifopt")) return true;

    Expression expression = {
        scanner, directive->text + directive->name_length, directive->length - directive->name_length, 0, 0,
    };
    Value value = parse_relation(&expression);
    if (value.known) return value.value != 0;

    // Remember the assumption when the condition depends on a single symbol.
    expression.position = 0;
    bool inverted = expression_accept(&expression, "not");
    while (expression_accept(&expression, "(")) {}
    if (expression_accept(&expression, "defined")) {
        expression_accept(&expression, "(");
        size_t name_length = expression_word(&expression, &symbol);
        while (expression_accept(&expression, ")")) {}
        expression_skip_space(&expression);
        if (expression.position == expression.length) set_symbol(scanner, symbol, name_length, !inverted);
    }
    return true;
}

// Reads a directive or comment from its second character on, with the lexer after `{` or `(*`.
static void read_directive(TSLexer *lexer, bool brace, Directive *directive) {
    directive->length = 0;
    directive->name_length = 0;
    bool in_name = true;
    bool in_string = false;
    while (!lexer->eof(lexer)) {
        int32_t c = lexer->lookahead;
        advance(lexer);
        if (c == '\'') in_string = !in_string;
        if (c == '\n') in_string = false;
        if (brace ? c == '}' && !in_string : c == '*' && lexer->lookahead == ')') {
            if (!brace) advance(lexer);
            return;
        }
        if (in_name && !is_word_character(c)) {
            directive->name_length = directive->length;
            in_name = false;
        }
        if (directive->length < MAX_DIRECTIVE) directive->text[directive->length++] = lowercase(c);
        if (in_name) directive->name_length = directive->length;
    }
}

static void read_block_comment(TSLexer *lexer, bool brace, bool nested) {
    unsigned depth = 1;
    while (!lexer->eof(lexer)) {
        int32_t c = lexer->lookahead;
        advance(lexer);
        if (brace) {
            if (c == '{' && nested) depth++;
            if (c == '}' && --depth == 0) return;
        } else if (c == '*' && lexer->lookahead == ')') {
            advance(lexer);
            if (--depth == 0) return;
        } else if (c == '(' && lexer->lookahead == '*' && nested) {
            advance(lexer);
            depth++;
        }
    }
}

// Moves over the text of the branches that are not part of the tree and the directive after it.
// Returns whether there is any text, which makes a token unless this is only looking ahead.
static bool scan_inactive(Scanner *scanner, TSLexer *lexer, Directive *directive, bool makes_token) {
    while (is_space(lexer->lookahead) && !lexer->eof(lexer)) lexer->advance(lexer, makes_token);
    bool to_end = scanner->skip == SKIP_TO_END;
    bool has_content = false;
    unsigned depth = 0;
    directive->length = 0;
    directive->name_length = 0;
    for (;;) {
        if (lexer->eof(lexer)) {
            if (makes_token) lexer->mark_end(lexer);
            return has_content;
        }
        int32_t c = lexer->lookahead;
        if (c == '{' || c == '(') {
            if (makes_token) lexer->mark_end(lexer);
            advance(lexer);
            bool brace = c == '{';
            if (!brace) {
                if (lexer->lookahead != '*') {
                    has_content = true;
                    continue;
                }
                advance(lexer);
            }
            if (lexer->lookahead != '$') {
                has_content = true;
                read_block_comment(lexer, brace, scanner->nested_comments);
                continue;
            }
            advance(lexer);
            read_directive(lexer, brace, directive);
            DirectiveKind kind = directive_kind(directive);
            if (kind == DIRECTIVE_IF) {
                depth++;
            } else if (kind == DIRECTIVE_END) {
                if (depth == 0) return has_content;
                depth--;
            } else if (kind != DIRECTIVE_OTHER && depth == 0 && !to_end) {
                return has_content;
            }
            has_content = true;
        } else if (c == '/') {
            has_content = true;
            advance(lexer);
            if (lexer->lookahead == '/') {
                while (!at_line_end(lexer)) advance(lexer);
            }
        } else if (c == '\'') {
            has_content = true;
            advance(lexer);
            while (!at_line_end(lexer) && lexer->lookahead != '\'') advance(lexer);
            if (lexer->lookahead == '\'') advance(lexer);
        } else {
            if (!is_space(c)) has_content = true;
            advance(lexer);
        }
    }
}

// Updates the state after a directive that is part of the tree.
static void apply_directive(Scanner *scanner, const Directive *directive) {
    bool from_skipped_branch = scanner->skip == SKIP_TO_BRANCH;
    scanner->skip = SKIP_NOTHING;
    const char *argument;
    size_t length = directive_argument(directive, &argument);
    switch (directive_kind(directive)) {
        case DIRECTIVE_IF:
            if (!directive_condition(scanner, directive)) scanner->skip = SKIP_TO_BRANCH;
            return;
        case DIRECTIVE_ELSE:
            if (!from_skipped_branch) scanner->skip = SKIP_TO_END;
            return;
        case DIRECTIVE_ELSE_IF:
            if (!from_skipped_branch) {
                scanner->skip = SKIP_TO_END;
            } else if (!directive_condition(scanner, directive)) {
                scanner->skip = SKIP_TO_BRANCH;
            }
            return;
        case DIRECTIVE_END:
            return;
        case DIRECTIVE_OTHER:
            break;
    }
    if (directive_name_is(directive, "define")) {
        set_symbol(scanner, argument, length, true);
    } else if (directive_name_is(directive, "undef")) {
        set_symbol(scanner, argument, length, false);
    } else if (directive_name_is(directive, "mode")) {
        scanner->nested_comments =
            word_is(argument, length, "objfpc") || word_is(argument, length, "fpc") || word_is(argument, length, "default");
    } else if (directive_name_is(directive, "modeswitch") && word_is(argument, length, "nestedcomments")) {
        const char *next = argument + length;
        scanner->nested_comments = next >= directive->text + directive->length || *next != '-';
    }
}

// LOOKAHEAD OVER CODE

typedef struct {
    char text[MAX_WORD];
    size_t length;
} Word;

static void read_word(TSLexer *lexer, Word *word) {
    word->length = 0;
    while (is_word_character(lexer->lookahead)) {
        if (word->length < MAX_WORD) word->text[word->length++] = lowercase(lexer->lookahead);
        advance(lexer);
    }
}

static bool is(const Word *word, const char *text) { return word_is(word->text, word->length, text); }

// Skips spaces, comments and directives, following the active branches. The scanner is a copy
// because looking ahead must not have effects.
static void skip_trivia(Scanner *scanner, TSLexer *lexer) {
    Directive directive;
    for (;;) {
        while (is_space(lexer->lookahead) && !lexer->eof(lexer)) advance(lexer);
        if (lexer->lookahead != '{') return;
        advance(lexer);
        if (lexer->lookahead != '$') {
            read_block_comment(lexer, true, scanner->nested_comments);
            continue;
        }
        advance(lexer);
        read_directive(lexer, true, &directive);
        apply_directive(scanner, &directive);
        while (scanner->skip != SKIP_NOTHING && !lexer->eof(lexer)) {
            scan_inactive(scanner, lexer, &directive, false);
            apply_directive(scanner, &directive);
        }
    }
}

static bool is_routine_keyword(const Word *word) {
    return is(word, "procedure") || is(word, "function") || is(word, "constructor") ||
           is(word, "destructor") || is(word, "operator");
}

typedef enum { NOT_NAMED, PLAIN_NAME, QUALIFIED_NAME, RESOLUTION_CLAUSE } RoutineName;

// Reads the name after `procedure` and similar.
static RoutineName scan_routine_name(TSLexer *lexer) {
    if (!is_space(lexer->lookahead)) return NOT_NAMED;
    while (is_space(lexer->lookahead) && !lexer->eof(lexer)) advance(lexer);
    if (lexer->lookahead == '&') advance(lexer);
    if (!is_word_start(lexer->lookahead)) return NOT_NAMED;
    Word word;
    read_word(lexer, &word);
    // Reserved words are not names: `procedure` before `end` is an anonymous routine.
    if (is(&word, "begin") || is(&word, "var") || is(&word, "const") || is(&word, "of") ||
        is(&word, "end") || is(&word, "else") || is(&word, "until") || is(&word, "except") ||
        is(&word, "finally") || is(&word, "then") || is(&word, "do") || is_routine_keyword(&word)) {
        return NOT_NAMED;
    }
    RoutineName result = PLAIN_NAME;
    unsigned depth = 0;
    for (;;) {
        while (is_space(lexer->lookahead) && !lexer->eof(lexer)) advance(lexer);
        int32_t c = lexer->lookahead;
        if (c == '.') {
            if (depth == 0) result = QUALIFIED_NAME;
        } else if (c == '<') {
            depth++;
        } else if (c == '>' && depth > 0) {
            depth--;
        } else if (c == '=' && depth == 0) {
            return RESOLUTION_CLAUSE;
        } else if (!is_word_character(c) && !(depth > 0 && (c == ',' || c == ';' || c == ':'))) {
            return result;
        }
        if (lexer->eof(lexer)) return result;
        advance(lexer);
    }
}

// Decides whether a routine header is followed by a body, with the lexer at a word.
//
// Between the header and its body there can be declarations and nested routines. The routines
// after a header without a body look the same, so when they are not indented this pairs each
// header with a body, until the first one gets its own or turns out to not have it.
static bool has_routine_body(const Scanner *scanner, TSLexer *lexer) {
    Scanner lookahead_scanner = *scanner;
    bool first = true;
    bool after_type_operator = false;
    unsigned headers = 1;
    unsigned block_depth = 0;
    bool indented = true;
    int32_t previous = 0;
    for (unsigned budget = MAX_BODY_LOOKAHEAD; budget > 0;) {
        skip_trivia(&lookahead_scanner, lexer);
        if (lexer->eof(lexer)) return false;
        int32_t c = lexer->lookahead;
        if (is_word_start(c)) {
            bool at_line_start = lexer->get_column(lexer) == 0;
            Word word;
            read_word(lexer, &word);
            budget -= budget > word.length ? (unsigned)word.length : budget;
            // Labels of assembler blocks and escaped identifiers.
            bool is_keyword = previous != '@' && previous != '.' && previous != '&' && previous != '%';
            if (!is_keyword) {
            } else if (block_depth > 0) {
                if (is(&word, "begin") || is(&word, "case") || is(&word, "try") || is(&word, "asm")) {
                    block_depth++;
                } else if (is(&word, "end") && --block_depth == 0) {
                    headers--;
                }
            } else if (is(&word, "begin") || is(&word, "asm")) {
                if (headers == 1 || indented) return true;
                block_depth = 1;
            } else if (is(&word, "implementation") || is(&word, "initialization") || is(&word, "finalization")) {
                return false;
            } else if (is_routine_keyword(&word) && !after_type_operator) {
                RoutineName name = scan_routine_name(lexer);
                if (name == QUALIFIED_NAME) return false;
                if (name == PLAIN_NAME) {
                    headers++;
                    if (at_line_start) indented = false;
                }
            } else if (!first && (is(&word, "forward") || is(&word, "external"))) {
                headers--;
            } else if (first && (is(&word, "end") || is(&word, "uses") || is(&word, "exports") ||
                                 is(&word, "property") || is(&word, "interface"))) {
                return false;
            } else if (first && !is(&word, "var") && !is(&word, "const") && !is(&word, "type") &&
                       !is(&word, "label") && !is(&word, "class") && !is(&word, "threadvar") &&
                       !is(&word, "resourcestring") && !is(&word, "generic")) {
                // An attribute, which is still a part of the header.
                return true;
            }
            after_type_operator = is(&word, "to");
        } else if (first) {
            return true;
        } else {
            advance(lexer);
            budget--;
            if (c == '\'') {
                while (!at_line_end(lexer) && lexer->lookahead != '\'') advance(lexer);
                if (lexer->lookahead == '\'') advance(lexer);
            } else if (c == '/' && lexer->lookahead == '/') {
                while (!at_line_end(lexer)) advance(lexer);
            } else if (c == '(' && lexer->lookahead == '*') {
                advance(lexer);
                read_block_comment(lexer, false, lookahead_scanner.nested_comments);
            }
            after_type_operator = c == ':' || c == '=';
        }
        previous = c;
        first = false;
    }
    return false;
}

// With the lexer after a `<`, tells if it starts a list of generic arguments. Like C#, it is one
// when the text up to the matching `>` could be types and what follows cannot be an operand.
static bool is_generic_argument_list(TSLexer *lexer) {
    unsigned depth = 1;
    bool has_argument = false;
    for (unsigned budget = 1000; budget > 0; budget--) {
        int32_t c = lexer->lookahead;
        if (lexer->eof(lexer)) return false;
        if (is_word_character(c)) {
            Word word;
            read_word(lexer, &word);
            if (is(&word, "and") || is(&word, "or") || is(&word, "then") || is(&word, "do") || is(&word, "not") ||
                is(&word, "xor") || is(&word, "div") || is(&word, "mod") || is(&word, "in") || is(&word, "is")) {
                return false;
            }
            has_argument = true;
            continue;
        }
        if (c == '<') {
            if (!has_argument) return false;
            depth++;
        } else if (c == '>') {
            if (!has_argument) return false;
            depth--;
        } else if (c != ',' && c != '.' && c != '&' && !is_space(c)) {
            return false;
        }
        advance(lexer);
        if (depth == 0) break;
    }
    if (depth != 0) return false;
    while (is_space(lexer->lookahead) && !lexer->eof(lexer)) advance(lexer);
    if (is_word_start(lexer->lookahead)) {
        static const char *const followers[] = {"then", "do", "and", "or", "xor", "of", "else", "end", "to", "in", "is", "as"};
        Word word;
        read_word(lexer, &word);
        for (unsigned i = 0; i < sizeof(followers) / sizeof(followers[0]); i++) {
            if (is(&word, followers[i])) return true;
        }
        return false;
    }
    switch (lexer->lookahead) {
        case '(':
        case ')':
        case '[':
        case ']':
        case '.':
        case ',':
        case ';':
        case ':':
        case '<':
        case '^':
        case '{':
        case '}':
            return true;
        case '=':
            return true;
        default:
            return lexer->eof(lexer);
    }
}

typedef enum { NOT_ROUTINE_ATTRIBUTES, ROUTINE_ATTRIBUTES, EXTERNAL_ATTRIBUTES } RoutineAttributes;

// With the lexer at a `[` after a routine header: it belongs to the header when there is a
// semicolon after the `]`.
static RoutineAttributes scan_routine_attributes(TSLexer *lexer) {
    RoutineAttributes result = ROUTINE_ATTRIBUTES;
    while (!lexer->eof(lexer) && lexer->lookahead != ']') {
        if (lexer->lookahead == '\'') {
            advance(lexer);
            while (!at_line_end(lexer) && lexer->lookahead != '\'') advance(lexer);
            if (lexer->lookahead == '\'') advance(lexer);
        } else if (is_word_start(lexer->lookahead)) {
            Word word;
            read_word(lexer, &word);
            if (is(&word, "external") || is(&word, "weakexternal") || is(&word, "internproc")) {
                result = EXTERNAL_ATTRIBUTES;
            }
        } else {
            advance(lexer);
        }
    }
    if (lexer->eof(lexer)) return NOT_ROUTINE_ATTRIBUTES;
    advance(lexer);
    while (is_space(lexer->lookahead) && !lexer->eof(lexer)) advance(lexer);
    return lexer->lookahead == ';' ? result : NOT_ROUTINE_ATTRIBUTES;
}

// Whether the text at the lexer, which is at a word, can only be after the end of the open blocks.
static bool closes_blocks(TSLexer *lexer) {
    Word word;
    switch (lowercase(lexer->lookahead)) {
        case 'c':
        case 'd':
        case 'e':
        case 'f':
        case 'i':
        case 'o':
        case 'p':
        case 't':
            break;
        default:
            return false;
    }
    read_word(lexer, &word);
    if (is(&word, "implementation") || is(&word, "initialization") || is(&word, "finalization")) return true;
    if (is(&word, "type")) return true;
    if (is(&word, "end")) {
        // The final `end.` belongs to the unit or to the main block.
        while (is_space(lexer->lookahead) && !lexer->eof(lexer)) advance(lexer);
        if (lexer->lookahead != '.') return false;
        advance(lexer);
        return !is_word_character(lexer->lookahead);
    }
    if (is(&word, "class")) {
        while (is_space(lexer->lookahead) && !lexer->eof(lexer)) advance(lexer);
        read_word(lexer, &word);
    }
    if (is_routine_keyword(&word)) return scan_routine_name(lexer) != NOT_NAMED;
    return false;
}

// Whether the text at the lexer, which is at a word, can only be after the end of a class.
static bool closes_class(TSLexer *lexer, bool in_type_section) {
    Word word;
    read_word(lexer, &word);
    if (is(&word, "implementation") || is(&word, "initialization") || is(&word, "finalization") ||
        is(&word, "begin")) {
        return true;
    }
    if (is(&word, "class")) {
        while (is_space(lexer->lookahead) && !lexer->eof(lexer)) advance(lexer);
        read_word(lexer, &word);
    }
    if (is_routine_keyword(&word)) return scan_routine_name(lexer) == QUALIFIED_NAME && lexer->lookahead != '=';
    if (in_type_section) return false;
    // `TNext = class` while the class before it has no `end`.
    while (is_space(lexer->lookahead) && !lexer->eof(lexer)) advance(lexer);
    if (lexer->lookahead != '=') return false;
    advance(lexer);
    while (is_space(lexer->lookahead) && !lexer->eof(lexer)) advance(lexer);
    read_word(lexer, &word);
    return is(&word, "class") || is(&word, "record") || is(&word, "interface") || is(&word, "object") ||
           is(&word, "packed");
}

// Delphi 12: ''' at the end of a line up to the same quotes at the start of another one.
static bool scan_multiline_string(TSLexer *lexer) {
    unsigned quotes = 0;
    while (lexer->lookahead == '\'') {
        advance(lexer);
        quotes++;
    }
    if (quotes < 3 || quotes % 2 == 0 || !at_line_end(lexer)) return false;
    while (!lexer->eof(lexer)) {
        while (is_space(lexer->lookahead)) advance(lexer);
        unsigned closing = 0;
        while (lexer->lookahead == '\'') {
            advance(lexer);
            closing++;
        }
        if (closing >= quotes) {
            lexer->mark_end(lexer);
            return true;
        }
        while (!at_line_end(lexer)) advance(lexer);
    }
    return false;
}

// The words that end the statement or expression before them.
static bool is_terminator(const Word *word) {
    static const char *const words[] = {
        "end", "else", "until", "except", "finally", "then", "do", "of", "to", "downto", "implementation",
        "initialization", "finalization", "uses", "type", "resourcestring", "threadvar",
    };
    for (unsigned i = 0; i < sizeof(words) / sizeof(words[0]); i++) {
        if (is(word, words[i])) return true;
    }
    return false;
}

static bool starts_statement(const Word *word) {
    static const char *const words[] = {
        "begin", "if", "for", "while", "repeat", "with", "try", "case", "raise", "goto", "var", "const",
    };
    for (unsigned i = 0; i < sizeof(words) / sizeof(words[0]); i++) {
        if (is(word, words[i])) return true;
    }
    return false;
}

static bool is_operator_word(const Word *word) {
    return is(word, "and") || is(word, "or") || is(word, "xor") || is(word, "div") || is(word, "mod") ||
           is(word, "in") || is(word, "is") || is(word, "as") || is(word, "shl") || is(word, "shr");
}

// Whether the declaration at the lexer, which is at the `=` or the `:` after its name, is a new
// one. The alternative is that the name is a type on its own line, before a default value.
static bool is_new_declaration(TSLexer *lexer) {
    if (lexer->lookahead == ':') return true;
    if (lexer->lookahead != '=') return false;
    advance(lexer);
    while (is_space(lexer->lookahead) && !lexer->eof(lexer)) advance(lexer);
    int32_t c = lexer->lookahead;
    if (is_word_start(c)) {
        Word value;
        read_word(lexer, &value);
        return !is(&value, "nil") && !is(&value, "true") && !is(&value, "false");
    }
    return c == '(' || c == '^' || lexer->eof(lexer);
}

// Finds out if something that has not been written yet is expected before the next token, which
// starts with `c`. The lexer is at that character, or after it when it is not part of a word.
static bool scan_missing(TSLexer *lexer, const bool *valid_symbols, int32_t c, bool same_line) {
    bool ended = lexer->eof(lexer);
    Word word;
    word.length = 0;
    bool named_routine = false;
    if (!ended && is_word_start(c)) {
        read_word(lexer, &word);
        named_routine = is_routine_keyword(&word) && scan_routine_name(lexer) != NOT_NAMED;
    }
    bool terminated = ended || c == ';' || named_routine || is_terminator(&word);

    if (valid_symbols[MISSING_MEMBER]) {
        lexer->result_symbol = MISSING_MEMBER;
        return terminated || (word.length == 0 && c != '&') || starts_statement(&word) || is_operator_word(&word);
    }
    if (valid_symbols[MISSING_TYPE]) {
        lexer->result_symbol = MISSING_TYPE;
        if (word.length > 0 && !named_routine && (!same_line || is(&word, "const") || is(&word, "type"))) {
            // `array of const` and `= type Integer` against the start of the next section, and
            // `= Integer` against the next declaration.
            bool starts_section = is(&word, "const") || is(&word, "type");
            while (is_space(lexer->lookahead) && !lexer->eof(lexer)) advance(lexer);
            if (starts_section) {
                Word name;
                read_word(lexer, &name);
                if (name.length == 0) return false;
                while (is_space(lexer->lookahead) && !lexer->eof(lexer)) advance(lexer);
            }
            if (starts_section) return lexer->lookahead == '=' || lexer->lookahead == ':';
            if (is_new_declaration(lexer)) return true;
        }
        return terminated || c == ')' || c == ']' || c == ',' || c == '=' || starts_statement(&word);
    }
    if (valid_symbols[MISSING_VALUE]) {
        lexer->result_symbol = MISSING_VALUE;
        // `Target :=` before the assignment of the next line. In a call that is a named argument.
        if (word.length > 0 && !terminated && !same_line && !valid_symbols[MISSING_CLOSE]) {
            while (lexer->lookahead == '.' || is_word_character(lexer->lookahead)) advance(lexer);
            while (is_space(lexer->lookahead) && !lexer->eof(lexer)) advance(lexer);
            if (lexer->lookahead == ':') {
                advance(lexer);
                if (lexer->lookahead == '=') return true;
            }
        }
        return terminated || c == ']' || c == ',' || c == '=' || starts_statement(&word);
    }
    if (valid_symbols[MISSING_OPERAND]) {
        lexer->result_symbol = MISSING_OPERAND;
        return terminated || c == ')' || c == ']' || c == ',' || starts_statement(&word);
    }
    if (valid_symbols[MISSING_STATEMENT]) {
        lexer->result_symbol = MISSING_STATEMENT;
        return terminated;
    }
    if (valid_symbols[MISSING_LAMBDA_BODY]) {
        lexer->result_symbol = MISSING_LAMBDA_BODY;
        // The header may still take arguments, a result type or a calling convention.
        if (c == '(' || c == ':' || c == ';') return false;
        // The body starts with `begin`, or with a local declaration of the routine.
        return terminated || !(is(&word, "begin") || is(&word, "var") || is(&word, "const") ||
                               is(&word, "type") || is(&word, "label") || is(&word, "procedure") ||
                               is(&word, "function") || is(&word, "threadvar") ||
                               is(&word, "resourcestring") || is(&word, "cdecl") ||
                               is(&word, "stdcall") || is(&word, "pascal") ||
                               is(&word, "register") || is(&word, "safecall") ||
                               is(&word, "overload") || is(&word, "inline"));
    }
    if (valid_symbols[MISSING_CLOSE]) {
        lexer->result_symbol = MISSING_CLOSE;
        return terminated || starts_statement(&word) || is_terminator(&word);
    }
    if (valid_symbols[UNFINISHED_HEADER]) {
        lexer->result_symbol = UNFINISHED_HEADER;
        return c != ';' && (terminated || starts_statement(&word));
    }
    if (valid_symbols[UNFINISHED]) {
        lexer->result_symbol = UNFINISHED;
        return c != '=' && c != ':' && c != ',' && c != '<' && c != '.';
    }
    return false;
}

static bool scan_directive_token(Scanner *scanner, TSLexer *lexer, const bool *valid_symbols, bool recovering, bool brace) {
    Directive directive;
    advance(lexer);
    read_directive(lexer, brace, &directive);
    lexer->mark_end(lexer);
    lexer->result_symbol = DIRECTIVE;
    apply_directive(scanner, &directive);
    if (!recovering && valid_symbols[INCLUDED_EXPRESSION] &&
        (directive_name_is(&directive, "i") || directive_name_is(&directive, "include")) &&
        directive.length > directive.name_length && is_space(directive.text[directive.name_length])) {
        // const Version = {$I version.inc};
        bool same_line = true;
        while (is_space(lexer->lookahead) && !lexer->eof(lexer)) {
            if (lexer->lookahead == '\n') same_line = false;
            advance(lexer);
        }
        int32_t c = lexer->lookahead;
        bool starts_operand = is_word_character(c) || c == '\'' || c == '#' || c == '$' || c == '%' || c == '&' ||
                              c == '@' || c == '(' || c == '[' || c == '^';
        if (!same_line || !starts_operand) lexer->result_symbol = INCLUDED_EXPRESSION;
    }
    return true;
}

static bool scan(Scanner *scanner, TSLexer *lexer, const bool *valid_symbols) {
    bool recovering = valid_symbols[ERROR_SENTINEL];

    if (scanner->skip != SKIP_NOTHING && valid_symbols[INACTIVE]) {
        Directive directive;
        if (scan_inactive(scanner, lexer, &directive, true)) {
            lexer->result_symbol = INACTIVE;
            return true;
        }
        if (directive.length == 0) return false;
        lexer->mark_end(lexer);
        lexer->result_symbol = DIRECTIVE;
        apply_directive(scanner, &directive);
        return true;
    }

    // Zero-width tokens go right after the previous token.
    lexer->mark_end(lexer);
    bool same_line = true;
    while (is_space(lexer->lookahead) && !lexer->eof(lexer)) {
        if (lexer->lookahead == '\n') same_line = false;
        lexer->advance(lexer, true);
    }

    if (lexer->eof(lexer)) {
        if (recovering) return false;
        if (scan_missing(lexer, valid_symbols, 0, same_line)) return true;
        if (valid_symbols[NO_BODY]) {
            lexer->result_symbol = NO_BODY;
            return true;
        }
        if (valid_symbols[MISSING_END]) {
            lexer->result_symbol = MISSING_END;
            return true;
        }
        if (valid_symbols[MISSING_CLASS_END]) {
            lexer->result_symbol = MISSING_CLASS_END;
            return true;
        }
        return false;
    }

    int32_t c = lexer->lookahead;
    if (c == '{') {
        advance(lexer);
        if (lexer->lookahead == '$') return scan_directive_token(scanner, lexer, valid_symbols, recovering, true);
        read_block_comment(lexer, true, scanner->nested_comments);
        lexer->mark_end(lexer);
        lexer->result_symbol = BLOCK_COMMENT;
        return true;
    }
    if (c == '(') {
        advance(lexer);
        if (lexer->lookahead == '*') {
            advance(lexer);
            if (lexer->lookahead == '$') return scan_directive_token(scanner, lexer, valid_symbols, recovering, false);
            read_block_comment(lexer, false, scanner->nested_comments);
            lexer->mark_end(lexer);
            lexer->result_symbol = BLOCK_COMMENT;
            return true;
        }
    } else if (c == '/') {
        advance(lexer);
        if (lexer->lookahead == '/') {
            while (!at_line_end(lexer)) advance(lexer);
            lexer->mark_end(lexer);
            lexer->result_symbol = LINE_COMMENT;
            return true;
        }
    }
    if (recovering) return false;

    if (valid_symbols[TRAILING_TEXT]) {
        while (!lexer->eof(lexer)) advance(lexer);
        lexer->mark_end(lexer);
        lexer->result_symbol = TRAILING_TEXT;
        return true;
    }
    if (c == '\'') {
        if (!valid_symbols[MULTILINE_STRING] || !scan_multiline_string(lexer)) return false;
        lexer->result_symbol = MULTILINE_STRING;
        return true;
    }
    if (c == '<') {
        if (!valid_symbols[GENERIC_OPEN]) return false;
        advance(lexer);
        lexer->mark_end(lexer);
        lexer->result_symbol = GENERIC_OPEN;
        return is_generic_argument_list(lexer);
    }
    if (c == '[') {
        if (valid_symbols[ROUTINE_ATTRIBUTES_OPEN] || valid_symbols[EXTERNAL_ATTRIBUTES_OPEN]) {
            RoutineAttributes attributes = scan_routine_attributes(lexer);
            if (attributes != NOT_ROUTINE_ATTRIBUTES) {
                lexer->result_symbol = attributes == EXTERNAL_ATTRIBUTES && valid_symbols[EXTERNAL_ATTRIBUTES_OPEN]
                                           ? EXTERNAL_ATTRIBUTES_OPEN
                                           : ROUTINE_ATTRIBUTES_OPEN;
                return true;
            }
        }
        if (!valid_symbols[NO_BODY]) return false;
        lexer->result_symbol = NO_BODY;
        return true;
    }
    if (valid_symbols[MISSING_MEMBER] || valid_symbols[MISSING_TYPE] || valid_symbols[MISSING_VALUE] ||
        valid_symbols[MISSING_OPERAND] || valid_symbols[MISSING_STATEMENT] ||
        valid_symbols[MISSING_LAMBDA_BODY] || valid_symbols[MISSING_CLOSE] ||
        valid_symbols[UNFINISHED] || valid_symbols[UNFINISHED_HEADER]) {
        return scan_missing(lexer, valid_symbols, c, same_line);
    }
    if (is_word_start(c)) {
        if (valid_symbols[PUBLIC_LINKAGE] && lowercase(c) == 'p') {
            Word word;
            read_word(lexer, &word);
            if (is(&word, "public")) {
                lexer->mark_end(lexer);
                while (is_space(lexer->lookahead) && !lexer->eof(lexer)) advance(lexer);
                if (lexer->lookahead != ';') {
                    read_word(lexer, &word);
                    if (!is(&word, "name")) return false;
                }
                lexer->result_symbol = PUBLIC_LINKAGE;
                return true;
            }
            // The other words that matter here are not in the places that have a linkage, except
            // for routines, which end a class.
            if (!valid_symbols[MISSING_CLASS_END] || !is_routine_keyword(&word)) return false;
            lexer->result_symbol = MISSING_CLASS_END;
            return scan_routine_name(lexer) == QUALIFIED_NAME && lexer->lookahead != '=';
        }
        if (valid_symbols[NO_BODY]) {
            if (has_routine_body(scanner, lexer)) return false;
            lexer->result_symbol = NO_BODY;
            return true;
        }
        if (valid_symbols[MISSING_END]) {
            if (!closes_blocks(lexer)) return false;
            lexer->result_symbol = MISSING_END;
            return true;
        }
        if (valid_symbols[MISSING_CLASS_END]) {
            if (!closes_class(lexer, valid_symbols[TYPE_SECTION_MARKER])) return false;
            lexer->result_symbol = MISSING_CLASS_END;
            return true;
        }
    }
    return false;
}

void *tree_sitter_pascal_external_scanner_create(void) { return ts_calloc(1, sizeof(Scanner)); }

void tree_sitter_pascal_external_scanner_destroy(void *payload) { ts_free(payload); }

unsigned tree_sitter_pascal_external_scanner_serialize(void *payload, char *buffer) {
    const Scanner *scanner = payload;
    // Most files start without directives, whose state is the empty one.
    if (scanner->skip == 0 && scanner->nested_comments == 0 && scanner->symbol_count == 0) return 0;
    buffer[0] = (char)scanner->skip;
    buffer[1] = (char)scanner->nested_comments;
    unsigned size = scanner->symbol_count * sizeof(uint16_t);
    memcpy(buffer + 2, scanner->symbols, size);
    return size + 2;
}

void tree_sitter_pascal_external_scanner_deserialize(void *payload, const char *buffer, unsigned length) {
    Scanner *scanner = payload;
    scanner->skip = SKIP_NOTHING;
    scanner->nested_comments = 0;
    scanner->symbol_count = 0;
    if (length < 2) return;
    scanner->skip = (uint8_t)buffer[0];
    scanner->nested_comments = (uint8_t)buffer[1];
    scanner->symbol_count = (uint16_t)((length - 2) / sizeof(uint16_t));
    memcpy(scanner->symbols, buffer + 2, scanner->symbol_count * sizeof(uint16_t));
}

bool tree_sitter_pascal_external_scanner_scan(void *payload, TSLexer *lexer, const bool *valid_symbols) {
    return scan(payload, lexer, valid_symbols);
}
