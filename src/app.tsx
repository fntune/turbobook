import fs from 'node:fs';
import path from 'node:path';
import React, {useCallback, useEffect, useMemo, useRef, useState} from 'react';
import {Box, Text, useApp, useStdout} from 'ink';
import type {TextBuffer} from './buffer.js';
import {bufferText, createBuffer, insertText} from './buffer.js';
import type {VimState} from './vim.js';
import {defaultVimState, handleVimKey, modeString, getVisualRange} from './vim.js';
import {loadTbFile, saveTbFile} from './tb-format.js';
import type {KeyEvent} from './keyboard-types.js';
import type {UseKeypressOptions} from './use-keypress.js';
import {useKeypress, codes as keyCodes} from './use-keypress.js';
import {KernelClient} from './kernel-client.js';
import type {KernelResponse, VariableInfo} from './kernel-types.js';
import type {AppMode, Cell, Notebook, ViewMode} from './notebook.js';
import {type Token, type TokenStyle, getHighlightCache, theme, type HighlightCache} from './highlighting/index.js';
import {parseMarkdown, renderMarkdown} from './markdown/index.js';
import {getLspClient, hoverToString, type LspClient} from './lsp/index.js';
import type {Diagnostic} from './lsp/lsp-types.js';
import type {AiState, NotebookContext, AgentMessage, ChatMessage} from './ai/index.js';
import {buildNotebookContext, runAgent} from './ai/index.js';
import {
	deleteFocusedCell,
	focusedCell,
	insertCellAbove,
	insertCellBelow,
	newNotebook,
	nextCell,
	prevCell,
} from './notebook.js';

type State = {
	viewMode: ViewMode;
	appMode: AppMode;
	vim: VimState;
	notebook: Notebook;
	buffers: Record<string, TextBuffer>;
	executingCellId: string | null;
	executionState: 'idle' | 'busy';
	advanceOnComplete: boolean;
	statusMessage: string;
	commandLine: string;
	showHelp: boolean;
	exitPromptActive: boolean;
	filePath: string | null;
	connected: boolean;
	sessionInfo: string;
	execCount: number;
	// LSP state
	lspConnected: boolean;
	hoverInfo: string | null;
	ghostText: string | null; // Inline completion ghost text
	completionPrefix: string; // What the user typed before ghost text
	diagnostics: Record<string, Diagnostic[]>; // cellId -> diagnostics
	// AI context
	contextCache: VariableInfo[]; // Variables from last execution
	// AI prompt mode
	ai: AiState;
	// Chat sidebar
	chat: {
		visible: boolean;
		fullScreen: boolean; // Interleaved view
		messages: ChatMessage[];
		inputBuffer: string;
		streaming: boolean;
	};
};

type DebugInfo = {
	lastRawChunk: string;
	lastRawCodes: string;
	lastKeyEvent: KeyEvent | null;
};

type Effect =
	| {type: 'none'}
	| {type: 'exit'}
	| {type: 'kernel_execute'; id: string; code: string}
	| {type: 'kernel_interrupt'}
	| {type: 'save_file'; path: string; thenExit: boolean}
	| {type: 'load_file'; path: string}
	| {type: 'schedule_advance'; delayMs: number}
	| {type: 'lsp_hover'; row: number; col: number}
	| {type: 'lsp_complete'; row: number; col: number}
	| {type: 'lsp_definition'; row: number; col: number}
	| {type: 'lsp_references'; row: number; col: number}
	| {type: 'ai_run'; prompt: string; context: NotebookContext}
	| {type: 'ai_cancel'}
	| {type: 'chat_send'; message: string; context: NotebookContext};

export function App({
	initialViewMode,
	initialFilePath,
	debugKeys = false,
}: {
	initialViewMode: ViewMode;
	initialFilePath?: string;
	debugKeys?: boolean;
}) {
	const {exit} = useApp();
	const {stdout} = useStdout();

	const kernelRef = useRef<KernelClient | null>(null);
	const lspClientRef = useRef<LspClient>(getLspClient());
	const highlightCacheRef = useRef<HighlightCache>(getHighlightCache());
	const aiAbortRef = useRef<AbortController | null>(null);
	const [highlightReady, setHighlightReady] = useState(false);
	const [state, setState] = useState<State>(() => createInitialState(initialViewMode, initialFilePath));
	const stateRef = useRef<State>(state);
	stateRef.current = state;
	const runEffectsRef = useRef<(effects: Effect[]) => void>(() => {});

	const debugEnabled =
		debugKeys || Boolean(process.env.TB_DEBUG_KEYS) || Boolean(process.env.TB_DEBUG_KEYS_TS);
	const [debugInfo, setDebugInfo] = useState<DebugInfo>({
		lastRawChunk: '',
		lastRawCodes: '',
		lastKeyEvent: null,
	});

	const onRawChunk = useCallback(
		(chunk: string) => {
			if (!debugEnabled) return;
			try {
				fs.appendFileSync('/tmp/turbobook-keys.log', `raw ${keyCodes(chunk)} ${JSON.stringify(chunk)}\n`);
			} catch {}
			setDebugInfo(current => ({
				...current,
				lastRawChunk: chunk,
				lastRawCodes: keyCodes(chunk),
			}));
		},
		[debugEnabled],
	);

	const onKeyEvent = useCallback(
		(event: KeyEvent) => {
			if (!debugEnabled) return;
			try {
				fs.appendFileSync('/tmp/turbobook-keys.log', `key ${JSON.stringify(event)}\n`);
			} catch {}
			setDebugInfo(current => ({...current, lastKeyEvent: event}));
		},
		[debugEnabled],
	);

	const keypressOptions: UseKeypressOptions = useMemo(
		() => ({
			onRawChunk,
			onKeyEvent,
		}),
		[onKeyEvent, onRawChunk],
	);

	// Initialize syntax highlighting (tree-sitter)
	useEffect(() => {
		void highlightCacheRef.current.init().then(() => {
			setHighlightReady(true);
		});
	}, []);

	// Initialize LSP client
	useEffect(() => {
		const lsp = lspClientRef.current;
		const rootUri = `file://${process.cwd()}`;

		lsp.on('ready', () => {
			apply(stateRef, setState, runEffectsRef, {type: 'lsp_ready'});
		});

		lsp.on('error', (msg: string) => {
			apply(stateRef, setState, runEffectsRef, {type: 'status', message: `LSP: ${msg}`});
		});

		lsp.on('diagnostics', (uri: string, diagnostics: Diagnostic[]) => {
			// Extract cell ID from URI (file://cwd/cell-<id>.py)
			const match = uri.match(/cell-([^.]+)\.py$/);
			if (match) {
				const cellId = match[1]!;
				apply(stateRef, setState, runEffectsRef, {type: 'lsp_diagnostics', cellId, diagnostics});
			}
		});

		void lsp.connect(rootUri);

		return () => {
			void lsp.shutdown();
		};
	}, []);

	useEffect(() => {
		// Enable kitty keyboard protocol when supported.
		// Default to DISAMBIGUATE_ESCAPE_CODES (1) + REPORT_ALL_KEYS_AS_ESCAPE_CODES (8) so Shift+Enter can be
		// represented as CSI-u (e.g. CSI 13;2u). Override with TB_KITTY_FLAGS (set to 1 for safer legacy-ish mode,
		// or 0 to disable).
		const kittyFlags = (() => {
			const raw = process.env.TB_KITTY_FLAGS;
			if (raw === undefined) return 9;
			const n = Number(raw);
			if (!Number.isFinite(n)) return 9;
			return Math.max(0, Math.min(0xffff, Math.floor(n)));
		})();

		try {
			if (kittyFlags > 0) stdout.write(`\u001B[>${kittyFlags}u`);
			// Also enable xterm's modifyOtherKeys (level 2) where supported, which enables modified keys as CSI-u too.
			stdout.write('\u001B[>4;2m');
		} catch {}

		return () => {
			try {
				if (kittyFlags > 0) stdout.write('\u001B[<1u');
				stdout.write('\u001B[>4;0m');
			} catch {}
		};
	}, [stdout]);

	useEffect(() => {
		const kernel = new KernelClient();
		kernelRef.current = kernel;

		const onReady = (info: {pid: number; sessionId: string}) => {
			apply(stateRef, setState, runEffectsRef, {type: 'kernel_ready', pid: info.pid, sessionId: info.sessionId});
		};

		const onResponse = (resp: KernelResponse) => {
			apply(stateRef, setState, runEffectsRef, {type: 'kernel_response', response: resp});
		};

		const onExit = (evt: {code: number | null; signal: NodeJS.Signals | null}) => {
			apply(stateRef, setState, runEffectsRef, {type: 'kernel_exit', code: evt.code, signal: evt.signal});
		};

		kernel.on('ready', onReady);
		kernel.on('response', onResponse);
		kernel.on('exit', onExit);

		void kernel.connect().catch(error => {
			apply(stateRef, setState, runEffectsRef, {
				type: 'kernel_error',
				message: `failed to start runtime: ${String(error)}`,
			});
		});

		return () => {
			kernel.off('ready', onReady);
			kernel.off('response', onResponse);
			kernel.off('exit', onExit);
			void kernel.shutdown().catch(() => {});
		};
	}, []);

	const runEffects = useCallback(
		(effects: Effect[]) => {
			const withLspCell = (callback: (uri: string, cell: {id: string; source: string}) => void) => {
				const cell = focusedCell(stateRef.current.notebook);
				if (cell && cell.type === 'code') {
					const uri = `file://${process.cwd()}/cell-${cell.id}.py`;
					lspClientRef.current.didChange(uri, cell.source);
					callback(uri, cell);
				}
			};

			for (const effect of effects) {
				switch (effect.type) {
					case 'none':
						break;
					case 'exit':
						exit();
						break;
					case 'kernel_execute':
						void kernelRef.current?.execute({id: effect.id, code: effect.code});
						break;
					case 'kernel_interrupt':
						void kernelRef.current?.interrupt();
						break;
					case 'save_file':
						try {
							saveTbFile(stateRef.current.notebook, effect.path);
							apply(stateRef, setState, runEffectsRef, {type: 'saved', path: effect.path});
							if (effect.thenExit) exit();
						} catch (error) {
							apply(stateRef, setState, runEffectsRef, {
								type: 'status',
								message: `Error: ${String(error)}`,
							});
						}
						break;
					case 'load_file':
						try {
							const notebook = loadTbFile(effect.path);
							apply(stateRef, setState, runEffectsRef, {type: 'loaded', notebook, path: effect.path});
						} catch (error) {
							apply(stateRef, setState, runEffectsRef, {
								type: 'status',
								message: `Error loading: ${String(error)}`,
							});
						}
						break;
					case 'schedule_advance':
						setTimeout(() => {
							apply(stateRef, setState, runEffectsRef, {type: 'do_advance'});
						}, effect.delayMs);
						break;
					case 'lsp_hover':
						withLspCell((uri) => {
							void lspClientRef.current.hover(uri, effect.row, effect.col).then(hover => {
								const text = hoverToString(hover);
								apply(stateRef, setState, runEffectsRef, {type: 'lsp_hover', text});
							});
						});
						break;
					case 'lsp_complete':
						withLspCell((uri, cell) => {
							const buffer = stateRef.current.buffers[cell.id];
							const currentLine = buffer?.lines[effect.row] ?? '';
							// Find the word prefix before cursor
							let prefixStart = effect.col;
							while (prefixStart > 0 && /[a-zA-Z0-9_]/.test(currentLine[prefixStart - 1] ?? '')) {
								prefixStart--;
							}
							const prefix = currentLine.slice(prefixStart, effect.col);

							void lspClientRef.current.completion(uri, effect.row, effect.col).then(items => {
								if (items.length > 0) {
									const first = items[0]!;
									const insertText = first.insertText ?? first.label;
									// Ghost text is the part after what user already typed
									const ghostText = insertText.startsWith(prefix)
										? insertText.slice(prefix.length)
										: insertText;
									apply(stateRef, setState, runEffectsRef, {type: 'lsp_ghosttext', text: ghostText, prefix});
								} else {
									apply(stateRef, setState, runEffectsRef, {type: 'lsp_ghosttext', text: null, prefix: ''});
								}
							});
						});
						break;
					case 'lsp_definition':
						withLspCell((uri) => {
							void lspClientRef.current.definition(uri, effect.row, effect.col).then(location => {
								if (location) {
									const loc = Array.isArray(location) ? location[0] : location;
									if (loc) {
										// If definition is in same cell, jump to it
										if (loc.uri === uri) {
											apply(stateRef, setState, runEffectsRef, {
												type: 'jump_to_position',
												row: loc.range.start.line,
												col: loc.range.start.character,
											});
										} else {
											apply(stateRef, setState, runEffectsRef, {
												type: 'status',
												message: `Definition: ${loc.uri}:${loc.range.start.line + 1}`,
											});
										}
									}
								} else {
									apply(stateRef, setState, runEffectsRef, {
										type: 'status',
										message: 'No definition found',
									});
								}
							});
						});
						break;
					case 'lsp_references':
						withLspCell((uri) => {
							void lspClientRef.current.references(uri, effect.row, effect.col).then(locations => {
								if (locations && locations.length > 0) {
									const count = locations.length;
									const first = locations[0]!;
									apply(stateRef, setState, runEffectsRef, {
										type: 'status',
										message: `${count} reference${count > 1 ? 's' : ''}: ${first.uri}:${first.range.start.line + 1}`,
									});
								} else {
									apply(stateRef, setState, runEffectsRef, {
										type: 'status',
										message: 'No references found',
									});
								}
							});
						});
						break;
					case 'ai_run': {
						const abortController = new AbortController();
						aiAbortRef.current = abortController;
						void (async () => {
							let generatedCode: string | undefined;
							let tokensIn = 0;
							let tokensOut = 0;
							try {
								for await (const msg of runAgent(effect.prompt, effect.context, {abortController})) {
									if (msg.type === 'done') {
										generatedCode = msg.code;
										tokensIn = msg.tokensIn;
										tokensOut = msg.tokensOut;
									} else if (msg.type === 'error') {
										apply(stateRef, setState, runEffectsRef, {
											type: 'ai_error',
											message: msg.message,
										});
										return;
									}
								}
								apply(stateRef, setState, runEffectsRef, {
									type: 'ai_done',
									code: generatedCode,
									tokensIn,
									tokensOut,
								});
							} catch (error) {
								apply(stateRef, setState, runEffectsRef, {
									type: 'ai_error',
									message: error instanceof Error ? error.message : String(error),
								});
							}
						})();
						break;
					}
					case 'ai_cancel':
						aiAbortRef.current?.abort();
						aiAbortRef.current = null;
						break;
					case 'chat_send': {
						const chatAbort = new AbortController();
						aiAbortRef.current = chatAbort;
						void (async () => {
							let generatedCode: string | undefined;
							let responseText = '';
							try {
								for await (const msg of runAgent(effect.message, effect.context, {abortController: chatAbort})) {
									if (msg.type === 'text') {
										responseText += msg.text;
									} else if (msg.type === 'done') {
										generatedCode = msg.code;
									} else if (msg.type === 'error') {
										apply(stateRef, setState, runEffectsRef, {
											type: 'chat_error',
											message: msg.message,
										});
										return;
									}
								}
								apply(stateRef, setState, runEffectsRef, {
									type: 'chat_response',
									content: responseText || 'Done.',
									code: generatedCode,
								});
							} catch (error) {
								apply(stateRef, setState, runEffectsRef, {
									type: 'chat_error',
									message: error instanceof Error ? error.message : String(error),
								});
							}
						})();
						break;
					}
				}
			}
		},
		[exit],
	);
	runEffectsRef.current = runEffects;

	useEffect(() => {
		if (!initialFilePath) return;
		const resolved = path.resolve(initialFilePath);
		if (!fs.existsSync(resolved)) return;
		runEffects([{type: 'load_file', path: resolved}]);
	}, [initialFilePath, runEffects]);

	const handleKey = useCallback(
		(key: KeyEvent) => {
			const {nextState, effects} = reduceKey(stateRef.current, key);
			stateRef.current = nextState;
			setState(nextState);
			runEffects(effects);
		},
		[runEffects],
	);

	useKeypress(handleKey, true, keypressOptions);

	// Interleaved view takes over the whole screen
	if (state.chat.fullScreen) {
		return (
			<Box flexDirection="column" paddingX={1}>
				<TitleBar state={state} />
				<InterleavedView state={state} highlightCache={highlightCacheRef.current} />
				<StatusBar state={state} />
			</Box>
		);
	}

	return (
		<Box flexDirection="column" paddingX={1}>
			<TitleBar state={state} />
			<Box flexDirection="column" marginTop={1}>
				{state.showHelp ? (
					<Help />
				) : (
					<NotebookView state={state} highlightCache={highlightCacheRef.current} />
				)}
			</Box>
			{state.hoverInfo && <HoverPopup text={state.hoverInfo} />}
			{(state.ai.promptMode || state.ai.confirmMode || state.ai.editMode) && <AiPopup ai={state.ai} />}
			{state.chat.visible && <ChatSidebar chat={state.chat} />}
			<StatusBar state={state} />
			{debugEnabled && <DebugBar debugInfo={debugInfo} />}
		</Box>
	);
}


function createInitialState(viewMode: ViewMode, filePath?: string): State {
	const notebook = newNotebook(viewMode);
	const first = notebook.cells[0]!;
	const buffers: Record<string, TextBuffer> = {[first.id]: createBuffer(first.source)};

	let appMode: AppMode = 'navigation';
	let vim = defaultVimState();

	if (viewMode === 'repl') {
		appMode = 'editor';
		vim = {...vim, mode: {type: 'insert'} as const};
	}

	return {
		viewMode,
		appMode,
		vim,
		notebook,
		buffers,
		executingCellId: null,
		executionState: 'idle',
		advanceOnComplete: false,
		statusMessage: 'Shift/Alt+Enter to execute, Ctrl+D or :q to quit',
		commandLine: '',
		showHelp: false,
		exitPromptActive: false,
		filePath: filePath ? path.resolve(filePath) : null,
		connected: false,
		sessionInfo: '',
		execCount: 1,
		lspConnected: false,
		hoverInfo: null,
		ghostText: null,
		completionPrefix: '',
		diagnostics: {},
		contextCache: [],
		ai: {
			promptMode: false,
			promptBuffer: '',
			pendingCode: null,
			confirmMode: false,
			editMode: false,
			tokensIn: 0,
			tokensOut: 0,
			streaming: false,
			error: null,
		},
		chat: {
			visible: false,
			fullScreen: false,
			messages: [],
			inputBuffer: '',
			streaming: false,
		},
	};
}

function reduceKey(state: State, key: KeyEvent): {nextState: State; effects: Effect[]} {
	// Exit prompt handling
	if (state.exitPromptActive) {
		return reduceExitPrompt(state, key);
	}

	// Global quit (Ctrl+D)
	if (key.ctrl && key.code.type === 'char' && key.code.char === 'd') {
		return requestQuitOrExit(state);
	}

	// Toggle help
	if (key.code.type === 'char' && key.code.char === '?' && state.appMode === 'navigation') {
		return {nextState: {...state, showHelp: !state.showHelp}, effects: []};
	}

	if (state.showHelp) {
		if (key.code.type === 'esc' || (key.code.type === 'char' && key.code.char === '?')) {
			return {nextState: {...state, showHelp: false}, effects: []};
		}
		return {nextState: state, effects: []};
	}

	// AI prompt mode handling
	if (state.ai.promptMode || state.ai.confirmMode) {
		return reduceAiPrompt(state, key);
	}

	// Interleaved view (full screen chat) input handling
	if (state.chat.fullScreen) {
		return reduceInterleavedInput(state, key);
	}

	// Chat sidebar input handling
	if (state.chat.visible) {
		return reduceChatInput(state, key);
	}

	switch (state.appMode) {
		case 'command':
			return reduceCommand(state, key);
		case 'navigation':
			return reduceNavigation(state, key);
		case 'editor':
			return reduceEditor(state, key);
	}
}

function reduceExitPrompt(state: State, key: KeyEvent): {nextState: State; effects: Effect[]} {
	if (key.code.type === 'char') {
		if (key.code.char === 'y' || key.code.char === 'Y') {
			if (!state.filePath) {
				return {
					nextState: {...state, exitPromptActive: false, statusMessage: 'No file path. Use :w <path>.'},
					effects: [],
				};
			}

			return {
				nextState: {...state, exitPromptActive: false},
				effects: [{type: 'save_file', path: state.filePath, thenExit: true}],
			};
		}

		if (key.code.char === 'n' || key.code.char === 'N') {
			return {nextState: {...state, exitPromptActive: false}, effects: [{type: 'exit'}]};
		}

		if (key.code.char === 'c' || key.code.char === 'C' || key.code.char === 'q') {
			return {
				nextState: {...state, exitPromptActive: false, statusMessage: 'Cancelled exit'},
				effects: [],
			};
		}
	}

	if (key.code.type === 'esc') {
		return {nextState: {...state, exitPromptActive: false, statusMessage: 'Cancelled exit'}, effects: []};
	}

	return {nextState: state, effects: []};
}

function reduceAiPrompt(state: State, key: KeyEvent): {nextState: State; effects: Effect[]} {
	const ai = state.ai;

	// Escape cancels prompt mode
	if (key.code.type === 'esc') {
		return {
			nextState: {
				...state,
				ai: {...ai, promptMode: false, confirmMode: false, promptBuffer: '', pendingCode: null, error: null},
			},
			effects: [],
		};
	}

	// In confirm mode (y/n/e after generation)
	if (ai.confirmMode && ai.pendingCode) {
		if (key.code.type === 'char') {
			if (key.code.char === 'y') {
				// Apply the generated code
				const cell = focusedCell(state.notebook);
				if (cell) {
					const buffer = state.buffers[cell.id] ?? createBuffer('');
					const newBuffer = insertText(buffer, ai.pendingCode);
					return {
						nextState: {
							...state,
							buffers: {...state.buffers, [cell.id]: newBuffer},
							ai: {...ai, confirmMode: false, pendingCode: null, promptBuffer: ''},
							statusMessage: 'Code applied',
						},
						effects: [],
					};
				}
			} else if (key.code.char === 'n') {
				return {
					nextState: {
						...state,
						ai: {...ai, confirmMode: false, pendingCode: null, promptBuffer: ''},
						statusMessage: 'Cancelled',
					},
					effects: [],
				};
			} else if (key.code.char === 'e') {
				// Edit mode - put the code in prompt buffer for editing
				return {
					nextState: {
						...state,
						ai: {...ai, editMode: true, promptBuffer: ai.pendingCode, confirmMode: false},
					},
					effects: [],
				};
			}
		}
		return {nextState: state, effects: []};
	}

	// In edit mode (full vim editing of generated code)
	if (ai.editMode) {
		if (key.code.type === 'enter') {
			// Apply the edited code
			const cell = focusedCell(state.notebook);
			if (cell) {
				const buffer = state.buffers[cell.id] ?? createBuffer('');
				const newBuffer = insertText(buffer, ai.promptBuffer);
				return {
					nextState: {
						...state,
						buffers: {...state.buffers, [cell.id]: newBuffer},
						ai: {...ai, editMode: false, promptMode: false, promptBuffer: '', pendingCode: null},
						statusMessage: 'Code applied',
					},
					effects: [],
				};
			}
		}
		// Handle typing in edit mode
		if (key.code.type === 'char' && !key.ctrl && key.code.char) {
			return {nextState: {...state, ai: {...ai, promptBuffer: ai.promptBuffer + key.code.char}}, effects: []};
		}
		if (key.code.type === 'backspace') {
			return {nextState: {...state, ai: {...ai, promptBuffer: ai.promptBuffer.slice(0, -1)}}, effects: []};
		}
		return {nextState: state, effects: []};
	}

	// In prompt mode (typing prompt)
	if (ai.promptMode) {
		if (key.code.type === 'enter' && ai.promptBuffer.trim()) {
			// Submit prompt
			const cell = focusedCell(state.notebook);
			const context = buildNotebookContext(state.notebook, state.contextCache, cell?.id ?? '');
			return {
				nextState: {...state, ai: {...ai, streaming: true}},
				effects: [{type: 'ai_run', prompt: ai.promptBuffer, context}],
			};
		}
		if (key.code.type === 'char' && !key.ctrl && key.code.char) {
			return {nextState: {...state, ai: {...ai, promptBuffer: ai.promptBuffer + key.code.char}}, effects: []};
		}
		if (key.code.type === 'backspace') {
			return {nextState: {...state, ai: {...ai, promptBuffer: ai.promptBuffer.slice(0, -1)}}, effects: []};
		}
	}

	return {nextState: state, effects: []};
}

function reduceChatInput(state: State, key: KeyEvent): {nextState: State; effects: Effect[]} {
	const chat = state.chat;

	// Escape closes chat
	if (key.code.type === 'esc') {
		return {
			nextState: {...state, chat: {...chat, visible: false}},
			effects: [],
		};
	}

	// Ctrl+L also closes chat (toggle)
	if (isCtrlChar(key, 'l')) {
		return {
			nextState: {...state, chat: {...chat, visible: false}},
			effects: [],
		};
	}

	// 'y' in chat to insert last AI code at cursor (if there's code)
	if (key.code.type === 'char' && key.code.char === 'y' && !chat.streaming) {
		const lastAssistant = [...chat.messages].reverse().find(m => m.role === 'assistant' && m.code);
		if (lastAssistant?.code) {
			const cell = focusedCell(state.notebook);
			if (cell) {
				const buffer = state.buffers[cell.id] ?? createBuffer(cell.source);
				const newBuffer = insertText(buffer, lastAssistant.code);
				return {
					nextState: {
						...state,
						buffers: {...state.buffers, [cell.id]: newBuffer},
						chat: {...chat, visible: false},
						statusMessage: 'Code inserted',
					},
					effects: [],
				};
			}
		}
	}

	// Enter sends message
	if (key.code.type === 'enter' && chat.inputBuffer.trim() && !chat.streaming) {
		const userMessage: ChatMessage = {
			role: 'user',
			content: chat.inputBuffer.trim(),
			timestamp: Date.now(),
		};
		const cell = focusedCell(state.notebook);
		const context = buildNotebookContext(state.notebook, state.contextCache, cell?.id ?? '');
		return {
			nextState: {
				...state,
				chat: {
					...chat,
					messages: [...chat.messages, userMessage],
					inputBuffer: '',
					streaming: true,
				},
			},
			effects: [{type: 'chat_send', message: chat.inputBuffer.trim(), context}],
		};
	}

	// Typing in chat input
	if (key.code.type === 'char' && !key.ctrl && key.code.char) {
		return {nextState: {...state, chat: {...chat, inputBuffer: chat.inputBuffer + key.code.char}}, effects: []};
	}

	if (key.code.type === 'backspace') {
		return {nextState: {...state, chat: {...chat, inputBuffer: chat.inputBuffer.slice(0, -1)}}, effects: []};
	}

	return {nextState: state, effects: []};
}

function reduceInterleavedInput(state: State, key: KeyEvent): {nextState: State; effects: Effect[]} {
	const chat = state.chat;

	// Escape closes interleaved view
	if (key.code.type === 'esc') {
		return {
			nextState: {...state, chat: {...chat, fullScreen: false}},
			effects: [],
		};
	}

	// Ctrl+Shift+L also closes (toggle)
	if (isCtrlChar(key, 'l') && key.shift) {
		return {
			nextState: {...state, chat: {...chat, fullScreen: false}},
			effects: [],
		};
	}

	// Ctrl+L switches to sidebar mode
	if (isCtrlChar(key, 'l') && !key.shift) {
		return {
			nextState: {...state, chat: {...chat, fullScreen: false, visible: true}},
			effects: [],
		};
	}

	// j/k to navigate cells
	if (key.code.type === 'char' && key.code.char === 'j' && !chat.inputBuffer) {
		return {
			nextState: {...state, notebook: nextCell(state.notebook)},
			effects: [],
		};
	}
	if (key.code.type === 'char' && key.code.char === 'k' && !chat.inputBuffer) {
		return {
			nextState: {...state, notebook: prevCell(state.notebook)},
			effects: [],
		};
	}

	// Enter on cell executes it
	if (key.code.type === 'enter' && !chat.inputBuffer && !key.shift) {
		const cell = focusedCell(state.notebook);
		if (cell && cell.type === 'code') {
			return {
				nextState: {...state, executingCellId: cell.id, executionState: 'busy'},
				effects: [{type: 'kernel_execute', id: cell.id, code: cell.source}],
			};
		}
	}

	// Shift+Enter sends chat message
	if (key.code.type === 'enter' && key.shift && chat.inputBuffer.trim() && !chat.streaming) {
		const userMessage: ChatMessage = {
			role: 'user',
			content: chat.inputBuffer.trim(),
			timestamp: Date.now(),
		};
		const cell = focusedCell(state.notebook);
		const context = buildNotebookContext(state.notebook, state.contextCache, cell?.id ?? '');
		return {
			nextState: {
				...state,
				chat: {
					...chat,
					messages: [...chat.messages, userMessage],
					inputBuffer: '',
					streaming: true,
				},
			},
			effects: [{type: 'chat_send', message: chat.inputBuffer.trim(), context}],
		};
	}

	// 'y' to insert last AI code at cursor
	if (key.code.type === 'char' && key.code.char === 'y' && !chat.inputBuffer && !chat.streaming) {
		const lastAssistant = [...chat.messages].reverse().find(m => m.role === 'assistant' && m.code);
		if (lastAssistant?.code) {
			const cell = focusedCell(state.notebook);
			if (cell) {
				const buffer = state.buffers[cell.id] ?? createBuffer(cell.source);
				const newBuffer = insertText(buffer, lastAssistant.code);
				return {
					nextState: {
						...state,
						buffers: {...state.buffers, [cell.id]: newBuffer},
						notebook: updateCellSource(state.notebook, cell.id, bufferText(newBuffer)),
						statusMessage: 'Code inserted',
					},
					effects: [],
				};
			}
		}
	}

	// Typing in input (when inputBuffer has content or starting new input)
	if (key.code.type === 'char' && !key.ctrl && key.code.char) {
		return {nextState: {...state, chat: {...chat, inputBuffer: chat.inputBuffer + key.code.char}}, effects: []};
	}

	if (key.code.type === 'backspace') {
		return {nextState: {...state, chat: {...chat, inputBuffer: chat.inputBuffer.slice(0, -1)}}, effects: []};
	}

	return {nextState: state, effects: []};
}

function reduceCommand(state: State, key: KeyEvent): {nextState: State; effects: Effect[]} {
	if (key.code.type === 'esc') {
		return {
			nextState: {...state, appMode: 'navigation', commandLine: ''},
			effects: [],
		};
	}

	if (key.code.type === 'enter') {
		const {nextState, effects} = executeCommand(state, state.commandLine.trim());
		return {nextState: {...nextState, appMode: 'navigation', commandLine: ''}, effects};
	}

	if (key.code.type === 'backspace') {
		return {nextState: {...state, commandLine: state.commandLine.slice(0, -1)}, effects: []};
	}

	if (key.code.type === 'char' && !key.ctrl && key.code.char) {
		return {nextState: {...state, commandLine: state.commandLine + key.code.char}, effects: []};
	}

	return {nextState: state, effects: []};
}

function executeCommand(state: State, commandLine: string): {nextState: State; effects: Effect[]} {
	if (!commandLine) return {nextState: state, effects: []};

	const [cmd, rest] = splitOnce(commandLine, ' ');
	const arg = rest?.trim();

	switch (cmd) {
		case 'q':
		case 'quit': {
			if (state.notebook.modified) {
				return {nextState: requestQuit(state), effects: []};
			}

			return {nextState: state, effects: [{type: 'exit'}]};
		}

		case 'q!':
			return {nextState: state, effects: [{type: 'exit'}]};

		case 'w':
		case 'write': {
			const target = arg ? path.resolve(arg) : state.filePath;
			if (!target) {
				return {nextState: {...state, statusMessage: 'Usage: :w <filename>'}, effects: []};
			}
			return {nextState: state, effects: [{type: 'save_file', path: target, thenExit: false}]};
		}

		case 'wq':
		case 'x': {
			const target = arg ? path.resolve(arg) : state.filePath;
			if (!target) {
				return {nextState: {...state, statusMessage: 'Usage: :wq <filename>'}, effects: []};
			}
			return {nextState: state, effects: [{type: 'save_file', path: target, thenExit: true}]};
		}

		case 'e':
		case 'edit': {
			if (!arg) {
				return {nextState: {...state, statusMessage: 'Usage: :e <filename>'}, effects: []};
			}
			return {nextState: state, effects: [{type: 'load_file', path: path.resolve(arg)}]};
		}
	}

	return {nextState: {...state, statusMessage: `Unknown command: ${cmd}`}, effects: []};
}

function reduceNavigation(state: State, key: KeyEvent): {nextState: State; effects: Effect[]} {
	// Enter edit mode (without modifiers)
	if (
		key.code.type === 'enter' &&
		!key.shift &&
		!key.ctrl &&
		!key.alt
	) {
		return {nextState: {...state, appMode: 'editor'}, effects: []};
	}

	// Navigation
	if (isKeyChar(key, 'j') || isArrow(key, 'down')) {
		return {nextState: ensureFocusedBuffer(nextFocus(syncFocusedBuffer(state), 'next')), effects: []};
	}

	if (isKeyChar(key, 'k') || isArrow(key, 'up')) {
		return {nextState: ensureFocusedBuffer(nextFocus(syncFocusedBuffer(state), 'prev')), effects: []};
	}

	// Execution shortcuts
	if (key.code.type === 'enter' && (key.shift || key.alt)) {
		const {nextState, effects} = executeFocusedCell(state, {advance: true});
		return {nextState: ensureFocusedBuffer(nextState), effects};
	}

	if (key.code.type === 'enter' && key.ctrl) {
		const {nextState, effects} = executeFocusedCell(state, {advance: false});
		return {nextState, effects};
	}

	// Cell manipulation
	if (isCtrlChar(key, 'd')) {
		return requestQuitOrExit(state);
	}

	if (isKeyChar(key, 'x')) {
		const nextState = ensureFocusedBuffer({
			...state,
			notebook: deleteFocusedCell(state.notebook),
		});
		return {nextState, effects: []};
	}

	if (isKeyChar(key, 'a')) {
		const notebook = insertCellAbove(state.notebook, 'code');
		const nextState = ensureFocusedBuffer({...state, notebook});
		return {nextState, effects: []};
	}

	if (isKeyChar(key, 'b')) {
		const notebook = insertCellBelow(state.notebook, 'code');
		const nextState = ensureFocusedBuffer({...state, notebook});
		return {nextState, effects: []};
	}

	// Toggle cell type (code <-> markdown)
	if (isKeyChar(key, 'm')) {
		const cell = focusedCell(state.notebook);
		if (cell) {
			const newType = cell.type === 'code' ? 'markdown' : 'code';
			const notebook = updateCell(state.notebook, cell.id, c => ({...c, type: newType}));
			return {nextState: {...state, notebook, statusMessage: `Cell type: ${newType}`}, effects: []};
		}
	}

	// Command
	if (isKeyChar(key, ':')) {
		return {nextState: {...state, appMode: 'command', commandLine: ''}, effects: []};
	}

	// Toggle view
	if (isCtrlChar(key, 'g') || isCtrlChar(key, 't')) {
		return {nextState: toggleViewMode(state), effects: []};
	}

	// Quit
	if (isKeyChar(key, 'q')) {
		if (state.notebook.modified) {
			return {nextState: {...state, statusMessage: 'Unsaved changes. Use :q! to force quit or :wq'}, effects: []};
		}
		return {nextState: state, effects: [{type: 'exit'}]};
	}

	return {nextState: state, effects: []};
}

function reduceEditor(state: State, key: KeyEvent): {nextState: State; effects: Effect[]} {
	// Dismiss hover/ghost text with Escape
	if (key.code.type === 'esc' && (state.hoverInfo || state.ghostText)) {
		return {nextState: {...state, hoverInfo: null, ghostText: null, completionPrefix: ''}, effects: []};
	}

	// Tab accepts ghost text completion
	if (state.ghostText && key.code.type === 'tab' && !key.shift) {
		const cell = focusedCell(state.notebook);
		if (cell) {
			const buffer = state.buffers[cell.id] ?? createBuffer(cell.source);
			const newBuffer = insertText(buffer, state.ghostText);
			return {
				nextState: {
					...state,
					buffers: {...state.buffers, [cell.id]: newBuffer},
					notebook: updateCellSource(state.notebook, cell.id, bufferText(newBuffer)),
					ghostText: null,
					completionPrefix: '',
				},
				effects: [],
			};
		}
	}

	// Ctrl+C: interrupt if running
	if (isCtrlChar(key, 'c')) {
		if (state.executingCellId) {
			return {nextState: {...state, statusMessage: 'Interrupting...'}, effects: [{type: 'kernel_interrupt'}]};
		}
		return {nextState: {...state, statusMessage: 'Nothing running. Use Ctrl+D or :q to quit'}, effects: []};
	}

	// Escape to Navigation mode (if in Normal mode)
	if (key.code.type === 'esc' && state.vim.mode.type === 'normal') {
		return {nextState: {...state, appMode: 'navigation'}, effects: []};
	}

	// Command mode entry
	if (isKeyChar(key, ':') && state.vim.mode.type === 'normal') {
		return {nextState: {...state, appMode: 'command', commandLine: ''}, effects: []};
	}

	// Ctrl+D to quit (EOF behavior)
	if (isCtrlChar(key, 'd')) {
		return requestQuitOrExit(state);
	}

	// Ctrl+K to enter AI prompt mode (both normal and insert mode, Cursor-style)
	if (isCtrlChar(key, 'k')) {
		return {
			nextState: {...state, ai: {...state.ai, promptMode: true, promptBuffer: ''}},
			effects: [],
		};
	}

	// Ctrl+L to toggle chat sidebar (Cursor-style)
	if (isCtrlChar(key, 'l') && !key.shift) {
		return {
			nextState: {...state, chat: {...state.chat, visible: true}},
			effects: [],
		};
	}

	// Ctrl+Shift+L to toggle interleaved view (full screen chat)
	if (isCtrlChar(key, 'l') && key.shift) {
		return {
			nextState: {...state, chat: {...state.chat, fullScreen: true, visible: false}},
			effects: [],
		};
	}

	// Ctrl+Space to trigger LSP completions (manual trigger)
	if (key.ctrl && key.code.type === 'char' && key.code.char === ' ' && state.lspConnected) {
		const cell = focusedCell(state.notebook);
		if (cell) {
			const buffer = state.buffers[cell.id] ?? createBuffer(cell.source);
			return {
				nextState: state,
				effects: [{type: 'lsp_complete', row: buffer.cursor.row, col: buffer.cursor.col}],
			};
		}
	}

	const cell = focusedCell(state.notebook);
	if (!cell) return {nextState: state, effects: []};

	const buffer = state.buffers[cell.id] ?? createBuffer(cell.source);

	// Cross-cell navigation from Normal mode at boundaries
	if (state.vim.mode.type === 'normal') {
		if ((isKeyChar(key, 'k') || isArrow(key, 'up')) && buffer.cursor.row === 0) {
			const next = ensureFocusedBuffer(nextFocus(syncFocusedBuffer(state), 'prev'));
			return {nextState: next, effects: []};
		}

		if (
			(isKeyChar(key, 'j') || isArrow(key, 'down')) &&
			buffer.cursor.row >= buffer.lines.length - 1
		) {
			const next = ensureFocusedBuffer(nextFocus(syncFocusedBuffer(state), 'next'));
			return {nextState: next, effects: []};
		}
	}

	// Execution shortcuts (handled at app layer to avoid conflicting with Insert-mode newline)
	if (key.code.type === 'enter') {
		if (key.ctrl) {
			const {nextState, effects} = executeFocusedCell(state, {advance: false});
			return {nextState, effects};
		}

		if (key.shift || key.alt) {
			const {nextState, effects} = executeFocusedCell(state, {advance: true});
			return {nextState: ensureFocusedBuffer(nextState), effects};
		}
	}

	// Vim handling
	const {vim, buffer: nextBuffer, action} = handleVimKey(state.vim, key, buffer);

	let nextState: State = {
		...state,
		vim,
		buffers: {...state.buffers, [cell.id]: nextBuffer},
		notebook: updateCellSource(state.notebook, cell.id, bufferText(nextBuffer)),
	};

	const effects: Effect[] = [];

	switch (action.type) {
		case 'none':
			break;
		case 'enter_command':
			nextState = {...nextState, appMode: 'command', commandLine: ''};
			break;
		case 'execute': {
			const result = executeFocusedCell(nextState, {advance: false});
			nextState = result.nextState;
			effects.push(...result.effects);
			break;
		}
		case 'execute_and_next': {
			const result = executeFocusedCell(nextState, {advance: true});
			nextState = ensureFocusedBuffer(result.nextState);
			effects.push(...result.effects);
			break;
		}
		case 'next_cell':
			nextState = ensureFocusedBuffer(nextFocus(syncFocusedBuffer(nextState), 'next'));
			break;
		case 'prev_cell':
			nextState = ensureFocusedBuffer(nextFocus(syncFocusedBuffer(nextState), 'prev'));
			break;
		case 'toggle_view':
			nextState = toggleViewMode(nextState);
			break;
		case 'lsp_hover':
			effects.push({type: 'lsp_hover', row: nextBuffer.cursor.row, col: nextBuffer.cursor.col});
			break;
		case 'lsp_definition':
			effects.push({type: 'lsp_definition', row: nextBuffer.cursor.row, col: nextBuffer.cursor.col});
			break;
		case 'lsp_references':
			effects.push({type: 'lsp_references', row: nextBuffer.cursor.row, col: nextBuffer.cursor.col});
			break;
		case 'lsp_complete':
			effects.push({type: 'lsp_complete', row: nextBuffer.cursor.row, col: nextBuffer.cursor.col});
			break;
	}

	// Clear ghost text on typing (no auto-trigger - use Ctrl+Space for completions)
	if (vim.mode.type === 'insert' && (key.code.type === 'char' || key.code.type === 'backspace' || key.code.type === 'delete' || key.code.type === 'enter')) {
		nextState = {...nextState, ghostText: null, completionPrefix: ''};
	}

	return {nextState, effects};
}

function executeFocusedCell(
	state: State,
	{advance}: {advance: boolean},
): {nextState: State; effects: Effect[]} {
	const cell = focusedCell(state.notebook);
	if (!cell) return {nextState: state, effects: []};
	if (cell.type !== 'code') return {nextState: state, effects: []};

	const buffer = state.buffers[cell.id] ?? createBuffer(cell.source);
	const code = bufferText(buffer);

	let notebook = state.notebook;
	notebook = updateCellSource(notebook, cell.id, code);
	notebook = updateCell(notebook, cell.id, c => ({
		...c,
		outputs: [],
		meta: {...c.meta, exec_count: state.execCount},
	}));

	const nextState: State = {
		...state,
		notebook: {...notebook, modified: true},
		executingCellId: cell.id,
		executionState: 'busy',
		advanceOnComplete: advance,
		statusMessage: 'Executing…',
	};

	return {nextState, effects: [{type: 'kernel_execute', id: cell.id, code}]};
}

function requestQuit(state: State): State {
	if (state.notebook.modified) {
		return {
			...state,
			exitPromptActive: true,
			statusMessage: 'Unsaved changes. Save? [y]es/[n]o/[c]ancel',
		};
	}

	return state;
}

function requestQuitOrExit(state: State): {nextState: State; effects: Effect[]} {
	if (state.notebook.modified) {
		return {nextState: requestQuit(state), effects: []};
	}

	return {nextState: state, effects: [{type: 'exit'}]};
}

function ensureFocusedBuffer(state: State): State {
	const cell = focusedCell(state.notebook);
	if (!cell) return state;
	if (state.buffers[cell.id]) return state;

	return {...state, buffers: {...state.buffers, [cell.id]: createBuffer(cell.source)}};
}

function syncFocusedBuffer(state: State): State {
	const cell = focusedCell(state.notebook);
	if (!cell) return state;
	const buffer = state.buffers[cell.id];
	if (!buffer) return state;
	return {...state, notebook: updateCellSource(state.notebook, cell.id, bufferText(buffer))};
}

function nextFocus(
	state: State,
	direction: 'next' | 'prev',
	{createIfMissing = false}: {createIfMissing?: boolean} = {},
): State {
	let notebook = state.notebook;
	notebook = direction === 'next' ? nextCell(notebook) : prevCell(notebook);

	if (createIfMissing && notebook.focused === state.notebook.focused) {
		notebook = insertCellBelow(notebook, 'code');
	}

	return {...state, notebook};
}

function toggleView(viewMode: ViewMode): ViewMode {
	return viewMode === 'repl' ? 'tui' : 'repl';
}

function toggleViewMode(state: State): State {
	const viewMode = toggleView(state.viewMode);

	let nextState: State = {
		...state,
		viewMode,
		statusMessage: `Switched to ${viewMode === 'repl' ? 'REPL' : 'TUI'} view (Ctrl+G to toggle)`,
	};

	if (viewMode === 'repl') {
		nextState = {
			...nextState,
			notebook: {...nextState.notebook, focused: nextState.notebook.cells.length - 1},
			appMode: 'editor',
			vim: {...defaultVimState(), mode: {type: 'insert'} as const},
		};
		nextState = ensureFocusedBuffer(nextState);
	} else {
		nextState = {
			...nextState,
			appMode: 'navigation',
			vim: defaultVimState(),
		};
	}

	return nextState;
}

function isKeyChar(key: KeyEvent, ch: string): boolean {
	return key.code.type === 'char' && key.code.char === ch && !key.ctrl;
}

function isCtrlChar(key: KeyEvent, ch: string): boolean {
	return key.code.type === 'char' && key.code.char === ch && key.ctrl;
}

function isArrow(key: KeyEvent, direction: 'up' | 'down' | 'left' | 'right'): boolean {
	return key.code.type === 'arrow' && key.code.direction === direction;
}

function updateCellSource(notebook: Notebook, cellId: string, source: string): Notebook {
	return updateCell(notebook, cellId, c => ({...c, source}));
}

function updateCell(notebook: Notebook, cellId: string, updater: (cell: Cell) => Cell): Notebook {
	const cells = notebook.cells.map(cell => (cell.id === cellId ? updater(cell) : cell));
	return {...notebook, cells, modified: true};
}

function splitOnce(input: string, sep: string): [string, string | undefined] {
	const idx = input.indexOf(sep);
	if (idx === -1) return [input, undefined];
	return [input.slice(0, idx), input.slice(idx + sep.length)];
}

function TitleBar({state}: {state: State}) {
	const filename = state.filePath ? path.basename(state.filePath) : 'untitled.tb';
	return (
		<Box flexDirection="row" justifyContent="space-between">
			<Text bold>
				turbobook · {filename} {state.notebook.modified ? '[+]' : ''}
			</Text>
			<Text dimColor>
				{state.connected ? state.sessionInfo : 'connecting…'} · {state.viewMode.toUpperCase()} ·{' '}
				{state.executionState}
			</Text>
		</Box>
	);
}

function NotebookView({state, highlightCache}: {state: State; highlightCache: HighlightCache}) {
	const {cells, focused} = state.notebook;
	const windowSize = 5; // Show up to 5 cells at a time

	// Calculate visible window centered on focused cell
	let start = Math.max(0, focused - Math.floor(windowSize / 2));
	const end = Math.min(cells.length, start + windowSize);
	start = Math.max(0, end - windowSize); // Adjust if at end

	const visible = cells.slice(start, end);
	const hasAbove = start > 0;
	const hasBelow = end < cells.length;

	return (
		<Box flexDirection="column">
			{hasAbove && (
				<Text dimColor>↑ {start} more cell{start > 1 ? 's' : ''} above</Text>
			)}
			{visible.map((cell, offset) => (
				<CellView
					key={cell.id}
					cell={cell}
					index={start + offset}
					state={state}
					highlightCache={highlightCache}
				/>
			))}
			{hasBelow && (
				<Text dimColor>↓ {cells.length - end} more cell{cells.length - end > 1 ? 's' : ''} below</Text>
			)}
		</Box>
	);
}

function CellView({cell, index, state, highlightCache}: {cell: Cell; index: number; state: State; highlightCache: HighlightCache}) {
	const isFocused = index === state.notebook.focused;
	const isExecuting = state.executingCellId === cell.id;

	const buffer = isFocused ? state.buffers[cell.id] : undefined;
	const promptNum =
		cell.meta.exec_count ??
		(isFocused && state.viewMode === 'repl' ? state.execCount : index + 1);

	// Get diagnostics for this cell
	const cellDiagnostics = state.diagnostics[cell.id] ?? [];
	const errors = cellDiagnostics.filter(d => d.severity === 1);
	const warnings = cellDiagnostics.filter(d => d.severity === 2);
	const diagIndicator = errors.length > 0
		? <Text color="red"> ✗{errors.length}</Text>
		: warnings.length > 0
			? <Text color="yellow"> ⚠{warnings.length}</Text>
			: null;

	return (
		<Box flexDirection="column" marginBottom={1}>
			<Text color={isFocused ? 'cyan' : undefined} bold={isFocused}>
				In [{promptNum}]: {cell.type}
				{isExecuting ? '  ◐ running' : ''}
				{diagIndicator}
			</Text>
			<Box flexDirection="column" paddingLeft={2}>
				{renderSourceLines(cell, buffer, state, isFocused, highlightCache)}
			</Box>
			{isFocused && errors.length > 0 && (
				<Box paddingLeft={2}>
					<Text color="red" dimColor>{errors[0]!.message}</Text>
				</Box>
			)}
			{cell.outputs.length > 0 && (
				<Box flexDirection="column" paddingLeft={2} marginTop={1}>
					{renderOutputs(cell.outputs)}
				</Box>
			)}
		</Box>
	);
}

function renderSourceLines(cell: Cell, buffer: TextBuffer | undefined, state: State, focused: boolean, highlightCache: HighlightCache) {
	// When focused in editor mode, show raw source with cursor
	if (focused && state.appMode === 'editor' && buffer) {
		return renderBuffer(buffer, state.vim, cell.id, cell.source, highlightCache, state.ghostText);
	}

	const source = cell.source;
	if (!source.trim()) return <Text dimColor>(empty)</Text>;

	// Markdown cells: render parsed markdown when not editing
	if (cell.type === 'markdown') {
		const mdTokens = parseMarkdown(source);
		return renderMarkdown(mdTokens, highlightCache, cell.id);
	}

	// Code cells: render with syntax highlighting
	const lines = source.split('\n');
	const tokens = highlightCache.getTokens(cell.id, source);
	if (!tokens) {
		return lines.map((line, i) => <Text key={i}>{line}</Text>);
	}

	return lines.map((line, row) => {
		const lineTokens = tokens[row];
		if (!lineTokens || lineTokens.length === 0) {
			return <Text key={row}>{line}</Text>;
		}
		return (
			<Text key={row}>
				{lineTokens.map((tok, i) => {
					const style = theme[tok.type];
					return (
						<Text
							key={i}
							color={style.color}
							bold={style.bold}
							italic={style.italic}
							dimColor={style.dimColor}
						>
							{tok.text}
						</Text>
					);
				})}
			</Text>
		);
	});
}

function renderBuffer(buffer: TextBuffer, vim: VimState, cellId: string, source: string, highlightCache: HighlightCache, ghostText: string | null) {
	// Get visual selection range if in visual mode
	const selection = vim.mode.type === 'visual'
		? getVisualRange(buffer, vim.mode.start, vim.mode.visualType)
		: null;

	// Get tokens for this cell (may be null if not ready)
	const allTokens = highlightCache.getTokens(cellId, source);

	return buffer.lines.map((line, row) => {
		const col = buffer.cursor.col;
		const isCursorRow = row === buffer.cursor.row;
		const lineTokens = allTokens?.[row];
		// Only show ghost text on cursor row, in insert mode
		const showGhost = isCursorRow && ghostText && vim.mode.type === 'insert';

		// Check if this row has any selection
		const hasSelection = selection &&
			row >= selection.from.row &&
			row <= selection.to.row;

		// Simple case: no cursor, no selection - just render tokens
		if (!hasSelection && !isCursorRow) {
			return renderTokenizedLine(line, lineTokens, row);
		}

		// Calculate selection boundaries for this row
		let selStart = 0;
		let selEnd = line.length;

		if (hasSelection && selection) {
			if (vim.mode.type === 'visual' && vim.mode.visualType === 'line') {
				selStart = 0;
				selEnd = line.length;
			} else {
				if (row === selection.from.row) {
					selStart = selection.from.col;
				}
				if (row === selection.to.row) {
					selEnd = Math.min(selection.to.col, line.length);
				}
			}
		}

		// Cursor row without selection - render with cursor overlay and ghost text
		if (!hasSelection) {
			return renderTokenizedLineWithCursor(line, lineTokens, row, col, showGhost ? ghostText : null);
		}

		// Selection with or without cursor
		return renderTokenizedLineWithSelection(line, lineTokens, row, selStart, selEnd, isCursorRow ? col : null);
	});
}

// Render a line with syntax highlighting only
function renderTokenizedLine(line: string, tokens: Token[] | undefined, row: number): React.ReactNode {
	if (!tokens || tokens.length === 0) {
		return <Text key={row}>{line}</Text>;
	}
	return (
		<Text key={row}>
			{tokens.map((tok, i) => {
				const style = theme[tok.type];
				return (
					<Text
						key={i}
						color={style.color}
						bold={style.bold}
						italic={style.italic}
						dimColor={style.dimColor}
					>
						{tok.text}
					</Text>
				);
			})}
		</Text>
	);
}

// Render a line with cursor overlay on tokens, and optional ghost text
function renderTokenizedLineWithCursor(line: string, tokens: Token[] | undefined, row: number, cursorCol: number, ghostText: string | null): React.ReactNode {
	const col = Math.max(0, Math.min(cursorCol, line.length));
	const cursorChar = col < line.length ? line[col]! : (ghostText ? ghostText[0]! : ' ');
	const ghostAfterCursor = ghostText && col >= line.length ? ghostText.slice(1) : (ghostText ?? '');

	if (!tokens || tokens.length === 0) {
		const before = line.slice(0, col);
		const after = col < line.length ? line.slice(col + 1) : '';
		return (
			<Text key={row}>
				{before}
				<Text inverse>{cursorChar}</Text>
				{after}
				{ghostAfterCursor && <Text dimColor>{ghostAfterCursor}</Text>}
			</Text>
		);
	}

	// Find which token the cursor is in and split it
	const parts: React.ReactNode[] = [];
	let partKey = 0;
	let cursorRendered = false;

	for (const tok of tokens) {
		const style = theme[tok.type];

		if (tok.end <= col || tok.start > col) {
			// Token entirely before or after cursor
			parts.push(
				<Text
					key={partKey++}
					color={style.color}
					bold={style.bold}
					italic={style.italic}
					dimColor={style.dimColor}
				>
					{tok.text}
				</Text>
			);
		} else {
			// Cursor is within this token - split it
			cursorRendered = true;
			const relCol = col - tok.start;
			const before = tok.text.slice(0, relCol);
			const char = tok.text[relCol] ?? ' ';
			const after = tok.text.slice(relCol + 1);

			if (before) {
				parts.push(
					<Text
						key={partKey++}
						color={style.color}
						bold={style.bold}
						italic={style.italic}
						dimColor={style.dimColor}
					>
						{before}
					</Text>
				);
			}
			parts.push(
				<Text
					key={partKey++}
					inverse
					color={style.color}
					bold={style.bold}
				>
					{char}
				</Text>
			);
			if (after) {
				parts.push(
					<Text
						key={partKey++}
						color={style.color}
						bold={style.bold}
						italic={style.italic}
						dimColor={style.dimColor}
					>
						{after}
					</Text>
				);
			}
		}
	}

	// Handle cursor at end of line (past last token)
	if (!cursorRendered && col >= line.length) {
		if (ghostText) {
			parts.push(<Text key={partKey++} inverse>{ghostText[0]}</Text>);
			if (ghostText.length > 1) {
				parts.push(<Text key={partKey++} dimColor>{ghostText.slice(1)}</Text>);
			}
		} else {
			parts.push(<Text key={partKey++} inverse>{' '}</Text>);
		}
	} else if (ghostText && col >= line.length) {
		// Ghost text after existing content
		parts.push(<Text key={partKey++} dimColor>{ghostText}</Text>);
	}

	return <Text key={row}>{parts}</Text>;
}

// Render a line with selection (and optional cursor) overlay
function renderTokenizedLineWithSelection(
	line: string,
	tokens: Token[] | undefined,
	row: number,
	selStart: number,
	selEnd: number,
	cursorCol: number | null
): React.ReactNode {
	if (!tokens || tokens.length === 0) {
		// Fallback to non-tokenized rendering
		const parts: React.ReactNode[] = [];
		let partKey = 0;

		if (selStart > 0) {
			parts.push(<Text key={partKey++}>{line.slice(0, selStart)}</Text>);
		}

		const selectedText = line.slice(selStart, selEnd);
		if (cursorCol !== null && cursorCol >= selStart && cursorCol < selEnd) {
			const beforeCursor = line.slice(selStart, cursorCol);
			const cursorChar = line[cursorCol] ?? ' ';
			const afterCursor = line.slice(cursorCol + 1, selEnd);
			if (beforeCursor) parts.push(<Text key={partKey++} backgroundColor="blue">{beforeCursor}</Text>);
			parts.push(<Text key={partKey++} inverse backgroundColor="blue">{cursorChar}</Text>);
			if (afterCursor) parts.push(<Text key={partKey++} backgroundColor="blue">{afterCursor}</Text>);
		} else {
			parts.push(<Text key={partKey++} backgroundColor="blue">{selectedText}</Text>);
		}

		if (selEnd < line.length) {
			if (cursorCol !== null && cursorCol >= selEnd) {
				const middle = line.slice(selEnd, cursorCol);
				const cursorChar = line[cursorCol] ?? ' ';
				const after = cursorCol < line.length ? line.slice(cursorCol + 1) : '';
				parts.push(<Text key={partKey++}>{middle}</Text>);
				parts.push(<Text key={partKey++} inverse>{cursorChar}</Text>);
				if (after) parts.push(<Text key={partKey++}>{after}</Text>);
			} else {
				parts.push(<Text key={partKey++}>{line.slice(selEnd)}</Text>);
			}
		}

		return <Text key={row}>{parts}</Text>;
	}

	// Tokenized rendering with selection
	const parts: React.ReactNode[] = [];
	let partKey = 0;

	for (const tok of tokens) {
		const style = theme[tok.type];

		// Token completely before selection
		if (tok.end <= selStart) {
			parts.push(
				<Text
					key={partKey++}
					color={style.color}
					bold={style.bold}
					italic={style.italic}
					dimColor={style.dimColor}
				>
					{tok.text}
				</Text>
			);
			continue;
		}

		// Token completely after selection
		if (tok.start >= selEnd) {
			// Check if cursor is in this token
			if (cursorCol !== null && cursorCol >= tok.start && cursorCol < tok.end) {
				const relCol = cursorCol - tok.start;
				const before = tok.text.slice(0, relCol);
				const char = tok.text[relCol] ?? ' ';
				const after = tok.text.slice(relCol + 1);
				if (before) parts.push(<Text key={partKey++} color={style.color} bold={style.bold}>{before}</Text>);
				parts.push(<Text key={partKey++} inverse color={style.color}>{char}</Text>);
				if (after) parts.push(<Text key={partKey++} color={style.color} bold={style.bold}>{after}</Text>);
			} else {
				parts.push(
					<Text
						key={partKey++}
						color={style.color}
						bold={style.bold}
						italic={style.italic}
						dimColor={style.dimColor}
					>
						{tok.text}
					</Text>
				);
			}
			continue;
		}

		// Token overlaps with selection - need to split
		const tokSelStart = Math.max(0, selStart - tok.start);
		const tokSelEnd = Math.min(tok.text.length, selEnd - tok.start);

		// Part before selection (if any)
		if (tokSelStart > 0) {
			parts.push(
				<Text
					key={partKey++}
					color={style.color}
					bold={style.bold}
					italic={style.italic}
					dimColor={style.dimColor}
				>
					{tok.text.slice(0, tokSelStart)}
				</Text>
			);
		}

		// Selected part
		const selectedPart = tok.text.slice(tokSelStart, tokSelEnd);
		if (cursorCol !== null && cursorCol >= tok.start + tokSelStart && cursorCol < tok.start + tokSelEnd) {
			// Cursor within selected part of this token
			const relCursor = cursorCol - tok.start - tokSelStart;
			const beforeCursor = selectedPart.slice(0, relCursor);
			const cursorChar = selectedPart[relCursor] ?? ' ';
			const afterCursor = selectedPart.slice(relCursor + 1);
			if (beforeCursor) parts.push(<Text key={partKey++} backgroundColor="blue" color={style.color}>{beforeCursor}</Text>);
			parts.push(<Text key={partKey++} inverse backgroundColor="blue" color={style.color}>{cursorChar}</Text>);
			if (afterCursor) parts.push(<Text key={partKey++} backgroundColor="blue" color={style.color}>{afterCursor}</Text>);
		} else {
			parts.push(<Text key={partKey++} backgroundColor="blue" color={style.color}>{selectedPart}</Text>);
		}

		// Part after selection (if any)
		if (tokSelEnd < tok.text.length) {
			const afterPart = tok.text.slice(tokSelEnd);
			// Check if cursor is in the after part
			if (cursorCol !== null && cursorCol >= tok.start + tokSelEnd && cursorCol < tok.end) {
				const relCursor = cursorCol - tok.start - tokSelEnd;
				const before = afterPart.slice(0, relCursor);
				const char = afterPart[relCursor] ?? ' ';
				const after = afterPart.slice(relCursor + 1);
				if (before) parts.push(<Text key={partKey++} color={style.color}>{before}</Text>);
				parts.push(<Text key={partKey++} inverse color={style.color}>{char}</Text>);
				if (after) parts.push(<Text key={partKey++} color={style.color}>{after}</Text>);
			} else {
				parts.push(<Text key={partKey++} color={style.color} bold={style.bold}>{afterPart}</Text>);
			}
		}
	}

	return <Text key={row}>{parts}</Text>;
}

function renderOutputs(outputs: Cell['outputs']) {
	const lines: Array<{text: string; color?: string}> = [];

	for (const output of outputs) {
		switch (output.type) {
			case 'stream': {
				const color = output.name === 'stderr' ? 'yellow' : undefined;
				for (const line of output.text.trimEnd().split('\n')) {
					lines.push({text: line, color});
				}
				break;
			}

			case 'execute_result': {
				const text = output.data['text/plain'] ?? JSON.stringify(output.data);
				lines.push({text, color: 'green'});
				break;
			}

			case 'error': {
				lines.push({text: `${output.ename}: ${output.evalue}`.trim(), color: 'red'});
				for (const t of output.traceback) {
					lines.push({text: t.trimEnd(), color: 'red'});
				}
				break;
			}
		}
	}

	// Truncate long outputs: show first 15 + last 10 lines
	const maxLines = 30;
	const headLines = 15;
	const tailLines = 10;

	if (lines.length > maxLines) {
		const hidden = lines.length - headLines - tailLines;
		const truncated = [
			...lines.slice(0, headLines),
			{text: `  ··· ${hidden} lines hidden ···`, color: 'gray' as const},
			...lines.slice(-tailLines),
		];
		return truncated.map((line, i) => (
			<Text key={i} color={line.color} dimColor={line.color === 'gray'}>
				{line.text}
			</Text>
		));
	}

	return lines.map((line, i) => (
		<Text key={i} color={line.color}>
			{line.text}
		</Text>
	));
}

function StatusBar({state}: {state: State}) {
	const mode =
		state.appMode === 'navigation'
			? 'NAV'
			: state.appMode === 'editor'
				? modeString(state.vim.mode)
				: 'CMD';

	const lspIndicator = state.lspConnected ? ' LSP' : '';
	const ghostHint = state.ghostText ? ' [Tab: accept]' : '';

	// Get diagnostics for focused cell
	const cell = focusedCell(state.notebook);
	const cellDiagnostics = cell ? (state.diagnostics[cell.id] ?? []) : [];
	const errors = cellDiagnostics.filter(d => d.severity === 1);
	const warnings = cellDiagnostics.filter(d => d.severity === 2);
	const diagInfo = errors.length > 0
		? ` ✗${errors.length}`
		: warnings.length > 0
			? ` ⚠${warnings.length}`
			: '';

	const content =
		state.appMode === 'command'
			? `${mode} :${state.commandLine}`
			: `${mode} │ [${state.notebook.focused + 1}/${state.notebook.cells.length}] │ ${
					state.executingCellId ? '◐ running' : '● idle'
				}${lspIndicator}${diagInfo}${ghostHint} │ ${state.exitPromptActive ? 'Unsaved changes. Save? [y]es/[n]o/[c]ancel' : state.statusMessage}`;

	return (
		<Box marginTop={1}>
			<Text backgroundColor="gray" color="white">
				{' ' + content + ' '}
			</Text>
		</Box>
	);
}

function HoverPopup({text}: {text: string}) {
	const lines = text.split('\n').slice(0, 5); // Limit to 5 lines
	return (
		<Box flexDirection="column" borderStyle="single" borderColor="cyan" paddingX={1} marginY={1}>
			<Text color="cyan" bold>Hover Info (Esc to dismiss)</Text>
			{lines.map((line, i) => (
				<Text key={i} dimColor>{line}</Text>
			))}
		</Box>
	);
}

function AiPopup({ai}: {ai: AiState}) {
	if (ai.streaming) {
		return (
			<Box flexDirection="column" borderStyle="single" borderColor="magenta" paddingX={1} marginY={1}>
				<Text color="magenta" bold>AI Generating...</Text>
				<Text dimColor>Press Esc to cancel</Text>
			</Box>
		);
	}

	if (ai.confirmMode && ai.pendingCode) {
		const lines = ai.pendingCode.split('\n').slice(0, 10);
		return (
			<Box flexDirection="column" borderStyle="single" borderColor="green" paddingX={1} marginY={1}>
				<Text color="green" bold>AI Result ({ai.tokensIn}/{ai.tokensOut} tokens)</Text>
				<Box flexDirection="column" marginY={1}>
					{lines.map((line, i) => (
						<Text key={i} color="white">{line}</Text>
					))}
					{ai.pendingCode.split('\n').length > 10 && <Text dimColor>... ({ai.pendingCode.split('\n').length} lines)</Text>}
				</Box>
				<Text>[y] Apply  [n] Cancel  [e] Edit</Text>
			</Box>
		);
	}

	if (ai.editMode) {
		return (
			<Box flexDirection="column" borderStyle="single" borderColor="yellow" paddingX={1} marginY={1}>
				<Text color="yellow" bold>Edit Code</Text>
				<Box marginY={1}>
					<Text color="white">{ai.promptBuffer}</Text>
					<Text color="cyan">█</Text>
				</Box>
				<Text dimColor>Enter to apply, Esc to cancel</Text>
			</Box>
		);
	}

	if (ai.promptMode) {
		return (
			<Box flexDirection="column" borderStyle="single" borderColor="magenta" paddingX={1} marginY={1}>
				<Text color="magenta" bold>Ctrl+K</Text>
				<Box marginY={1}>
					<Text color="magenta">&gt; </Text>
					<Text color="white">{ai.promptBuffer}</Text>
					<Text color="cyan">█</Text>
				</Box>
				{ai.error && <Text color="red">{ai.error}</Text>}
				<Text dimColor>Enter to submit, Esc to cancel</Text>
			</Box>
		);
	}

	return null;
}

function ChatSidebar({chat}: {chat: State['chat']}) {
	const SIDEBAR_WIDTH = 40;

	return (
		<Box
			flexDirection="column"
			borderStyle="single"
			borderColor="blue"
			width={SIDEBAR_WIDTH}
			height={20}
			marginY={1}
		>
			<Box paddingX={1} borderBottom>
				<Text color="blue" bold>Ctrl+L Chat</Text>
				<Text dimColor> (Esc to close)</Text>
			</Box>

			<Box flexDirection="column" flexGrow={1} paddingX={1} overflow="hidden">
				{chat.messages.length === 0 ? (
					<Text dimColor>No messages yet. Type below...</Text>
				) : (
					chat.messages.slice(-10).map((msg, i) => (
						<Box key={i} flexDirection="column" marginBottom={1}>
							<Text color={msg.role === 'user' ? 'cyan' : 'green'} bold>
								{msg.role === 'user' ? 'You' : 'AI'}:
							</Text>
							<Text wrap="wrap">{msg.content.slice(0, 100)}{msg.content.length > 100 ? '...' : ''}</Text>
							{msg.code && (
								<Text color="yellow" dimColor>[y to insert code]</Text>
							)}
						</Box>
					))
				)}
				{chat.streaming && <Text color="magenta">AI typing...</Text>}
			</Box>

			<Box borderTop paddingX={1}>
				<Text color="blue">&gt; </Text>
				<Text>{chat.inputBuffer}</Text>
				<Text color="cyan">█</Text>
			</Box>
		</Box>
	);
}

type TimelineItem =
	| {type: 'chat'; message: ChatMessage; index: number}
	| {type: 'cell'; cell: Cell; focused: boolean};

function InterleavedView({
	state,
	highlightCache,
}: {
	state: State;
	highlightCache: HighlightCache;
}) {
	const {notebook, chat} = state;
	const focusedId = focusedCell(notebook)?.id;

	// Build timeline: interleave chat messages with cells based on timestamps
	// For simplicity, show all cells first, then chat messages
	// A more sophisticated approach would track when cells were created/modified
	const timeline: TimelineItem[] = [];

	// Add cells
	for (const cell of notebook.cells) {
		timeline.push({type: 'cell', cell, focused: cell.id === focusedId});
	}

	// Add chat messages (interleaved after cells for now)
	for (let i = 0; i < chat.messages.length; i++) {
		timeline.push({type: 'chat', message: chat.messages[i], index: i});
	}

	return (
		<Box flexDirection="column" marginTop={1}>
			<Box paddingX={1} marginBottom={1}>
				<Text color="magenta" bold>Interleaved View</Text>
				<Text dimColor> j/k navigate | Enter run | Shift+Enter chat | y insert | Esc exit</Text>
			</Box>

			<Box flexDirection="column" paddingX={1}>
				{timeline.map((item, idx) => {
					if (item.type === 'chat') {
						return (
							<ChatBubble
								key={`chat-${item.index}`}
								message={item.message}
							/>
						);
					} else {
						return (
							<InterleavedCell
								key={item.cell.id}
								cell={item.cell}
								focused={item.focused}
								buffer={state.buffers[item.cell.id]}
								highlightCache={highlightCache}
								execCount={item.cell.meta.exec_count ?? null}
							/>
						);
					}
				})}

				{chat.streaming && (
					<Box marginY={1}>
						<Text color="magenta">AI thinking...</Text>
					</Box>
				)}
			</Box>

			<Box borderTop paddingX={1} marginTop={1}>
				<Text color="magenta">&gt; </Text>
				<Text>{chat.inputBuffer}</Text>
				<Text color="cyan">█</Text>
			</Box>
		</Box>
	);
}

function ChatBubble({message}: {message: ChatMessage}) {
	const isUser = message.role === 'user';

	return (
		<Box
			flexDirection="column"
			marginY={1}
			paddingX={1}
			borderStyle="round"
			borderColor={isUser ? 'cyan' : 'green'}
		>
			<Text color={isUser ? 'cyan' : 'green'} bold>
				{isUser ? 'You' : 'AI'}
			</Text>
			<Text wrap="wrap">{message.content}</Text>
			{message.code && (
				<Box flexDirection="column" marginTop={1}>
					<Text color="yellow" dimColor>Generated code:</Text>
					<Text color="white">{message.code}</Text>
				</Box>
			)}
		</Box>
	);
}

function InterleavedCell({
	cell,
	focused,
	buffer,
	highlightCache,
	execCount,
}: {
	cell: Cell;
	focused: boolean;
	buffer: TextBuffer | undefined;
	highlightCache: HighlightCache;
	execCount: number | null;
}) {
	const source = buffer ? bufferText(buffer) : cell.source;
	const lines = source.split('\n');
	const tokens = cell.type === 'code' ? highlightCache.getTokens(cell.id, source) : null;

	const execMark = execCount !== null ? `[${execCount}]` : '[*]';
	const borderColor = focused ? 'yellow' : 'gray';

	return (
		<Box
			flexDirection="column"
			marginY={1}
			borderStyle={focused ? 'bold' : 'single'}
			borderColor={borderColor}
			paddingX={1}
		>
			<Box>
				<Text color={focused ? 'yellow' : 'gray'}>{execMark} </Text>
				<Text color={cell.type === 'code' ? 'blue' : 'green'}>{cell.type}</Text>
				{focused && <Text color="yellow"> (focused)</Text>}
			</Box>

			<Box flexDirection="column">
				{lines.map((line, i) => {
					const lineTokens = tokens?.[i];
					if (lineTokens && lineTokens.length > 0) {
						return (
							<Text key={i}>
								{lineTokens.map((token, j) => {
									const style = theme[token.type];
									return (
										<Text
											key={j}
											color={style.color as any}
											bold={style.bold}
											italic={style.italic}
											dimColor={style.dimColor}
										>
											{token.text}
										</Text>
									);
								})}
							</Text>
						);
					}
					return <Text key={i}>{line || ' '}</Text>;
				})}
			</Box>

			{cell.outputs.length > 0 && (
				<Box flexDirection="column" marginTop={1} borderTop>
					{cell.outputs.map((output, i) => (
						<InterleavedOutput key={i} output={output} />
					))}
				</Box>
			)}
		</Box>
	);
}

function InterleavedOutput({output}: {output: Cell['outputs'][number]}) {
	if (output.type === 'stream') {
		return (
			<Text color={output.name === 'stderr' ? 'red' : undefined}>
				{output.text}
			</Text>
		);
	}
	if (output.type === 'execute_result') {
		return <Text>{output.data['text/plain'] ?? ''}</Text>;
	}
	if (output.type === 'error') {
		return (
			<Box flexDirection="column">
				<Text color="red">{output.ename}: {output.evalue}</Text>
				{output.traceback.slice(0, 3).map((line, i) => (
					<Text key={i} color="red" dimColor>{line}</Text>
				))}
			</Box>
		);
	}
	// display_data and any other types
	return <Text dimColor>[display data]</Text>;
}

function DebugBar({debugInfo}: {debugInfo: DebugInfo}) {
	const raw =
		debugInfo.lastRawCodes && debugInfo.lastRawChunk
			? `${debugInfo.lastRawCodes} ${JSON.stringify(debugInfo.lastRawChunk)}`
			: '(no input yet)';
	const key = debugInfo.lastKeyEvent ? JSON.stringify(debugInfo.lastKeyEvent) : '(no key events yet)';

	return (
		<Box marginTop={1}>
			<Text dimColor>
				raw {raw} │ key {key}
			</Text>
		</Box>
	);
}

function Help() {
	return (
		<Box flexDirection="column">
			<Text bold>Help</Text>
			<Text>j/k or ↑/↓ navigate · Enter edit</Text>
			<Text>Shift/Alt+Enter run &amp; next · Ctrl+Enter run</Text>
			<Text>Ctrl+C interrupt · Ctrl+D quit · Ctrl+G toggle REPL/TUI</Text>
			<Text>:w / :q / :wq / :e</Text>
			<Text dimColor>Press ? or Esc to close</Text>
		</Box>
	);
}

type InternalMessage =
	| {type: 'kernel_ready'; pid: number; sessionId: string}
	| {type: 'kernel_response'; response: KernelResponse}
	| {type: 'kernel_exit'; code: number | null; signal: NodeJS.Signals | null}
	| {type: 'kernel_error'; message: string}
	| {type: 'status'; message: string}
	| {type: 'saved'; path: string}
	| {type: 'loaded'; notebook: Notebook; path: string}
	| {type: 'do_advance'}
	| {type: 'lsp_ready'}
	| {type: 'lsp_hover'; text: string | null}
	| {type: 'lsp_ghosttext'; text: string | null; prefix: string}
	| {type: 'lsp_diagnostics'; cellId: string; diagnostics: Diagnostic[]}
	| {type: 'jump_to_position'; row: number; col: number}
	| {type: 'ai_done'; code: string | undefined; tokensIn: number; tokensOut: number}
	| {type: 'ai_error'; message: string}
	| {type: 'chat_response'; content: string; code: string | undefined}
	| {type: 'chat_error'; message: string};

function apply(
	stateRef: React.MutableRefObject<State>,
	setState: React.Dispatch<React.SetStateAction<State>>,
	runEffectsRef: React.MutableRefObject<(effects: Effect[]) => void>,
	msg: InternalMessage,
) {
	const current = stateRef.current;
	const {nextState, effects} = reduceInternalMessage(current, msg);
	stateRef.current = nextState;
	setState(nextState);

	if (effects.length > 0) {
		runEffectsRef.current(effects);
	}
}

function reduceInternalMessage(state: State, msg: InternalMessage): {nextState: State; effects: Effect[]} {
	switch (msg.type) {
		case 'kernel_ready':
			return {
				nextState: {
					...state,
					connected: true,
					sessionInfo: `pid=${msg.pid} session=${msg.sessionId}`,
					statusMessage: `connected (${msg.pid})`,
				},
				effects: [],
			};

		case 'kernel_error':
			return {nextState: {...state, statusMessage: msg.message}, effects: []};

		case 'kernel_exit':
			return {
				nextState: {
					...state,
					connected: false,
					executingCellId: null,
					executionState: 'idle',
					statusMessage: `runtime exited (${msg.signal ?? msg.code ?? 'unknown'})`,
				},
				effects: [],
			};

		case 'kernel_response':
			return handleKernelResponse(state, msg.response);

		case 'status':
			return {nextState: {...state, statusMessage: msg.message}, effects: []};

		case 'saved':
			return {
				nextState: {...state, filePath: msg.path, notebook: {...state.notebook, modified: false}, statusMessage: `Wrote ${msg.path}`},
				effects: [],
			};

		case 'loaded': {
			const first = msg.notebook.cells[0];
			const buffers: Record<string, TextBuffer> = first ? {[first.id]: createBuffer(first.source)} : {};
			const vim = state.viewMode === 'repl' ? {...defaultVimState(), mode: {type: 'insert'} as const} : defaultVimState();
			const appMode: AppMode = state.viewMode === 'repl' ? 'editor' : 'navigation';
			return {
				nextState: {
					...state,
					filePath: msg.path,
					notebook: msg.notebook,
					buffers,
					vim,
					appMode,
					statusMessage: `Loaded ${msg.path}`,
				},
				effects: [],
			};
		}

		case 'do_advance': {
			if (!state.advanceOnComplete) {
				return {nextState: state, effects: []};
			}
			let nextState: State = {
				...state,
				advanceOnComplete: false,
				execCount: state.execCount + 1,
				notebook: insertCellBelow(state.notebook, 'code'),
				vim: {...state.vim, mode: {type: 'insert'} as const},
				appMode: 'editor',
			};
			nextState = ensureFocusedBuffer(nextState);
			return {nextState, effects: []};
		}

		case 'lsp_ready':
			return {nextState: {...state, lspConnected: true, statusMessage: 'LSP connected'}, effects: []};

		case 'lsp_hover':
			return {nextState: {...state, hoverInfo: msg.text}, effects: []};

		case 'lsp_ghosttext':
			return {nextState: {...state, ghostText: msg.text, completionPrefix: msg.prefix}, effects: []};

		case 'lsp_diagnostics':
			return {
				nextState: {
					...state,
					diagnostics: {...state.diagnostics, [msg.cellId]: msg.diagnostics},
				},
				effects: [],
			};

		case 'jump_to_position': {
			const cell = focusedCell(state.notebook);
			if (!cell) return {nextState: state, effects: []};

			const buffer = state.buffers[cell.id] ?? createBuffer(cell.source);
			const maxRow = buffer.lines.length - 1;
			const row = Math.max(0, Math.min(msg.row, maxRow));
			const maxCol = (buffer.lines[row] ?? '').length;
			const col = Math.max(0, Math.min(msg.col, maxCol));

			const newBuffer = {...buffer, cursor: {row, col}};
			return {
				nextState: {
					...state,
					buffers: {...state.buffers, [cell.id]: newBuffer},
					statusMessage: `Jumped to ${row + 1}:${col + 1}`,
				},
				effects: [],
			};
		}

		case 'ai_done':
			return {
				nextState: {
					...state,
					ai: {
						...state.ai,
						streaming: false,
						pendingCode: msg.code ?? null,
						confirmMode: msg.code !== undefined,
						promptMode: msg.code === undefined,
						tokensIn: state.ai.tokensIn + msg.tokensIn,
						tokensOut: state.ai.tokensOut + msg.tokensOut,
						error: msg.code ? null : 'No code generated',
					},
					statusMessage: msg.code ? `AI: ${msg.tokensIn}/${msg.tokensOut} tokens` : 'AI: No code generated',
				},
				effects: [],
			};

		case 'ai_error':
			return {
				nextState: {
					...state,
					ai: {
						...state.ai,
						streaming: false,
						promptMode: false,
						error: msg.message,
					},
					statusMessage: `AI Error: ${msg.message}`,
				},
				effects: [],
			};

		case 'chat_response': {
			const assistantMessage: ChatMessage = {
				role: 'assistant',
				content: msg.content,
				timestamp: Date.now(),
				code: msg.code,
			};
			return {
				nextState: {
					...state,
					chat: {
						...state.chat,
						messages: [...state.chat.messages, assistantMessage],
						streaming: false,
					},
				},
				effects: [],
			};
		}

		case 'chat_error': {
			const errorMessage: ChatMessage = {
				role: 'assistant',
				content: `Error: ${msg.message}`,
				timestamp: Date.now(),
			};
			return {
				nextState: {
					...state,
					chat: {
						...state.chat,
						messages: [...state.chat.messages, errorMessage],
						streaming: false,
					},
					statusMessage: `Chat Error: ${msg.message}`,
				},
				effects: [],
			};
		}
	}
}

function handleKernelResponse(state: State, resp: KernelResponse): {nextState: State; effects: Effect[]} {
	switch (resp.type) {
		case 'status': {
			const executionState = resp.state;
			let nextState: State = {...state, executionState};
			const effects: Effect[] = [];

			if (resp.state === 'idle' && state.executingCellId === resp.id) {
				nextState = {...nextState, executingCellId: null, statusMessage: '✓ Done'};

				// Schedule advance to new cell after brief delay (Shift+Enter behavior)
				if (state.advanceOnComplete) {
					effects.push({type: 'schedule_advance', delayMs: 50});
				}
			}

			return {nextState, effects};
		}

		case 'stream': {
			const nextNotebook = updateCell(state.notebook, resp.id, cell => ({
				...cell,
				outputs: [...cell.outputs, {type: 'stream', name: resp.name, text: resp.text}],
			}));
			return {nextState: {...state, notebook: nextNotebook}, effects: []};
		}

		case 'execute_result': {
			const nextNotebook = updateCell(state.notebook, resp.id, cell => ({
				...cell,
				outputs: [...cell.outputs, {type: 'execute_result', data: resp.data}],
			}));
			return {nextState: {...state, notebook: nextNotebook}, effects: []};
		}

		case 'error': {
			const nextState: State = {
				...state,
				notebook: updateCell(state.notebook, resp.id, cell => ({
					...cell,
					outputs: [...cell.outputs, {type: 'error', ename: resp.ename, evalue: resp.evalue, traceback: resp.traceback}],
				})),
				executingCellId: null,
				executionState: 'idle',
				statusMessage: '✗ Error',
			};

			const effects: Effect[] = [];
			// Schedule advance to new cell after brief delay (Shift+Enter behavior)
			if (state.advanceOnComplete) {
				effects.push({type: 'schedule_advance', delayMs: 50});
			}

			return {nextState, effects};
		}

		case 'protocol_error':
			return {nextState: {...state, statusMessage: `Protocol error: ${resp.message}`, executingCellId: null, executionState: 'idle'}, effects: []};

		case 'ready':
			return {nextState: state, effects: []};

		case 'context_snapshot':
			return {nextState: {...state, contextCache: resp.variables}, effects: []};
	}
}
