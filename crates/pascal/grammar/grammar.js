/**
 * Object Pascal (Free Pascal, Lazarus, Delphi) grammar for the editor.
 *
 * Derived from tree-sitter-pascal by Philip Zander (MIT, see LICENSE). Differences with the
 * original and the reasons for them are described in README.md.
 */

const RELATIONAL = 1;
const ADDITIVE = 2;
const MULTIPLICATIVE = 3;
const PREFIX = 4;
const POSTFIX = 5;

// A list whose separators may be missing or doubled: conditional directives often leave a
// comma behind when one of the branches is skipped.
const looseList = (rule, separator = ',') => repeat1(choice(rule, separator));

const separated = (rule, separator = ',') => seq(rule, repeat(seq(separator, rule)));

const caseInsensitive = word => new RegExp(word, 'i');

// Words that can never be identifiers. Having them reserved keeps a half typed `Foo.` from
// swallowing the `end` on the next line.
const RESERVED = [
	'And', 'Array', 'As', 'Asm', 'Begin', 'Case', 'Class', 'Const', 'Constructor', 'Destructor',
	'DispInterface', 'Div', 'Do', 'Downto', 'Else', 'End', 'Except', 'File', 'Finalization',
	'Finally', 'For', 'Function', 'Goto', 'If', 'Implementation', 'In', 'Inherited', 'Label', 'Exports',
	'Initialization', 'Interface', 'Is', 'Mod', 'Nil', 'Not', 'Of', 'Or', 'Packed',
	'Procedure', 'Program', 'Property', 'Raise', 'Record', 'Repeat', 'Resourcestring', 'Set', 'Shl',
	'Shr', 'String', 'Then', 'Threadvar', 'To', 'Try', 'Type', 'Until', 'Uses', 'Var', 'While',
	'With', 'Xor',
];

const KEYWORDS = [
	...RESERVED,
	'Program', 'Library', 'Unit', 'Package', 'Requires', 'Contains',
	'Label', 'Exports', 'Constref', 'Out', 'Operator',
	'Absolute', 'Read', 'Write', 'Readonly', 'Writeonly', 'Implements', 'Default', 'Nodefault',
	'Stored', 'Index', 'DispId',
	'Object', 'Objcclass', 'Objccategory', 'Objcprotocol', 'Cppclass', 'Helper', 'Bitpacked',
	'Generic', 'Specialize', 'Reference', 'Nested', 'Align',
	'On', 'Otherwise',
	'Published', 'Public', 'Protected', 'Private', 'Strict', 'Required', 'Optional',
	'Forward', 'External', 'Weakexternal', 'Delayed', 'Name', 'Abstract', 'Sealed', 'Cvar', 'Export', 'Location',
	'Deprecated', 'Platform', 'Experimental', 'Unimplemented',
	'True', 'False',
];

const keywordRules = Object.fromEntries(
	[...new Set(KEYWORDS)].map(word => [`k${word}`, _ => caseInsensitive(word.toLowerCase())])
);

module.exports = grammar({
	name: 'pascal',

	externals: $ => [
		$.pp,
		$.ppInactive,
		$._includedExpression,
		$.lineComment,
		$.blockComment,
		$._multilineString,
		// The `<` of a generic argument list, told apart from "less than" by looking ahead.
		$._genericOpen,
		// Zero-width: the next `[` starts attributes of the routine header before it, as in
		// `[public, alias: 'X'];`, and not those of the next declaration.
		$._routineAttributesOpen,
		// The same for `[external name 'X'];`, after which there is no body.
		$._externalAttributesOpen,
		// The `public` of `public name 'X'`, told apart from the start of a class section.
		$._publicLinkage,
		// Zero-width: the routine header before it has no body.
		$._noBody,
		// Zero-width: the `end` of a statement block or of a class is missing.
		$._missingEnd,
		$._missingClassEnd,
		// Zero-width stand-ins for what is not written yet. They keep the tree of the rest of the
		// file whole, which the generic error recovery often does not.
		$._missingMember,
		$._missingType,
		$._missingValue,
		$._missingOperand,
		$._missingStatement,
		// Zero-width: an anonymous routine whose `begin` is not written yet.
		$._missingLambdaBody,
		$._missingClose,
		// Zero-width: a declaration stops after its name, or there is no semicolon after a routine header or
		// colon after a case label.
		$._unfinished,
		$._unfinishedHeader,
		// Never produced; tells the scanner that a declaration `Name = ...` may follow.
		$._typeSectionMarker,
		// Whatever follows the final `end.`, which compilers ignore.
		$._trailingText,
		// Never used, so it is only valid during error recovery.
		$._errorSentinel,
	],

	extras: $ => [/\s+/, /\uFEFF/, $.lineComment, $.blockComment, $.pp, $.ppInactive],

	word: $ => $.identifier,

	reserved: {
		global: $ => RESERVED.map(word => $[`k${word}`]),
		assembler: $ => [$.kEnd],
	},

	// For the queries, where a list of alternatives has a cost for every open node.
	supertypes: $ => [$._simpleStatement, $._compoundStatement, $._member],

	inline: $ => [$._type, $._parameterType, $._anyType],

	conflicts: $ => [
		// `Unit.TType` and `Unit.First..Unit.Last`.
		[$._typeName, $._rangeBound],
		// `Name = record` without its section, against the statement `Name = Value`.
		[$._fragmentType, $._ref],
	],

	rules: {
		root: $ => optional(choice($.program, $.library, $.package, $.unit, $._fragment)),

		_moduleEnd: $ => seq($.kEndDot, optional(alias($._trailingText, $.blockComment))),

		// MODULES --------------------------------------------------------------

		program: $ => seq(
			$.kProgram, $.moduleName,
			optional(seq('(', looseList($.identifier), ')')),
			repeat($._hint),
			';',
			repeat($._definition),
			optional(seq($._mainBlock, $._moduleEnd)),
		),

		library: $ => seq(
			$.kLibrary, $.moduleName, repeat($._hint), ';',
			repeat($._definition),
			optional(seq(choice($._mainBlock, $.kEnd), $._moduleEnd)),
		),

		package: $ => seq(
			$.kPackage, $.moduleName, ';',
			repeat(choice($.declRequires, $.declContains)),
			$.kEnd, $._moduleEnd,
		),
		declRequires: $ => seq($.kRequires, looseList($.moduleName), ';'),
		declContains: $ => seq($.kContains, looseList($._usedUnit), ';'),

		unit: $ => seq(
			$.kUnit, $.moduleName, repeat($._hint), ';',
			optional($.interface),
			optional($.implementation),
			repeat(choice($.initialization, $.finalization)),
			optional(seq(optional($.kEnd), $._moduleEnd)),
		),

		interface: $ => prec.right(seq($.kInterface, repeat($._declaration))),
		implementation: $ => prec.right(seq(
			$.kImplementation, repeat($._definition), optional($._mainBlock),
		)),
		initialization: $ => prec.right(seq($.kInitialization, optional($._statements))),
		finalization: $ => prec.right(seq($.kFinalization, optional($._statements))),

		_mainBlock: $ => alias($.strayBlock, $.block),

		moduleName: $ => prec.right(separated($.identifier, $.kDot)),

		// Include files and the branches skipped by the preprocessor hold any part of a unit.
		_fragment: $ => repeat1(choice(
			$._definition,
			$.interface,
			$.implementation,
			$.initialization,
			$.finalization,
			$._fragmentStatement,
			alias($.fragmentType, $.declType),
			alias($.fragmentField, $.declField),
			alias($.fragmentVisibility, $.visibility),
			$._mainBlock,
			$.kEnd,
			$.kEndDot,
			',', ')', ';',
		)),
		// Declarations whose section is in the including file. The ones that look like an
		// expression or like a label and a statement are left as that.
		fragmentType: $ => seq(repeat($._attributes), optional($.kGeneric), $._fragmentType),
		_fragmentType: $ => prec.right(seq(
			field('name', $.identifier),
			$.kEq,
			field('type', choice($.declClass, $.declIntf, $.declHelper, $._fragmentTypeExpression)),
			repeat($._hint),
			optional(seq(';', repeat($._callingConvention))),
		)),
		fragmentField: $ => prec.right(1, seq(
			field('name', $.identifier),
			':',
			field('type', $._fragmentTypeExpression),
			repeat($._variableModifier),
			optional(seq(';', repeat($._callingConvention))),
		)),
		_fragmentTypeExpression: $ => choice(
			$.declMetaClass, $.declSet, $.declArray, $.declFile, $.declProcRef,
			alias($.declRecord, $.declClass),
			alias($.pointerType, $.typeref),
		),
		pointerType: $ => $.typerefPtr,
		_fragmentStatement: $ => prec.right(choice(
			$._simpleStatement,
			$._structuredStatement,
			$.label,
		)),

		// STATEMENTS -----------------------------------------------------------

		// Semicolons are not required, which keeps the tree whole while a line is being typed.
		_statements: $ => prec.right(repeat1(choice($._statement, $.varDef, $.label, ';'))),

		_statement: $ => choice($._simpleStatement, $._structuredStatement, $.block),

		_body: $ => choice($._statement, $._missingStatement),

		_simpleStatement: $ => choice(
			$.assignment, $.statement, $.raise, $.goto,
		),
		_structuredStatement: $ => choice($.if, $._compoundStatement),
		_compoundStatement: $ => choice(
			$.while, $.repeat, $.for, $.foreach, $.try, $.case, $.with, $.asm,
		),

		statement: $ => $._expr,

		assignment: $ => prec.right(seq(
			field('lhs', choice($._ref, $.exprUnary)),
			field('operator', choice(
				$.kAssign, $.kAssignAdd, $.kAssignSub, $.kAssignMul, $.kAssignDiv,
			)),
			field('rhs', $._value),
		)),

		varDef: $ => prec.right(seq(
			choice($.kVar, $.kConst),
			field('name', separated($.identifier)),
			optional(seq(':', field('type', $._anyType))),
			optional(seq(choice($.kAssign, $.kEq), field('value', $._initializer))),
		)),

		label: $ => seq(choice($.identifier, $.literalNumber), ':'),

		if: $ => prec.right(seq(
			$.kIf, field('condition', $._condition), $.kThen,
			field('then', $._body),
			optional(seq($.kElse, field('else', $._body))),
		)),

		while: $ => prec.right(seq(
			$.kWhile, field('condition', $._condition), $.kDo, field('body', $._body),
		)),

		repeat: $ => seq(
			$.kRepeat, field('body', optional($.statements)),
			$.kUntil, field('condition', $._condition),
		),

		for: $ => prec.right(seq(
			$.kFor,
			field('start', choice($.assignment, $.varDef)),
			choice($.kTo, $.kDownto),
			field('end', $._condition),
			$.kDo,
			field('body', $._body),
		)),

		foreach: $ => prec.right(seq(
			$.kFor,
			field('iterator', choice($._ref, $.varDef)),
			$.kIn,
			field('iterable', $._condition),
			$.kDo,
			field('body', $._body),
		)),

		with: $ => prec.right(seq(
			$.kWith, separated(field('entity', $._expr)), $.kDo,
			field('body', $._body),
		)),

		try: $ => seq(
			$.kTry, field('try', optional($.statements)),
			// Only missing while the statement is being typed.
			optional(choice(
				seq($.kExcept, optional(field('except', choice(
					$.statements,
					$._exceptionHandlers,
				)))),
				seq($.kFinally, field('finally', optional($.statements))),
			)),
			$._end,
		),
		_exceptionHandlers: $ => seq(
			$.exceptionHandler,
			repeat(choice($.exceptionHandler, ';')),
			optional($.exceptionElse),
		),
		exceptionHandler: $ => prec.right(seq(
			$.kOn,
			optional(seq(field('variable', $.identifier), ':')),
			field('exception', $.typeref),
			$.kDo,
			field('body', $._body),
		)),
		exceptionElse: $ => seq($.kElse, optional($._statements)),

		case: $ => seq(
			$.kCase, field('selector', $._condition), $.kOf,
			repeat(choice($.caseCase, ';')),
			optional($.caseElse),
			$._end,
		),
		caseCase: $ => prec.right(choice(
			seq(field('label', $.caseLabel), field('body', $._body)),
			seq(field('label', alias($.unfinishedCaseLabel, $.caseLabel)), $._unfinishedHeader),
		)),
		unfinishedCaseLabel: $ => $._expr,
		caseLabel: $ => seq(separated(choice($._expr, $.range)), ':'),
		caseElse: $ => seq(choice($.kElse, $.kOtherwise), optional($._statements)),

		block: $ => seq($.kBegin, optional($._statements), $._end),

		// Never closed by the scanner, which allows telling the final `end.` from the `end`
		// of a block that was left open.
		strayBlock: $ => seq($.kBegin, optional($._statements), $.kEnd),

		statements: $ => $._statements,

		_end: $ => choice($.kEnd, $._missingEnd),

		raise: $ => prec.right(seq(
			$.kRaise,
			choice(
				seq(field('exception', $._expr), optional(seq($.kRaiseAt, separated($._expr)))),
				$._missingValue,
			),
		)),

		goto: $ => seq($.kGoto, choice($.identifier, $.literalNumber)),

		asm: $ => prec.right(seq(
			$.kAsm, optional($.asmBody), $._end,
			optional(seq('[', looseList($.literalString), ']')),
		)),

		asmBody: $ => repeat1(choice(
			reserved('assembler', $.identifier),
			alias($._asmLabel, $.identifier),
			alias($._asmString, $.literalString),
			alias($._asmNumber, $.literalNumber),
			$._asmPunctuation,
		)),
		_asmLabel: _ => token(prec(1, /[@.%]+[a-zA-Z_][@.$\w]*|[@.%$&]+/)),
		_asmString: _ => token(/'[^'\r\n]*'?|"[^"\r\n]*"?/),
		_asmNumber: _ => token(/[$%&]?[0-9][0-9a-zA-Z_]*/),
		_asmPunctuation: _ => token(/[^\s\w@.%$&'"{]/),

		// EXPRESSIONS ----------------------------------------------------------

		_expr: $ => choice($._ref, $.exprBinary, $.exprUnary),
		// Anonymous routines are not operands, which avoids a copy of their states for every place
		// that has an expression.
		_value: $ => choice($._expr, $.lambda, $._included, $._missingValue),
		_condition: $ => choice($._expr, $._missingValue),
		// Not a part of `_expr`: at the start of a statement or of a file the directive is just an
		// extra.
		_included: $ => alias($._includedExpression, $.pp),

		_ref: $ => choice(
			$.identifier,
			$._literal,
			$.kString,
			$.kFile,
			$.inherited,
			$.exprDot,
			$.exprDeref,
			$.exprSubscript,
			$.exprCall,
			$.exprTpl,
			$.exprParens,
			$.exprBrackets,
		),

		inherited: $ => prec.right(seq($.kInherited, optional($.identifier))),

		// `Foo.` is what most edits look like for a moment.
		exprDot: $ => prec.left(POSTFIX, seq(
			field('lhs', $._ref), field('operator', $.kDot),
			choice(
				seq(optional($.kSpecialize), field('rhs', $.identifier)),
				$._missingMember,
			),
		)),
		exprDeref: $ => prec.left(POSTFIX, seq(field('operand', $._ref), field('operator', $.kHat))),
		exprSubscript: $ => prec.left(POSTFIX, seq(
			field('entity', $._ref), '[', field('args', optional(alias($.subscriptArgs, $.exprArgs))), ']',
		)),
		exprCall: $ => prec.left(POSTFIX, seq(
			field('entity', $._ref), '(', field('args', optional($.exprArgs)), $._closeParenthesis,
		)),
		exprTpl: $ => prec.left(POSTFIX, seq(
			$._genericHead, field('args', $.typerefArgs), $.kGt,
		)),
		_genericHead: $ => prec.left(POSTFIX, choice(
			seq(field('entity', $._ref), alias($._genericOpen, $.kLt)),
			seq(
				$.kSpecialize,
				field('entity', separated($.identifier, $.kDot)),
				choice(alias($._genericOpen, $.kLt), $.kLt),
			),
		)),
		exprParens: $ => prec.left(POSTFIX, seq('(', $._value, $._closeParenthesis)),
		_closeParenthesis: $ => choice(')', $._missingClose),
		exprBrackets: $ => seq('[', optional($._exprList), ']'),

		// OLE calls may omit arguments: `Documents.Open(Name, , True)`.
		exprArgs: $ => choice(
			seq($._exprArg, repeat(seq(',', optional($._exprArg)))),
			repeat1(seq(',', optional($._exprArg))),
		),
		subscriptArgs: $ => separated(choice(
			$._expr,
			$.range,
			// Turbo Pascal: Mem[Segment:Offset]
			seq($._expr, ':', $._expr),
		)),
		_exprArg: $ => choice(
			$._value,
			seq($._expr, choice($.legacyFormat, seq($.kAssign, $._expr))),
		),
		legacyFormat: $ => repeat1(seq(':', $._expr)),

		_exprList: $ => looseList(choice($._expr, $.range, $._attributeArguments, $._included)),
		// FPC: [public, alias: 'FOO', external name 'BAR']
		_attributeArguments: $ => prec.right(1, seq($.identifier, choice(
			seq(':', $._expr),
			$.literalString,
			seq(optional($.literalString), $.kName, $._expr),
		))),
		range: $ => seq(field('from', $._expr), $.kRange, field('to', $._expr)),

		exprBinary: $ => choice(
			prec.left(RELATIONAL, seq(
				field('lhs', $._expr),
				field('operator', choice(
					$.kLt, $.kEq, $.kNeq, $.kGt, $.kLte, $.kGte, $.kIn, $.kIs,
					alias(seq($.kNot, $.kIn), $.kNotIn),
					alias(seq($.kIs, $.kNot), $.kIsNot),
				)),
				field('rhs', choice($._expr, $._missingOperand)),
			)),
			prec.left(ADDITIVE, seq(
				field('lhs', $._expr),
				field('operator', choice($.kAdd, $.kSub, $.kOr, $.kXor, $.kSymmetricDifference)),
				field('rhs', choice($._expr, $._included, $._missingOperand)),
			)),
			prec.left(MULTIPLICATIVE, seq(
				field('lhs', $._expr),
				field('operator', choice(
					$.kMul, $.kFdiv, $.kDiv, $.kMod, $.kAnd, $.kShl, $.kShr, $.kAs, $.kPower,
					alias('<<', $.kShl), alias('>>', $.kShr),
				)),
				field('rhs', choice($._expr, $._missingOperand)),
			)),
		),

		exprUnary: $ => prec.right(PREFIX, seq(
			field('operator', choice($.kNot, $.kAdd, $.kSub, $.kAt)),
			field('operand', $._expr),
		)),

		lambda: $ => seq(
			$._lambdaHeader,
			field('local', repeat($._localDefinition)),
			field('body', choice($.block, $._missingLambdaBody)),
		),
		_lambdaHeader: $ => seq(
			choice($.kProcedure, $.kFunction),
			field('args', optional($.declArgs)),
			optional(seq(':', field('type', $.typeref))),
			repeat(choice($.kCallingConvention, ';')),
		),

		// LITERALS -------------------------------------------------------------

		_literal: $ => choice(
			$.literalString,
			$.literalNumber,
			$.kNil, $.kTrue, $.kFalse,
		),
		literalString: $ => prec.right(choice(
			seq(
				choice($._quotedString, $.literalChar, alias($._controlCharacter, $.literalChar)),
				repeat(choice($._quotedString, $.literalChar, alias($._controlCharacter, $.literalChar))),
			),
			$._multilineString,
		)),
		// Without the closing quote the string ends with the line.
		_quotedString: _ => token(choice(/'[^'\r\n]*'?/, /`[^`]*`/)),
		literalChar: _ => token(/#([0-9][0-9_]*|\$[0-9a-fA-F]+|%[01]+|&[0-7]+)/),
		_controlCharacter: _ => token(/\^[a-zA-Z]/),
		literalNumber: _ => token(choice(
			/[0-9][0-9_]*(\.[0-9][0-9_]*)?([eE][-+]?[0-9]+)?/,
			/\$[0-9a-fA-F_]+/,
			/%[01_]+/,
			/&[0-7]+/,
		)),

		// TYPES ----------------------------------------------------------------

		_type: $ => choice(
			$.typeref, $.declArray, $.declString,
			$._missingType,
			$.declMetaClass,
			$.declEnum,
			$.declSet,
			$.declFile,
			$._included,
			alias($.typeRange, $.range),
			alias($.declRecord, $.declClass),
		),
		_parameterType: $ => choice(
			$.typeref, $.declArray, $.declString, $.declProcRef, $._missingType,
		),
		_anyType: $ => choice($._type, $.declProcRef),

		typeref: $ => prec.right(seq(optional($.kSpecialize), $._typeName)),

		_typeName: $ => choice(
			$.identifier,
			$.kString,
			$.kFile,
			$.typerefDot,
			$.typerefTpl,
			$.typerefPtr,
		),
		typerefDot: $ => prec.left(seq($._typeName, $.kDot, $.identifier)),
		typerefTpl: $ => prec.left(seq(
			field('entity', $._typeName), $.kLt, field('args', $.typerefArgs), $.kGt,
		)),
		typerefPtr: $ => prec.right(seq($.kHat, $.typeref)),
		typerefArgs: $ => looseList(choice($.typeref, $.literalNumber)),

		// Bounds of subrange types. They repeat a part of the expressions because `=`, `<` and
		// `;` after a type mean something else.
		typeRange: $ => seq(field('from', $._rangeBound), $.kRange, field('to', $._rangeBoundOperand)),
		_rangeBound: $ => choice(
			$.identifier,
			$.literalNumber,
			alias($.boundString, $.literalString),
			alias($.boundDot, $.exprDot),
			alias($.boundCall, $.exprCall),
			alias($.boundUnary, $.exprUnary),
			alias($.boundBinary, $.exprBinary),
		),
		boundString: $ => choice($._quotedString, $.literalChar),
		boundDot: $ => prec.left(POSTFIX, seq($._rangeBound, $.kDot, $.identifier)),
		boundCall: $ => prec.left(POSTFIX, seq(
			field('entity', $._rangeBound), '(', field('args', optional($.exprArgs)), ')',
		)),
		_rangeBoundOperand: $ => choice(
			$._rangeBound,
			alias($.boundParens, $.exprParens),
			alias($.boundParensBinary, $.exprBinary),
		),
		boundParensBinary: $ => prec.left(ADDITIVE, seq(
			alias($.boundParens, $.exprParens),
			choice($.kAdd, $.kSub, $.kMul, $.kDiv, $.kShl, $.kShr),
			$._rangeBoundOperand,
		)),
		boundParens: $ => seq('(', $._expr, ')'),
		boundUnary: $ => prec.right(PREFIX, seq(choice($.kAdd, $.kSub), $._rangeBound)),
		boundBinary: $ => choice(
			prec.left(ADDITIVE, seq(
				$._rangeBound, choice($.kAdd, $.kSub, $.kOr), $._rangeBoundOperand,
			)),
			prec.left(MULTIPLICATIVE, seq(
				$._rangeBound,
				choice($.kMul, $.kDiv, $.kMod, $.kShl, $.kShr, $.kAnd),
				$._rangeBoundOperand,
			)),
		),

		declEnum: $ => seq('(', repeat(choice($.declEnumValue, ',')), ')'),
		declEnumValue: $ => seq(
			field('name', $.identifier),
			optional(seq(choice($.kEq, $.kAssign), field('value', $._expr))),
			repeat($._hint),
		),
		declSet: $ => seq(optional($._packed), $._set),
		_set: $ => seq($.kSet, $.kOf, $._type),
		declArray: $ => seq(optional($._packed), $._array),
		_array: $ => seq(
			$.kArray,
			optional(seq('[', optional($._exprList), ']')),
			$.kOf,
			choice($._anyType, $.kConst),
		),
		declFile: $ => seq(optional($._packed), $._file),
		_file: $ => seq($.kFile, $.kOf, $._type),
		declString: $ => prec(1, seq(choice($.kString, $.identifier), '[', $._expr, ']')),
		declMetaClass: $ => seq($.kClass, $.kOf, $.typeref),
		declProcRef: $ => prec.right(seq(
			optional(seq($.kReference, $.kTo)),
			choice($.kProcedure, $.kFunction),
			repeat($._signaturePart),
		)),
		_signaturePart: $ => choice(
			field('args', $.declArgs),
			seq(':', field('type', $.typeref)),
			seq($.kOf, $.kObject),
			seq($.kIs, $.kNested),
			$.kCallingConvention,
		),

		_packed: $ => choice($.kPacked, $.kBitpacked),

		// GENERIC DECLARATIONS -------------------------------------------------

		_genericName: $ => choice($.identifier, $.genericDot, $.genericTpl),
		genericDot: $ => prec.left(seq(
			field('lhs', $._genericName), field('operator', $.kDot), field('rhs', $.identifier),
		)),
		genericTpl: $ => prec.left(seq(
			field('entity', $._genericName),
			$.kLt, field('args', $.genericArgs), $.kGt,
		)),
		genericArgs: $ => separated($.genericArg, ';'),
		genericArg: $ => seq(
			optional(choice($.kConst, $.kIn, $.kOut)),
			field('name', separated($.identifier)),
			optional(seq(':', field('type', separated(choice(
				$.typeref, $.kClass, $.kRecord, $.kConstructor, $.kInterface, $.kObject,
			))))),
		),

		// DECLARATIONS ---------------------------------------------------------

		_definition: $ => choice(
			$._localDefinition,
			$.declUses,
			$.declExports,
			$.declProp,
			prec(1, seq(alias($.strayBlock, $.block), ';')),
		),

		_localDefinition: $ => choice(
			$.declTypes, $.declVars, $.declConsts, $.declLabels,
			$.defProc,
			seq($.declProc, $._noBody),
			alias($.declProcExternal, $.declProc),
		),

		defProc: $ => prec.right(seq(
			field('header', $.declProc),
			field('local', repeat($._localDefinition)),
			field('body', choice($.block, $.asm)),
			optional(';'),
		)),

		_declaration: $ => choice(
			$.declTypes, $.declVars, $.declConsts, $.declLabels, $.declUses, $.declExports, $.declProp,
			$.declProc,
			alias($.declProcExternal, $.declProc),
		),

		_member: $ => choice(
			$.declTypes, $.declVars, $.declConsts, $.declProc, $.declProp,
		),

		declUses: $ => prec.right(seq(
			$.kUses, repeat(choice($._usedUnit, ',')), optional(';'),
		)),
		_usedUnit: $ => seq($.moduleName, optional(seq($.kIn, field('path', $.literalString)))),

		declExports: $ => seq($.kExports, repeat(choice($.declExport, ',')), ';'),
		declExport: $ => seq(
			separated($.identifier, $.kDot), optional($.declArgs),
			repeat($._linkName),
		),

		declLabels: $ => seq($.kLabel, separated($.declLabel), ';'),
		declLabel: $ => field('name', choice($.identifier, $.literalNumber)),

		declTypes: $ => prec.right(seq(
			$.kType, repeat(choice($.declType, ';')), optional($._typeSectionMarker),
		)),
		declVars: $ => prec.right(seq(
			optional($.kClass), choice($.kVar, $.kThreadvar), repeat($.declVar),
		)),
		declConsts: $ => prec.right(seq(
			optional($.kClass), choice($.kConst, $.kResourcestring), repeat($.declConst),
		)),

		declType: $ => seq(repeat($._attributes), optional($.kGeneric), $._typeDefinition),
		_unfinishedName: $ => prec.right(seq(
			field('name', $.identifier), $._unfinished, optional(';'),
		)),
		_typeDefinition: $ => choice($._unfinishedName, prec.right(seq(
			field('name', $._genericName),
			$.kEq,
			field('type', choice(
				seq($.kType, $._anyType),
				// type AnsiString(CP_UTF8)
				seq($.kType, $.typeref, '(', choice($.identifier, $.literalNumber), ')'),
				$._anyType,
				$.declClass, $.declIntf, $.declHelper,
			)),
			repeat($._hint),
			optional(seq(';', repeat(choice(
				$._callingConvention, prec.right(seq($._hint, optional(';'))),
			)))),
		))),

		declVar: $ => seq(repeat($._attributes), $._variable),
		_variable: $ => choice($._unfinishedName, prec.right(seq(
			field('name', separated($.identifier)),
			':',
			choice(
				seq(
					field('type', $._type),
					repeat($._variableModifier),
					optional(seq(';', repeat($._variableLinkage))),
				),
				// The calling convention of routine types can be after the semicolon.
				seq(
					field('type', $.declProcRef),
					repeat($._variableModifier),
					optional(seq(';', repeat(choice(
						$._callingConvention,
						$._lateInitializer,
						$._variableLinkage,
					)))),
				),
			),
		))),
		_callingConvention: $ => prec.right(seq($.kCallingConvention, optional(';'))),
		_lateInitializer: $ => prec.right(seq(
			$.kEq, field('defaultValue', $._initializer), optional(';'),
		)),
		_variableModifier: $ => choice(
			$._hint,
			seq($.kAbsolute, $._expr, optional(seq(':', $._expr))),
			seq($.kEq, field('defaultValue', $._initializer)),
			alias($.variableLinkage, $.procAttribute),
		),
		_variableLinkage: $ => prec.right(seq(alias($.variableLinkage, $.procAttribute), optional(';'))),
		variableLinkage: $ => prec.right(choice(
			$.kCvar,
			seq(choice(alias($._publicLinkage, $.kPublic), $.kExport), optional($._linkName)),
			seq(
				choice($.kExternal, $.kWeakexternal),
				optional($._linkOperand),
				optional($._linkName),
			),
		)),
		_linkName: $ => seq(choice($.kName, $.kIndex), $._linkOperand),
		_linkOperand: $ => prec.right(separated(
			choice($.literalString, $.literalNumber, $.identifier), $.kAdd,
		)),

		declConst: $ => seq(repeat($._attributes), $._constant),
		_constant: $ => choice($._unfinishedName, prec.right(seq(
			field('name', $.identifier),
			optional(seq(':', field('type', $._anyType))),
			$.kEq, field('defaultValue', $._initializer),
			repeat($._hint),
			optional(seq(';', repeat($._variableLinkage))),
		))),

		declField: $ => seq(repeat($._attributes), $._field),
		_field: $ => choice($._unfinishedName, prec.right(seq(
			field('name', separated(choice(
				$.identifier,
				alias($.kRequired, $.identifier),
				alias($.kOptional, $.identifier),
				alias($.kGeneric, $.identifier),
			))),
			':',
			choice(
				seq(field('type', $._type), repeat($._fieldModifier), optional(';')),
				seq(
					field('type', $.declProcRef),
					repeat($._fieldModifier),
					optional(seq(';', repeat($._callingConvention))),
				),
			),
		))),
		_fieldModifier: $ => choice($._hint, seq($.kEq, field('defaultValue', $._initializer))),

		_initializer: $ => choice($._value, $.recInitializer, $.arrInitializer),
		recInitializer: $ => seq(
			'(', $.recInitializerField, repeat(choice(';', $.recInitializerField)), ')',
		),
		recInitializerField: $ => seq(field('name', $.identifier), ':', field('value', $._initializer)),
		arrInitializer: $ => seq(
			'(',
			optional(choice(
				seq($._initializer, repeat1(seq(',', optional($._initializer)))),
				$.recInitializer,
				$.arrInitializer,
			)),
			')',
		),

		// CLASSES, RECORDS AND INTERFACES --------------------------------------

		declClass: $ => prec.right(seq(
			optional($._packed),
			choice(
				$.kClass, $.kObject, $.kCppclass,
				$.kObjcclass, $.kObjccategory, $.kObjcprotocol,
			),
			repeat(choice($.kAbstract, $.kSealed, $._classExternal)),
			optional(seq('(', field('parent', looseList($.typeref)), ')')),
			optional($._classBody),
		)),
		declRecord: $ => seq(
			optional($._packed),
			$.kRecord,
			optional(seq('(', field('parent', looseList($.typeref)), ')')),
			$._classBody,
		),
		_classExternal: $ => prec.right(seq(
			$.kExternal, optional($.literalString), optional($._linkName),
		)),

		declIntf: $ => prec.right(seq(
			choice($.kInterface, $.kDispInterface),
			optional($._classExternal),
			optional(seq('(', field('parent', looseList($.typeref)), ')')),
			field('guid', optional($.guid)),
			optional($._classBody),
		)),

		declHelper: $ => seq(
			choice($.kClass, $.kRecord, $.kType), $.kHelper,
			optional(seq('(', field('parent', looseList($.typeref)), ')')),
			$.kFor, field('target', $.typeref),
			$._classBody,
		),

		guid: $ => prec(1, seq('[', $._expr, ']')),

		_classBody: $ => seq(
			repeat(choice($.declField, $._member)),
			repeat($.declSection),
			optional($.declVariant),
			choice(seq($.kEnd, optional(seq($.kAlign, $._expr))), $._missingClassEnd),
		),

		declSection: $ => prec.right(seq(
			$.visibility,
			repeat(choice($.declField, $._member)),
		)),
		visibility: $ => choice(
			seq(optional($.kStrict), choice($.kPublic, $.kPrivate, $.kProtected, $.kPublished)),
			// objcprotocol
			$.kRequired, $.kOptional,
		),
		// `public` is more often `public name 'X'` in the fragments.
		fragmentVisibility: $ => seq(
			optional($.kStrict), choice($.kPrivate, $.kProtected, $.kPublished),
		),

		declVariant: $ => prec.right(seq(
			$.kCase,
			optional(seq(field('name', $.identifier), ':')),
			field('type', $.typeref),
			$.kOf,
			repeat(choice($.declVariantClause, ';')),
		)),
		declVariantClause: $ => seq(
			$.caseLabel,
			'(',
			repeat(choice(alias($.declVariantField, $.declField), ';')),
			optional($.declVariant),
			')',
		),
		declVariantField: $ => seq(
			field('name', separated($.identifier)),
			':',
			field('type', $._anyType),
			repeat($._hint),
		),

		declProp: $ => seq(repeat($._attributes), optional($.kClass), $._property),
		_property: $ => prec.right(seq(
			$.kProperty,
			field('name', $.identifier),
			field('args', optional($.declPropArgs)),
			optional(seq(':', field('type', $._parameterType))),
			repeat($._propertySpecifier),
			';',
			repeat(seq(alias($.memberAttribute, $.procAttribute), ';')),
		)),
		declPropArgs: $ => seq('[', repeat(choice($.declArg, ';')), ']'),
		_propertySpecifier: $ => choice(
			seq($.kIndex, field('index', $._expr)),
			seq($.kDispId, field('dispid', $._expr)),
			seq($.kRead, field('getter', $._condition)),
			seq($.kWrite, field('setter', $._condition)),
			seq($.kImplements, field('implements', separated($.typeref))),
			seq($.kDefault, field('defaultValue', optional($._expr))),
			seq($.kStored, field('stored', $._expr)),
			$.kNodefault, $.kReadonly, $.kWriteonly,
			$._hint,
		),
		memberAttribute: $ => choice(
			$.kDefault, $._hintContent, seq($.identifier, optional($.identifier)),
		),

		// ROUTINES -------------------------------------------------------------

		declProc: $ => prec.right(seq(
			$._routineHeader, choice($._routineTail, $._unfinishedHeader),
		)),

		declProcExternal: $ => prec.right(seq(
			$._routineHeader, $._routineTail,
			choice(
				seq(alias($.externalAttributes, $.rttiAttributes), ';', repeat(seq($.procAttribute, ';'))),
				seq($.kForward, ';', repeat(seq($.procAttribute, ';'))),
				seq($.procExternal, ';', repeat(seq(choice($.procAttribute, $.procExternal), ';'))),
			),
		)),

		_routineTail: $ => repeat1(choice(
			';',
			$.procAttribute,
			// FPC: procedure Foo; [public, alias: 'FOO'];
			seq(alias($.routineAttributes, $.rttiAttributes), ';'),
		)),

		routineAttributes: $ => seq(
			$._routineAttributesOpen, '[', optional($._exprList), ']',
		),

		externalAttributes: $ => seq(
			$._externalAttributesOpen, '[', optional($._exprList), ']',
		),

		_routineHeader: $ => seq(
			repeat($._attributes),
			optional($.kGeneric),
			optional($.kClass),
			choice($._procedureHeader, $._operatorHeader),
		),
		_procedureHeader: $ => seq(
			choice($.kProcedure, $.kFunction, $.kConstructor, $.kDestructor),
			choice(field('name', $._genericName), $._missingMember),
			field('args', optional($.declArgs)),
			optional(seq(':', field('type', choice($.typeref, $._missingType)))),
			// Method resolution: procedure IFoo.Bar = Baz;
			optional(seq($.kEq, field('assign', $.identifier))),
		),
		_operatorHeader: $ => prec.right(seq(
			$.kOperator,
			field('name', choice(
				$._genericName,
				$.operatorName,
				alias($.operatorDot, $.genericDot),
			)),
			field('args', optional($.declArgs)),
			field('resultName', optional($.identifier)),
			optional(seq(':', field('type', $.typeref))),
		)),
		operatorDot: $ => seq(
			field('lhs', $._genericName), field('operator', $.kDot), field('rhs', $.operatorName),
		),
		operatorName: $ => choice(
			$.kLt, $.kEq, $.kNeq, $.kGt, $.kLte, $.kGte,
			$.kAdd, $.kSub, $.kMul, $.kFdiv, $.kDiv, $.kMod, $.kPower, $.kSymmetricDifference,
			$.kAssign, $.kOr, $.kXor, $.kAnd, $.kShl, $.kShr, $.kNot, $.kIn, $.kAs, $.kIs,
		),

		declArgs: $ => seq('(', repeat(choice($.declArg, ';')), ')'),
		declArg: $ => seq(repeat($._attributes), choice(
			seq(
				choice($.kVar, $.kConst, $.kOut, $.kConstref),
				optional($._attributes),
				$._argument,
			),
			$._argument,
			seq(field('name', alias($.kOut, $.identifier)), ':', field('type', $._parameterType)),
		)),
		_argument: $ => seq(
			field('name', separated($.identifier)),
			optional(seq(':', field('type', $._parameterType))),
			// AmigaOS: Parameter: Type location 'a0'
			optional(seq($.kLocation, $.literalString)),
			optional(seq($.kEq, field('defaultValue', $._expr))),
		),

		// ATTRIBUTES AND HINTS -------------------------------------------------

		// Any word is accepted: nothing else can follow a header, and every compiler
		// version adds new ones.
		procAttribute: $ => prec.right(choice(
			seq($.identifier, optional(':'), repeat($._attributeArgument)),
			$.kCallingConvention,
			$._hintContent,
		)),
		_attributeArgument: $ => choice($._expr, $._linkName),

		procExternal: $ => prec.right(seq(
			choice($.kExternal, $.kWeakexternal),
			optional($._linkOperand),
			repeat(choice($._linkName, $.kDelayed)),
		)),

		_hint: $ => alias($.hint, $.procAttribute),
		hint: $ => $._hintContent,
		_hintContent: $ => prec.right(choice(
			prec.right(seq($.kDeprecated, optional($._linkOperand))),
			$.kPlatform, $.kExperimental, $.kUnimplemented, $.kLibrary,
		)),

		// Attributes share the rule of set and array literals: both can be at the same place in
		// a fragment.
		_attributes: $ => prec(1, alias($.exprBrackets, $.rttiAttributes)),

		// TERMINAL SYMBOLS -----------------------------------------------------

		...keywordRules,

		kCallingConvention: _ => /cdecl|stdcall|register|pascal|safecall|cppdecl|mwpascal|winapi|varargs|vectorcall|oldfpccall|far|near|sysv_abi_default|sysv_abi_cdecl|ms_abi_default|ms_abi_cdecl|extdecl/i,

		kRaiseAt: _ => /at/i,

		kEndDot: _ => '.',
		kDot: _ => '.',
		kRange: _ => '..',
		kLt: _ => '<',
		kEq: _ => '=',
		kNeq: _ => '<>',
		kGt: _ => '>',
		kLte: _ => '<=',
		kGte: _ => '>=',
		kAdd: _ => '+',
		kSub: _ => '-',
		kMul: _ => '*',
		kFdiv: _ => '/',
		kPower: _ => '**',
		kSymmetricDifference: _ => '><',
		kAt: _ => '@',
		kHat: _ => '^',
		kAssign: _ => ':=',
		kAssignAdd: _ => '+=',
		kAssignSub: _ => '-=',
		kAssignMul: _ => '*=',
		kAssignDiv: _ => '/=',

		identifier: _ => /&{0,2}[\p{L}_][\p{L}\p{N}_]*/,
	},
});
