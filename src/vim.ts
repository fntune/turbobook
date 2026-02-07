import type {KeyEvent} from './keyboard-types.js';
import type {TextBuffer, Cursor, BufferSnapshot} from './buffer.js';
import {
	deletePrevChar,
	deleteNextChar,
	deleteRange,
	getTextBetween,
	insertLineAbove,
	insertLineBelow,
	insertNewline,
	insertText,
	insertTextAfter,
	moveDown,
	moveEnd,
	moveHead,
	moveLeft,
	moveRight,
	moveUp,
	moveWordBack,
	moveWordEnd,
	moveWordForward,
	pushUndo,
	replaceRange,
	redo,
	snapshot,
	undo,
} from './buffer.js';

export type VimMode =
	| {type: 'normal'; pending?: 'g' | 'r'}
	| {type: 'insert'}
	| {type: 'visual'; start: Cursor; visualType: 'char' | 'line'; pending?: 'g'}
	| {type: 'operator'; operator: Operator; opCount: number; textObjectPrefix?: 'i' | 'a'}
	| {type: 'search'; direction: 'forward' | 'backward'; query: string};

export type Operator = 'delete' | 'change' | 'yank';

export type RegisterType = 'char' | 'line';

export type Register = {
	content: string;
	type: RegisterType;
};

export type VimState = {
	mode: VimMode;
	count: number | null;
	registers: {
		unnamed: Register | null;
		named: Record<string, Register>;
		zero: Register | null;
	};
	search: {
		lastQuery: string | null;
		lastDirection: 'forward' | 'backward';
	};
};

export type VimAction =
	| {type: 'none'}
	| {type: 'enter_command'}
	| {type: 'execute'}
	| {type: 'execute_and_next'}
	| {type: 'next_cell'}
	| {type: 'prev_cell'}
	| {type: 'toggle_view'}
	| {type: 'lsp_hover'}
	| {type: 'lsp_definition'}
	| {type: 'lsp_references'}
	| {type: 'lsp_complete'};

export function defaultVimState(): VimState {
	return {
		mode: {type: 'normal'},
		count: null,
		registers: {
			unnamed: null,
			named: {},
			zero: null,
		},
		search: {
			lastQuery: null,
			lastDirection: 'forward',
		},
	};
}

export function modeString(mode: VimMode): string {
	switch (mode.type) {
		case 'normal':
			return 'NORMAL';
		case 'insert':
			return 'INSERT';
		case 'visual':
			return mode.visualType === 'line' ? 'V-LINE' : 'VISUAL';
		case 'operator': {
			const op: Operator = mode.operator;
			switch (op) {
				case 'delete':
					return 'DELETE';
				case 'change':
					return 'CHANGE';
				case 'yank':
					return 'YANK';
				default: {
					const _: never = op;
					return 'OPERATOR';
				}
			}
		}
		case 'search':
			return mode.direction === 'forward' ? '/' : '?';
	}
}

export function handleVimKey(
	vim: VimState,
	key: KeyEvent,
	buffer: TextBuffer,
): {vim: VimState; buffer: TextBuffer; action: VimAction} {
	switch (vim.mode.type) {
		case 'normal':
			return handleNormal(vim, key, buffer);
		case 'insert':
			return handleInsert(vim, key, buffer);
		case 'visual':
			return handleVisual(vim, key, buffer);
		case 'operator':
			return handleOperator(vim, key, buffer);
		case 'search':
			return handleSearch(vim, key, buffer);
	}
}

function handleNormal(
	vim: VimState,
	key: KeyEvent,
	buffer: TextBuffer,
): {vim: VimState; buffer: TextBuffer; action: VimAction} {
	// Handle pending "r" (replace char)
	if (vim.mode.type === 'normal' && vim.mode.pending === 'r') {
		if (key.code.type === 'char') {
			const {row, col} = buffer.cursor;
			const line = buffer.lines[row] ?? '';
			if (col < line.length) {
				const before = snapshot(buffer);
				const newLine = line.slice(0, col) + key.code.char + line.slice(col + 1);
				const newBuffer = pushUndo(before, {
					...buffer,
					lines: [...buffer.lines.slice(0, row), newLine, ...buffer.lines.slice(row + 1)],
				});
				return {vim: {...vim, mode: {type: 'normal'}, count: null}, buffer: newBuffer, action: {type: 'none'}};
			}
		}
		return {vim: {...vim, mode: {type: 'normal'}, count: null}, buffer, action: {type: 'none'}};
	}

	// Handle pending "g" prefix (e.g. gg, gd, gh)
	if (vim.mode.type === 'normal' && vim.mode.pending === 'g') {
		const count = vim.count ?? 1;
		if (key.code.type === 'char') {
			switch (key.code.char) {
				case 'g': {
					const row = Math.max(0, Math.min(count - 1, buffer.lines.length - 1));
					return {vim: {...vim, mode: {type: 'normal'}, count: null}, buffer: moveToRowStart(buffer, row), action: {type: 'none'}};
				}
				case 'd':
					return {vim: {...vim, mode: {type: 'normal'}, count: null}, buffer, action: {type: 'lsp_definition'}};
				case 'h':
					return {vim: {...vim, mode: {type: 'normal'}, count: null}, buffer, action: {type: 'lsp_hover'}};
				case 'r':
					return {vim: {...vim, mode: {type: 'normal'}, count: null}, buffer, action: {type: 'lsp_references'}};
			}
		}

		// Unknown "g" sequence: drop the prefix and interpret the key normally.
		return handleNormal({...vim, mode: {type: 'normal'}, count: vim.count}, key, buffer);
	}

	// Count prefix
	if (key.code.type === 'char' && /^[0-9]$/.test(key.code.char)) {
		const digit = Number(key.code.char);
		if (vim.count !== null || digit !== 0) {
			const nextCount = (vim.count ?? 0) * 10 + digit;
			return {vim: {...vim, count: nextCount}, buffer, action: {type: 'none'}};
		}
	}

	const count = vim.count ?? 1;
	const nextVim: VimState = {...vim, count: null};

	const repeated = (fn: (b: TextBuffer) => TextBuffer) => {
		let b = buffer;
		for (let i = 0; i < count; i++) b = fn(b);
		return b;
	};

	if (key.code.type === 'char') {
		switch (key.code.char) {
			case 'h':
				return {vim: nextVim, buffer: repeated(moveLeft), action: {type: 'none'}};
			case 'l':
				return {vim: nextVim, buffer: repeated(moveRight), action: {type: 'none'}};
			case 'j':
				return {vim: nextVim, buffer: repeated(moveDown), action: {type: 'none'}};
			case 'k':
				return {vim: nextVim, buffer: repeated(moveUp), action: {type: 'none'}};
			case 'w':
				return {vim: nextVim, buffer: repeated(moveWordForward), action: {type: 'none'}};
			case 'b':
				return {vim: nextVim, buffer: repeated(moveWordBack), action: {type: 'none'}};
			case 'e':
				return {vim: nextVim, buffer: repeated(moveWordEnd), action: {type: 'none'}};
			case '0':
				return {vim: nextVim, buffer: moveHead(buffer), action: {type: 'none'}};
			case '$':
				return {vim: nextVim, buffer: moveEnd(buffer), action: {type: 'none'}};
			case '^':
				return {vim: nextVim, buffer: moveFirstNonBlank(buffer), action: {type: 'none'}};
			case 'G': {
				const row = vim.count === null ? buffer.lines.length - 1 : Math.max(0, Math.min(count - 1, buffer.lines.length - 1));
				return {vim: nextVim, buffer: moveToRowStart(buffer, row), action: {type: 'none'}};
			}
			case 'g':
				// "g" is a prefix in Vim; only implement "gg" for now.
				return {vim: {...vim, mode: {type: 'normal', pending: 'g'}}, buffer, action: {type: 'none'}};
			case 'J':
				return {vim: nextVim, buffer, action: {type: 'next_cell'}};
			case 'K':
				return {vim: nextVim, buffer, action: {type: 'prev_cell'}};
			case 'i':
				return {vim: {...nextVim, mode: {type: 'insert'}}, buffer, action: {type: 'none'}};
			case 'a':
				return {
					vim: {...nextVim, mode: {type: 'insert'}},
					buffer: moveRight(buffer),
					action: {type: 'none'},
				};
			case 'I':
				return {
					vim: {...nextVim, mode: {type: 'insert'}},
					buffer: moveHead(buffer),
					action: {type: 'none'},
				};
			case 'A':
				return {
					vim: {...nextVim, mode: {type: 'insert'}},
					buffer: moveEnd(buffer),
					action: {type: 'none'},
				};
			case 'o': {
				let b = moveEnd(buffer);
				b = insertNewline(b);
				return {vim: {...nextVim, mode: {type: 'insert'}}, buffer: b, action: {type: 'none'}};
			}
			case 'O': {
				let b = moveHead(buffer);
				b = insertNewline(b);
				b = moveUp(b);
				return {vim: {...nextVim, mode: {type: 'insert'}}, buffer: b, action: {type: 'none'}};
			}
			case 'x':
				return {vim: nextVim, buffer: repeated(deleteNextChar), action: {type: 'none'}};
			case 'u':
				return {vim: nextVim, buffer: repeated(undo), action: {type: 'none'}};
			case 'd':
				return {
					vim: {...vim, mode: {type: 'operator', operator: 'delete', opCount: count}, count: null},
					buffer,
					action: {type: 'none'},
				};
			case 'c':
				return {
					vim: {...vim, mode: {type: 'operator', operator: 'change', opCount: count}, count: null},
					buffer,
					action: {type: 'none'},
				};
			case 'y':
				return {
					vim: {...vim, mode: {type: 'operator', operator: 'yank', opCount: count}, count: null},
					buffer,
					action: {type: 'none'},
				};
			case 'p':
				return pasteAfter(nextVim, buffer);
			case 'P':
				return pasteBefore(nextVim, buffer);
			case 'v':
				return {
					vim: {...nextVim, mode: {type: 'visual', start: buffer.cursor, visualType: 'char'}},
					buffer,
					action: {type: 'none'},
				};
			case 'V':
				return {
					vim: {...nextVim, mode: {type: 'visual', start: buffer.cursor, visualType: 'line'}},
					buffer,
					action: {type: 'none'},
				};
			case ':':
				return {vim: nextVim, buffer, action: {type: 'enter_command'}};
			case '/':
				return {
					vim: {...nextVim, mode: {type: 'search', direction: 'forward', query: ''}},
					buffer,
					action: {type: 'none'},
				};
			case '?':
				return {
					vim: {...nextVim, mode: {type: 'search', direction: 'backward', query: ''}},
					buffer,
					action: {type: 'none'},
				};
			case 'n':
				return searchNext(nextVim, buffer, false);
			case 'N':
				return searchNext(nextVim, buffer, true);
			case 'D': {
				// Delete to end of line (like d$)
				const line = buffer.lines[buffer.cursor.row] ?? '';
				const text = line.slice(buffer.cursor.col);
				const newVim = storeInRegister(nextVim, text, 'char');
				const newBuffer = deleteRange(buffer, buffer.cursor, {row: buffer.cursor.row, col: line.length});
				return {vim: newVim, buffer: newBuffer, action: {type: 'none'}};
			}
			case 'C': {
				// Change to end of line (like c$)
				const line = buffer.lines[buffer.cursor.row] ?? '';
				const text = line.slice(buffer.cursor.col);
				const newVim = storeInRegister(nextVim, text, 'char');
				const newBuffer = deleteRange(buffer, buffer.cursor, {row: buffer.cursor.row, col: line.length});
				return {vim: {...newVim, mode: {type: 'insert'}}, buffer: newBuffer, action: {type: 'none'}};
			}
			case 's': {
				// Substitute char (delete char and enter insert)
				const newBuffer = deleteNextChar(buffer);
				return {vim: {...nextVim, mode: {type: 'insert'}}, buffer: newBuffer, action: {type: 'none'}};
			}
			case 'S': {
				// Substitute line (delete line contents and enter insert)
				const row = buffer.cursor.row;
				const line = buffer.lines[row] ?? '';
				const newVim = storeInRegister(nextVim, line, 'char');
				const before = snapshot(buffer);
				const newBuffer = pushUndo(before, {
					...buffer,
					lines: [...buffer.lines.slice(0, row), '', ...buffer.lines.slice(row + 1)],
					cursor: {row, col: 0},
				});
				return {vim: {...newVim, mode: {type: 'insert'}}, buffer: newBuffer, action: {type: 'none'}};
			}
			case 'r':
				if (!key.ctrl) {
					return {vim: {...vim, mode: {type: 'normal', pending: 'r'}}, buffer, action: {type: 'none'}};
				}
				break;
		}
	}

	if (key.ctrl && key.code.type === 'char' && key.code.char === 'r') {
		return {vim: nextVim, buffer: repeated(redo), action: {type: 'none'}};
	}

	if (key.ctrl && key.code.type === 'char' && key.code.char === 't') {
		return {vim: nextVim, buffer, action: {type: 'toggle_view'}};
	}

	if (key.ctrl && key.code.type === 'char' && key.code.char === 'g') {
		return {vim: nextVim, buffer, action: {type: 'toggle_view'}};
	}

	if (key.code.type === 'arrow') {
		switch (key.code.direction) {
			case 'left':
				return {vim: nextVim, buffer: repeated(moveLeft), action: {type: 'none'}};
			case 'right':
				return {vim: nextVim, buffer: repeated(moveRight), action: {type: 'none'}};
			case 'down':
				return {vim: nextVim, buffer: repeated(moveDown), action: {type: 'none'}};
			case 'up':
				return {vim: nextVim, buffer: repeated(moveUp), action: {type: 'none'}};
		}
	}

	if (key.code.type === 'enter') {
		if (key.shift || key.alt) return {vim: nextVim, buffer, action: {type: 'execute_and_next'}};
		if (key.ctrl) return {vim: nextVim, buffer, action: {type: 'execute'}};
		return {vim: nextVim, buffer, action: {type: 'execute'}};
	}

	return {vim: nextVim, buffer, action: {type: 'none'}};
}

function handleInsert(
	vim: VimState,
	key: KeyEvent,
	buffer: TextBuffer,
): {vim: VimState; buffer: TextBuffer; action: VimAction} {
	if (key.code.type === 'esc') {
		return {vim: {...vim, mode: {type: 'normal'}}, buffer: moveLeft(buffer), action: {type: 'none'}};
	}

	if (key.ctrl && key.code.type === 'char' && key.code.char === 't') {
		return {vim, buffer, action: {type: 'toggle_view'}};
	}

	if (key.ctrl && key.code.type === 'char' && key.code.char === 'g') {
		return {vim, buffer, action: {type: 'toggle_view'}};
	}

	if (key.code.type === 'enter') {
		if (key.shift || key.alt) return {vim, buffer, action: {type: 'execute_and_next'}};
		if (key.ctrl) return {vim, buffer, action: {type: 'execute'}};
		return {vim, buffer: insertNewline(buffer), action: {type: 'none'}};
	}

	// Ctrl+Space or Tab for completion
	if (key.ctrl && key.code.type === 'char' && key.code.char === ' ') {
		return {vim, buffer, action: {type: 'lsp_complete'}};
	}

	const next = handleBufferInput(key, buffer);
	return {vim, buffer: next, action: {type: 'none'}};
}

function handleOperator(
	vim: VimState,
	key: KeyEvent,
	buffer: TextBuffer,
): {vim: VimState; buffer: TextBuffer; action: VimAction} {
	if (vim.mode.type !== 'operator') {
		return {vim, buffer, action: {type: 'none'}};
	}

	const op = vim.mode.operator;
	const opCount = vim.mode.opCount;
	const textObjectPrefix = vim.mode.textObjectPrefix;

	if (key.code.type === 'esc') {
		return {vim: {...vim, mode: {type: 'normal'}}, buffer, action: {type: 'none'}};
	}

	if (key.code.type === 'char') {
		// Handle text object prefix (i or a)
		if (!textObjectPrefix && (key.code.char === 'i' || key.code.char === 'a')) {
			return {
				vim: {...vim, mode: {...vim.mode, textObjectPrefix: key.code.char}},
				buffer,
				action: {type: 'none'},
			};
		}

		// Handle text object resolution
		if (textObjectPrefix) {
			const inner = textObjectPrefix === 'i';
			const objectType = key.code.char;
			const range = resolveTextObject(buffer, objectType, inner);

			if (range) {
				const {from, to} = range;
				const text = getTextBetween(buffer, from, to);
				let nextVim = storeInRegister(vim, text, 'char');
				let nextBuffer = buffer;

				if (op === 'delete' || op === 'change') {
					nextBuffer = deleteRange(buffer, from, to);
				}

				const mode: VimMode = op === 'change' ? {type: 'insert'} : {type: 'normal'};
				return {vim: {...nextVim, mode}, buffer: nextBuffer, action: {type: 'none'}};
			}

			// Invalid text object, return to normal mode
			return {vim: {...vim, mode: {type: 'normal'}}, buffer, action: {type: 'none'}};
		}

		// Linewise operator: dd / cc / yy (supports count like 3dd)
		if ((key.code.char === 'd' && op === 'delete') || (key.code.char === 'c' && op === 'change') || (key.code.char === 'y' && op === 'yank')) {
			const startRow = buffer.cursor.row;
			const lastRow = buffer.lines.length - 1;
			const endRow = Math.min(lastRow, startRow + Math.max(1, opCount) - 1);

			// Extract text for register
			const lines = buffer.lines.slice(startRow, endRow + 1);
			const text = lines.join('\n') + '\n';
			const nextVim = storeInRegister(vim, text, 'line');

			// yy: just yank, don't delete
			if (key.code.char === 'y' && op === 'yank') {
				return {vim: {...nextVim, mode: {type: 'normal'}}, buffer, action: {type: 'none'}};
			}

			// dd: delete lines
			if (key.code.char === 'd' && op === 'delete') {
				if (endRow < lastRow) {
					const b = replaceRange(buffer, {row: startRow, col: 0}, {row: endRow + 1, col: 0}, '');
					return {vim: {...nextVim, mode: {type: 'normal'}}, buffer: b, action: {type: 'none'}};
				}

				const lastLine = buffer.lines[endRow] ?? '';
				if (startRow === 0) {
					const b = replaceRange(buffer, {row: 0, col: 0}, {row: endRow, col: lastLine.length}, '');
					return {vim: {...nextVim, mode: {type: 'normal'}}, buffer: b, action: {type: 'none'}};
				}

				const prevLine = buffer.lines[startRow - 1] ?? '';
				const b = replaceRange(buffer, {row: startRow - 1, col: prevLine.length}, {row: endRow, col: lastLine.length}, '');
				return {vim: {...nextVim, mode: {type: 'normal'}}, buffer: b, action: {type: 'none'}};
			}

			// cc: change lines
			if (key.code.char === 'c' && op === 'change') {
				const from = {row: startRow, col: 0};
				if (endRow < lastRow) {
					const b = replaceRange(buffer, from, {row: endRow + 1, col: 0}, '\n');
					return {vim: {...nextVim, mode: {type: 'insert'}}, buffer: b, action: {type: 'none'}};
				}

				const b = replaceRange(buffer, from, {row: endRow, col: (buffer.lines[endRow] ?? '').length}, '');
				return {vim: {...nextVim, mode: {type: 'insert'}}, buffer: b, action: {type: 'none'}};
			}
		}

		// Motions
		const motion = key.code.char;
		let target = resolveMotion(buffer, motion, opCount);
		if (target) {
			// Make inclusive motions (e, $) actually include the target character
			const inclusiveMotions = ['e', '$'];
			if (inclusiveMotions.includes(motion)) {
				target = {...target, col: target.col + 1};
			}

			let nextVim = vim;
			let nextBuffer = buffer;

			// Extract text for all operators
			const {text, type} = getTextRange(buffer, buffer.cursor, target);

			// Store in register
			if (op === 'yank' || op === 'delete' || op === 'change') {
				nextVim = storeInRegister(vim, text, type);
			}

			// Delete for delete/change (but NOT yank)
			if (op === 'delete' || op === 'change') {
				nextBuffer = deleteRange(buffer, buffer.cursor, target);
			}

			const mode: VimMode = op === 'change' ? {type: 'insert'} : {type: 'normal'};
			return {vim: {...nextVim, mode}, buffer: nextBuffer, action: {type: 'none'}};
		}
	}

	return {vim: {...vim, mode: {type: 'normal'}}, buffer, action: {type: 'none'}};
}

function handleVisual(
	vim: VimState,
	key: KeyEvent,
	buffer: TextBuffer,
): {vim: VimState; buffer: TextBuffer; action: VimAction} {
	if (vim.mode.type !== 'visual') {
		return {vim, buffer, action: {type: 'none'}};
	}

	const {start, visualType, pending} = vim.mode;

	// Handle pending "g" prefix (e.g. gg)
	if (pending === 'g') {
		if (key.code.type === 'char' && key.code.char === 'g') {
			const newBuffer = {...buffer, cursor: {row: 0, col: 0}};
			return {vim: {...vim, mode: {type: 'visual', start, visualType}}, buffer: newBuffer, action: {type: 'none'}};
		}
		// Unknown "g" sequence: drop the prefix
		return handleVisual({...vim, mode: {type: 'visual', start, visualType}}, key, buffer);
	}

	// ESC: exit visual mode
	if (key.code.type === 'esc') {
		return {
			vim: {...vim, mode: {type: 'normal'}},
			buffer,
			action: {type: 'none'},
		};
	}

	// v: toggle to char mode or exit if already in char mode
	if (key.code.type === 'char' && key.code.char === 'v') {
		if (visualType === 'char') {
			return {vim: {...vim, mode: {type: 'normal'}}, buffer, action: {type: 'none'}};
		}
		return {vim: {...vim, mode: {...vim.mode, visualType: 'char'}}, buffer, action: {type: 'none'}};
	}

	// V: toggle to line mode or exit if already in line mode
	if (key.code.type === 'char' && key.code.char === 'V') {
		if (visualType === 'line') {
			return {vim: {...vim, mode: {type: 'normal'}}, buffer, action: {type: 'none'}};
		}
		return {vim: {...vim, mode: {...vim.mode, visualType: 'line'}}, buffer, action: {type: 'none'}};
	}

	// Operators: apply to selection
	if (key.code.type === 'char') {
		const op = key.code.char;
		if (op === 'd' || op === 'x' || op === 'y' || op === 'c') {
			const {from, to} = getVisualRange(buffer, start, visualType);

			// Get text for register
			const text = visualType === 'line'
				? buffer.lines.slice(from.row, to.row + 1).join('\n') + '\n'
				: getTextBetween(buffer, from, to);
			const regType: RegisterType = visualType === 'line' ? 'line' : 'char';
			const nextVim = storeInRegister(vim, text, regType);

			// Delete text (for d, x, c - but not y)
			let nextBuffer = buffer;
			if (op === 'd' || op === 'x' || op === 'c') {
				if (visualType === 'line') {
					// Delete full lines
					nextBuffer = deleteLines(buffer, from.row, to.row);
				} else {
					nextBuffer = deleteRange(buffer, from, to);
				}
			}

			const mode: VimMode = op === 'c' ? {type: 'insert'} : {type: 'normal'};
			return {vim: {...nextVim, mode}, buffer: nextBuffer, action: {type: 'none'}};
		}
	}

	// Motions: move cursor to extend selection
	if (key.code.type === 'char') {
		const motion = key.code.char;
		let nextBuffer = buffer;

		switch (motion) {
			case 'h':
				nextBuffer = moveLeft(buffer);
				break;
			case 'l':
				nextBuffer = moveRight(buffer);
				break;
			case 'j':
				nextBuffer = moveDown(buffer);
				break;
			case 'k':
				nextBuffer = moveUp(buffer);
				break;
			case 'w':
				nextBuffer = moveWordForward(buffer);
				break;
			case 'b':
				nextBuffer = moveWordBack(buffer);
				break;
			case 'e':
				nextBuffer = moveWordEnd(buffer);
				break;
			case '0':
				nextBuffer = moveHead(buffer);
				break;
			case '$':
				nextBuffer = moveEnd(buffer);
				break;
			case 'G':
				nextBuffer = {...buffer, cursor: {row: buffer.lines.length - 1, col: 0}};
				break;
			case 'g':
				// Start pending g for gg
				return {vim: {...vim, mode: {...vim.mode, pending: 'g'}}, buffer, action: {type: 'none'}};
			default:
				break;
		}

		if (nextBuffer !== buffer) {
			return {vim, buffer: nextBuffer, action: {type: 'none'}};
		}
	}

	// Arrow keys
	if (key.code.type === 'arrow') {
		let nextBuffer = buffer;
		switch (key.code.direction) {
			case 'left':
				nextBuffer = moveLeft(buffer);
				break;
			case 'right':
				nextBuffer = moveRight(buffer);
				break;
			case 'up':
				nextBuffer = moveUp(buffer);
				break;
			case 'down':
				nextBuffer = moveDown(buffer);
				break;
		}
		return {vim, buffer: nextBuffer, action: {type: 'none'}};
	}

	return {vim, buffer, action: {type: 'none'}};
}

function handleSearch(
	vim: VimState,
	key: KeyEvent,
	buffer: TextBuffer,
): {vim: VimState; buffer: TextBuffer; action: VimAction} {
	if (vim.mode.type !== 'search') {
		return {vim, buffer, action: {type: 'none'}};
	}

	const {direction, query} = vim.mode;

	// ESC: cancel search
	if (key.code.type === 'esc') {
		return {vim: {...vim, mode: {type: 'normal'}}, buffer, action: {type: 'none'}};
	}

	// Enter: execute search
	if (key.code.type === 'enter') {
		// Use empty query to repeat last search if available
		const searchQuery = query.length === 0 ? vim.search.lastQuery : query;
		if (!searchQuery) {
			return {vim: {...vim, mode: {type: 'normal'}}, buffer, action: {type: 'none'}};
		}

		const newVim: VimState = {
			...vim,
			mode: {type: 'normal'},
			search: {lastQuery: searchQuery, lastDirection: direction},
		};

		const result = findMatch(buffer, searchQuery, direction, false);
		if (result) {
			return {vim: newVim, buffer: {...buffer, cursor: result}, action: {type: 'none'}};
		}
		return {vim: newVim, buffer, action: {type: 'none'}};
	}

	// Backspace: delete last char
	if (key.code.type === 'backspace') {
		const newQuery = query.slice(0, -1);
		return {
			vim: {...vim, mode: {type: 'search', direction, query: newQuery}},
			buffer,
			action: {type: 'none'},
		};
	}

	// Regular char: append to query
	if (key.code.type === 'char') {
		const newQuery = query + key.code.char;
		return {
			vim: {...vim, mode: {type: 'search', direction, query: newQuery}},
			buffer,
			action: {type: 'none'},
		};
	}

	return {vim, buffer, action: {type: 'none'}};
}

function searchNext(
	vim: VimState,
	buffer: TextBuffer,
	reverse: boolean,
): {vim: VimState; buffer: TextBuffer; action: VimAction} {
	const {lastQuery, lastDirection} = vim.search;
	if (!lastQuery) {
		return {vim, buffer, action: {type: 'none'}};
	}

	// If reverse, flip the direction
	const direction = reverse
		? (lastDirection === 'forward' ? 'backward' : 'forward')
		: lastDirection;

	const result = findMatch(buffer, lastQuery, direction, true);
	if (result) {
		return {vim, buffer: {...buffer, cursor: result}, action: {type: 'none'}};
	}
	return {vim, buffer, action: {type: 'none'}};
}

function findMatch(
	buffer: TextBuffer,
	query: string,
	direction: 'forward' | 'backward',
	skipCurrent: boolean,
): Cursor | null {
	const {row: startRow, col: startCol} = buffer.cursor;
	const lineCount = buffer.lines.length;

	if (direction === 'forward') {
		// Search forward from cursor, wrapping around
		for (let i = 0; i <= lineCount; i++) {
			const row = (startRow + i) % lineCount;
			const line = buffer.lines[row] ?? '';
			const isFirstPass = (i === 0);
			const isWrapPass = (row === startRow && i > 0);

			let searchStart: number;
			let searchEnd: number;

			if (isFirstPass) {
				// First pass: search from cursor to end of line
				searchStart = skipCurrent ? startCol + 1 : startCol;
				searchEnd = line.length;
			} else if (isWrapPass) {
				// Wrapped back to start line: search from start to cursor
				searchStart = 0;
				searchEnd = startCol;
			} else {
				// Other lines: search entire line
				searchStart = 0;
				searchEnd = line.length;
			}

			const idx = line.indexOf(query, searchStart);
			if (idx !== -1 && idx < searchEnd) {
				return {row, col: idx};
			}
		}
	} else {
		// Search backward from cursor, wrapping around
		for (let i = 0; i <= lineCount; i++) {
			const row = (startRow - i + lineCount) % lineCount;
			const line = buffer.lines[row] ?? '';
			const isFirstPass = (i === 0);
			const isWrapPass = (row === startRow && i > 0);

			let searchStart: number;
			let searchEnd: number;

			if (isFirstPass) {
				// First pass: search from start to cursor
				searchStart = 0;
				searchEnd = skipCurrent ? startCol - 1 : startCol;
			} else if (isWrapPass) {
				// Wrapped back to start line: search from cursor to end
				searchStart = startCol;
				searchEnd = line.length;
			} else {
				// Other lines: search entire line
				searchStart = 0;
				searchEnd = line.length;
			}

			const idx = line.lastIndexOf(query, searchEnd);
			if (idx !== -1 && idx >= searchStart) {
				return {row, col: idx};
			}
		}
	}

	return null;
}

export function getVisualRange(
	buffer: TextBuffer,
	start: Cursor,
	visualType: 'char' | 'line',
): {from: Cursor; to: Cursor} {
	const cursor = buffer.cursor;

	if (visualType === 'line') {
		const startRow = Math.min(start.row, cursor.row);
		const endRow = Math.max(start.row, cursor.row);
		return {
			from: {row: startRow, col: 0},
			to: {row: endRow, col: (buffer.lines[endRow] ?? '').length},
		};
	}

	// Character-wise: determine from/to based on position
	if (start.row < cursor.row || (start.row === cursor.row && start.col <= cursor.col)) {
		return {from: start, to: {...cursor, col: cursor.col + 1}};
	}
	return {from: cursor, to: {...start, col: start.col + 1}};
}

function deleteLines(buffer: TextBuffer, startRow: number, endRow: number): TextBuffer {
	const snap = snapshot(buffer);
	const beforeLines = buffer.lines.slice(0, startRow);
	const afterLines = buffer.lines.slice(endRow + 1);
	const nextLines = beforeLines.length === 0 && afterLines.length === 0 ? [''] : [...beforeLines, ...afterLines];
	const nextRow = Math.min(startRow, nextLines.length - 1);
	return pushUndo(snap, {...buffer, lines: nextLines, cursor: {row: nextRow, col: 0}});
}

function moveToRowStart(buffer: TextBuffer, row: number): TextBuffer {
	const nextRow = Math.max(0, Math.min(row, buffer.lines.length - 1));
	return {...buffer, cursor: {row: nextRow, col: 0}};
}

function moveFirstNonBlank(buffer: TextBuffer): TextBuffer {
	const {row} = buffer.cursor;
	const line = buffer.lines[row] ?? '';
	let col = 0;
	while (col < line.length && /\s/.test(line[col]!)) {
		col++;
	}
	return {...buffer, cursor: {row, col}};
}

function resolveMotion(buffer: TextBuffer, motion: string, count: number): TextBuffer['cursor'] | null {
	const clampCount = Math.max(1, count);
	const repeat = (fn: (b: TextBuffer) => TextBuffer) => {
		let b = buffer;
		for (let i = 0; i < clampCount; i++) b = fn(b);
		return b;
	};

	switch (motion) {
		case 'w':
			return repeat(moveWordForward).cursor;
		case 'e':
			return repeat(moveWordEnd).cursor;
		case 'b':
			return repeat(moveWordBack).cursor;
		case 'h':
			return repeat(moveLeft).cursor;
		case 'l':
			return repeat(moveRight).cursor;
		case 'j':
			return repeat(moveDown).cursor;
		case 'k':
			return repeat(moveUp).cursor;
		case '0':
			return {...buffer.cursor, col: 0};
		case '^':
			return moveFirstNonBlank(buffer).cursor;
		case '$': {
			const line = buffer.lines[buffer.cursor.row] ?? '';
			return {...buffer.cursor, col: line.length};
		}
		default:
			return null;
	}
}

function handleBufferInput(key: KeyEvent, buffer: TextBuffer): TextBuffer {
	if (key.code.type === 'char') {
		if (key.ctrl) return buffer;
		return insertText(buffer, key.code.char);
	}

	switch (key.code.type) {
		case 'backspace':
			return deletePrevChar(buffer);
		case 'delete':
			return deleteNextChar(buffer);
		case 'tab':
			return insertText(buffer, '\t');
		case 'arrow': {
			switch (key.code.direction) {
				case 'left':
					return moveLeft(buffer);
				case 'right':
					return moveRight(buffer);
				case 'up':
					return moveUp(buffer);
				case 'down':
					return moveDown(buffer);
			}
		}
		default:
			return buffer;
	}
}

function getTextRange(
	buffer: TextBuffer,
	from: TextBuffer['cursor'],
	to: TextBuffer['cursor'],
): {text: string; type: RegisterType} {
	const text = getTextBetween(buffer, from, to);

	// Motion-based operators are always char-wise
	// Line-wise operators (yy/dd/cc) have separate handling
	return {
		text,
		type: 'char',
	};
}

function storeInRegister(
	vim: VimState,
	text: string,
	type: RegisterType,
): VimState {
	return {
		...vim,
		registers: {
			...vim.registers,
			unnamed: {content: text, type},
			zero: {content: text, type},
		},
	};
}

function pasteAfter(
	vim: VimState,
	buffer: TextBuffer,
): {vim: VimState; buffer: TextBuffer; action: VimAction} {
	const reg = vim.registers.unnamed;
	if (!reg) return {vim, buffer, action: {type: 'none'}};

	const nextBuffer =
		reg.type === 'line'
			? insertLineBelow(buffer, reg.content)
			: insertTextAfter(buffer, reg.content);

	return {vim, buffer: nextBuffer, action: {type: 'none'}};
}

function pasteBefore(
	vim: VimState,
	buffer: TextBuffer,
): {vim: VimState; buffer: TextBuffer; action: VimAction} {
	const reg = vim.registers.unnamed;
	if (!reg) return {vim, buffer, action: {type: 'none'}};

	const nextBuffer =
		reg.type === 'line'
			? insertLineAbove(buffer, reg.content)
			: insertText(buffer, reg.content);

	return {vim, buffer: nextBuffer, action: {type: 'none'}};
}

// Text Object Resolution
function resolveTextObject(
	buffer: TextBuffer,
	objectType: string,
	inner: boolean,
): {from: Cursor; to: Cursor} | null {
	switch (objectType) {
		case 'w':
		case 'W':
			return resolveWordObject(buffer, inner);
		case '(':
		case ')':
		case 'b':
			return resolveBracketObject(buffer, '(', ')', inner);
		case '{':
		case '}':
		case 'B':
			return resolveBracketObject(buffer, '{', '}', inner);
		case '[':
		case ']':
			return resolveBracketObject(buffer, '[', ']', inner);
		case '<':
		case '>':
			return resolveBracketObject(buffer, '<', '>', inner);
		case '"':
			return resolveQuoteObject(buffer, '"', inner);
		case "'":
			return resolveQuoteObject(buffer, "'", inner);
		case '`':
			return resolveQuoteObject(buffer, '`', inner);
		default:
			return null;
	}
}

function resolveWordObject(
	buffer: TextBuffer,
	inner: boolean,
): {from: Cursor; to: Cursor} | null {
	const {row, col} = buffer.cursor;
	const line = buffer.lines[row] ?? '';
	if (line.length === 0) return null;

	const isWordChar = (ch: string) => /[A-Za-z0-9_]/.test(ch);
	const cursorChar = line[col] ?? '';

	// Find word boundaries
	let wordStart = col;
	let wordEnd = col;

	if (isWordChar(cursorChar)) {
		// Cursor is on a word character
		while (wordStart > 0 && isWordChar(line[wordStart - 1]!)) {
			wordStart--;
		}
		while (wordEnd < line.length - 1 && isWordChar(line[wordEnd + 1]!)) {
			wordEnd++;
		}
	} else {
		// Cursor is on non-word character, find surrounding non-word chars
		while (wordStart > 0 && !isWordChar(line[wordStart - 1]!)) {
			wordStart--;
		}
		while (wordEnd < line.length - 1 && !isWordChar(line[wordEnd + 1]!)) {
			wordEnd++;
		}
	}

	if (inner) {
		// Inner word: just the word
		return {
			from: {row, col: wordStart},
			to: {row, col: wordEnd + 1},
		};
	}

	// Around word: include trailing whitespace (or leading if at end)
	let trailingEnd = wordEnd + 1;
	while (trailingEnd < line.length && /\s/.test(line[trailingEnd]!)) {
		trailingEnd++;
	}

	if (trailingEnd > wordEnd + 1) {
		return {
			from: {row, col: wordStart},
			to: {row, col: trailingEnd},
		};
	}

	// No trailing whitespace, try leading
	let leadingStart = wordStart;
	while (leadingStart > 0 && /\s/.test(line[leadingStart - 1]!)) {
		leadingStart--;
	}

	return {
		from: {row, col: leadingStart},
		to: {row, col: wordEnd + 1},
	};
}

function resolveBracketObject(
	buffer: TextBuffer,
	openChar: string,
	closeChar: string,
	inner: boolean,
): {from: Cursor; to: Cursor} | null {
	const {row, col} = buffer.cursor;

	// Search for matching brackets
	// First, find the opening bracket (search backwards)
	let openPos: Cursor | null = null;
	let depth = 0;
	let searchRow = row;
	let searchCol = col;

	// Search backwards for opening bracket
	while (searchRow >= 0) {
		const line = buffer.lines[searchRow] ?? '';
		const startCol = searchRow === row ? searchCol : line.length - 1;

		for (let c = startCol; c >= 0; c--) {
			const ch = line[c];
			if (ch === closeChar) {
				depth++;
			} else if (ch === openChar) {
				if (depth === 0) {
					openPos = {row: searchRow, col: c};
					break;
				}
				depth--;
			}
		}

		if (openPos) break;
		searchRow--;
	}

	if (!openPos) return null;

	// Search forwards for closing bracket
	let closePos: Cursor | null = null;
	depth = 0;
	searchRow = openPos.row;
	searchCol = openPos.col + 1;

	while (searchRow < buffer.lines.length) {
		const line = buffer.lines[searchRow] ?? '';
		const startCol = searchRow === openPos.row ? searchCol : 0;

		for (let c = startCol; c < line.length; c++) {
			const ch = line[c];
			if (ch === openChar) {
				depth++;
			} else if (ch === closeChar) {
				if (depth === 0) {
					closePos = {row: searchRow, col: c};
					break;
				}
				depth--;
			}
		}

		if (closePos) break;
		searchRow++;
	}

	if (!closePos) return null;

	if (inner) {
		// Inner: exclude brackets
		return {
			from: {row: openPos.row, col: openPos.col + 1},
			to: closePos,
		};
	}

	// Around: include brackets
	return {
		from: openPos,
		to: {row: closePos.row, col: closePos.col + 1},
	};
}

function resolveQuoteObject(
	buffer: TextBuffer,
	quoteChar: string,
	inner: boolean,
): {from: Cursor; to: Cursor} | null {
	const {row, col} = buffer.cursor;
	const line = buffer.lines[row] ?? '';

	// Find quotes on the current line only
	const quotes: number[] = [];
	for (let i = 0; i < line.length; i++) {
		if (line[i] === quoteChar) {
			// Skip escaped quotes
			if (i > 0 && line[i - 1] === '\\') continue;
			quotes.push(i);
		}
	}

	// Find the pair that contains the cursor (check all consecutive pairs)
	for (let i = 0; i < quotes.length - 1; i++) {
		const openIdx = quotes[i]!;
		const closeIdx = quotes[i + 1]!;

		if (col >= openIdx && col <= closeIdx) {
			if (inner) {
				return {
					from: {row, col: openIdx + 1},
					to: {row, col: closeIdx},
				};
			}
			return {
				from: {row, col: openIdx},
				to: {row, col: closeIdx + 1},
			};
		}
	}

	// If cursor is before first quote, try to select first pair
	if (quotes.length >= 2 && col < quotes[0]!) {
		const openIdx = quotes[0]!;
		const closeIdx = quotes[1]!;
		if (inner) {
			return {
				from: {row, col: openIdx + 1},
				to: {row, col: closeIdx},
			};
		}
		return {
			from: {row, col: openIdx},
			to: {row, col: closeIdx + 1},
		};
	}

	return null;
}
