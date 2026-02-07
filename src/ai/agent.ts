import {query} from '@anthropic-ai/claude-agent-sdk';
import type {NotebookContext, AgentMessage} from './ai-types.js';
import {buildSystemPrompt} from './context-builder.js';

export type AgentOptions = {
	model?: string;
	abortController?: AbortController;
};

/** Strip env vars that conflict when spawning a nested Claude Code process. */
function cleanEnv(): Record<string, string> {
	const env: Record<string, string> = {};
	for (const [k, v] of Object.entries(process.env)) {
		if (v === undefined) continue;
		if (k === 'CLAUDECODE' || k.startsWith('CLAUDE_CODE_')) continue;
		env[k] = v;
	}
	return env;
}

export async function* runAgent(
	prompt: string,
	context: NotebookContext,
	options: AgentOptions = {},
): AsyncGenerator<AgentMessage> {
	yield {type: 'start'};

	let tokensIn = 0;
	let tokensOut = 0;
	let generatedCode: string | undefined;

	try {
		for await (const message of query({
			prompt,
			options: {
				systemPrompt: buildSystemPrompt(context),
				model: options.model ?? 'claude-haiku-4-5-20251001',
				maxTurns: 3,
				cwd: process.cwd(),
				env: cleanEnv(),
				persistSession: false,
				disallowedTools: ['Write', 'Edit', 'Bash', 'NotebookEdit'],
				settingSources: [],
				...(options.abortController && {abortController: options.abortController}),
			},
		})) {
			if (message.type === 'assistant' && message.message?.content) {
				for (const block of message.message.content) {
					if ('text' in block && block.text) {
						yield {type: 'text', text: block.text};

						// Extract python code blocks from response
						const codeMatch = block.text.match(/```python\n([\s\S]*?)```/);
						if (codeMatch) {
							generatedCode = codeMatch[1].trim();
						}
					} else if ('name' in block) {
						yield {type: 'tool_call', tool: block.name, args: block.input};
					}
				}
			} else if (message.type === 'result') {
				tokensIn = message.usage?.input_tokens ?? 0;
				tokensOut = message.usage?.output_tokens ?? 0;

				// Extract code from result text if not found in assistant messages
				if (!generatedCode && message.subtype === 'success' && message.result) {
					const codeMatch = message.result.match(/```python\n([\s\S]*?)```/);
					if (codeMatch) {
						generatedCode = codeMatch[1].trim();
					}
				}
			}
		}

		yield {type: 'done', code: generatedCode, tokensIn, tokensOut};
	} catch (error) {
		const msg = error instanceof Error ? error.message : String(error);
		yield {type: 'error', message: msg};
	}
}
