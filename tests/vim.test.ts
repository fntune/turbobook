import {describe, it, expect} from 'vitest';
import {handleVimKey, defaultVimState, type VimState} from '../src/vim.js';
import {createBuffer, bufferText, type TextBuffer} from '../src/buffer.js';
import type {KeyCode} from '../src/keyboard-types.js';

// Helper to simulate vim key sequence
function vimSequence(
	text: string,
	keys: Array<{char?: string; ctrl?: boolean; type?: string}>,
): {vim: VimState; buffer: TextBuffer} {
	let vim = defaultVimState();
	let buffer = createBuffer(text);

	for (const key of keys) {
		const code: KeyCode = key.char
			? {type: 'char', char: key.char}
			: ({type: key.type} as KeyCode);
		const keyEvent = {
			code,
			ctrl: key.ctrl ?? false,
			shift: false,
			alt: false,
		};
		const result = handleVimKey(vim, keyEvent, buffer);
		vim = result.vim;
		buffer = result.buffer;
	}

	return {vim, buffer};
}

describe('vim.ts - Basic Commands', () => {
	describe('Mode Transitions', () => {
		it('i enters insert mode', () => {
			const {vim} = vimSequence('hello', [{char: 'i'}]);
			expect(vim.mode.type).toBe('insert');
		});

		it('ESC returns to normal mode from insert', () => {
			const {vim} = vimSequence('hello', [{char: 'i'}, {type: 'esc'}]);
			expect(vim.mode.type).toBe('normal');
		});

		it('a enters insert mode and moves right', () => {
			const {vim, buffer} = vimSequence('hello', [{char: 'a'}]);
			expect(vim.mode.type).toBe('insert');
			expect(buffer.cursor).toEqual({row: 0, col: 1});
		});

		it('A enters insert mode at end of line', () => {
			let buffer = createBuffer('hello');
			let vim = defaultVimState();

			const result = handleVimKey(vim, {code: {type: 'char', char: 'A'}, ctrl: false, shift: false, alt: false}, buffer);
			expect(result.vim.mode.type).toBe('insert');
			expect(result.buffer.cursor.col).toBe(5); // end of line
		});

		it('I enters insert mode at start of line', () => {
			let buffer = createBuffer('hello');
			buffer = {...buffer, cursor: {row: 0, col: 3}};
			let vim = defaultVimState();

			const result = handleVimKey(vim, {code: {type: 'char', char: 'I'}, ctrl: false, shift: false, alt: false}, buffer);
			expect(result.vim.mode.type).toBe('insert');
			expect(result.buffer.cursor.col).toBe(0); // start of line
		});

		it('o opens line below and enters insert', () => {
			let buffer = createBuffer('line1\nline2');
			let vim = defaultVimState();

			const result = handleVimKey(vim, {code: {type: 'char', char: 'o'}, ctrl: false, shift: false, alt: false}, buffer);
			expect(result.vim.mode.type).toBe('insert');
			expect(result.buffer.lines.length).toBe(3);
			expect(result.buffer.cursor.row).toBe(1);
		});

		it('O opens line above and enters insert', () => {
			let buffer = createBuffer('line1\nline2');
			buffer = {...buffer, cursor: {row: 1, col: 0}};
			let vim = defaultVimState();

			const result = handleVimKey(vim, {code: {type: 'char', char: 'O'}, ctrl: false, shift: false, alt: false}, buffer);
			expect(result.vim.mode.type).toBe('insert');
			expect(result.buffer.lines.length).toBe(3);
			expect(result.buffer.cursor.row).toBe(1); // on the new line
		});
	});

	describe('Motions', () => {
		it('h moves left', () => {
			let buffer = createBuffer('hello');
			buffer = {...buffer, cursor: {row: 0, col: 3}};
			let vim = defaultVimState();

			const result = handleVimKey(vim, {code: {type: 'char', char: 'h'}, ctrl: false, shift: false, alt: false}, buffer);
			expect(result.buffer.cursor).toEqual({row: 0, col: 2});
		});

		it('l moves right', () => {
			const {buffer} = vimSequence('hello', [{char: 'l'}]);
			expect(buffer.cursor).toEqual({row: 0, col: 1});
		});

		it('w moves to word start', () => {
			const {buffer} = vimSequence('hello world', [{char: 'w'}]);
			expect(buffer.cursor).toEqual({row: 0, col: 6});
		});

		it('e moves to word end', () => {
			const {buffer} = vimSequence('hello world', [{char: 'e'}]);
			expect(buffer.cursor).toEqual({row: 0, col: 4}); // end of "hello"
		});

		it('$ moves to end of line', () => {
			const {buffer} = vimSequence('hello', [{char: '$'}]);
			expect(buffer.cursor).toEqual({row: 0, col: 5});
		});

		it('0 moves to start of line', () => {
			let {buffer} = vimSequence('hello', [{char: '$'}, {char: '0'}]);
			expect(buffer.cursor).toEqual({row: 0, col: 0});
		});

		it('j moves down', () => {
			let buffer = createBuffer('line1\nline2\nline3');
			let vim = defaultVimState();

			const result = handleVimKey(vim, {code: {type: 'char', char: 'j'}, ctrl: false, shift: false, alt: false}, buffer);
			expect(result.buffer.cursor.row).toBe(1);
		});

		it('k moves up', () => {
			let buffer = createBuffer('line1\nline2\nline3');
			buffer = {...buffer, cursor: {row: 2, col: 0}};
			let vim = defaultVimState();

			const result = handleVimKey(vim, {code: {type: 'char', char: 'k'}, ctrl: false, shift: false, alt: false}, buffer);
			expect(result.buffer.cursor.row).toBe(1);
		});

		it('b moves to previous word start', () => {
			let buffer = createBuffer('hello world test');
			buffer = {...buffer, cursor: {row: 0, col: 12}}; // on "test"
			let vim = defaultVimState();

			const result = handleVimKey(vim, {code: {type: 'char', char: 'b'}, ctrl: false, shift: false, alt: false}, buffer);
			expect(result.buffer.cursor.col).toBe(6); // start of "world"
		});

		it('^ moves to first non-blank character', () => {
			let buffer = createBuffer('   hello');
			buffer = {...buffer, cursor: {row: 0, col: 7}};
			let vim = defaultVimState();

			const result = handleVimKey(vim, {code: {type: 'char', char: '^'}, ctrl: false, shift: false, alt: false}, buffer);
			expect(result.buffer.cursor.col).toBe(3); // First non-whitespace char at position 3
		});
	});

	describe('Arrow Keys', () => {
		it('left arrow moves left', () => {
			let buffer = createBuffer('hello');
			buffer = {...buffer, cursor: {row: 0, col: 3}};
			let vim = defaultVimState();

			const result = handleVimKey(vim, {code: {type: 'arrow', direction: 'left'}, ctrl: false, shift: false, alt: false}, buffer);
			expect(result.buffer.cursor.col).toBe(2);
		});

		it('right arrow moves right', () => {
			let buffer = createBuffer('hello');
			let vim = defaultVimState();

			const result = handleVimKey(vim, {code: {type: 'arrow', direction: 'right'}, ctrl: false, shift: false, alt: false}, buffer);
			expect(result.buffer.cursor.col).toBe(1);
		});

		it('up arrow moves up', () => {
			let buffer = createBuffer('line1\nline2');
			buffer = {...buffer, cursor: {row: 1, col: 0}};
			let vim = defaultVimState();

			const result = handleVimKey(vim, {code: {type: 'arrow', direction: 'up'}, ctrl: false, shift: false, alt: false}, buffer);
			expect(result.buffer.cursor.row).toBe(0);
		});

		it('down arrow moves down', () => {
			let buffer = createBuffer('line1\nline2');
			let vim = defaultVimState();

			const result = handleVimKey(vim, {code: {type: 'arrow', direction: 'down'}, ctrl: false, shift: false, alt: false}, buffer);
			expect(result.buffer.cursor.row).toBe(1);
		});
	});

	describe('Count Prefix', () => {
		it('3l moves right 3 times', () => {
			const {buffer} = vimSequence('hello', [{char: '3'}, {char: 'l'}]);
			expect(buffer.cursor).toEqual({row: 0, col: 3});
		});

		it('2w moves forward 2 words', () => {
			const {buffer} = vimSequence('one two three', [{char: '2'}, {char: 'w'}]);
			expect(buffer.cursor).toEqual({row: 0, col: 8}); // "three"
		});
	});
});

describe('vim.ts - Phase 1: Yank/Paste', () => {
	describe('Yank Word (yw)', () => {
		it('yanks word and stores in register', () => {
			const {vim, buffer} = vimSequence('hello world', [{char: 'y'}, {char: 'w'}]);

			expect(vim.mode.type).toBe('normal');
			expect(vim.registers.unnamed).toEqual({
				content: 'hello ',
				type: 'char',
			});
			expect(bufferText(buffer)).toBe('hello world'); // Buffer unchanged
		});

		it('yank then paste after (yw → p)', () => {
			let {vim, buffer} = vimSequence('hello world', [{char: 'y'}, {char: 'w'}]);

			// Move to "world" and paste
			buffer = {...buffer, cursor: {row: 0, col: 6}};
			const result = handleVimKey(vim, {code: {type: 'char', char: 'p'}, ctrl: false, shift: false, alt: false}, buffer);

			expect(bufferText(result.buffer)).toBe('hello whello orld');
		});
	});

	describe('Yank Line (yy)', () => {
		it('yanks entire line', () => {
			const {vim} = vimSequence('line1\nline2', [{char: 'y'}, {char: 'y'}]);

			expect(vim.registers.unnamed).toEqual({
				content: 'line1\n',
				type: 'line',
			});
		});

		it('yank line then paste below (yy → p)', () => {
			const {vim, buffer: b1} = vimSequence('line1\nline2', [{char: 'y'}, {char: 'y'}]);

			const result = handleVimKey(vim, {code: {type: 'char', char: 'p'}, ctrl: false, shift: false, alt: false}, b1);

			expect(result.buffer.lines).toEqual(['line1', 'line1', 'line2']);
			expect(result.buffer.cursor).toEqual({row: 1, col: 0});
		});

		it('3yy yanks 3 lines', () => {
			const {vim} = vimSequence('line1\nline2\nline3\nline4', [
				{char: '3'},
				{char: 'y'},
				{char: 'y'},
			]);

			expect(vim.registers.unnamed?.content).toBe('line1\nline2\nline3\n');
			expect(vim.registers.unnamed?.type).toBe('line');
		});
	});

	describe('Delete and Paste (dd → p)', () => {
		it('delete stores in register', () => {
			const {vim, buffer} = vimSequence('line1\nline2', [{char: 'd'}, {char: 'd'}]);

			expect(vim.registers.unnamed?.content).toBe('line1\n');
			expect(bufferText(buffer)).toBe('line2');
		});

		it('delete then paste restores line', () => {
			let {vim, buffer} = vimSequence('line1\nline2', [{char: 'd'}, {char: 'd'}]);

			const result = handleVimKey(vim, {code: {type: 'char', char: 'p'}, ctrl: false, shift: false, alt: false}, buffer);

			expect(result.buffer.lines).toEqual(['line2', 'line1']);
		});
	});

	describe('Paste Before (P)', () => {
		it('pastes line above with P', () => {
			let {vim, buffer} = vimSequence('line2', [{char: 'y'}, {char: 'y'}]);

			const result = handleVimKey(vim, {code: {type: 'char', char: 'P'}, ctrl: false, shift: false, alt: false}, buffer);

			expect(result.buffer.lines).toEqual(['line2', 'line2']);
			expect(result.buffer.cursor).toEqual({row: 0, col: 0});
		});

		it('pastes char before cursor with P', () => {
			let {vim, buffer} = vimSequence('hello', [{char: 'y'}, {char: 'w'}]);
			buffer = {...buffer, cursor: {row: 0, col: 2}};

			const result = handleVimKey(vim, {code: {type: 'char', char: 'P'}, ctrl: false, shift: false, alt: false}, buffer);

			// Yank "hello" (5 chars), paste before col 2: "he" + "hello" + "llo" = "hehellollo"
			expect(bufferText(result.buffer)).toBe('hehellollo');
		});
	});

	describe('Operator with Motions', () => {
		it('dw deletes word', () => {
			const {buffer} = vimSequence('hello world', [{char: 'd'}, {char: 'w'}]);
			expect(bufferText(buffer)).toBe('world');
		});

		it('cw changes word (enters insert)', () => {
			const {vim, buffer} = vimSequence('hello world', [{char: 'c'}, {char: 'w'}]);
			expect(vim.mode.type).toBe('insert');
			expect(bufferText(buffer)).toBe('world');
		});

		it('d$ deletes to end of line', () => {
			let {buffer} = vimSequence('hello world', [{char: 'w'}, {char: 'd'}, {char: '$'}]);
			expect(bufferText(buffer)).toBe('hello ');
		});
	});

	describe('Register Behavior', () => {
		it('zero register updated on yank', () => {
			const {vim} = vimSequence('hello', [{char: 'y'}, {char: 'w'}]);
			expect(vim.registers.zero).toEqual(vim.registers.unnamed);
		});

		it('unnamed register updated on delete', () => {
			const {vim} = vimSequence('hello world', [{char: 'd'}, {char: 'w'}]);
			expect(vim.registers.unnamed?.content).toBe('hello ');
		});

		it('empty register does not paste', () => {
			const {buffer} = vimSequence('hello', [{char: 'p'}]);
			expect(bufferText(buffer)).toBe('hello');
		});
	});
});

describe('vim.ts - Edge Cases', () => {
	it('handles empty buffer', () => {
		const {vim, buffer} = vimSequence('', [{char: 'y'}, {char: 'y'}]);
		// Line-wise yank of empty line still includes newline
		expect(vim.registers.unnamed?.content).toBe('\n');
	});

	it('handles single character buffer', () => {
		const {buffer} = vimSequence('a', [{char: 'x'}]);
		expect(bufferText(buffer)).toBe('');
	});

	it('gg goes to first line', () => {
		let buffer = createBuffer('line1\nline2\nline3');
		buffer = {...buffer, cursor: {row: 2, col: 0}};
		let vim = defaultVimState();

		let result = handleVimKey(vim, {code: {type: 'char', char: 'g'}, ctrl: false, shift: false, alt: false}, buffer);
		result = handleVimKey(result.vim, {code: {type: 'char', char: 'g'}, ctrl: false, shift: false, alt: false}, result.buffer);

		expect(result.buffer.cursor.row).toBe(0);
	});

	it('G goes to last line', () => {
		const {buffer} = vimSequence('line1\nline2\nline3', [{char: 'G'}]);
		expect(buffer.cursor.row).toBe(2);
	});
});

describe('vim.ts - Phase 2: Visual Mode', () => {
	describe('Visual Mode Entry', () => {
		it('v enters char-wise visual mode', () => {
			const {vim} = vimSequence('hello world', [{char: 'v'}]);
			expect(vim.mode.type).toBe('visual');
			if (vim.mode.type === 'visual') {
				expect(vim.mode.visualType).toBe('char');
				expect(vim.mode.start).toEqual({row: 0, col: 0});
			}
		});

		it('V enters line-wise visual mode', () => {
			const {vim} = vimSequence('hello world', [{char: 'V'}]);
			expect(vim.mode.type).toBe('visual');
			if (vim.mode.type === 'visual') {
				expect(vim.mode.visualType).toBe('line');
			}
		});

		it('ESC exits visual mode', () => {
			const {vim} = vimSequence('hello world', [{char: 'v'}, {type: 'esc'}]);
			expect(vim.mode.type).toBe('normal');
		});

		it('v exits char-wise visual mode when already in char mode', () => {
			const {vim} = vimSequence('hello world', [{char: 'v'}, {char: 'v'}]);
			expect(vim.mode.type).toBe('normal');
		});

		it('V exits line-wise visual mode when already in line mode', () => {
			const {vim} = vimSequence('hello world', [{char: 'V'}, {char: 'V'}]);
			expect(vim.mode.type).toBe('normal');
		});
	});

	describe('Visual Mode Motions', () => {
		it('extends selection with l', () => {
			const {vim, buffer} = vimSequence('hello', [{char: 'v'}, {char: 'l'}, {char: 'l'}]);
			expect(vim.mode.type).toBe('visual');
			expect(buffer.cursor).toEqual({row: 0, col: 2});
		});

		it('extends selection with w', () => {
			const {vim, buffer} = vimSequence('hello world', [{char: 'v'}, {char: 'w'}]);
			expect(vim.mode.type).toBe('visual');
			expect(buffer.cursor.col).toBeGreaterThan(0);
		});

		it('extends selection with $', () => {
			const {vim, buffer} = vimSequence('hello', [{char: 'v'}, {char: '$'}]);
			expect(vim.mode.type).toBe('visual');
			expect(buffer.cursor.col).toBe(5); // End of "hello"
		});

		it('extends selection with j in line mode', () => {
			const {vim, buffer} = vimSequence('line1\nline2\nline3', [{char: 'V'}, {char: 'j'}]);
			expect(vim.mode.type).toBe('visual');
			expect(buffer.cursor.row).toBe(1);
		});
	});

	describe('Visual Mode Operators', () => {
		it('y yanks selection and exits visual mode', () => {
			const {vim, buffer} = vimSequence('hello world', [{char: 'v'}, {char: 'l'}, {char: 'l'}, {char: 'l'}, {char: 'l'}, {char: 'y'}]);
			expect(vim.mode.type).toBe('normal');
			expect(vim.registers.unnamed?.content).toBe('hello');
			expect(vim.registers.unnamed?.type).toBe('char');
			// Buffer should be unchanged
			expect(bufferText(buffer)).toBe('hello world');
		});

		it('d deletes selection and exits visual mode', () => {
			const {vim, buffer} = vimSequence('hello world', [{char: 'v'}, {char: 'l'}, {char: 'l'}, {char: 'l'}, {char: 'l'}, {char: 'd'}]);
			expect(vim.mode.type).toBe('normal');
			expect(vim.registers.unnamed?.content).toBe('hello');
			expect(bufferText(buffer)).toBe(' world');
		});

		it('c changes selection and enters insert mode', () => {
			const {vim, buffer} = vimSequence('hello world', [{char: 'v'}, {char: 'l'}, {char: 'l'}, {char: 'l'}, {char: 'l'}, {char: 'c'}]);
			expect(vim.mode.type).toBe('insert');
			expect(vim.registers.unnamed?.content).toBe('hello');
			expect(bufferText(buffer)).toBe(' world');
		});

		it('V + j + d deletes multiple lines', () => {
			const {vim, buffer} = vimSequence('line1\nline2\nline3', [{char: 'V'}, {char: 'j'}, {char: 'd'}]);
			expect(vim.mode.type).toBe('normal');
			expect(vim.registers.unnamed?.content).toBe('line1\nline2\n');
			expect(vim.registers.unnamed?.type).toBe('line');
			expect(bufferText(buffer)).toBe('line3');
		});

		it('V + y yanks full line', () => {
			const {vim, buffer} = vimSequence('line1\nline2', [{char: 'V'}, {char: 'y'}]);
			expect(vim.mode.type).toBe('normal');
			expect(vim.registers.unnamed?.content).toBe('line1\n');
			expect(vim.registers.unnamed?.type).toBe('line');
			expect(bufferText(buffer)).toBe('line1\nline2'); // Unchanged
		});
	});

	describe('Visual Mode + Paste Integration', () => {
		it('visual select + yank + paste works', () => {
			// Select "hello", yank, move to end, paste
			let vim = defaultVimState();
			let buffer = createBuffer('hello world');

			// v + llll + y (select and yank "hello")
			let result = handleVimKey(vim, {code: {type: 'char', char: 'v'}, ctrl: false, shift: false, alt: false}, buffer);
			for (let i = 0; i < 4; i++) {
				result = handleVimKey(result.vim, {code: {type: 'char', char: 'l'}, ctrl: false, shift: false, alt: false}, result.buffer);
			}
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'y'}, ctrl: false, shift: false, alt: false}, result.buffer);

			expect(result.vim.registers.unnamed?.content).toBe('hello');

			// Move to end and paste
			result.buffer = {...result.buffer, cursor: {row: 0, col: 11}};
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'p'}, ctrl: false, shift: false, alt: false}, result.buffer);

			expect(bufferText(result.buffer)).toBe('hello worldhello');
		});
	});
});

describe('vim.ts - Phase 3: Text Objects', () => {
	describe('Word Objects (iw/aw)', () => {
		it('ciw changes inner word', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('hello world');
			buffer = {...buffer, cursor: {row: 0, col: 2}}; // cursor on 'l' in "hello"

			// ciw
			let result = handleVimKey(vim, {code: {type: 'char', char: 'c'}, ctrl: false, shift: false, alt: false}, buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'i'}, ctrl: false, shift: false, alt: false}, result.buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'w'}, ctrl: false, shift: false, alt: false}, result.buffer);

			expect(result.vim.mode.type).toBe('insert');
			expect(bufferText(result.buffer)).toBe(' world');
			expect(result.vim.registers.unnamed?.content).toBe('hello');
		});

		it('diw deletes inner word', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('hello world');
			buffer = {...buffer, cursor: {row: 0, col: 7}}; // cursor on 'o' in "world"

			// diw
			let result = handleVimKey(vim, {code: {type: 'char', char: 'd'}, ctrl: false, shift: false, alt: false}, buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'i'}, ctrl: false, shift: false, alt: false}, result.buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'w'}, ctrl: false, shift: false, alt: false}, result.buffer);

			expect(result.vim.mode.type).toBe('normal');
			expect(bufferText(result.buffer)).toBe('hello ');
		});

		it('daw deletes around word (includes trailing space)', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('hello world');
			buffer = {...buffer, cursor: {row: 0, col: 2}}; // cursor on 'l' in "hello"

			// daw
			let result = handleVimKey(vim, {code: {type: 'char', char: 'd'}, ctrl: false, shift: false, alt: false}, buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'a'}, ctrl: false, shift: false, alt: false}, result.buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'w'}, ctrl: false, shift: false, alt: false}, result.buffer);

			expect(bufferText(result.buffer)).toBe('world');
		});

		it('yiw yanks inner word', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('hello world');
			buffer = {...buffer, cursor: {row: 0, col: 7}}; // cursor on 'o' in "world"

			// yiw
			let result = handleVimKey(vim, {code: {type: 'char', char: 'y'}, ctrl: false, shift: false, alt: false}, buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'i'}, ctrl: false, shift: false, alt: false}, result.buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'w'}, ctrl: false, shift: false, alt: false}, result.buffer);

			expect(result.vim.mode.type).toBe('normal');
			expect(result.vim.registers.unnamed?.content).toBe('world');
			expect(bufferText(result.buffer)).toBe('hello world'); // unchanged
		});
	});

	describe('Bracket Objects (i(/a(, i{/a{)', () => {
		it('di( deletes inside parentheses', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('foo(bar)baz');
			buffer = {...buffer, cursor: {row: 0, col: 5}}; // cursor on 'a' in "bar"

			// di(
			let result = handleVimKey(vim, {code: {type: 'char', char: 'd'}, ctrl: false, shift: false, alt: false}, buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'i'}, ctrl: false, shift: false, alt: false}, result.buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: '('}, ctrl: false, shift: false, alt: false}, result.buffer);

			expect(bufferText(result.buffer)).toBe('foo()baz');
		});

		it('da( deletes around parentheses', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('foo(bar)baz');
			buffer = {...buffer, cursor: {row: 0, col: 5}}; // cursor on 'a' in "bar"

			// da(
			let result = handleVimKey(vim, {code: {type: 'char', char: 'd'}, ctrl: false, shift: false, alt: false}, buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'a'}, ctrl: false, shift: false, alt: false}, result.buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: '('}, ctrl: false, shift: false, alt: false}, result.buffer);

			expect(bufferText(result.buffer)).toBe('foobaz');
		});

		it('ci{ changes inside braces', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('if {condition} else');
			buffer = {...buffer, cursor: {row: 0, col: 6}}; // cursor inside braces

			// ci{
			let result = handleVimKey(vim, {code: {type: 'char', char: 'c'}, ctrl: false, shift: false, alt: false}, buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'i'}, ctrl: false, shift: false, alt: false}, result.buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: '{'}, ctrl: false, shift: false, alt: false}, result.buffer);

			expect(result.vim.mode.type).toBe('insert');
			expect(bufferText(result.buffer)).toBe('if {} else');
		});

		it('di[ deletes inside brackets', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('arr[index]');
			buffer = {...buffer, cursor: {row: 0, col: 5}}; // cursor on 'n' in "index"

			// di[
			let result = handleVimKey(vim, {code: {type: 'char', char: 'd'}, ctrl: false, shift: false, alt: false}, buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'i'}, ctrl: false, shift: false, alt: false}, result.buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: '['}, ctrl: false, shift: false, alt: false}, result.buffer);

			expect(bufferText(result.buffer)).toBe('arr[]');
		});

		it('handles nested brackets', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('outer(inner(deep))');
			buffer = {...buffer, cursor: {row: 0, col: 13}}; // cursor on 'd' in "deep"

			// di(
			let result = handleVimKey(vim, {code: {type: 'char', char: 'd'}, ctrl: false, shift: false, alt: false}, buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'i'}, ctrl: false, shift: false, alt: false}, result.buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: '('}, ctrl: false, shift: false, alt: false}, result.buffer);

			expect(bufferText(result.buffer)).toBe('outer(inner())');
		});
	});

	describe('Quote Objects (i"/a")', () => {
		it('di" deletes inside double quotes', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('say "hello" there');
			buffer = {...buffer, cursor: {row: 0, col: 6}}; // cursor on 'e' in "hello"

			// di"
			let result = handleVimKey(vim, {code: {type: 'char', char: 'd'}, ctrl: false, shift: false, alt: false}, buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'i'}, ctrl: false, shift: false, alt: false}, result.buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: '"'}, ctrl: false, shift: false, alt: false}, result.buffer);

			expect(bufferText(result.buffer)).toBe('say "" there');
		});

		it('da" deletes around double quotes', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('say "hello" there');
			buffer = {...buffer, cursor: {row: 0, col: 6}}; // cursor on 'e' in "hello"

			// da"
			let result = handleVimKey(vim, {code: {type: 'char', char: 'd'}, ctrl: false, shift: false, alt: false}, buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'a'}, ctrl: false, shift: false, alt: false}, result.buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: '"'}, ctrl: false, shift: false, alt: false}, result.buffer);

			expect(bufferText(result.buffer)).toBe('say  there');
		});

		it("ci' changes inside single quotes", () => {
			let vim = defaultVimState();
			let buffer = createBuffer("it's 'working' now");
			buffer = {...buffer, cursor: {row: 0, col: 8}}; // cursor on 'r' in 'working'

			// ci'
			let result = handleVimKey(vim, {code: {type: 'char', char: 'c'}, ctrl: false, shift: false, alt: false}, buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'i'}, ctrl: false, shift: false, alt: false}, result.buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: "'"}, ctrl: false, shift: false, alt: false}, result.buffer);

			expect(result.vim.mode.type).toBe('insert');
			expect(bufferText(result.buffer)).toBe("it's '' now");
		});

		it('yi` yanks inside backticks', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('code `snippet` here');
			buffer = {...buffer, cursor: {row: 0, col: 8}}; // cursor on 'n' in "snippet"

			// yi`
			let result = handleVimKey(vim, {code: {type: 'char', char: 'y'}, ctrl: false, shift: false, alt: false}, buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'i'}, ctrl: false, shift: false, alt: false}, result.buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: '`'}, ctrl: false, shift: false, alt: false}, result.buffer);

			expect(result.vim.registers.unnamed?.content).toBe('snippet');
			expect(bufferText(result.buffer)).toBe('code `snippet` here'); // unchanged
		});
	});

	describe('Text Objects Edge Cases', () => {
		it('returns to normal mode on invalid text object', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('hello world');

			// diz (invalid text object)
			let result = handleVimKey(vim, {code: {type: 'char', char: 'd'}, ctrl: false, shift: false, alt: false}, buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'i'}, ctrl: false, shift: false, alt: false}, result.buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'z'}, ctrl: false, shift: false, alt: false}, result.buffer);

			expect(result.vim.mode.type).toBe('normal');
			expect(bufferText(result.buffer)).toBe('hello world'); // unchanged
		});

		it('handles cursor before quotes', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('say "hello"');
			buffer = {...buffer, cursor: {row: 0, col: 0}}; // cursor at start

			// di"
			let result = handleVimKey(vim, {code: {type: 'char', char: 'd'}, ctrl: false, shift: false, alt: false}, buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'i'}, ctrl: false, shift: false, alt: false}, result.buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: '"'}, ctrl: false, shift: false, alt: false}, result.buffer);

			// Should still find and delete the quoted content
			expect(bufferText(result.buffer)).toBe('say ""');
		});
	});
});

describe('vim.ts - Phase 4: Search and Additional Operators', () => {
	describe('Search Commands', () => {
		it('/ enters forward search mode', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('hello world');

			let result = handleVimKey(vim, {code: {type: 'char', char: '/'}, ctrl: false, shift: false, alt: false}, buffer);

			expect(result.vim.mode.type).toBe('search');
			if (result.vim.mode.type === 'search') {
				expect(result.vim.mode.direction).toBe('forward');
				expect(result.vim.mode.query).toBe('');
			}
		});

		it('? enters backward search mode', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('hello world');

			let result = handleVimKey(vim, {code: {type: 'char', char: '?'}, ctrl: false, shift: false, alt: false}, buffer);

			expect(result.vim.mode.type).toBe('search');
			if (result.vim.mode.type === 'search') {
				expect(result.vim.mode.direction).toBe('backward');
			}
		});

		it('typing in search mode builds query', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('hello world');

			// Enter search mode
			let result = handleVimKey(vim, {code: {type: 'char', char: '/'}, ctrl: false, shift: false, alt: false}, buffer);

			// Type "wor"
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'w'}, ctrl: false, shift: false, alt: false}, result.buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'o'}, ctrl: false, shift: false, alt: false}, result.buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'r'}, ctrl: false, shift: false, alt: false}, result.buffer);

			expect(result.vim.mode.type).toBe('search');
			if (result.vim.mode.type === 'search') {
				expect(result.vim.mode.query).toBe('wor');
			}
		});

		it('Enter executes search and moves cursor', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('hello world');

			// Enter search mode and type "world"
			let result = handleVimKey(vim, {code: {type: 'char', char: '/'}, ctrl: false, shift: false, alt: false}, buffer);
			for (const char of 'world') {
				result = handleVimKey(result.vim, {code: {type: 'char', char}, ctrl: false, shift: false, alt: false}, result.buffer);
			}

			// Press Enter
			result = handleVimKey(result.vim, {code: {type: 'enter'}, ctrl: false, shift: false, alt: false}, result.buffer);

			expect(result.vim.mode.type).toBe('normal');
			expect(result.buffer.cursor.col).toBe(6); // "world" starts at col 6
		});

		it('ESC cancels search', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('hello world');

			let result = handleVimKey(vim, {code: {type: 'char', char: '/'}, ctrl: false, shift: false, alt: false}, buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'x'}, ctrl: false, shift: false, alt: false}, result.buffer);
			result = handleVimKey(result.vim, {code: {type: 'esc'}, ctrl: false, shift: false, alt: false}, result.buffer);

			expect(result.vim.mode.type).toBe('normal');
			expect(result.buffer.cursor.col).toBe(0); // cursor unchanged
		});

		it('n repeats search forward', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('foo bar foo baz');

			// Search for "foo", press Enter
			let result = handleVimKey(vim, {code: {type: 'char', char: '/'}, ctrl: false, shift: false, alt: false}, buffer);
			for (const char of 'foo') {
				result = handleVimKey(result.vim, {code: {type: 'char', char}, ctrl: false, shift: false, alt: false}, result.buffer);
			}
			result = handleVimKey(result.vim, {code: {type: 'enter'}, ctrl: false, shift: false, alt: false}, result.buffer);
			expect(result.buffer.cursor.col).toBe(0); // first "foo"

			// Press n to go to next match
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'n'}, ctrl: false, shift: false, alt: false}, result.buffer);
			expect(result.buffer.cursor.col).toBe(8); // second "foo"
		});

		it('N repeats search backward', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('foo bar foo baz');
			buffer = {...buffer, cursor: {row: 0, col: 8}}; // at second "foo"

			// Set up search state
			vim = {...vim, search: {lastQuery: 'foo', lastDirection: 'forward'}};

			// Press N to go backward
			let result = handleVimKey(vim, {code: {type: 'char', char: 'N'}, ctrl: false, shift: false, alt: false}, buffer);
			expect(result.buffer.cursor.col).toBe(0); // first "foo"
		});

		it('search wraps around', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('foo bar');
			buffer = {...buffer, cursor: {row: 0, col: 4}}; // after "foo"

			// Search for "foo"
			let result = handleVimKey(vim, {code: {type: 'char', char: '/'}, ctrl: false, shift: false, alt: false}, buffer);
			for (const char of 'foo') {
				result = handleVimKey(result.vim, {code: {type: 'char', char}, ctrl: false, shift: false, alt: false}, result.buffer);
			}
			result = handleVimKey(result.vim, {code: {type: 'enter'}, ctrl: false, shift: false, alt: false}, result.buffer);

			// Should wrap and find "foo" at start
			expect(result.buffer.cursor.col).toBe(0);
		});
	});

	describe('Additional Operators', () => {
		it('D deletes to end of line', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('hello world');
			buffer = {...buffer, cursor: {row: 0, col: 5}}; // at space

			let result = handleVimKey(vim, {code: {type: 'char', char: 'D'}, ctrl: false, shift: false, alt: false}, buffer);

			expect(bufferText(result.buffer)).toBe('hello');
			expect(result.vim.registers.unnamed?.content).toBe(' world');
		});

		it('C changes to end of line', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('hello world');
			buffer = {...buffer, cursor: {row: 0, col: 5}}; // at space

			let result = handleVimKey(vim, {code: {type: 'char', char: 'C'}, ctrl: false, shift: false, alt: false}, buffer);

			expect(result.vim.mode.type).toBe('insert');
			expect(bufferText(result.buffer)).toBe('hello');
			expect(result.vim.registers.unnamed?.content).toBe(' world');
		});

		it('s substitutes character', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('hello');
			buffer = {...buffer, cursor: {row: 0, col: 0}};

			let result = handleVimKey(vim, {code: {type: 'char', char: 's'}, ctrl: false, shift: false, alt: false}, buffer);

			expect(result.vim.mode.type).toBe('insert');
			expect(bufferText(result.buffer)).toBe('ello'); // 'h' deleted
		});

		it('S substitutes entire line', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('hello world');

			let result = handleVimKey(vim, {code: {type: 'char', char: 'S'}, ctrl: false, shift: false, alt: false}, buffer);

			expect(result.vim.mode.type).toBe('insert');
			expect(bufferText(result.buffer)).toBe('');
			expect(result.vim.registers.unnamed?.content).toBe('hello world');
		});

		it('r replaces character', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('hello');
			buffer = {...buffer, cursor: {row: 0, col: 0}};

			// r enters pending mode
			let result = handleVimKey(vim, {code: {type: 'char', char: 'r'}, ctrl: false, shift: false, alt: false}, buffer);
			expect(result.vim.mode.type).toBe('normal');
			if (result.vim.mode.type === 'normal') {
				expect(result.vim.mode.pending).toBe('r');
			}

			// Type replacement char
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'X'}, ctrl: false, shift: false, alt: false}, result.buffer);

			expect(result.vim.mode.type).toBe('normal');
			expect(bufferText(result.buffer)).toBe('Xello');
		});

		it('ctrl+r still works for redo', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('hello');

			// Delete char
			let result = handleVimKey(vim, {code: {type: 'char', char: 'x'}, ctrl: false, shift: false, alt: false}, buffer);
			expect(bufferText(result.buffer)).toBe('ello');

			// Undo
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'u'}, ctrl: false, shift: false, alt: false}, result.buffer);
			expect(bufferText(result.buffer)).toBe('hello');

			// Redo with ctrl+r
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'r'}, ctrl: true, shift: false, alt: false}, result.buffer);
			expect(bufferText(result.buffer)).toBe('ello');
		});

		it('backspace in search mode deletes query char', () => {
			let vim = defaultVimState();
			let buffer = createBuffer('hello world');

			// Enter search mode and type "wor"
			let result = handleVimKey(vim, {code: {type: 'char', char: '/'}, ctrl: false, shift: false, alt: false}, buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'w'}, ctrl: false, shift: false, alt: false}, result.buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'o'}, ctrl: false, shift: false, alt: false}, result.buffer);
			result = handleVimKey(result.vim, {code: {type: 'char', char: 'r'}, ctrl: false, shift: false, alt: false}, result.buffer);

			expect(result.vim.mode.type).toBe('search');
			if (result.vim.mode.type === 'search') {
				expect(result.vim.mode.query).toBe('wor');
			}

			// Backspace
			result = handleVimKey(result.vim, {code: {type: 'backspace'}, ctrl: false, shift: false, alt: false}, result.buffer);

			expect(result.vim.mode.type).toBe('search');
			if (result.vim.mode.type === 'search') {
				expect(result.vim.mode.query).toBe('wo');
			}
		});
	});
});

describe('vim.ts - App-Specific Actions', () => {
	it('J triggers next_cell action', () => {
		let vim = defaultVimState();
		let buffer = createBuffer('hello');

		const result = handleVimKey(vim, {code: {type: 'char', char: 'J'}, ctrl: false, shift: false, alt: false}, buffer);
		expect(result.action.type).toBe('next_cell');
	});

	it('K triggers prev_cell action', () => {
		let vim = defaultVimState();
		let buffer = createBuffer('hello');

		const result = handleVimKey(vim, {code: {type: 'char', char: 'K'}, ctrl: false, shift: false, alt: false}, buffer);
		expect(result.action.type).toBe('prev_cell');
	});

	it(': triggers enter_command action', () => {
		let vim = defaultVimState();
		let buffer = createBuffer('hello');

		const result = handleVimKey(vim, {code: {type: 'char', char: ':'}, ctrl: false, shift: false, alt: false}, buffer);
		expect(result.action.type).toBe('enter_command');
	});

	it('ctrl+t triggers toggle_view action', () => {
		let vim = defaultVimState();
		let buffer = createBuffer('hello');

		const result = handleVimKey(vim, {code: {type: 'char', char: 't'}, ctrl: true, shift: false, alt: false}, buffer);
		expect(result.action.type).toBe('toggle_view');
	});
});

describe('vim.ts - Insert Mode', () => {
	it('typing in insert mode adds characters', () => {
		let vim = defaultVimState();
		let buffer = createBuffer('hllo');
		buffer = {...buffer, cursor: {row: 0, col: 1}};

		// Enter insert mode
		let result = handleVimKey(vim, {code: {type: 'char', char: 'i'}, ctrl: false, shift: false, alt: false}, buffer);

		// Type 'e'
		result = handleVimKey(result.vim, {code: {type: 'char', char: 'e'}, ctrl: false, shift: false, alt: false}, result.buffer);

		expect(bufferText(result.buffer)).toBe('hello');
	});

	it('backspace in insert mode deletes character', () => {
		let vim = defaultVimState();
		let buffer = createBuffer('helllo');
		buffer = {...buffer, cursor: {row: 0, col: 4}};

		// Enter insert mode
		let result = handleVimKey(vim, {code: {type: 'char', char: 'i'}, ctrl: false, shift: false, alt: false}, buffer);

		// Backspace
		result = handleVimKey(result.vim, {code: {type: 'backspace'}, ctrl: false, shift: false, alt: false}, result.buffer);

		expect(bufferText(result.buffer)).toBe('hello');
	});

	it('arrow keys work in insert mode', () => {
		let vim = defaultVimState();
		let buffer = createBuffer('hello');

		// Enter insert mode
		let result = handleVimKey(vim, {code: {type: 'char', char: 'i'}, ctrl: false, shift: false, alt: false}, buffer);

		// Right arrow
		result = handleVimKey(result.vim, {code: {type: 'arrow', direction: 'right'}, ctrl: false, shift: false, alt: false}, result.buffer);
		expect(result.buffer.cursor.col).toBe(1);

		// Left arrow
		result = handleVimKey(result.vim, {code: {type: 'arrow', direction: 'left'}, ctrl: false, shift: false, alt: false}, result.buffer);
		expect(result.buffer.cursor.col).toBe(0);
	});

	it('enter in insert mode creates newline', () => {
		let vim = defaultVimState();
		let buffer = createBuffer('hello');
		buffer = {...buffer, cursor: {row: 0, col: 5}};

		// Enter insert mode
		let result = handleVimKey(vim, {code: {type: 'char', char: 'a'}, ctrl: false, shift: false, alt: false}, buffer);

		// Enter key
		result = handleVimKey(result.vim, {code: {type: 'enter'}, ctrl: false, shift: false, alt: false}, result.buffer);

		expect(result.buffer.lines.length).toBe(2);
	});
});

describe('vim.ts - Visual Mode Arrow Keys', () => {
	it('arrow keys extend selection in visual mode', () => {
		let vim = defaultVimState();
		let buffer = createBuffer('hello world');

		// Enter visual mode
		let result = handleVimKey(vim, {code: {type: 'char', char: 'v'}, ctrl: false, shift: false, alt: false}, buffer);
		expect(result.vim.mode.type).toBe('visual');

		// Right arrow extends selection
		result = handleVimKey(result.vim, {code: {type: 'arrow', direction: 'right'}, ctrl: false, shift: false, alt: false}, result.buffer);
		expect(result.buffer.cursor.col).toBe(1);
	});
});

describe('vim.ts - Fixes & Improvements', () => {
	it('visual mode gg goes to first line', () => {
		let vim = defaultVimState();
		let buffer = createBuffer('line1\nline2\nline3');
		buffer = {...buffer, cursor: {row: 2, col: 0}};

		// Enter visual mode
		let result = handleVimKey(vim, {code: {type: 'char', char: 'v'}, ctrl: false, shift: false, alt: false}, buffer);

		// Press g (should set pending)
		result = handleVimKey(result.vim, {code: {type: 'char', char: 'g'}, ctrl: false, shift: false, alt: false}, result.buffer);
		expect(result.vim.mode.type).toBe('visual');
		if (result.vim.mode.type === 'visual') {
			expect(result.vim.mode.pending).toBe('g');
		}

		// Press g again (should go to first line)
		result = handleVimKey(result.vim, {code: {type: 'char', char: 'g'}, ctrl: false, shift: false, alt: false}, result.buffer);
		expect(result.buffer.cursor.row).toBe(0);
	});

	it('^ moves to first non-blank character correctly', () => {
		let vim = defaultVimState();
		let buffer = createBuffer('  \t hello world');
		buffer = {...buffer, cursor: {row: 0, col: 10}};

		let result = handleVimKey(vim, {code: {type: 'char', char: '^'}, ctrl: false, shift: false, alt: false}, buffer);
		expect(result.buffer.cursor.col).toBe(4); // First non-whitespace at position 4
	});

	it('^ on line with no leading whitespace stays at column 0', () => {
		let vim = defaultVimState();
		let buffer = createBuffer('hello world');
		buffer = {...buffer, cursor: {row: 0, col: 5}};

		let result = handleVimKey(vim, {code: {type: 'char', char: '^'}, ctrl: false, shift: false, alt: false}, buffer);
		expect(result.buffer.cursor.col).toBe(0);
	});

	it('empty search query repeats last search', () => {
		let vim = defaultVimState();
		let buffer = createBuffer('foo bar foo baz');
		// Set up last search
		vim = {...vim, search: {lastQuery: 'foo', lastDirection: 'forward'}};

		// Enter search mode with empty query
		let result = handleVimKey(vim, {code: {type: 'char', char: '/'}, ctrl: false, shift: false, alt: false}, buffer);

		// Press Enter with empty query
		result = handleVimKey(result.vim, {code: {type: 'enter'}, ctrl: false, shift: false, alt: false}, result.buffer);

		// Should find first 'foo'
		expect(result.buffer.cursor.col).toBe(0);
	});

	it('empty search with no previous query returns to normal mode', () => {
		let vim = defaultVimState();
		let buffer = createBuffer('hello world');

		// Enter search mode
		let result = handleVimKey(vim, {code: {type: 'char', char: '/'}, ctrl: false, shift: false, alt: false}, buffer);

		// Press Enter with empty query and no previous search
		result = handleVimKey(result.vim, {code: {type: 'enter'}, ctrl: false, shift: false, alt: false}, result.buffer);

		expect(result.vim.mode.type).toBe('normal');
	});

	it('d^ works in operator context', () => {
		let vim = defaultVimState();
		let buffer = createBuffer('   hello world');
		buffer = {...buffer, cursor: {row: 0, col: 10}};

		// d^
		let result = handleVimKey(vim, {code: {type: 'char', char: 'd'}, ctrl: false, shift: false, alt: false}, buffer);
		result = handleVimKey(result.vim, {code: {type: 'char', char: '^'}, ctrl: false, shift: false, alt: false}, result.buffer);

		// Should delete from cursor back to first non-blank
		expect(result.vim.registers.unnamed?.content).toBeTruthy();
	});
});
