import fs from 'node:fs';
import {useEffect, useMemo, useRef} from 'react';
import {useStdin} from 'ink';
import {KeyParser} from './keyboard-parser.js';
import type {KeyEvent} from './keyboard-types.js';

const DEBUG_KEYS = Boolean(process.env.TB_DEBUG_KEYS) || Boolean(process.env.TB_DEBUG_KEYS_TS);
const DEBUG_LOG_PATH = '/tmp/turbobook-keys.log';
const ESC_TIMEOUT_MS = (() => {
	const raw = process.env.TB_ESC_TIMEOUT_MS;
	if (!raw) return 40;
	const n = Number(raw);
	if (!Number.isFinite(n)) return 40;
	return Math.max(0, Math.min(1000, Math.floor(n)));
})();

function debugAppend(line: string) {
	if (!DEBUG_KEYS) return;
	try {
		fs.appendFileSync(DEBUG_LOG_PATH, line + '\n');
	} catch {}
}

export function codes(chunk: string): string {
	const bytes: number[] = [];
	for (let i = 0; i < chunk.length; i++) bytes.push(chunk.charCodeAt(i));
	return `[${bytes.join(',')}]`;
}

export type UseKeypressOptions = {
	onRawChunk?: (chunk: string) => void;
	onKeyEvent?: (event: KeyEvent) => void;
};

export function useKeypress(handler: (event: KeyEvent) => void, isActive = true, options?: UseKeypressOptions) {
	const {setRawMode, internal_eventEmitter} = useStdin();
	const parser = useMemo(() => new KeyParser(), []);
	const escapeTimeoutRef = useRef<NodeJS.Timeout | null>(null);

	useEffect(() => {
		if (!isActive) return;
		setRawMode(true);
		return () => setRawMode(false);
	}, [isActive, setRawMode]);

	useEffect(() => {
		if (!isActive) return;

		const onInput = (chunk: string) => {
			debugAppend(`raw ${codes(chunk)} ${JSON.stringify(chunk)}`);
			options?.onRawChunk?.(chunk);

			if (escapeTimeoutRef.current) {
				clearTimeout(escapeTimeoutRef.current);
				escapeTimeoutRef.current = null;
			}

			const events = parser.push(chunk);
			for (const event of events) {
				debugAppend(`key ${JSON.stringify(event)}`);
				options?.onKeyEvent?.(event);
				handler(event);
			}

			if (parser.hasPendingEscape()) {
				escapeTimeoutRef.current = setTimeout(() => {
					escapeTimeoutRef.current = null;
					const event = parser.flushPendingEscape();
					if (event) {
						debugAppend(`key ${JSON.stringify(event)} (flushPendingEscape)`);
						handler(event);
					}
				}, ESC_TIMEOUT_MS);
			}
		};

		internal_eventEmitter.on('input', onInput);
		return () => {
			internal_eventEmitter.off('input', onInput);
			if (escapeTimeoutRef.current) {
				clearTimeout(escapeTimeoutRef.current);
				escapeTimeoutRef.current = null;
			}
		};
	}, [handler, internal_eventEmitter, isActive, options, parser]);
}
