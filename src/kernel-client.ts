import {randomUUID} from 'node:crypto';
import {spawn, spawnSync} from 'node:child_process';
import {EventEmitter} from 'node:events';
import fs from 'node:fs';
import path from 'node:path';
import {fileURLToPath} from 'node:url';
import {encodeMessage, LengthPrefixedJsonParser} from './kernel-protocol.js';
import type {KernelRequest, KernelResponse, ReadyResponse} from './kernel-types.js';

type ReadyInfo = {pid: number; sessionId: string};

export class KernelClient extends EventEmitter {
	private child: ReturnType<typeof spawn> | null = null;
	private parser = new LengthPrefixedJsonParser();
	private readyInfo: ReadyInfo | null = null;

	constructor() {
		super();
		this.parser.on('message', message => {
			const response = message as KernelResponse;
			if (response.type === 'ready') {
				const ready = response as ReadyResponse;
				this.readyInfo = {pid: ready.pid, sessionId: ready.session_id};
				this.emit('ready', this.readyInfo);
				return;
			}

			this.emit('response', response);
		});
	}

	async connect() {
		if (this.child) return;

		const python = findPython();
		const runtimePath = findRuntimePath();

		const sessionId = randomUUID();

		const env = {
			...process.env,
			TB_SESSION_ID: sessionId,
			PYTHONUNBUFFERED: '1',
			PYTHONPATH: joinPathEnv(runtimePath, process.env.PYTHONPATH),
		};

		const child = spawn(python, ['-m', 'turbobook_runtime'], {
			stdio: ['pipe', 'pipe', 'inherit'],
			env,
		});
		this.child = child;

		child.stdout.on('data', chunk => {
			this.parser.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk));
		});

		child.on('exit', (code, signal) => {
			this.child = null;
			this.emit('exit', {code, signal});
		});

		await this.waitForReady(5000);
	}

	async execute(req: {id: string; code: string}) {
		await this.ensureConnected();
		this.send({type: 'execute', id: req.id, code: req.code});
	}

	async interrupt() {
		await this.ensureConnected();
		const pid = this.readyInfo?.pid ?? this.child?.pid;
		if (!pid) return;
		process.kill(pid, 'SIGINT');
	}

	async shutdown() {
		if (!this.child) return;
		try {
			this.send({type: 'shutdown'});
		} finally {
			this.child.kill();
		}
	}

	private async ensureConnected() {
		if (this.child && this.readyInfo) return;
		await this.connect();
	}

	private send(request: KernelRequest) {
		if (!this.child?.stdin) throw new Error('runtime not started');
		this.child.stdin.write(encodeMessage(request));
	}

	private waitForReady(timeoutMs: number): Promise<void> {
		if (this.readyInfo) return Promise.resolve();

		return new Promise((resolve, reject) => {
			const timeout = setTimeout(() => {
				cleanup();
				reject(new Error('timeout waiting for runtime ready'));
			}, timeoutMs);

			const onReady = () => {
				cleanup();
				resolve();
			};

			const onExit = () => {
				cleanup();
				reject(new Error('runtime exited before ready'));
			};

			const cleanup = () => {
				clearTimeout(timeout);
				this.off('ready', onReady);
				this.off('exit', onExit);
			};

			this.on('ready', onReady);
			this.on('exit', onExit);
		});
	}
}

function findPython(): string {
	for (const cmd of ['python', 'python3']) {
		const res = spawnSync(cmd, ['--version'], {stdio: 'ignore'});
		if (!res.error) return cmd;
	}

	throw new Error('Python not found (tried python, python3)');
}

function findRuntimePath(): string {
	const fromEnv = process.env.TURBOBOOK_RUNTIME?.trim();
	if (fromEnv && fs.existsSync(fromEnv)) return fromEnv;

	const here = path.dirname(fileURLToPath(import.meta.url));
	const candidates = [
		// repo root (preferred)
		path.resolve(process.cwd()),
		path.resolve(process.cwd(), '..'),
		path.resolve(process.cwd(), '..', '..'),
		// legacy: runtime/ wrapper dir
		path.resolve(process.cwd(), 'runtime'),
		path.resolve(process.cwd(), '..', 'runtime'),
		path.resolve(process.cwd(), '..', '..', 'runtime'),
		// based on dist location
		path.resolve(here, '..'),
		path.resolve(here, '..', '..', 'runtime'),
		path.resolve(here, '..', '..', '..', 'runtime'),
		path.resolve(here, '..', '..', '..', '..', 'runtime'),
	];

	for (const candidate of candidates) {
		if (fs.existsSync(path.join(candidate, 'turbobook_runtime'))) return candidate;
	}

	throw new Error('Could not find turbobook runtime. Set TURBOBOOK_RUNTIME.');
}

function joinPathEnv(entry: string, existing: string | undefined): string {
	return existing ? `${entry}${path.delimiter}${existing}` : entry;
}
