#!/usr/bin/env node
import React from 'react';
import {render} from 'ink';
import {App} from './app.js';
import type {ViewMode} from './notebook.js';

const argv = process.argv.slice(2);

let forceTui = false;
let filePath: string | undefined;
let debugKeys = false;

for (const arg of argv) {
	if (arg === '-t' || arg === '--tui') {
		forceTui = true;
		continue;
	}

	if (arg === '--debug-keys' || arg === '--debug-keys-ts' || arg === '--debug') {
		debugKeys = true;
		continue;
	}

	if (arg.startsWith('-')) continue;

	filePath ??= arg;
}

const viewMode: ViewMode = forceTui || filePath ? 'tui' : 'repl';

render(<App initialViewMode={viewMode} initialFilePath={filePath} debugKeys={debugKeys} />, {
	exitOnCtrlC: false,
});
