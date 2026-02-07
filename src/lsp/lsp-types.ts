// LSP Position and Range
export type Position = {
	line: number;
	character: number;
};

export type Range = {
	start: Position;
	end: Position;
};

// LSP Location
export type Location = {
	uri: string;
	range: Range;
};

// Diagnostic severity
export type DiagnosticSeverity = 1 | 2 | 3 | 4; // Error, Warning, Info, Hint

export type Diagnostic = {
	range: Range;
	severity?: DiagnosticSeverity;
	code?: string | number;
	source?: string;
	message: string;
};

// Completion
export type CompletionItemKind = number; // 1=Text, 2=Method, 3=Function, etc.

export type CompletionItem = {
	label: string;
	kind?: CompletionItemKind;
	detail?: string;
	documentation?: string | {kind: string; value: string};
	insertText?: string;
	textEdit?: {range: Range; newText: string};
};

export type CompletionList = {
	isIncomplete: boolean;
	items: CompletionItem[];
};

// Hover
export type Hover = {
	contents: string | {kind: string; value: string} | Array<string | {language: string; value: string}>;
	range?: Range;
};

// TextDocumentIdentifier
export type TextDocumentIdentifier = {
	uri: string;
};

export type VersionedTextDocumentIdentifier = TextDocumentIdentifier & {
	version: number;
};

export type TextDocumentItem = {
	uri: string;
	languageId: string;
	version: number;
	text: string;
};

export type TextDocumentContentChangeEvent = {
	text: string;
};

// LSP JSON-RPC types
export type LspRequest = {
	jsonrpc: "2.0";
	id: number;
	method: string;
	params?: unknown;
};

export type LspNotification = {
	jsonrpc: "2.0";
	method: string;
	params?: unknown;
};

export type LspResponse = {
	jsonrpc: "2.0";
	id: number;
	result?: unknown;
	error?: {code: number; message: string; data?: unknown};
};

export type LspMessage = LspRequest | LspNotification | LspResponse;

// Initialize params
export type InitializeParams = {
	processId: number | null;
	rootUri: string | null;
	capabilities: ClientCapabilities;
};

export type ClientCapabilities = {
	textDocument?: {
		completion?: {
			completionItem?: {
				snippetSupport?: boolean;
				documentationFormat?: string[];
			};
		};
		hover?: {
			contentFormat?: string[];
		};
		definition?: Record<string, never>;
		references?: Record<string, never>;
		publishDiagnostics?: {
			relatedInformation?: boolean;
		};
	};
};

export type InitializeResult = {
	capabilities: ServerCapabilities;
};

export type ServerCapabilities = {
	completionProvider?: {
		triggerCharacters?: string[];
		resolveProvider?: boolean;
	};
	hoverProvider?: boolean;
	definitionProvider?: boolean;
	referencesProvider?: boolean;
	textDocumentSync?: number | {openClose?: boolean; change?: number};
};

// Completion params
export type CompletionParams = {
	textDocument: TextDocumentIdentifier;
	position: Position;
};

// Hover params
export type HoverParams = {
	textDocument: TextDocumentIdentifier;
	position: Position;
};

// Definition params
export type DefinitionParams = {
	textDocument: TextDocumentIdentifier;
	position: Position;
};

// References params
export type ReferenceParams = {
	textDocument: TextDocumentIdentifier;
	position: Position;
	context: {includeDeclaration: boolean};
};

// PublishDiagnostics notification
export type PublishDiagnosticsParams = {
	uri: string;
	diagnostics: Diagnostic[];
};
