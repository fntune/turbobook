import {describe, it, expect, beforeEach, afterEach} from "vitest";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import {loadTbFile, saveTbFile} from "../src/tb-format.js";
import type {Notebook, Cell, Output} from "../src/notebook.js";

describe("tb-format.ts", () => {
	let tmpDir: string;

	beforeEach(() => {
		tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "tb-test-"));
	});

	afterEach(() => {
		fs.rmSync(tmpDir, {recursive: true, force: true});
	});

	const tmpFile = (name: string) => path.join(tmpDir, name);

	describe("roundtrip", () => {
		it("preserves notebook structure through save/load", () => {
			const notebook: Notebook = {
				cells: [
					{
						id: "cell-1",
						type: "code",
						source: "print('hello')\n1 + 1",
						outputs: [
							{type: "stream", name: "stdout", text: "hello\n"},
							{type: "execute_result", data: {"text/plain": "2"}},
						],
						meta: {collapsed: false, exec_count: 1, exec_ms: 12},
					},
					{
						id: "cell-2",
						type: "markdown",
						source: "# Notes\n\nSome context.",
						outputs: [],
						meta: {collapsed: false},
					},
				],
				metadata: {title: "Test Notebook"},
				focused: 0,
				modified: false,
			};

			const filePath = tmpFile("roundtrip.tb");
			saveTbFile(notebook, filePath);
			const loaded = loadTbFile(filePath);

			expect(loaded.cells).toHaveLength(2);
			expect(loaded.cells[0]!.id).toBe("cell-1");
			expect(loaded.cells[0]!.type).toBe("code");
			expect(loaded.cells[0]!.source).toBe("print('hello')\n1 + 1");
			expect(loaded.cells[0]!.outputs).toHaveLength(2);
			expect(loaded.cells[0]!.meta.exec_count).toBe(1);
			expect(loaded.cells[0]!.meta.exec_ms).toBe(12);

			expect(loaded.cells[1]!.id).toBe("cell-2");
			expect(loaded.cells[1]!.type).toBe("markdown");
			expect(loaded.cells[1]!.source).toBe("# Notes\n\nSome context.");

			expect(loaded.metadata.title).toBe("Test Notebook");
		});

		it("preserves all output types", () => {
			const outputs: Output[] = [
				{type: "stream", name: "stdout", text: "output\n"},
				{type: "stream", name: "stderr", text: "warning\n"},
				{type: "execute_result", data: {"text/plain": "42", "text/html": "<b>42</b>"}},
				{type: "error", ename: "ValueError", evalue: "bad input", traceback: ["line 1", "line 2"]},
			];

			const notebook: Notebook = {
				cells: [{id: "c1", type: "code", source: "x", outputs, meta: {collapsed: false}}],
				metadata: {},
				focused: 0,
				modified: false,
			};

			const filePath = tmpFile("outputs.tb");
			saveTbFile(notebook, filePath);
			const loaded = loadTbFile(filePath);

			const loadedOutputs = loaded.cells[0]!.outputs;
			expect(loadedOutputs).toHaveLength(4);

			expect(loadedOutputs[0]).toEqual({type: "stream", name: "stdout", text: "output\n"});
			expect(loadedOutputs[1]).toEqual({type: "stream", name: "stderr", text: "warning\n"});
			expect(loadedOutputs[2]).toEqual({type: "execute_result", data: {"text/plain": "42", "text/html": "<b>42</b>"}});
			expect(loadedOutputs[3]).toEqual({type: "error", ename: "ValueError", evalue: "bad input", traceback: ["line 1", "line 2"]});
		});
	});

	describe("unicode", () => {
		it("handles emoji in source", () => {
			const notebook: Notebook = {
				cells: [{id: "c1", type: "code", source: "print('🚀🎉')", outputs: [], meta: {collapsed: false}}],
				metadata: {title: "Emoji Test 🔥"},
				focused: 0,
				modified: false,
			};

			const filePath = tmpFile("emoji.tb");
			saveTbFile(notebook, filePath);
			const loaded = loadTbFile(filePath);

			expect(loaded.cells[0]!.source).toBe("print('🚀🎉')");
			expect(loaded.metadata.title).toBe("Emoji Test 🔥");
		});

		it("handles CJK characters", () => {
			const notebook: Notebook = {
				cells: [{id: "c1", type: "markdown", source: "# 你好世界\n\n日本語テスト", outputs: [], meta: {collapsed: false}}],
				metadata: {title: "中文标题"},
				focused: 0,
				modified: false,
			};

			const filePath = tmpFile("cjk.tb");
			saveTbFile(notebook, filePath);
			const loaded = loadTbFile(filePath);

			expect(loaded.cells[0]!.source).toBe("# 你好世界\n\n日本語テスト");
			expect(loaded.metadata.title).toBe("中文标题");
		});

		it("handles mixed unicode in outputs", () => {
			const notebook: Notebook = {
				cells: [{
					id: "c1",
					type: "code",
					source: "x",
					outputs: [
						{type: "stream", name: "stdout", text: "Привет мир 🌍\n"},
						{type: "execute_result", data: {"text/plain": "العربية"}},
					],
					meta: {collapsed: false},
				}],
				metadata: {},
				focused: 0,
				modified: false,
			};

			const filePath = tmpFile("mixed-unicode.tb");
			saveTbFile(notebook, filePath);
			const loaded = loadTbFile(filePath);

			expect(loaded.cells[0]!.outputs[0]).toEqual({type: "stream", name: "stdout", text: "Привет мир 🌍\n"});
			expect(loaded.cells[0]!.outputs[1]).toEqual({type: "execute_result", data: {"text/plain": "العربية"}});
		});
	});

	describe("error handling", () => {
		it("throws on missing version", () => {
			const filePath = tmpFile("no-version.tb");
			fs.writeFileSync(filePath, JSON.stringify({cells: []}));

			expect(() => loadTbFile(filePath)).toThrow("missing version");
		});

		it("throws on newer version", () => {
			const filePath = tmpFile("future.tb");
			fs.writeFileSync(filePath, JSON.stringify({version: 999, cells: []}));

			expect(() => loadTbFile(filePath)).toThrow(/newer than supported/);
		});

		it("throws on invalid cells", () => {
			const filePath = tmpFile("bad-cells.tb");
			fs.writeFileSync(filePath, JSON.stringify({version: 1, cells: "not-array"}));

			expect(() => loadTbFile(filePath)).toThrow("invalid cells");
		});

		it("throws on invalid cell type", () => {
			const filePath = tmpFile("bad-type.tb");
			fs.writeFileSync(filePath, JSON.stringify({
				version: 1,
				cells: [{id: "c1", type: "unknown", source: "x"}],
			}));

			expect(() => loadTbFile(filePath)).toThrow(/invalid cell.type/);
		});

		it("throws on invalid output type", () => {
			const filePath = tmpFile("bad-output.tb");
			fs.writeFileSync(filePath, JSON.stringify({
				version: 1,
				cells: [{id: "c1", type: "code", source: "x", outputs: [{type: "unknown"}]}],
			}));

			expect(() => loadTbFile(filePath)).toThrow(/unknown output.type/);
		});

		it("throws on malformed JSON", () => {
			const filePath = tmpFile("bad-json.tb");
			fs.writeFileSync(filePath, "not json {");

			expect(() => loadTbFile(filePath)).toThrow();
		});
	});

	describe("edge cases", () => {
		it("handles empty notebook", () => {
			const notebook: Notebook = {
				cells: [],
				metadata: {},
				focused: 0,
				modified: false,
			};

			const filePath = tmpFile("empty.tb");
			saveTbFile(notebook, filePath);
			const loaded = loadTbFile(filePath);

			expect(loaded.cells).toHaveLength(0);
		});

		it("handles cell with empty source", () => {
			const notebook: Notebook = {
				cells: [{id: "c1", type: "code", source: "", outputs: [], meta: {collapsed: false}}],
				metadata: {},
				focused: 0,
				modified: false,
			};

			const filePath = tmpFile("empty-source.tb");
			saveTbFile(notebook, filePath);
			const loaded = loadTbFile(filePath);

			expect(loaded.cells[0]!.source).toBe("");
		});

		it("handles multiline source with special characters", () => {
			const source = 'x = "line1\\nline2"\ny = \'tab\\there\'\nz = `backtick`';
			const notebook: Notebook = {
				cells: [{id: "c1", type: "code", source, outputs: [], meta: {collapsed: false}}],
				metadata: {},
				focused: 0,
				modified: false,
			};

			const filePath = tmpFile("special-chars.tb");
			saveTbFile(notebook, filePath);
			const loaded = loadTbFile(filePath);

			expect(loaded.cells[0]!.source).toBe(source);
		});

		it("initializes focused and modified on load", () => {
			const filePath = tmpFile("init.tb");
			fs.writeFileSync(filePath, JSON.stringify({
				version: 1,
				cells: [{id: "c1", type: "code", source: "x"}],
			}));

			const loaded = loadTbFile(filePath);

			expect(loaded.focused).toBe(0);
			expect(loaded.modified).toBe(false);
		});

		it("handles missing optional metadata fields", () => {
			const filePath = tmpFile("no-meta.tb");
			fs.writeFileSync(filePath, JSON.stringify({
				version: 1,
				cells: [{id: "c1", type: "code", source: "x"}],
			}));

			const loaded = loadTbFile(filePath);

			expect(loaded.metadata).toEqual({});
			expect(loaded.cells[0]!.meta).toEqual({collapsed: false});
		});
	});
});
