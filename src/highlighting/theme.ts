export type TokenType =
	| "keyword"
	| "string"
	| "comment"
	| "number"
	| "function"
	| "class"
	| "operator"
	| "variable"
	| "builtin"
	| "decorator"
	| "parameter"
	| "property"
	| "punctuation"
	| "none";

export type TokenStyle = {
	color?: string;
	bold?: boolean;
	italic?: boolean;
	dimColor?: boolean;
};

export const theme: Record<TokenType, TokenStyle> = {
	keyword: {color: "magenta", bold: true},
	string: {color: "green"},
	comment: {color: "gray", italic: true, dimColor: true},
	number: {color: "yellow"},
	function: {color: "blue"},
	class: {color: "cyan", bold: true},
	operator: {color: "white"},
	variable: {},
	builtin: {color: "cyan"},
	decorator: {color: "yellow"},
	parameter: {color: "white"},
	property: {color: "blue"},
	punctuation: {color: "white"},
	none: {},
};

// Map tree-sitter node types to token types
export function nodeTypeToTokenType(nodeType: string): TokenType {
	// Python keywords
	if (
		[
			"if",
			"else",
			"elif",
			"for",
			"while",
			"try",
			"except",
			"finally",
			"with",
			"as",
			"import",
			"from",
			"def",
			"class",
			"return",
			"yield",
			"raise",
			"pass",
			"break",
			"continue",
			"and",
			"or",
			"not",
			"in",
			"is",
			"lambda",
			"global",
			"nonlocal",
			"assert",
			"async",
			"await",
			"True",
			"False",
			"None",
		].includes(nodeType)
	) {
		return "keyword";
	}

	// Tree-sitter Python node types
	switch (nodeType) {
		case "string":
		case "string_content":
		case "string_start":
		case "string_end":
		case "escape_sequence":
			return "string";

		case "comment":
			return "comment";

		case "integer":
		case "float":
		case "number":
			return "number";

		case "function_definition":
		case "call":
		case "identifier": // Will be refined based on context
			return "function";

		case "class_definition":
			return "class";

		case "decorator":
			return "decorator";

		case "parameter":
		case "parameters":
			return "parameter";

		case "attribute":
			return "property";

		case "operator":
		case "binary_operator":
		case "unary_operator":
		case "comparison_operator":
		case "boolean_operator":
			return "operator";

		case "(":
		case ")":
		case "[":
		case "]":
		case "{":
		case "}":
		case ",":
		case ":":
		case ".":
		case ";":
			return "punctuation";

		default:
			return "none";
	}
}
