import {describe, it, expect} from 'vitest';
import {
	createBuffer,
	bufferText,
	moveLeft,
	moveRight,
	moveUp,
	moveDown,
	moveWordEnd,
	insertText,
	getTextBetween,
	insertLineBelow,
	insertLineAbove,
	insertTextAfter,
	deleteRange,
	undo,
	redo,
} from '../src/buffer.js';

describe('buffer.ts - Basic Operations', () => {
	describe('createBuffer', () => {
		it('creates buffer from text', () => {
			const buffer = createBuffer('hello\nworld');
			expect(buffer.lines).toEqual(['hello', 'world']);
			expect(buffer.cursor).toEqual({row: 0, col: 0});
		});

		it('handles empty text', () => {
			const buffer = createBuffer('');
			expect(buffer.lines).toEqual(['']);
			expect(buffer.cursor).toEqual({row: 0, col: 0});
		});
	});

	describe('Movement', () => {
		it('moveRight advances cursor', () => {
			let buffer = createBuffer('hello');
			buffer = moveRight(buffer);
			expect(buffer.cursor).toEqual({row: 0, col: 1});
		});

		it('moveRight wraps to next line at end', () => {
			let buffer = createBuffer('hello\nworld');
			buffer = {...buffer, cursor: {row: 0, col: 5}};
			buffer = moveRight(buffer);
			expect(buffer.cursor).toEqual({row: 1, col: 0});
		});

		it('moveLeft retreats cursor', () => {
			let buffer = createBuffer('hello');
			buffer = {...buffer, cursor: {row: 0, col: 3}};
			buffer = moveLeft(buffer);
			expect(buffer.cursor).toEqual({row: 0, col: 2});
		});

		it('moveWordEnd goes to end of word', () => {
			let buffer = createBuffer('hello world');
			buffer = moveWordEnd(buffer);
			expect(buffer.cursor).toEqual({row: 0, col: 4}); // end of "hello"
		});
	});

	describe('Text Manipulation', () => {
		it('insertText adds text at cursor', () => {
			let buffer = createBuffer('helo');
			buffer = {...buffer, cursor: {row: 0, col: 2}};
			buffer = insertText(buffer, 'l');
			expect(bufferText(buffer)).toBe('hello');
			expect(buffer.cursor).toEqual({row: 0, col: 3});
		});

		it('deleteRange removes text between cursors', () => {
			let buffer = createBuffer('hello world');
			buffer = deleteRange(buffer, {row: 0, col: 0}, {row: 0, col: 5});
			expect(bufferText(buffer)).toBe(' world');
		});
	});
});

describe('buffer.ts - Phase 1 Functions', () => {
	describe('getTextBetween', () => {
		it('extracts text between two positions', () => {
			const buffer = createBuffer('hello world');
			const text = getTextBetween(buffer, {row: 0, col: 0}, {row: 0, col: 5});
			expect(text).toBe('hello');
		});

		it('handles multi-line extraction', () => {
			const buffer = createBuffer('hello\nworld');
			const text = getTextBetween(buffer, {row: 0, col: 0}, {row: 1, col: 5});
			expect(text).toBe('hello\nworld');
		});

		it('swaps positions if reversed', () => {
			const buffer = createBuffer('hello world');
			const text = getTextBetween(buffer, {row: 0, col: 5}, {row: 0, col: 0});
			expect(text).toBe('hello');
		});
	});

	describe('insertLineBelow', () => {
		it('inserts single line below cursor', () => {
			let buffer = createBuffer('line1\nline3');
			buffer = insertLineBelow(buffer, 'line2');
			expect(buffer.lines).toEqual(['line1', 'line2', 'line3']);
			expect(buffer.cursor).toEqual({row: 1, col: 0});
		});

		it('inserts multiple lines below cursor', () => {
			let buffer = createBuffer('line1\nline4');
			buffer = insertLineBelow(buffer, 'line2\nline3');
			expect(buffer.lines).toEqual(['line1', 'line2', 'line3', 'line4']);
		});
	});

	describe('insertLineAbove', () => {
		it('inserts line above cursor', () => {
			let buffer = createBuffer('line2\nline3');
			buffer = insertLineAbove(buffer, 'line1');
			expect(buffer.lines).toEqual(['line1', 'line2', 'line3']);
			expect(buffer.cursor).toEqual({row: 0, col: 0});
		});
	});

	describe('insertTextAfter', () => {
		it('inserts text after cursor position', () => {
			let buffer = createBuffer('hllo');
			buffer = {...buffer, cursor: {row: 0, col: 0}};
			buffer = insertTextAfter(buffer, 'e');
			expect(bufferText(buffer)).toBe('hello');
		});
	});
});

describe('buffer.ts - Undo/Redo', () => {
	it('undo reverts changes', () => {
		let buffer = createBuffer('hello');
		buffer = {...buffer, cursor: {row: 0, col: 5}}; // Move cursor to end
		buffer = insertText(buffer, ' world');
		expect(bufferText(buffer)).toBe('hello world');

		buffer = undo(buffer);
		expect(bufferText(buffer)).toBe('hello');
	});

	it('redo reapplies changes', () => {
		let buffer = createBuffer('hello');
		buffer = {...buffer, cursor: {row: 0, col: 5}}; // Move cursor to end
		buffer = insertText(buffer, ' world');
		buffer = undo(buffer);
		buffer = redo(buffer);
		expect(bufferText(buffer)).toBe('hello world');
	});

	it('undo restores cursor position', () => {
		let buffer = createBuffer('hello');
		const originalCursor = {...buffer.cursor};
		buffer = insertText(buffer, ' world');
		buffer = undo(buffer);
		expect(buffer.cursor).toEqual(originalCursor);
	});
});
