import type {KeyCode, KeyEvent} from './keyboard-types.js';

export class KeyParser {
	private buffer = '';
	private sawCarriageReturn = false;

	push(chunk: string): KeyEvent[] {
		this.buffer += chunk;
		const events: KeyEvent[] = [];

		while (this.buffer.length > 0) {
			const decoded = tryDecode(this.buffer, {mapLineFeedToShiftEnter: this.sawCarriageReturn});
			if (!decoded) break;

			events.push(decoded.event);
			if (decoded.observedEnterByte === '\r') this.sawCarriageReturn = true;
			this.buffer = this.buffer.slice(decoded.consumed);
		}

		return events;
	}

	hasPendingEscape(): boolean {
		return this.buffer === '\u001B';
	}

	flushPendingEscape(): KeyEvent | null {
		if (!this.hasPendingEscape()) return null;
		this.buffer = '';
		return {code: {type: 'esc'}, ctrl: false, shift: false, alt: false};
	}
}

type Decoded = {event: KeyEvent; consumed: number; observedEnterByte?: '\r'};

function tryDecode(input: string, hints: {mapLineFeedToShiftEnter: boolean}): Decoded | null {
	// CSI sequences
	if (input.startsWith('\u001B[')) {
		const decoded = decodeCsi(input);
		if (decoded) return decoded;
		// Avoid stalling forever on unknown CSI; consume the sequence if it is complete.
		const unknown = consumeUnknownCsi(input);
		if (unknown) return unknown;
		return null;
	}

	// SS3 sequences (ESC O ...)
	if (input.startsWith('\u001BO')) {
		const decoded = decodeSs3(input);
		if (decoded) return decoded;
		// Not an SS3 key: treat as a literal Esc key to keep Vim flows like "Esc then O" working.
		return {event: {code: {type: 'esc'}, ctrl: false, shift: false, alt: false}, consumed: 1};
	}

	// ESC (alt/meta or escape)
	if (input.startsWith('\u001B')) {
		if (input.length === 1) return null;

		const next = input[1]!;

		// Some terminals encode Alt+Enter (and sometimes Shift+Enter) as ESC + CR/LF.
		// Treat this as "enter with alt modifier" for parity with the Rust implementation.
		if (next === '\r' || next === '\n') {
			return {
				event: {code: {type: 'enter'}, ctrl: false, shift: false, alt: true},
				consumed: 2,
			};
		}

		// For all other cases, prefer emitting a literal Esc key.
		// This avoids breaking Vim flows like "Esc then j" which are indistinguishable from
		// Alt+j at the byte level in many terminals.
		return {event: {code: {type: 'esc'}, ctrl: false, shift: false, alt: false}, consumed: 1};
	}

	return decodeSingleChar(input[0]!, hints);
}

function decodeCsi(input: string): Decoded | null {
	// CSI-u (kitty keyboard protocol / fixterms)
	// Example: ESC [ 13 ; 2 u  => Enter with Shift
	const uIndex = input.indexOf('u');
	if (uIndex !== -1) {
		const candidate = input.slice(0, uIndex + 1);
		if (/^\u001B\[[0-9:;]+u$/.test(candidate)) {
			const event = decodeCsiU(candidate);
			if (event) return {event, consumed: candidate.length};
		}
	}

	// xterm modifyOtherKeys (legacy): CSI 27;modifier;keycode~
	// Example: ESC [ 27 ; 2 ; 13 ~  => Shift+Enter
	const modifyOtherKeysMatch = /^\u001B\[27;(\d+);(\d+)(?:;\d+)*~/.exec(input);
	if (modifyOtherKeysMatch) {
		const mods = Number(modifyOtherKeysMatch[1]);
		const keyCode = Number(modifyOtherKeysMatch[2]);
		if (Number.isFinite(mods) && Number.isFinite(keyCode)) {
			const {ctrl, shift, alt} = decodeXtermModifier(mods);
			const code: KeyCode = codeFromUnicodeKeyCode(keyCode);
			return {event: {code, ctrl, shift, alt}, consumed: modifyOtherKeysMatch[0].length};
		}
	}

	// Some terminals emit CSI <keycode>;<modifier>~ for modified keys (best-effort).
	const csiTildeMatch = /^\u001B\[(\d+);(\d+)(?:;\d+)*~/.exec(input);
	if (csiTildeMatch) {
		const keyCode = Number(csiTildeMatch[1]);
		const mods = Number(csiTildeMatch[2]);
		if (Number.isFinite(mods) && Number.isFinite(keyCode)) {
			const {ctrl, shift, alt} = decodeXtermModifier(mods);
			const code: KeyCode = codeFromUnicodeKeyCode(keyCode);
			return {event: {code, ctrl, shift, alt}, consumed: csiTildeMatch[0].length};
		}
	}

	// Common arrow keys
	if (input.length >= 3) {
		const seq = input.slice(0, 3);
		switch (seq) {
			case '\u001B[A':
				return {event: arrow('up'), consumed: 3};
			case '\u001B[B':
				return {event: arrow('down'), consumed: 3};
			case '\u001B[C':
				return {event: arrow('right'), consumed: 3};
			case '\u001B[D':
				return {event: arrow('left'), consumed: 3};
		}
	}

	// Arrow keys with modifiers: ESC [ 1 ; <mod> <A/B/C/D>
	const modifierMatch = /^\u001B\[1;(\d+)([ABCD])/.exec(input);
	if (modifierMatch) {
		const mods = Number(modifierMatch[1]);
		const code = modifierMatch[2]!;
		const {ctrl, shift, alt} = decodeXtermModifier(mods);
		const direction = code === 'A' ? 'up' : code === 'B' ? 'down' : code === 'C' ? 'right' : 'left';
		return {event: {code: {type: 'arrow', direction}, ctrl, shift, alt}, consumed: modifierMatch[0].length};
	}

	// Delete key: ESC [ 3 ~
	if (input.startsWith('\u001B[3~')) {
		return {event: {code: {type: 'delete'}, ctrl: false, shift: false, alt: false}, consumed: 4};
	}

	// Page up/down: ESC [ 5 ~ / ESC [ 6 ~
	if (input.startsWith('\u001B[5~')) {
		return {event: {code: {type: 'page', direction: 'up'}, ctrl: false, shift: false, alt: false}, consumed: 4};
	}

	if (input.startsWith('\u001B[6~')) {
		return {event: {code: {type: 'page', direction: 'down'}, ctrl: false, shift: false, alt: false}, consumed: 4};
	}

	// Shift+Tab (backtab): ESC [ Z
	if (input.startsWith('\u001B[Z')) {
		return {event: {code: {type: 'tab'}, ctrl: false, shift: true, alt: false}, consumed: 3};
	}

	// Need more bytes
	return null;
}

function decodeSs3(input: string): Decoded | null {
	if (input.length < 3) return null;

	const seq = input.slice(0, 3);
	switch (seq) {
		case '\u001BOA':
			return {event: arrow('up'), consumed: 3};
		case '\u001BOB':
			return {event: arrow('down'), consumed: 3};
		case '\u001BOC':
			return {event: arrow('right'), consumed: 3};
		case '\u001BOD':
			return {event: arrow('left'), consumed: 3};
		case '\u001BOM':
			return {event: {code: {type: 'enter'}, ctrl: false, shift: false, alt: false}, consumed: 3};
		case '\u001BOP':
		case '\u001BOQ':
		case '\u001BOR':
		case '\u001BOS':
			// F1..F4 (ignored)
			return {event: {code: {type: 'char', char: ''}, ctrl: false, shift: false, alt: false}, consumed: 3};
		default:
			return null;
	}
}

function consumeUnknownCsi(input: string): Decoded | null {
	// CSI sequence structure: ESC [ ... <final>
	// Final byte is in the range 0x40..0x7E.
	for (let i = 2; i < input.length; i++) {
		const code = input.charCodeAt(i);
		if (code >= 0x40 && code <= 0x7e) {
			return {
				event: {code: {type: 'char', char: ''}, ctrl: false, shift: false, alt: false},
				consumed: i + 1,
			};
		}
	}

	return null;
}

function decodeCsiU(sequence: string): KeyEvent | null {
	const inside = sequence.slice(2, -1); // strip ESC[
	const parts = inside.split(';');
	if (parts.length < 2) return null;

	const keyCodePart = parts[0] ?? '';
	const modsPart = parts[1] ?? '';

	const keyCode = Number(keyCodePart.split(':')[0]);
	const mods = Number(modsPart.split(':')[0]);
	if (!Number.isFinite(keyCode) || !Number.isFinite(mods)) return null;

	const {ctrl, shift, alt} = decodeXtermModifier(mods);

	const code: KeyCode = codeFromUnicodeKeyCode(keyCode);
	return {code, ctrl, shift, alt};
}

function decodeXtermModifier(mods: number): {ctrl: boolean; shift: boolean; alt: boolean} {
	// xterm-style modifiers: 1 + (shift?1) + (alt?2) + (ctrl?4)
	const mod = mods - 1;
	return {
		shift: (mod & 1) !== 0,
		alt: (mod & 2) !== 0,
		ctrl: (mod & 4) !== 0,
	};
}

function codeFromUnicodeKeyCode(codepoint: number): KeyCode {
	if (codepoint === 10 || codepoint === 13) return {type: 'enter'};
	if (codepoint === 27) return {type: 'esc'};
	if (codepoint === 9) return {type: 'tab'};
	if (codepoint === 8 || codepoint === 127) return {type: 'backspace'};

	// Fallback to printable char when possible.
	if (codepoint >= 32 && codepoint !== 127) {
		return {type: 'char', char: String.fromCodePoint(codepoint)};
	}

	return {type: 'char', char: ''};
}

function arrow(direction: 'up' | 'down' | 'left' | 'right'): KeyEvent {
	return {code: {type: 'arrow', direction}, ctrl: false, shift: false, alt: false};
}

function decodeSingleChar(ch: string, hints: {mapLineFeedToShiftEnter: boolean}): Decoded {
	// Special cases
	if (ch === '\r') {
		return {
			event: {code: {type: 'enter'}, ctrl: false, shift: false, alt: false},
			consumed: 1,
			observedEnterByte: '\r',
		};
	}

	if (ch === '\n') {
		// Some macOS terminals send Shift+Enter as LF (10) while Enter is CR (13).
		// If we've observed CR at least once, treat LF as Shift+Enter.
		const shift = hints.mapLineFeedToShiftEnter;
		return {event: {code: {type: 'enter'}, ctrl: false, shift, alt: false}, consumed: 1};
	}

	if (ch === '\t') {
		return {event: {code: {type: 'tab'}, ctrl: false, shift: false, alt: false}, consumed: 1};
	}

	if (ch === '\u007F' || ch === '\b') {
		return {event: {code: {type: 'backspace'}, ctrl: false, shift: false, alt: false}, consumed: 1};
	}

	// Ctrl+letter (0x01..0x1A)
	const code = ch.charCodeAt(0);
	if (code >= 1 && code <= 26) {
		const letter = String.fromCharCode('a'.charCodeAt(0) + code - 1);
		return {
			event: {code: {type: 'char', char: letter}, ctrl: true, shift: false, alt: false},
			consumed: 1,
		};
	}

	const shift = /^[A-Z]$/.test(ch);
	return {
		event: {code: {type: 'char', char: ch}, ctrl: false, shift, alt: false},
		consumed: 1,
	};
}
