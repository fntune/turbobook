import type {Tree} from "web-tree-sitter";
import type {Token} from "./tokenizer.js";
import {parseCode, tokenizeFromTree, ensureParser} from "./tokenizer.js";

type CellCache = {
	sourceHash: string;
	tree: Tree | null;
	tokens: Token[][];
};

const MAX_CACHE_ENTRIES = 100;

export class HighlightCache {
	private cache: Map<string, CellCache> = new Map();
	private initialized = false;
	private initPromise: Promise<void> | null = null;

	async init(): Promise<void> {
		if (this.initialized) return;
		if (!this.initPromise) {
			this.initPromise = ensureParser().then(() => {
				this.initialized = true;
			});
		}
		await this.initPromise;
	}

	isReady(): boolean {
		return this.initialized;
	}

	getTokens(cellId: string, source: string): Token[][] | null {
		if (!this.initialized) return null;

		const hash = simpleHash(source);
		const cached = this.cache.get(cellId);

		if (cached && cached.sourceHash === hash) {
			// Move to end for LRU freshness
			this.cache.delete(cellId);
			this.cache.set(cellId, cached);
			return cached.tokens;
		}

		// Parse and tokenize
		const tree = parseCode(source);
		if (!tree) return null;

		const tokens = tokenizeFromTree(tree, source);

		this.cache.set(cellId, {
			sourceHash: hash,
			tree,
			tokens,
		});

		this.evictIfNeeded();

		return tokens;
	}

	getLineTokens(cellId: string, source: string, row: number): Token[] {
		const tokens = this.getTokens(cellId, source);
		if (!tokens || row < 0 || row >= tokens.length) {
			return [];
		}
		return tokens[row] ?? [];
	}

	invalidate(cellId: string): void {
		const cached = this.cache.get(cellId);
		if (cached?.tree) {
			cached.tree.delete();
		}
		this.cache.delete(cellId);
	}

	private evictIfNeeded(): void {
		while (this.cache.size > MAX_CACHE_ENTRIES) {
			const oldest = this.cache.keys().next().value;
			if (oldest !== undefined) {
				this.invalidate(oldest);
			}
		}
	}

	invalidateAll(): void {
		for (const [cellId, cached] of this.cache) {
			if (cached.tree) {
				cached.tree.delete();
			}
		}
		this.cache.clear();
	}
}

function simpleHash(str: string): string {
	let hash = 0;
	for (let i = 0; i < str.length; i++) {
		const char = str.charCodeAt(i);
		hash = ((hash << 5) - hash) + char;
		hash = hash & hash; // Convert to 32bit integer
	}
	return hash.toString(36);
}

// Singleton instance
let highlightCache: HighlightCache | null = null;

export function getHighlightCache(): HighlightCache {
	if (!highlightCache) {
		highlightCache = new HighlightCache();
	}
	return highlightCache;
}
