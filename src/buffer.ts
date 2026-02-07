export type Cursor = {
	row: number;
	col: number;
};

export type BufferSnapshot = {
	lines: string[];
	cursor: Cursor;
};

export type TextBuffer = {
	lines: string[];
	cursor: Cursor;
	undoStack: BufferSnapshot[];
	redoStack: BufferSnapshot[];
};

const MAX_HISTORY = 500;

export function createBuffer(text: string): TextBuffer {
	const lines = splitLines(text);
	return {
		lines,
		cursor: {row: 0, col: 0},
		undoStack: [],
		redoStack: [],
	};
}

export function bufferText(buffer: TextBuffer): string {
	return buffer.lines.join('\n');
}

export function setBufferText(buffer: TextBuffer, text: string): TextBuffer {
	const next = {
		...buffer,
		lines: splitLines(text),
		cursor: {row: 0, col: 0},
	};
	return clearHistory(next);
}

export function clearHistory(buffer: TextBuffer): TextBuffer {
	return {...buffer, undoStack: [], redoStack: []};
}

export function moveLeft(buffer: TextBuffer): TextBuffer {
	const {row, col} = buffer.cursor;
	if (col > 0) {
		return {...buffer, cursor: {row, col: col - 1}};
	}

	if (row > 0) {
		const prevLine = buffer.lines[row - 1] ?? '';
		return {...buffer, cursor: {row: row - 1, col: prevLine.length}};
	}

	return buffer;
}

export function moveRight(buffer: TextBuffer): TextBuffer {
	const {row, col} = buffer.cursor;
	const line = buffer.lines[row] ?? '';
	if (col < line.length) {
		return {...buffer, cursor: {row, col: col + 1}};
	}

	if (row < buffer.lines.length - 1) {
		return {...buffer, cursor: {row: row + 1, col: 0}};
	}

	return buffer;
}

export function moveUp(buffer: TextBuffer): TextBuffer {
	const {row, col} = buffer.cursor;
	if (row <= 0) return buffer;

	const nextRow = row - 1;
	const nextCol = Math.min(col, (buffer.lines[nextRow] ?? '').length);
	return {...buffer, cursor: {row: nextRow, col: nextCol}};
}

export function moveDown(buffer: TextBuffer): TextBuffer {
	const {row, col} = buffer.cursor;
	if (row >= buffer.lines.length - 1) return buffer;

	const nextRow = row + 1;
	const nextCol = Math.min(col, (buffer.lines[nextRow] ?? '').length);
	return {...buffer, cursor: {row: nextRow, col: nextCol}};
}

export function moveHead(buffer: TextBuffer): TextBuffer {
	const {row} = buffer.cursor;
	return {...buffer, cursor: {row, col: 0}};
}

export function moveEnd(buffer: TextBuffer): TextBuffer {
	const {row} = buffer.cursor;
	const line = buffer.lines[row] ?? '';
	return {...buffer, cursor: {row, col: line.length}};
}

export function moveTop(buffer: TextBuffer): TextBuffer {
	return {...buffer, cursor: {row: 0, col: 0}};
}

export function moveBottom(buffer: TextBuffer): TextBuffer {
	return {...buffer, cursor: {row: buffer.lines.length - 1, col: 0}};
}

export function insertText(buffer: TextBuffer, text: string): TextBuffer {
	if (!text) return buffer;

	const before = snapshot(buffer);
	const {row, col} = buffer.cursor;
	const line = buffer.lines[row] ?? '';

	const parts = text.replaceAll('\r\n', '\n').split('\n');
	if (parts.length === 1) {
		const nextLine = line.slice(0, col) + text + line.slice(col);
		const nextLines = replaceLine(buffer.lines, row, nextLine);
		const next = {
			...buffer,
			lines: nextLines,
			cursor: {row, col: col + text.length},
		};
		return pushUndo(before, next);
	}

	const first = parts[0] ?? '';
	const last = parts.at(-1) ?? '';
	const middle = parts.slice(1, -1);

	const head = line.slice(0, col) + first;
	const tail = last + line.slice(col);

	const nextLines = [
		...buffer.lines.slice(0, row),
		head,
		...middle,
		tail,
		...buffer.lines.slice(row + 1),
	];

	const nextRow = row + parts.length - 1;
	const next = {
		...buffer,
		lines: nextLines,
		cursor: {row: nextRow, col: last.length},
	};

	return pushUndo(before, next);
}

export function insertNewline(buffer: TextBuffer): TextBuffer {
	return insertText(buffer, '\n');
}

export function deletePrevChar(buffer: TextBuffer): TextBuffer {
	const {row, col} = buffer.cursor;
	if (row === 0 && col === 0) return buffer;

	const before = snapshot(buffer);

	if (col > 0) {
		const line = buffer.lines[row] ?? '';
		const nextLine = line.slice(0, col - 1) + line.slice(col);
		const nextLines = replaceLine(buffer.lines, row, nextLine);
		const next = {...buffer, lines: nextLines, cursor: {row, col: col - 1}};
		return pushUndo(before, next);
	}

	const prevLine = buffer.lines[row - 1] ?? '';
	const line = buffer.lines[row] ?? '';
	const joined = prevLine + line;
	const nextLines = [
		...buffer.lines.slice(0, row - 1),
		joined,
		...buffer.lines.slice(row + 1),
	];
	const next = {...buffer, lines: nextLines, cursor: {row: row - 1, col: prevLine.length}};
	return pushUndo(before, next);
}

export function deleteNextChar(buffer: TextBuffer): TextBuffer {
	const {row, col} = buffer.cursor;
	const line = buffer.lines[row] ?? '';

	if (row === buffer.lines.length - 1 && col >= line.length) return buffer;

	const before = snapshot(buffer);

	if (col < line.length) {
		const nextLine = line.slice(0, col) + line.slice(col + 1);
		const nextLines = replaceLine(buffer.lines, row, nextLine);
		return pushUndo(before, {...buffer, lines: nextLines});
	}

	const nextLine = buffer.lines[row + 1] ?? '';
	const joined = line + nextLine;
	const nextLines = [
		...buffer.lines.slice(0, row),
		joined,
		...buffer.lines.slice(row + 2),
	];
	return pushUndo(before, {...buffer, lines: nextLines});
}

export function deleteLineByEnd(buffer: TextBuffer): TextBuffer {
	const {row, col} = buffer.cursor;
	const line = buffer.lines[row] ?? '';
	if (col >= line.length) return buffer;

	const before = snapshot(buffer);
	const nextLine = line.slice(0, col);
	const nextLines = replaceLine(buffer.lines, row, nextLine);
	return pushUndo(before, {...buffer, lines: nextLines});
}

export function insertLineBelow(buffer: TextBuffer, text: string): TextBuffer {
	const before = snapshot(buffer);
	const {row} = buffer.cursor;

	// Strip trailing newline to avoid creating extra empty line
	const cleanText = text.endsWith('\n') ? text.slice(0, -1) : text;
	const lines = cleanText.split('\n');
	const nextLines = [
		...buffer.lines.slice(0, row + 1),
		...lines,
		...buffer.lines.slice(row + 1),
	];

	const nextCursor = {row: row + 1, col: 0};
	const next = {...buffer, lines: nextLines, cursor: nextCursor};
	return pushUndo(before, next);
}

export function insertLineAbove(buffer: TextBuffer, text: string): TextBuffer {
	const before = snapshot(buffer);
	const {row} = buffer.cursor;

	// Strip trailing newline to avoid creating extra empty line
	const cleanText = text.endsWith('\n') ? text.slice(0, -1) : text;
	const lines = cleanText.split('\n');
	const nextLines = [
		...buffer.lines.slice(0, row),
		...lines,
		...buffer.lines.slice(row),
	];

	const nextCursor = {row, col: 0};
	const next = {...buffer, lines: nextLines, cursor: nextCursor};
	return pushUndo(before, next);
}

export function insertTextAfter(buffer: TextBuffer, text: string): TextBuffer {
	const before = snapshot(buffer);
	const {row, col} = buffer.cursor;
	const line = buffer.lines[row] ?? '';

	// Insert after cursor position (col+1, or at end if at end of line)
	const insertPos = col < line.length ? col + 1 : line.length;
	const nextLine = line.slice(0, insertPos) + text + line.slice(insertPos);
	const nextLines = replaceLine(buffer.lines, row, nextLine);

	// Cursor ends at last char of inserted text
	const nextCursor = {row, col: insertPos + text.length - 1};
	const next = {...buffer, lines: nextLines, cursor: nextCursor};
	return pushUndo(before, next);
}

export function undo(buffer: TextBuffer): TextBuffer {
	const previous = buffer.undoStack.at(-1);
	if (!previous) return buffer;

	const undoStack = buffer.undoStack.slice(0, -1);
	const redoStack = [...buffer.redoStack, snapshot(buffer)];

	return {
		...buffer,
		lines: [...previous.lines],
		cursor: {...previous.cursor},
		undoStack,
		redoStack,
	};
}

export function redo(buffer: TextBuffer): TextBuffer {
	const next = buffer.redoStack.at(-1);
	if (!next) return buffer;

	const redoStack = buffer.redoStack.slice(0, -1);
	const undoStack = [...buffer.undoStack, snapshot(buffer)];

	return {
		...buffer,
		lines: [...next.lines],
		cursor: {...next.cursor},
		undoStack,
		redoStack,
	};
}

export function moveWordForward(buffer: TextBuffer): TextBuffer {
	return {...buffer, cursor: wordForwardCursor(buffer)};
}

export function moveWordBack(buffer: TextBuffer): TextBuffer {
	return {...buffer, cursor: wordBackCursor(buffer)};
}

export function moveWordEnd(buffer: TextBuffer): TextBuffer {
	return {...buffer, cursor: wordEndCursor(buffer)};
}

export function deleteRange(buffer: TextBuffer, from: Cursor, to: Cursor): TextBuffer {
	return replaceRange(buffer, from, to, '');
}

export function getTextBetween(buffer: TextBuffer, from: Cursor, to: Cursor): string {
	const start = clampCursor(buffer, from);
	const end = clampCursor(buffer, to);

	let startIndex = cursorToIndex(buffer, start);
	let endIndex = cursorToIndex(buffer, end);

	if (endIndex < startIndex) {
		[startIndex, endIndex] = [endIndex, startIndex];
	}

	const text = bufferText(buffer);
	return text.slice(startIndex, endIndex);
}

export function replaceRange(buffer: TextBuffer, from: Cursor, to: Cursor, insert: string): TextBuffer {
	const before = snapshot(buffer);

	const start = clampCursor(buffer, from);
	const end = clampCursor(buffer, to);

	let startIndex = cursorToIndex(buffer, start);
	let endIndex = cursorToIndex(buffer, end);

	if (endIndex < startIndex) {
		[startIndex, endIndex] = [endIndex, startIndex];
	}

	const text = bufferText(buffer);
	const nextText = text.slice(0, startIndex) + insert + text.slice(endIndex);

	// No-op: keep history stable.
	if (nextText === text) return buffer;

	const nextLines = splitLines(nextText);
	const nextCursor = cursorFromIndex(nextLines, startIndex);

	const next: TextBuffer = {
		...buffer,
		lines: nextLines,
		cursor: nextCursor,
	};

	return pushUndo(before, next);
}

function wordForwardCursor(buffer: TextBuffer): Cursor {
	let cursor = {...buffer.cursor};
	const at = (pos: Cursor) => charAtPos(buffer, pos);
	const step = (pos: Cursor): Cursor => moveRight({...buffer, cursor: pos}).cursor;

	const current = at(cursor);

	if (current === undefined) return cursor;

	if (isWordChar(current)) {
		while (isWordChar(at(cursor))) {
			const next = step(cursor);
			if (next.row === cursor.row && next.col === cursor.col) break;
			cursor = next;
		}
	}

	while (!isWordChar(at(cursor)) && at(cursor) !== undefined) {
		const next = step(cursor);
		if (next.row === cursor.row && next.col === cursor.col) break;
		cursor = next;
	}

	return cursor;
}

function wordBackCursor(buffer: TextBuffer): Cursor {
	let cursor = {...buffer.cursor};
	const at = (pos: Cursor) => charAtPos(buffer, pos);
	const stepBack = (pos: Cursor): Cursor => moveLeft({...buffer, cursor: pos}).cursor;
	const stepForward = (pos: Cursor): Cursor => moveRight({...buffer, cursor: pos}).cursor;

	if (cursor.row === 0 && cursor.col === 0) return cursor;

	cursor = stepBack(cursor);

	while (!isWordChar(at(cursor)) && !(cursor.row === 0 && cursor.col === 0)) {
		const next = stepBack(cursor);
		if (next.row === cursor.row && next.col === cursor.col) break;
		cursor = next;
	}

	while (isWordChar(at(cursor)) && !(cursor.row === 0 && cursor.col === 0)) {
		const next = stepBack(cursor);
		if (next.row === cursor.row && next.col === cursor.col) break;
		cursor = next;
	}

	if (!isWordChar(at(cursor))) {
		cursor = stepForward(cursor);
	}

	return cursor;
}

function wordEndCursor(buffer: TextBuffer): Cursor {
	let cursor = {...buffer.cursor};
	const at = (pos: Cursor) => charAtPos(buffer, pos);
	const step = (pos: Cursor): Cursor => moveRight({...buffer, cursor: pos}).cursor;

	// If at end of file, stay there
	if (at(cursor) === undefined) return cursor;

	// If we're at the end of a word, move forward one to start looking for the next word
	const nextPos = step(cursor);
	if (isWordChar(at(cursor)) && !isWordChar(at(nextPos))) {
		cursor = nextPos;
	}

	// Skip non-word characters
	while (!isWordChar(at(cursor)) && at(cursor) !== undefined) {
		const next = step(cursor);
		if (next.row === cursor.row && next.col === cursor.col) break;
		cursor = next;
	}

	// Move to the end of the word
	while (isWordChar(at(cursor))) {
		const next = step(cursor);
		// Check if next char is still a word char
		if (!isWordChar(at(next))) break;
		if (next.row === cursor.row && next.col === cursor.col) break;
		cursor = next;
	}

	return cursor;
}

function clampCursor(buffer: TextBuffer, cursor: Cursor): Cursor {
	const row = Math.max(0, Math.min(cursor.row, buffer.lines.length - 1));
	const line = buffer.lines[row] ?? '';
	const col = Math.max(0, Math.min(cursor.col, line.length));
	return {row, col};
}

function cursorToIndex(buffer: TextBuffer, cursor: Cursor): number {
	let index = 0;

	for (let row = 0; row < cursor.row; row++) {
		index += (buffer.lines[row] ?? '').length;
		index += 1; // '\n'
	}

	return index + cursor.col;
}

function cursorFromIndex(lines: string[], index: number): Cursor {
	let remaining = Math.max(0, index);

	for (let row = 0; row < lines.length; row++) {
		const line = lines[row] ?? '';
		if (remaining <= line.length) return {row, col: remaining};
		remaining -= line.length;
		if (row < lines.length - 1) remaining -= 1; // '\n'
	}

	const lastRow = Math.max(0, lines.length - 1);
	return {row: lastRow, col: (lines[lastRow] ?? '').length};
}

function splitLines(text: string): string[] {
	const normalized = text.replaceAll('\r\n', '\n');
	const lines = normalized.split('\n');
	return lines.length === 0 ? [''] : lines;
}

function replaceLine(lines: string[], index: number, next: string): string[] {
	return [...lines.slice(0, index), next, ...lines.slice(index + 1)];
}

function isWordChar(ch: string | undefined): boolean {
	return Boolean(ch && /[A-Za-z0-9_]/.test(ch));
}

function charAtPos(buffer: TextBuffer, pos: Cursor): string | undefined {
	const line = buffer.lines[pos.row] ?? '';
	if (pos.col < line.length) return line[pos.col];
	if (pos.col === line.length && pos.row < buffer.lines.length - 1) return '\n';
	return undefined;
}

export function snapshot(buffer: TextBuffer): BufferSnapshot {
	return {lines: [...buffer.lines], cursor: {...buffer.cursor}};
}

export function pushUndo(before: BufferSnapshot, next: TextBuffer): TextBuffer {
	const undoStack = [...next.undoStack, before];
	const trimmed =
		undoStack.length > MAX_HISTORY ? undoStack.slice(undoStack.length - MAX_HISTORY) : undoStack;
	return {...next, undoStack: trimmed, redoStack: []};
}
