import {Parser, Language, type Tree, type Node} from "web-tree-sitter";
import fs from "node:fs";
import path from "node:path";
import {fileURLToPath} from "node:url";
import {type TokenType, nodeTypeToTokenType} from "./theme.js";

export type Token = {
	text: string;
	type: TokenType;
	start: number;
	end: number;
};

let parser: Parser | null = null;
let pythonLanguage: Language | null = null;
let initPromise: Promise<void> | null = null;

async function initParser(): Promise<void> {
	if (parser && pythonLanguage) return;

	const dirname = path.dirname(fileURLToPath(import.meta.url));

	// Let web-tree-sitter use its own bundled tree-sitter.wasm
	const webTsWasmDir = path.resolve(dirname, "../../node_modules/web-tree-sitter");
	await Parser.init({
		locateFile: (file: string) => path.join(webTsWasmDir, file),
	});
	parser = new Parser();

	// Load Python grammar as buffer (avoids ESM dynamic require issue)
	const pythonWasmPath = path.resolve(dirname, "../../node_modules/@vscode/tree-sitter-wasm/wasm/tree-sitter-python.wasm");
	const pythonWasmBuffer = fs.readFileSync(pythonWasmPath);
	pythonLanguage = await Language.load(pythonWasmBuffer);
	parser.setLanguage(pythonLanguage);
}

export async function ensureParser(): Promise<Parser> {
	if (!initPromise) {
		initPromise = initParser();
	}
	await initPromise;
	return parser!;
}

export function parseCode(code: string): Tree | null {
	if (!parser) return null;
	return parser.parse(code);
}

export function tokenizeFromTree(tree: Tree, code: string): Token[][] {
	const lines = code.split("\n");
	const result: Token[][] = lines.map(() => []);

	function visitNode(node: Node): void {
		// Only process leaf nodes (nodes with no children) or specific token types
		if (node.childCount === 0 || isTokenNode(node)) {
			const startRow = node.startPosition.row;
			const endRow = node.endPosition.row;

			// Handle single-line tokens
			if (startRow === endRow) {
				const token: Token = {
					text: node.text,
					type: getTokenType(node),
					start: node.startPosition.column,
					end: node.endPosition.column,
				};
				result[startRow]?.push(token);
			} else {
				// Handle multi-line tokens (like strings)
				for (let row = startRow; row <= endRow; row++) {
					const lineText = lines[row] ?? "";
					const start = row === startRow ? node.startPosition.column : 0;
					const end = row === endRow ? node.endPosition.column : lineText.length;
					const text = lineText.slice(start, end);

					if (text) {
						result[row]?.push({
							text,
							type: getTokenType(node),
							start,
							end,
						});
					}
				}
			}
		} else {
			// Recurse into children
			for (const child of node.children) {
				if (child) visitNode(child);
			}
		}
	}

	visitNode(tree.rootNode);

	// Sort tokens by start position and fill gaps
	for (let row = 0; row < result.length; row++) {
		const lineTokens = result[row]!;
		lineTokens.sort((a, b) => a.start - b.start);
		result[row] = fillGaps(lineTokens, lines[row] ?? "");
	}

	return result;
}

function isTokenNode(node: Node): boolean {
	// These node types should be treated as tokens even if they have children
	const tokenNodeTypes = [
		"string",
		"comment",
		"integer",
		"float",
		"identifier",
		"keyword_argument",
	];
	return tokenNodeTypes.includes(node.type);
}

function getTokenType(node: Node): TokenType {
	// Check parent context for better classification
	const parent = node.parent;

	if (node.type === "identifier") {
		// Check if it's a function name
		if (parent?.type === "function_definition") {
			const nameNode = parent.childForFieldName("name");
			if (nameNode && nodeEquals(nameNode, node)) {
				return "function";
			}
		}
		// Check if it's a class name
		if (parent?.type === "class_definition") {
			const nameNode = parent.childForFieldName("name");
			if (nameNode && nodeEquals(nameNode, node)) {
				return "class";
			}
		}
		// Check if it's a function call
		if (parent?.type === "call") {
			const funcNode = parent.childForFieldName("function");
			if (funcNode && nodeEquals(funcNode, node)) {
				return "function";
			}
		}
		// Check if it's a decorator
		if (parent?.type === "decorator") {
			return "decorator";
		}
		// Check if it's a parameter
		if (parent?.type === "parameters" || parent?.type === "parameter") {
			return "parameter";
		}
		// Check for builtins
		if (isBuiltin(node.text)) {
			return "builtin";
		}
		return "variable";
	}

	return nodeTypeToTokenType(node.type);
}

function nodeEquals(a: Node, b: Node): boolean {
	return (
		a.startIndex === b.startIndex &&
		a.endIndex === b.endIndex
	);
}

function isBuiltin(name: string): boolean {
	const builtins = [
		"print",
		"len",
		"range",
		"str",
		"int",
		"float",
		"list",
		"dict",
		"set",
		"tuple",
		"bool",
		"type",
		"isinstance",
		"issubclass",
		"hasattr",
		"getattr",
		"setattr",
		"delattr",
		"open",
		"input",
		"map",
		"filter",
		"zip",
		"enumerate",
		"sorted",
		"reversed",
		"sum",
		"min",
		"max",
		"abs",
		"round",
		"pow",
		"divmod",
		"all",
		"any",
		"iter",
		"next",
		"slice",
		"super",
		"object",
		"classmethod",
		"staticmethod",
		"property",
		"Exception",
		"ValueError",
		"TypeError",
		"KeyError",
		"IndexError",
		"AttributeError",
		"ImportError",
		"RuntimeError",
		"StopIteration",
	];
	return builtins.includes(name);
}

function fillGaps(tokens: Token[], line: string): Token[] {
	if (line.length === 0) return [];

	const result: Token[] = [];
	let pos = 0;

	for (const token of tokens) {
		// Fill gap before this token
		if (token.start > pos) {
			const gapText = line.slice(pos, token.start);
			if (gapText) {
				result.push({
					text: gapText,
					type: "none",
					start: pos,
					end: token.start,
				});
			}
		}
		result.push(token);
		pos = token.end;
	}

	// Fill gap after last token
	if (pos < line.length) {
		result.push({
			text: line.slice(pos),
			type: "none",
			start: pos,
			end: line.length,
		});
	}

	return result;
}

// Synchronous tokenization for a single line (uses cached tree)
export function tokenizeLine(lineTokens: Token[] | undefined): Token[] {
	return lineTokens ?? [];
}
