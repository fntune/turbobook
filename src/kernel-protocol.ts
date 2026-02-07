import {EventEmitter} from 'node:events';

export function encodeMessage(message: unknown): Buffer {
	const json = JSON.stringify(message);
	const header = `Content-Length: ${Buffer.byteLength(json, 'utf8')}\r\n\r\n`;
	return Buffer.concat([Buffer.from(header, 'ascii'), Buffer.from(json, 'utf8')]);
}

export class LengthPrefixedJsonParser extends EventEmitter {
	private buffer = Buffer.alloc(0);

	push(chunk: Buffer) {
		this.buffer = Buffer.concat([this.buffer, chunk]);

		while (true) {
			const decoded = tryDecode(this.buffer);
			if (!decoded) return;

			this.buffer = this.buffer.subarray(decoded.consumed);
			this.emit('message', decoded.message);
		}
	}
}

function tryDecode(buffer: Buffer): {message: unknown; consumed: number} | null {
	const headerEnd = buffer.indexOf('\r\n\r\n');
	if (headerEnd === -1) return null;

	const header = buffer.subarray(0, headerEnd).toString('ascii');
	// Support multiple headers (LSP sends Content-Type alongside Content-Length)
	const match = /Content-Length:\s*(\d+)/i.exec(header);
	if (!match) {
		throw new Error(`invalid header: ${header.slice(0, 200)}`);
	}

	const length = Number(match[1]);
	if (!Number.isFinite(length) || length < 0) {
		throw new Error(`invalid Content-Length: ${match[1]}`);
	}

	const bodyStart = headerEnd + 4;
	const end = bodyStart + length;
	if (buffer.length < end) return null;

	const body = buffer.subarray(bodyStart, end).toString('utf8');
	return {message: JSON.parse(body), consumed: end};
}
