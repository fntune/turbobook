import fs from 'node:fs';
import type {Cell, Notebook, NotebookMetadata, Output} from './notebook.js';

const FORMAT_VERSION = 1;

type TbFile = {
	version: number;
	cells: unknown;
	metadata?: unknown;
};

export function loadTbFile(filePath: string): Notebook {
	const raw = fs.readFileSync(filePath, 'utf8');
	const data = JSON.parse(raw) as TbFile;

	if (!isRecord(data)) {
		throw new Error('invalid .tb file');
	}

	if (typeof data.version !== 'number') {
		throw new Error('missing version');
	}

	if (data.version > FORMAT_VERSION) {
		throw new Error(
			`file version ${data.version} is newer than supported version ${FORMAT_VERSION}`,
		);
	}

	if (!Array.isArray(data.cells)) {
		throw new Error('invalid cells');
	}

	const cells = data.cells.map(parseCell);
	const metadata = parseMetadata(data.metadata);

	return {
		cells,
		metadata,
		focused: 0,
		modified: false,
	};
}

export function saveTbFile(notebook: Notebook, filePath: string) {
	const toSave = {
		version: FORMAT_VERSION,
		cells: notebook.cells,
		metadata: notebook.metadata,
	};

	fs.writeFileSync(filePath, JSON.stringify(toSave, null, 2) + '\n', 'utf8');
}

function parseMetadata(value: unknown): NotebookMetadata {
	if (!isRecord(value)) return {};

	const meta: NotebookMetadata = {};
	if (typeof value.title === 'string') meta.title = value.title;
	if (typeof value.created === 'string') meta.created = value.created;
	if (typeof value.modified === 'string') meta.modified = value.modified;
	return meta;
}

function parseCell(value: unknown): Cell {
	if (!isRecord(value)) {
		throw new Error('invalid cell');
	}

	if (typeof value.id !== 'string') throw new Error('cell.id must be a string');
	if (value.type !== 'code' && value.type !== 'markdown') {
		throw new Error(`invalid cell.type: ${String(value.type)}`);
	}

	if (typeof value.source !== 'string') throw new Error('cell.source must be a string');

	const outputs: Output[] = Array.isArray(value.outputs)
		? value.outputs.map(parseOutput)
		: [];

	const meta = parseCellMeta(value.meta);

	return {
		id: value.id,
		type: value.type,
		source: value.source,
		outputs,
		meta,
	};
}

function parseCellMeta(value: unknown): Cell['meta'] {
	if (!isRecord(value)) return {collapsed: false};

	const meta: Cell['meta'] = {collapsed: Boolean(value.collapsed)};
	if (typeof value.exec_count === 'number') meta.exec_count = value.exec_count;
	if (typeof value.exec_ms === 'number') meta.exec_ms = value.exec_ms;
	return meta;
}

function parseOutput(value: unknown): Output {
	if (!isRecord(value)) throw new Error('invalid output');
	if (typeof value.type !== 'string') throw new Error('output.type must be a string');

	switch (value.type) {
		case 'stream': {
			if (typeof value.name !== 'string') throw new Error('output.name must be a string');
			if (typeof value.text !== 'string') throw new Error('output.text must be a string');
			return {type: 'stream', name: value.name, text: value.text};
		}

		case 'execute_result': {
			if (!isRecord(value.data)) throw new Error('output.data must be an object');
			const data: Record<string, string> = {};
			for (const [k, v] of Object.entries(value.data)) {
				if (typeof v === 'string') data[k] = v;
			}
			return {type: 'execute_result', data};
		}

		case 'error': {
			if (typeof value.ename !== 'string') throw new Error('output.ename must be a string');
			if (typeof value.evalue !== 'string') throw new Error('output.evalue must be a string');
			const traceback = Array.isArray(value.traceback)
				? value.traceback.filter((t): t is string => typeof t === 'string')
				: [];
			return {type: 'error', ename: value.ename, evalue: value.evalue, traceback};
		}
	}

	throw new Error(`unknown output.type: ${value.type}`);
}

function isRecord(value: unknown): value is Record<string, unknown> {
	return typeof value === 'object' && value !== null && !Array.isArray(value);
}
