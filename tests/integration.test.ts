import {describe, it, expect} from 'vitest';
import {handleVimKey, defaultVimState, type VimState} from '../src/vim.js';
import {createBuffer, bufferText, type TextBuffer} from '../src/buffer.js';
import type {KeyCode, KeyEvent} from '../src/keyboard-types.js';

// Helper to create key event
function key(char: string, opts: {ctrl?: boolean; shift?: boolean; alt?: boolean} = {}): KeyEvent {
	return {
		code: {type: 'char', char},
		ctrl: opts.ctrl ?? false,
		shift: opts.shift ?? false,
		alt: opts.alt ?? false,
	};
}

function specialKey(type: string): KeyEvent {
	return {
		code: {type} as KeyCode,
		ctrl: false,
		shift: false,
		alt: false,
	};
}

// Helper to execute vim command sequence
function executeVim(text: string, commands: string): {vim: VimState; buffer: TextBuffer} {
	let vim = defaultVimState();
	let buffer = createBuffer(text);

	for (const char of commands) {
		const result = handleVimKey(vim, key(char), buffer);
		vim = result.vim;
		buffer = result.buffer;
	}

	return {vim, buffer};
}

describe('Integration Tests - Phase 1 Workflows', () => {
	describe('Complete yank-paste workflows', () => {
		it('yank word, move, paste (yw3lp)', () => {
			// Start: "hello world"
			// yank "hello ", move 3 right (cursor at position 3), paste after
			let {vim, buffer} = executeVim('hello world', 'yw');
			expect(vim.registers.unnamed?.content).toBe('hello ');

			// Move cursor to position 3 (second 'l' in "hello")
			const {buffer: b2} = executeVim(bufferText(buffer), 'lll');
			const result = handleVimKey(vim, key('p'), {...buffer, cursor: b2.cursor});

			// p pastes AFTER cursor (position 4): "hell" + "hello " + "o world"
			expect(bufferText(result.buffer)).toBe('hellhello o world');
		});

		it('yank line, paste below multiple times (yyppp)', () => {
			let {vim, buffer} = executeVim('original', 'yy');

			// Paste 3 times
			let result = handleVimKey(vim, key('p'), buffer);
			result = handleVimKey(result.vim, key('p'), result.buffer);
			result = handleVimKey(result.vim, key('p'), result.buffer);

			expect(result.buffer.lines).toEqual(['original', 'original', 'original', 'original']);
		});

		it('delete line, paste elsewhere (ddGp)', () => {
			let {vim, buffer} = executeVim('line1\nline2\nline3', 'dd');

			expect(bufferText(buffer)).toBe('line2\nline3');
			expect(vim.registers.unnamed?.content).toBe('line1\n');

			// Go to end (G) and paste
			buffer = {...buffer, cursor: {row: 1, col: 0}};
			const result = handleVimKey(vim, key('p'), buffer);

			expect(result.buffer.lines).toEqual(['line2', 'line3', 'line1']);
		});

		it('change word, type new text, ESC (cwfooESC)', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('hello world');

			// cw - change word
			let result = handleVimKey(vim, key('c'), buffer);
			result = handleVimKey(result.vim, key('w'), result.buffer);
			expect(result.vim.mode.type).toBe('insert');

			// Type "foo"
			for (const char of 'foo') {
				result = handleVimKey(result.vim, key(char), result.buffer);
			}

			// ESC
			result = handleVimKey(result.vim, specialKey('esc'), result.buffer);
			expect(result.vim.mode.type).toBe('normal');
			expect(bufferText(result.buffer)).toBe('fooworld');
		});
	});

	describe('Multi-line operations', () => {
		it('yank 2 lines, paste (2yyp)', () => {
			let {vim, buffer} = executeVim('line1\nline2\nline3', '2yy');

			expect(vim.registers.unnamed?.content).toBe('line1\nline2\n');

			const result = handleVimKey(vim, key('p'), buffer);
			expect(result.buffer.lines).toEqual(['line1', 'line1', 'line2', 'line2', 'line3']);
		});

		it('delete 3 lines (3dd)', () => {
			const {buffer} = executeVim('line1\nline2\nline3\nline4', '3dd');
			expect(bufferText(buffer)).toBe('line4');
		});

		it('yank to end of line (y$)', () => {
			let buffer = createBuffer('hello world');
			buffer = {...buffer, cursor: {row: 0, col: 6}}; // at "world"
			let vim = defaultVimState();

			let result = handleVimKey(vim, key('y'), buffer);
			result = handleVimKey(result.vim, key('$'), result.buffer);

			expect(result.vim.registers.unnamed?.content).toBe('world');
		});
	});

	describe('Complex cursor movements + operations', () => {
		it('gg to start, yy, G to end, p', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('line1\nline2\nline3');
			buffer = {...buffer, cursor: {row: 2, col: 0}};

			// gg (go to start)
			let result = handleVimKey(vim, key('g'), buffer);
			result = handleVimKey(result.vim, key('g'), result.buffer);
			expect(result.buffer.cursor.row).toBe(0);

			// yy (yank line)
			result = handleVimKey(result.vim, key('y'), result.buffer);
			result = handleVimKey(result.vim, key('y'), result.buffer);

			// G (go to end)
			result = handleVimKey(result.vim, key('G'), result.buffer);
			expect(result.buffer.cursor.row).toBe(2);

			// p (paste)
			result = handleVimKey(result.vim, key('p'), result.buffer);
			expect(result.buffer.lines).toEqual(['line1', 'line2', 'line3', 'line1']);
		});

		it('word motion with delete (wdw)', () => {
			const {buffer} = executeVim('one two three', 'wdw');
			expect(bufferText(buffer)).toBe('one three');
		});

		it('0 to start, d$ delete to end', () => {
			let buffer = createBuffer('hello world');
			buffer = {...buffer, cursor: {row: 0, col: 6}};
			let vim = defaultVimState();

			// 0 (start of line)
			let result = handleVimKey(vim, key('0'), buffer);
			expect(result.buffer.cursor.col).toBe(0);

			// d$ (delete to end)
			result = handleVimKey(result.vim, key('d'), result.buffer);
			result = handleVimKey(result.vim, key('$'), result.buffer);

			expect(bufferText(result.buffer)).toBe('');
		});
	});

	describe('Undo/Redo with yank/paste', () => {
		it('paste, undo, redo', () => {
			let {vim, buffer} = executeVim('hello', 'yy');

			// Paste
			let result = handleVimKey(vim, key('p'), buffer);
			expect(result.buffer.lines.length).toBe(2);

			// Undo (u)
			result = handleVimKey(result.vim, key('u'), result.buffer);
			expect(result.buffer.lines.length).toBe(1);

			// Redo (Ctrl+R)
			result = handleVimKey(result.vim, key('r', {ctrl: true}), result.buffer);
			expect(result.buffer.lines.length).toBe(2);
		});

		it('delete, undo, paste still works', () => {
			let {vim, buffer} = executeVim('hello world', 'dw');
			expect(bufferText(buffer)).toBe('world');

			// Undo delete
			buffer = {...buffer, undoStack: buffer.undoStack.slice(0, -1)};
			const result = handleVimKey(vim, key('p'), buffer);

			// Paste still has "hello " in register
			expect(vim.registers.unnamed?.content).toBe('hello ');
		});
	});

	describe('Edge cases and boundaries', () => {
		it('paste on empty buffer', () => {
			let vim = defaultVimState();
			vim = {
				...vim,
				registers: {
					unnamed: {content: 'hello', type: 'char'},
					named: {},
					zero: null,
				},
			};
			const buffer = createBuffer('');

			const result = handleVimKey(vim, key('p'), buffer);
			expect(bufferText(result.buffer)).toBe('hello');
		});

		it('yank empty line', () => {
			const {vim} = executeVim('', 'yy');
			// Line-wise yank of empty line still includes newline
			expect(vim.registers.unnamed?.content).toBe('\n');
		});

		it('paste before on first line (P)', () => {
			let {vim, buffer} = executeVim('line2', 'yy');

			const result = handleVimKey(vim, key('P'), buffer);
			expect(result.buffer.lines).toEqual(['line2', 'line2']);
		});

		it('count prefix with motion (5l)', () => {
			const {buffer} = executeVim('hello world', '5l');
			expect(buffer.cursor.col).toBe(5);
		});

		it('count prefix with operator (3x deletes 3 chars)', () => {
			const {buffer} = executeVim('hello', '3x');
			expect(bufferText(buffer)).toBe('lo');
		});
	});
});

describe('Integration Tests - Real-world scenarios', () => {
	it('refactor variable name workflow', () => {
		// Start: foo bar
		// Goal: baz bar (change first word to "baz")
		// Use executeVim helper for cleaner test

		const {vim, buffer} = executeVim('foo bar', 'ce');
		expect(vim.mode.type).toBe('insert');

		// Type "baz" and ESC
		let result = handleVimKey(vim, key('b'), buffer);
		result = handleVimKey(result.vim, key('a'), result.buffer);
		result = handleVimKey(result.vim, key('z'), result.buffer);
		result = handleVimKey(result.vim, specialKey('esc'), result.buffer);

		expect(bufferText(result.buffer)).toBe('baz bar');
	});

	it('duplicate line and modify', () => {
		// yy, p, move down, change content
		let {vim, buffer} = executeVim('original line', 'yy');

		// Paste
		let result = handleVimKey(vim, key('p'), buffer);

		// Move to second line
		result.buffer = {...result.buffer, cursor: {row: 1, col: 0}};

		// Delete and insert new content
		result = handleVimKey(result.vim, key('d'), result.buffer);
		result = handleVimKey(result.vim, key('d'), result.buffer);

		expect(result.buffer.lines).toEqual(['original line']);
		expect(result.vim.registers.unnamed?.content).toBe('original line\n');
	});

	it('copy section, paste multiple places', () => {
		let {vim, buffer} = executeVim('header\nbody\nfooter', 'yy');

		// Paste at line 1
		buffer = {...buffer, cursor: {row: 1, col: 0}};
		let result = handleVimKey(vim, key('p'), buffer);

		// Paste again at end
		result.buffer = {...result.buffer, cursor: {row: 3, col: 0}};
		result = handleVimKey(result.vim, key('p'), result.buffer);

		expect(result.buffer.lines).toEqual(['header', 'body', 'header', 'footer', 'header']);
	});
});
