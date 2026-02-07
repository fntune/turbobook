export type ExecuteRequest = {
	type: 'execute';
	id: string;
	code: string;
};

export type ShutdownRequest = {
	type: 'shutdown';
};

export type KernelRequest = ExecuteRequest | ShutdownRequest;

export type ExecutionState = 'busy' | 'idle';
export type StreamName = 'stdout' | 'stderr';

export type ReadyResponse = {
	type: 'ready';
	version?: string;
	pid: number;
	session_id: string;
};

export type StatusResponse = {
	type: 'status';
	id: string;
	state: ExecutionState;
};

export type StreamResponse = {
	type: 'stream';
	id: string;
	name: StreamName;
	text: string;
};

export type ExecuteResultResponse = {
	type: 'execute_result';
	id: string;
	data: Record<string, string>;
};

export type ErrorResponse = {
	type: 'error';
	id: string;
	ename: string;
	evalue: string;
	traceback: string[];
};

export type ProtocolErrorResponse = {
	type: 'protocol_error';
	message: string;
};

export type VariableInfo = {
	name: string;
	type: string;
	shape?: number[];
	columns?: string[];
	columns_truncated?: number;
	dtypes?: Record<string, string>;
	repr?: string;
};

export type ContextSnapshotResponse = {
	type: 'context_snapshot';
	id: string;
	variables: VariableInfo[];
};

export type KernelResponse =
	| ReadyResponse
	| StatusResponse
	| StreamResponse
	| ExecuteResultResponse
	| ErrorResponse
	| ProtocolErrorResponse
	| ContextSnapshotResponse;
