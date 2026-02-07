import {randomUUID} from 'node:crypto';

export type ViewMode = 'repl' | 'tui';
export type AppMode = 'navigation' | 'editor' | 'command';

export type CellType = 'code' | 'markdown';

export type NotebookMetadata = {
	title?: string;
	created?: string;
	modified?: string;
};

export type CellMeta = {
	exec_count?: number;
	exec_ms?: number;
	collapsed?: boolean;
};

export type Output =
	| {type: 'stream'; name: string; text: string}
	| {type: 'execute_result'; data: Record<string, string>}
	| {type: 'error'; ename: string; evalue: string; traceback: string[]};

export type Cell = {
	id: string;
	type: CellType;
	source: string;
	outputs: Output[];
	meta: CellMeta;
};

export type Notebook = {
	cells: Cell[];
	metadata: NotebookMetadata;
	focused: number;
	modified: boolean;
};

export function newNotebook(viewMode: ViewMode): Notebook {
	const welcome =
		viewMode === 'tui' ? "# Welcome to turbobook!\nprint('Hello, world!')" : '';

	return {
		cells: [newCodeCell(welcome)],
		metadata: {},
		focused: 0,
		modified: false,
	};
}

export function newCodeCell(source: string): Cell {
	return {
		id: randomUUID(),
		type: 'code',
		source,
		outputs: [],
		meta: {collapsed: false},
	};
}

export function newMarkdownCell(source: string): Cell {
	return {
		id: randomUUID(),
		type: 'markdown',
		source,
		outputs: [],
		meta: {collapsed: false},
	};
}

export function focusedCell(notebook: Notebook): Cell | undefined {
	return notebook.cells[notebook.focused];
}

export function withFocusedIndex(notebook: Notebook, nextFocused: number): Notebook {
	const focused = Math.max(0, Math.min(nextFocused, notebook.cells.length - 1));
	return {...notebook, focused};
}

export function nextCell(notebook: Notebook): Notebook {
	return withFocusedIndex(notebook, notebook.focused + 1);
}

export function prevCell(notebook: Notebook): Notebook {
	return withFocusedIndex(notebook, notebook.focused - 1);
}

export function insertCellBelow(notebook: Notebook, cellType: CellType): Notebook {
	const cell = cellType === 'code' ? newCodeCell('') : newMarkdownCell('');
	const index = notebook.focused + 1;

	const cells = [...notebook.cells.slice(0, index), cell, ...notebook.cells.slice(index)];

	return {
		...notebook,
		cells,
		focused: index,
		modified: true,
	};
}

export function insertCellAbove(notebook: Notebook, cellType: CellType): Notebook {
	const cell = cellType === 'code' ? newCodeCell('') : newMarkdownCell('');
	const index = notebook.focused;
	const cells = [...notebook.cells.slice(0, index), cell, ...notebook.cells.slice(index)];

	return {
		...notebook,
		cells,
		focused: index,
		modified: true,
	};
}

export function deleteFocusedCell(notebook: Notebook): Notebook {
	if (notebook.cells.length <= 1) {
		return notebook;
	}

	const cells = notebook.cells.filter((_, i) => i !== notebook.focused);
	const focused = Math.min(notebook.focused, cells.length - 1);

	return {
		...notebook,
		cells,
		focused,
		modified: true,
	};
}
