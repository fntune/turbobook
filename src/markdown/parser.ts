import {marked} from "marked";

export type MdToken =
	| {type: "heading"; depth: number; text: string}
	| {type: "paragraph"; text: string}
	| {type: "code"; lang: string; text: string}
	| {type: "codespan"; text: string}
	| {type: "list"; ordered: boolean; items: string[]}
	| {type: "blockquote"; text: string}
	| {type: "hr"}
	| {type: "text"; text: string};

export function parseMarkdown(source: string): MdToken[] {
	const tokens = marked.lexer(source);
	const result: MdToken[] = [];

	for (const token of tokens) {
		switch (token.type) {
			case "heading":
				result.push({type: "heading", depth: token.depth, text: token.text});
				break;
			case "paragraph":
				result.push({type: "paragraph", text: token.text});
				break;
			case "code":
				result.push({type: "code", lang: token.lang ?? "", text: token.text});
				break;
			case "list":
				result.push({
					type: "list",
					ordered: token.ordered,
					items: token.items.map((item: {text: string}) => item.text),
				});
				break;
			case "blockquote":
				result.push({type: "blockquote", text: token.text});
				break;
			case "hr":
				result.push({type: "hr"});
				break;
			case "space":
				// Skip whitespace tokens
				break;
			default:
				if ("text" in token && typeof token.text === "string") {
					result.push({type: "text", text: token.text});
				}
		}
	}

	return result;
}
