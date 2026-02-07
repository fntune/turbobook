import React from "react";
import {Box, Text} from "ink";
import type {MdToken} from "./parser.js";
import {type Token, theme} from "../highlighting/index.js";
import type {HighlightCache} from "../highlighting/cache.js";

export function renderMarkdown(
	tokens: MdToken[],
	highlightCache: HighlightCache,
	cellId: string
): React.ReactNode[] {
	return tokens.map((token, i) => renderToken(token, i, highlightCache, cellId));
}

function renderToken(
	token: MdToken,
	key: number,
	highlightCache: HighlightCache,
	cellId: string
): React.ReactNode {
	switch (token.type) {
		case "heading":
			return renderHeading(token.depth, token.text, key);
		case "paragraph":
			return React.createElement(Text, {key}, token.text);
		case "code":
			return renderCodeBlock(token.lang, token.text, key, highlightCache, cellId);
		case "codespan":
			return React.createElement(Text, {key, backgroundColor: "gray"}, ` ${token.text} `);
		case "list":
			return renderList(token.ordered, token.items, key);
		case "blockquote":
			return React.createElement(
				Box,
				{key, paddingLeft: 1, borderStyle: "single", borderLeft: true, borderRight: false, borderTop: false, borderBottom: false},
				React.createElement(Text, {dimColor: true, italic: true}, token.text)
			);
		case "hr":
			return React.createElement(Text, {key, dimColor: true}, "────────────────────");
		case "text":
			return React.createElement(Text, {key}, token.text);
	}
}

function renderHeading(depth: number, text: string, key: number): React.ReactNode {
	const prefix = "#".repeat(depth) + " ";
	return React.createElement(
		Text,
		{key, bold: true, color: depth === 1 ? "cyan" : depth === 2 ? "blue" : "white"},
		prefix + text
	);
}

function renderList(ordered: boolean, items: string[], key: number): React.ReactNode {
	return React.createElement(
		Box,
		{key, flexDirection: "column", paddingLeft: 1},
		...items.map((item, i) =>
			React.createElement(
				Text,
				{key: i},
				ordered ? `${i + 1}. ${item}` : `- ${item}`
			)
		)
	);
}

function renderCodeBlock(
	lang: string,
	code: string,
	key: number,
	highlightCache: HighlightCache,
	cellId: string
): React.ReactNode {
	const lines = code.split("\n");
	const codeId = `${cellId}-code-${key}`;

	// Only highlight Python code blocks
	if (lang === "python" || lang === "py") {
		const tokens = highlightCache.getTokens(codeId, code);
		if (tokens) {
			return React.createElement(
				Box,
				{key, flexDirection: "column", paddingLeft: 1},
				...lines.map((line, row) => renderHighlightedLine(line, tokens[row], row))
			);
		}
	}

	// Fallback: render without highlighting
	return React.createElement(
		Box,
		{key, flexDirection: "column", paddingLeft: 1},
		...lines.map((line, i) =>
			React.createElement(Text, {key: i, color: "gray"}, line)
		)
	);
}

function renderHighlightedLine(
	line: string,
	lineTokens: Token[] | undefined,
	row: number
): React.ReactNode {
	if (!lineTokens || lineTokens.length === 0) {
		return React.createElement(Text, {key: row}, line);
	}

	return React.createElement(
		Text,
		{key: row},
		...lineTokens.map((tok, i) => {
			const style = theme[tok.type];
			return React.createElement(
				Text,
				{
					key: i,
					color: style.color,
					bold: style.bold,
					italic: style.italic,
					dimColor: style.dimColor,
				},
				tok.text
			);
		})
	);
}
