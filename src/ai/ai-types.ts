import type {VariableInfo} from '../kernel-types.js';
import type {Cell} from '../notebook.js';

export type AiAction = 'explain' | 'generate' | 'fix' | 'prompt' | 'chat';

export type TableSchema = {
	name: string;
	columns: Array<{name: string; type: string; nullable?: boolean}>;
	primaryKey?: string[];
	foreignKeys?: Array<{column: string; references: {table: string; column: string}}>;
};

export type ConnectionSchema = {
	connectionName: string;
	tables: TableSchema[];
};

export type NotebookContext = {
	cells: Array<{
		id: string;
		source: string;
		outputs: Cell['outputs'];
		executionCount: number | null;
	}>;
	variables: VariableInfo[];
	currentCellId: string;
	schemas?: ConnectionSchema[];
};

export type ChatMessage = {
	role: 'user' | 'assistant';
	content: string;
	timestamp: number;
	code?: string; // If AI generated code
};

export type AiState = {
	promptMode: boolean;
	promptBuffer: string;
	pendingCode: string | null;
	confirmMode: boolean;
	editMode: boolean;
	tokensIn: number;
	tokensOut: number;
	streaming: boolean;
	error: string | null;
};

export type ChatState = {
	visible: boolean;
	fullScreen: boolean;
	messages: ChatMessage[];
	inputBuffer: string;
	streaming: boolean;
};

export type AgentMessage =
	| {type: 'start'}
	| {type: 'text'; text: string}
	| {type: 'tool_call'; tool: string; args: unknown}
	| {type: 'tool_result'; tool: string; result: string; success: boolean}
	| {type: 'done'; code?: string; tokensIn: number; tokensOut: number}
	| {type: 'error'; message: string};
