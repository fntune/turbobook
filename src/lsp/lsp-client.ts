import {spawn, spawnSync} from "node:child_process";
import {EventEmitter} from "node:events";
import {encodeMessage, LengthPrefixedJsonParser} from "../kernel-protocol.js";
import type {
	LspRequest,
	LspNotification,
	LspResponse,
	LspMessage,
	InitializeParams,
	InitializeResult,
	ServerCapabilities,
	CompletionParams,
	CompletionItem,
	CompletionList,
	HoverParams,
	Hover,
	DefinitionParams,
	ReferenceParams,
	Location,
	TextDocumentItem,
	TextDocumentContentChangeEvent,
	PublishDiagnosticsParams,
	Diagnostic,
} from "./lsp-types.js";

type PendingRequest = {
	resolve: (result: unknown) => void;
	reject: (error: Error) => void;
	timer: ReturnType<typeof setTimeout>;
};

export class LspClient extends EventEmitter {
	private child: ReturnType<typeof spawn> | null = null;
	private parser = new LengthPrefixedJsonParser();
	private nextId = 1;
	private pending = new Map<number, PendingRequest>();
	private capabilities: ServerCapabilities | null = null;
	private documentVersions = new Map<string, number>();

	constructor() {
		super();
		this.parser.on("message", (msg) => this.handleMessage(msg as LspMessage));
	}

	async connect(rootUri: string): Promise<boolean> {
		if (this.child) return true;

		const lspCommand = findLspServer();
		if (!lspCommand) {
			this.emit("error", "No Python LSP server found (tried pylsp, pyright-langserver)");
			return false;
		}

		const child = spawn(lspCommand.cmd, lspCommand.args, {
			stdio: ["pipe", "pipe", "pipe"],
			env: {...process.env, PYTHONUNBUFFERED: "1"},
		});
		this.child = child;

		child.stdout.on("data", (chunk: Buffer) => {
			this.parser.push(chunk);
		});

		child.stderr.on("data", (chunk: Buffer) => {
			// Log LSP server errors for debugging
			const text = chunk.toString();
			if (text.trim()) {
				this.emit("log", `LSP stderr: ${text}`);
			}
		});

		child.on("exit", (code, signal) => {
			this.child = null;
			this.emit("exit", {code, signal});
		});

		// Initialize the LSP server
		try {
			const initParams: InitializeParams = {
				processId: process.pid,
				rootUri,
				capabilities: {
					textDocument: {
						completion: {
							completionItem: {
								snippetSupport: false,
								documentationFormat: ["plaintext"],
							},
						},
						hover: {
							contentFormat: ["plaintext"],
						},
						definition: {},
						references: {},
						publishDiagnostics: {
							relatedInformation: false,
						},
					},
				},
			};

			const result = await this.request<InitializeResult>("initialize", initParams);
			this.capabilities = result.capabilities;

			// Send initialized notification
			this.notify("initialized", {});

			this.emit("ready", this.capabilities);
			return true;
		} catch (err) {
			this.emit("error", `LSP initialization failed: ${err}`);
			this.shutdown();
			return false;
		}
	}

	async shutdown(): Promise<void> {
		if (!this.child) return;

		try {
			await this.request("shutdown", null);
			this.notify("exit", null);
		} catch {
			// Ignore errors during shutdown
		}

		this.child.kill();
		this.child = null;
	}

	// Document synchronization
	didOpen(uri: string, languageId: string, text: string): void {
		const version = 1;
		this.documentVersions.set(uri, version);

		const doc: TextDocumentItem = {uri, languageId, version, text};
		this.notify("textDocument/didOpen", {textDocument: doc});
	}

	didChange(uri: string, text: string): void {
		// Auto-open document if not already open
		if (!this.documentVersions.has(uri)) {
			this.didOpen(uri, "python", text);
			return;
		}

		const version = (this.documentVersions.get(uri) ?? 0) + 1;
		this.documentVersions.set(uri, version);

		const changes: TextDocumentContentChangeEvent[] = [{text}];
		this.notify("textDocument/didChange", {
			textDocument: {uri, version},
			contentChanges: changes,
		});
	}

	didClose(uri: string): void {
		this.documentVersions.delete(uri);
		this.notify("textDocument/didClose", {textDocument: {uri}});
	}

	// LSP features
	async completion(uri: string, line: number, character: number): Promise<CompletionItem[]> {
		if (!this.capabilities?.completionProvider) return [];

		const params: CompletionParams = {
			textDocument: {uri},
			position: {line, character},
		};

		try {
			const result = await this.request<CompletionList | CompletionItem[] | null>(
				"textDocument/completion",
				params
			);

			if (!result) return [];
			if (Array.isArray(result)) return result;
			return result.items;
		} catch {
			return [];
		}
	}

	async hover(uri: string, line: number, character: number): Promise<Hover | null> {
		if (!this.capabilities?.hoverProvider) return null;

		const params: HoverParams = {
			textDocument: {uri},
			position: {line, character},
		};

		try {
			return await this.request<Hover | null>("textDocument/hover", params);
		} catch {
			return null;
		}
	}

	async definition(uri: string, line: number, character: number): Promise<Location | Location[] | null> {
		if (!this.capabilities?.definitionProvider) return null;

		const params: DefinitionParams = {
			textDocument: {uri},
			position: {line, character},
		};

		try {
			return await this.request<Location | Location[] | null>("textDocument/definition", params);
		} catch {
			return null;
		}
	}

	async references(uri: string, line: number, character: number): Promise<Location[] | null> {
		if (!this.capabilities?.referencesProvider) return null;

		const params: ReferenceParams = {
			textDocument: {uri},
			position: {line, character},
			context: {includeDeclaration: true},
		};

		try {
			return await this.request<Location[] | null>("textDocument/references", params);
		} catch {
			return null;
		}
	}

	// JSON-RPC methods
	private request<T>(method: string, params: unknown): Promise<T> {
		return new Promise((resolve, reject) => {
			if (!this.child?.stdin) {
				reject(new Error("LSP not connected"));
				return;
			}

			const id = this.nextId++;
			const request: LspRequest = {
				jsonrpc: "2.0",
				id,
				method,
				params: params ?? undefined,
			};

			const timer = setTimeout(() => {
				this.pending.delete(id);
				reject(new Error(`LSP request timed out: ${method}`));
			}, 10_000);

			this.pending.set(id, {
				resolve: resolve as (result: unknown) => void,
				reject,
				timer,
			});

			this.child.stdin.write(encodeMessage(request));
		});
	}

	private notify(method: string, params: unknown): void {
		if (!this.child?.stdin) return;

		const notification: LspNotification = {
			jsonrpc: "2.0",
			method,
			params: params ?? undefined,
		};

		this.child.stdin.write(encodeMessage(notification));
	}

	private handleMessage(msg: LspMessage): void {
		// Response to a request
		if ("id" in msg && msg.id !== undefined) {
			const pending = this.pending.get(msg.id);
			if (pending) {
				clearTimeout(pending.timer);
				this.pending.delete(msg.id);
				const response = msg as LspResponse;
				if (response.error) {
					pending.reject(new Error(response.error.message));
				} else {
					pending.resolve(response.result);
				}
			}
			return;
		}

		// Notification from server
		if ("method" in msg) {
			const notification = msg as LspNotification;
			switch (notification.method) {
				case "textDocument/publishDiagnostics": {
					const params = notification.params as PublishDiagnosticsParams;
					this.emit("diagnostics", params.uri, params.diagnostics);
					break;
				}
				case "window/logMessage":
				case "window/showMessage": {
					const params = notification.params as {type: number; message: string};
					this.emit("log", params.message);
					break;
				}
			}
		}
	}
}

type LspCommand = {cmd: string; args: string[]};

function findLspServer(): LspCommand | null {
	// Try pylsp first (python-lsp-server)
	if (checkCommand("pylsp", ["--help"])) {
		return {cmd: "pylsp", args: []};
	}

	// Try pyright-langserver
	if (checkCommand("pyright-langserver", ["--help"])) {
		return {cmd: "pyright-langserver", args: ["--stdio"]};
	}

	// Try python -m pylsp
	if (checkCommand("python", ["-m", "pylsp", "--help"])) {
		return {cmd: "python", args: ["-m", "pylsp"]};
	}

	return null;
}

function checkCommand(cmd: string, args: string[]): boolean {
	try {
		const result = spawnSync(cmd, args, {stdio: "ignore", timeout: 5000});
		return result.status === 0 || result.status === 1; // --help may return 1
	} catch {
		return false;
	}
}

// Singleton instance
let lspClient: LspClient | null = null;

export function getLspClient(): LspClient {
	if (!lspClient) {
		lspClient = new LspClient();
	}
	return lspClient;
}

// Helper to convert hover contents to string
export function hoverToString(hover: Hover | null): string | null {
	if (!hover) return null;

	const contents = hover.contents;
	if (typeof contents === "string") return contents;
	if ("value" in contents) return contents.value;
	if (Array.isArray(contents)) {
		return contents
			.map((c) => (typeof c === "string" ? c : c.value))
			.join("\n");
	}
	return null;
}

// Helper to format completion item
export function formatCompletionItem(item: CompletionItem): string {
	const kind = completionKindName(item.kind);
	return kind ? `${item.label} (${kind})` : item.label;
}

function completionKindName(kind?: number): string | null {
	const kinds: Record<number, string> = {
		1: "text",
		2: "method",
		3: "function",
		4: "constructor",
		5: "field",
		6: "variable",
		7: "class",
		8: "interface",
		9: "module",
		10: "property",
		11: "unit",
		12: "value",
		13: "enum",
		14: "keyword",
		15: "snippet",
		16: "color",
		17: "file",
		18: "reference",
	};
	return kind ? kinds[kind] ?? null : null;
}
