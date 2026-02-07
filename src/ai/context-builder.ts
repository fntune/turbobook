import type {VariableInfo} from '../kernel-types.js';
import type {Cell, Notebook} from '../notebook.js';
import type {ConnectionSchema, NotebookContext} from './ai-types.js';

const MAX_OUTPUT_LINES = 50;
const MAX_CELLS = 20;

export function buildNotebookContext(
	notebook: Notebook,
	variables: VariableInfo[],
	currentCellId: string,
	schemas?: ConnectionSchema[],
): NotebookContext {
	const cells = notebook.cells.slice(-MAX_CELLS).map(cell => ({
		id: cell.id,
		source: cell.source,
		outputs: cell.outputs,
		executionCount: cell.meta.exec_count ?? null,
	}));

	return {cells, variables, currentCellId, schemas};
}

export function buildSystemPrompt(context: NotebookContext): string {
	const parts: string[] = [];

	parts.push('You are an AI assistant embedded in a Python notebook (turbobook).');
	parts.push('Generate concise, working Python code. Prefer direct solutions over verbose explanations.');
	parts.push('When asked to write SQL, use the connection and schema info below to generate accurate queries.');
	parts.push('');
	parts.push('## Notebook Context');
	parts.push('');

	// Database schemas
	if (context.schemas && context.schemas.length > 0) {
		parts.push('### Database Schemas');
		for (const schema of context.schemas) {
			parts.push(`**Connection: ${schema.connectionName}**`);
			for (const table of schema.tables) {
				const cols = table.columns.map(c => {
					const nullable = c.nullable ? '?' : '';
					return `${c.name} ${c.type}${nullable}`;
				}).join(', ');
				parts.push(`- ${table.name}(${cols})`);

				if (table.primaryKey?.length) {
					parts.push(`  PK: ${table.primaryKey.join(', ')}`);
				}
				if (table.foreignKeys?.length) {
					for (const fk of table.foreignKeys) {
						parts.push(`  FK: ${fk.column} → ${fk.references.table}.${fk.references.column}`);
					}
				}
			}
			parts.push('');
		}
	}

	// Cells
	parts.push('### Cells');
	for (const cell of context.cells) {
		const execMark = cell.executionCount ? `[${cell.executionCount}]` : '[*]';
		const isCurrent = cell.id === context.currentCellId ? ' (current)' : '';
		parts.push(`${execMark}${isCurrent}:`);
		parts.push('```python');
		parts.push(cell.source);
		parts.push('```');

		const outputLines = formatOutputs(cell.outputs);
		if (outputLines.length > 0) {
			parts.push('Output:');
			parts.push(...outputLines);
		}
		parts.push('');
	}

	// Variables
	if (context.variables.length > 0) {
		parts.push('### Active Variables');
		for (const v of context.variables) {
			parts.push(formatVariable(v));
		}
		parts.push('');
	}

	return parts.join('\n');
}

function formatOutputs(outputs: Cell['outputs']): string[] {
	const lines: string[] = [];

	for (const output of outputs) {
		switch (output.type) {
			case 'stream':
				lines.push(...truncateLines(output.text.split('\n'), MAX_OUTPUT_LINES));
				break;
			case 'execute_result':
				lines.push(output.data['text/plain'] ?? '');
				break;
			case 'error':
				lines.push(`Error: ${output.ename}: ${output.evalue}`);
				break;
		}
	}

	return lines;
}

function formatVariable(v: VariableInfo): string {
	if (v.shape && v.columns) {
		const colList = v.columns.slice(0, 10).join(', ');
		const more = v.columns_truncated ? ` (+${v.columns_truncated - 10} more)` : '';
		return `- ${v.name}: DataFrame (${v.shape[0]} rows × ${v.shape[1]} cols) - columns: ${colList}${more}`;
	} else if (v.shape) {
		return `- ${v.name}: ${v.type} shape ${v.shape.join('×')}`;
	} else {
		const repr = v.repr ? `: ${v.repr}` : '';
		return `- ${v.name}: ${v.type}${repr}`;
	}
}

function truncateLines(lines: string[], max: number): string[] {
	if (lines.length <= max) return lines;

	const half = Math.floor(max / 2);
	return [
		...lines.slice(0, half),
		`... (${lines.length - max} lines omitted) ...`,
		...lines.slice(-half),
	];
}
