//! Lossless nbformat v4 `.ipynb` import and export bridge.
use crate::{
    protocol::{CellKind, Output},
    storage::{self, Notebook, StoredCell},
};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Serialize)]
pub struct ConversionReport {
    pub source: PathBuf,
    pub path: PathBuf,
    pub cells: usize,
}

pub fn import_ipynb(input: &Path, output: Option<&Path>, force: bool) -> Result<ConversionReport> {
    let source = storage::absolute(input)?;
    let destination = match output {
        Some(path) => storage::absolute(path)?,
        None => source.with_extension("tb"),
    };
    let raw = fs::read(&source).with_context(|| format!("read {}", source.display()))?;
    let document: Value =
        serde_json::from_slice(&raw).with_context(|| format!("parse {}", source.display()))?;
    let mut notebook = parse_ipynb(&document)?;
    let cell_count = notebook.cells.len();
    let bytes = storage::notebook_bytes(&mut notebook)?;
    write_output(&destination, &bytes, force)?;
    Ok(ConversionReport {
        source,
        path: destination,
        cells: cell_count,
    })
}

pub fn export_ipynb(input: &Path, output: Option<&Path>, force: bool) -> Result<ConversionReport> {
    let source = storage::absolute(input)?;
    let destination = match output {
        Some(path) => storage::absolute(path)?,
        None => source.with_extension("ipynb"),
    };
    let (notebook, _) = storage::read_notebook(&source)?;
    let cell_count = notebook.cells.len();
    let document = build_ipynb(&notebook);
    let mut bytes = serde_json::to_vec_pretty(&document)?;
    bytes.push(b'\n');
    write_output(&destination, &bytes, force)?;
    Ok(ConversionReport {
        source,
        path: destination,
        cells: cell_count,
    })
}

pub(crate) fn write_output(path: &Path, bytes: &[u8], force: bool) -> Result<()> {
    if force {
        return storage::write_atomic(path, bytes);
    }
    let parent = path.parent().context("output path needs a parent")?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    match temp.persist_noclobber(path) {
        Ok(_) => {
            fs::File::open(parent)?.sync_all()?;
            Ok(())
        }
        Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {
            bail!(
                "destination {} already exists (use --force to overwrite)",
                path.display()
            );
        }
        Err(error) => Err(error.error).with_context(|| format!("write {}", path.display())),
    }
}

pub(crate) fn parse_ipynb(document: &Value) -> Result<Notebook> {
    let root = document
        .as_object()
        .context("expected top-level JSON object in .ipynb")?;
    let nbformat = root
        .get("nbformat")
        .and_then(Value::as_u64)
        .context("missing or invalid nbformat field")?;
    ensure!(
        nbformat == 4,
        "unsupported nbformat version {nbformat}; only nbformat 4 is supported"
    );
    let raw_cells = root
        .get("cells")
        .and_then(Value::as_array)
        .context("missing or invalid cells array in .ipynb")?;

    let mut notebook = Notebook::default();
    if let Some(meta) = root.get("metadata").and_then(Value::as_object)
        && !meta.is_empty()
    {
        let mut meta = meta.clone();
        if let Some(id) = meta.remove(storage::EXECUTION_HISTORY_KEY) {
            notebook
                .metadata
                .insert(storage::EXECUTION_HISTORY_KEY.into(), id);
        }
        notebook
            .metadata
            .insert("ipynb".into(), Value::Object(meta));
    }

    let mut used_ids = HashSet::new();
    for raw_cell in raw_cells {
        let obj = raw_cell
            .as_object()
            .context("expected cell object in .ipynb")?;
        let cell_type = obj
            .get("cell_type")
            .and_then(Value::as_str)
            .context("missing cell_type in .ipynb cell")?;
        let (mut kind, is_raw) = match cell_type {
            "code" => (CellKind::Code, false),
            "markdown" => (CellKind::Markdown, false),
            "raw" => (CellKind::Markdown, true),
            other => bail!("unsupported .ipynb cell_type {other}"),
        };
        let mut tb_meta = None;
        let mut ipynb_cell_meta = obj
            .get("metadata")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(Value::Object(tb)) = ipynb_cell_meta.remove("turbobook") {
            if kind == CellKind::Code && tb.get("type").and_then(Value::as_str) == Some("sql") {
                kind = CellKind::Sql;
            }
            tb_meta = Some(tb);
        }
        let id = match obj.get("id").and_then(Value::as_str) {
            Some(candidate) if !candidate.is_empty() && used_ids.insert(candidate.to_owned()) => {
                candidate.to_owned()
            }
            _ => {
                let fresh = uuid::Uuid::new_v4().to_string();
                used_ids.insert(fresh.clone());
                fresh
            }
        };
        let source = join_multiline(obj.get("source").unwrap_or(&Value::Null))?;
        let mut cell = StoredCell::new_with_kind(kind, source);
        cell.id = id;
        if is_raw {
            cell.meta
                .insert("ipynb_cell_type".into(), Value::String("raw".into()));
        }
        if let Some(tb) = tb_meta {
            if let Some(revision) = tb.get("source_revision").and_then(Value::as_u64)
                && revision > 0
            {
                cell.set_source_revision(revision);
            }
            if let Some(revision) = tb.get("result_revision").and_then(Value::as_u64) {
                if let Some(actor) = tb
                    .get("result_actor")
                    .and_then(|actor| serde_json::from_value(actor.clone()).ok())
                {
                    cell.record_result(revision, &actor);
                } else {
                    cell.set_result_revision(revision);
                }
            }
            if let Some(conn) = tb.get("connection").and_then(Value::as_str) {
                cell.set_sql_connection(Some(conn.to_owned()));
            }
            if let Some(into) = tb.get("into").and_then(Value::as_str) {
                cell.set_sql_into(Some(into.to_owned()));
            }
            if tb.get("collapsed").and_then(Value::as_bool) == Some(true) {
                cell.set_collapsed(true);
            }
            if tb.get("output_collapsed").and_then(Value::as_bool) == Some(true) {
                cell.set_output_collapsed(true);
            }
        }
        if !ipynb_cell_meta.is_empty() {
            cell.meta
                .insert("ipynb".into(), Value::Object(ipynb_cell_meta));
        }
        if kind.is_executable() {
            if let Some(exec_count) = obj.get("execution_count").and_then(Value::as_u64) {
                cell.meta
                    .insert("exec_count".into(), Value::from(exec_count));
            }
            if let Some(outputs) = obj.get("outputs").and_then(Value::as_array) {
                for raw_output in outputs {
                    if let Some(converted) = import_output(raw_output)? {
                        cell.outputs.push(converted);
                    }
                }
            }
        }
        notebook.cells.push(cell);
    }

    Ok(notebook)
}

fn import_output(value: &Value) -> Result<Option<Output>> {
    let obj = value
        .as_object()
        .context("expected output object in .ipynb")?;
    let output_type = obj
        .get("output_type")
        .and_then(Value::as_str)
        .context("missing output_type in .ipynb output")?;
    match output_type {
        "stream" => {
            let name = match obj.get("name").and_then(Value::as_str) {
                Some("stderr") => "stderr".to_owned(),
                _ => "stdout".to_owned(),
            };
            let text = join_multiline(obj.get("text").unwrap_or(&Value::Null))?;
            Ok(Some(Output {
                kind: "stream".into(),
                name: Some(name),
                text: Some(text),
                ..Default::default()
            }))
        }
        "execute_result" | "display_data" => {
            let mut data = BTreeMap::new();
            if let Some(bundle) = obj.get("data").and_then(Value::as_object) {
                for (mime, payload) in bundle {
                    let encoded = if mime == "application/json" || mime.ends_with("+json") {
                        serde_json::to_string(payload)?
                    } else {
                        match payload {
                            Value::String(_) | Value::Array(_) => {
                                let joined = join_multiline(payload)?;
                                if mime == "image/png" {
                                    joined.replace(['\r', '\n'], "")
                                } else {
                                    joined
                                }
                            }
                            Value::Null => String::new(),
                            other => serde_json::to_string(other)?,
                        }
                    };
                    data.insert(mime.clone(), encoded);
                }
            }
            let text = data.get("text/plain").cloned();
            Ok(Some(Output {
                kind: output_type.to_owned(),
                text,
                data,
                ..Default::default()
            }))
        }
        "error" => {
            let ename = obj.get("ename").and_then(Value::as_str).map(str::to_owned);
            let evalue = obj.get("evalue").and_then(Value::as_str).map(str::to_owned);
            let traceback = obj
                .get("traceback")
                .and_then(Value::as_array)
                .map(|lines| {
                    lines
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let text = match (&ename, &evalue) {
                (Some(name), Some(val)) if !val.is_empty() => Some(format!("{name}: {val}")),
                (Some(name), _) => Some(name.clone()),
                _ if !traceback.is_empty() => Some(traceback.concat()),
                _ => None,
            };
            Ok(Some(Output {
                kind: "error".into(),
                text,
                ename,
                evalue,
                traceback,
                ..Default::default()
            }))
        }
        _ => Ok(None),
    }
}

pub(crate) fn build_ipynb(notebook: &Notebook) -> Value {
    let mut metadata = notebook
        .metadata
        .get("ipynb")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(id) = notebook.metadata.get(storage::EXECUTION_HISTORY_KEY) {
        metadata.insert(storage::EXECUTION_HISTORY_KEY.into(), id.clone());
    }
    metadata.entry("kernelspec".to_owned()).or_insert_with(|| {
        json!({
            "display_name": "Python 3",
            "language": "python",
            "name": "python3",
        })
    });
    metadata
        .entry("language_info".to_owned())
        .or_insert_with(|| {
            json!({
                "name": "python",
            })
        });

    let cells: Vec<Value> = notebook.cells.iter().map(export_cell).collect();
    json!({
        "nbformat": 4,
        "nbformat_minor": 5,
        "metadata": metadata,
        "cells": cells,
    })
}

pub(crate) fn build_ipynb_string(notebook: &Notebook) -> Result<String> {
    let document = build_ipynb(notebook);
    let mut text = serde_json::to_string_pretty(&document)?;
    text.push('\n');
    Ok(text)
}

pub fn build_ipynb_bytes(notebook: &Notebook) -> Result<Vec<u8>> {
    Ok(build_ipynb_string(notebook)?.into_bytes())
}

fn export_cell(cell: &StoredCell) -> Value {
    let mut cell_meta = cell
        .meta
        .get("ipynb")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut tb_meta = Map::new();
    if cell.source_revision() > 1 {
        tb_meta.insert(
            "source_revision".into(),
            Value::from(cell.source_revision()),
        );
    }
    if let Some(revision) = cell.result_revision() {
        tb_meta.insert("result_revision".into(), Value::from(revision));
    }
    if let Some(actor) = cell.result_actor() {
        tb_meta.insert("result_actor".into(), json!(actor));
    }
    if cell.kind == CellKind::Sql {
        tb_meta.insert("type".into(), Value::String("sql".into()));
        if let Some(conn) = cell.sql_connection() {
            tb_meta.insert("connection".into(), Value::String(conn));
        }
        if let Some(into) = cell.sql_into() {
            tb_meta.insert("into".into(), Value::String(into));
        }
    }
    if cell.collapsed() {
        tb_meta.insert("collapsed".into(), Value::Bool(true));
    }
    if cell.output_collapsed() {
        tb_meta.insert("output_collapsed".into(), Value::Bool(true));
    }
    if !tb_meta.is_empty() {
        cell_meta.insert("turbobook".into(), Value::Object(tb_meta));
    }
    let source = split_lines(&cell.source);
    match cell.kind {
        CellKind::Code | CellKind::Sql => {
            let exec_count = cell.exec_count().map(Value::from).unwrap_or(Value::Null);
            let outputs: Vec<Value> = cell
                .outputs
                .iter()
                .map(|output| export_output(output, &exec_count))
                .collect();
            json!({
                "id": cell.id,
                "cell_type": "code",
                "execution_count": exec_count,
                "metadata": cell_meta,
                "source": source,
                "outputs": outputs,
            })
        }
        CellKind::Markdown => {
            let cell_type =
                if cell.meta.get("ipynb_cell_type").and_then(Value::as_str) == Some("raw") {
                    "raw"
                } else {
                    "markdown"
                };
            json!({
                "id": cell.id,
                "cell_type": cell_type,
                "metadata": cell_meta,
                "source": source,
            })
        }
    }
}

fn export_output(output: &Output, exec_count: &Value) -> Value {
    match output.kind.as_str() {
        "stream" | "stdout" | "stderr" => {
            let name = if output.kind == "stderr" || output.name.as_deref() == Some("stderr") {
                "stderr"
            } else {
                "stdout"
            };
            json!({
                "output_type": "stream",
                "name": name,
                "text": split_lines(output.text.as_deref().unwrap_or_default()),
            })
        }
        "error" => {
            let ename = output.ename.clone().unwrap_or_else(|| "Error".into());
            let evalue = output
                .evalue
                .clone()
                .or_else(|| output.text.clone())
                .unwrap_or_default();
            let traceback = if !output.traceback.is_empty() {
                output.traceback.clone()
            } else if let Some(text) = &output.text {
                vec![text.clone()]
            } else {
                Vec::new()
            };
            json!({
                "output_type": "error",
                "ename": ename,
                "evalue": evalue,
                "traceback": traceback,
            })
        }
        kind => {
            let mut data = Map::new();
            for (mime, value) in &output.data {
                let encoded = if mime == "image/png"
                    || (mime.starts_with("image/") && mime != "image/svg+xml")
                {
                    Value::String(value.clone())
                } else if mime == "text/plain" || mime.starts_with("text/") {
                    Value::Array(split_lines(value))
                } else if mime == "application/json" || mime.ends_with("+json") {
                    serde_json::from_str(value).unwrap_or_else(|_| Value::String(value.clone()))
                } else {
                    Value::String(value.clone())
                };
                data.insert(mime.clone(), encoded);
            }
            if !data.contains_key("text/plain")
                && let Some(text) = &output.text
            {
                data.insert("text/plain".into(), Value::Array(split_lines(text)));
            }
            if kind == "display_data" {
                json!({
                    "output_type": "display_data",
                    "data": data,
                    "metadata": {},
                })
            } else {
                json!({
                    "output_type": "execute_result",
                    "execution_count": exec_count,
                    "data": data,
                    "metadata": {},
                })
            }
        }
    }
}

fn join_multiline(value: &Value) -> Result<String> {
    match value {
        Value::Null => Ok(String::new()),
        Value::String(text) => Ok(text.clone()),
        Value::Array(lines) => {
            let mut out = String::new();
            for line in lines {
                let piece = line
                    .as_str()
                    .context("expected string element in multiline array")?;
                out.push_str(piece);
            }
            Ok(out)
        }
        _ => bail!("expected string or string array for multiline field"),
    }
}

fn split_lines(text: &str) -> Vec<Value> {
    if text.is_empty() {
        return Vec::new();
    }
    text.split_inclusive('\n')
        .map(|line| Value::String(line.to_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipynb_round_trip_preserves_cells_outputs_metadata_and_raw_cells() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("sample.ipynb");
        let tb = dir.path().join("sample.tb");
        let roundtrip = dir.path().join("roundtrip.ipynb");
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==";
        let doc = json!({
            "nbformat": 4,
            "nbformat_minor": 5,
            "metadata": {
                "kernelspec": {"display_name": "Custom Py", "language": "python", "name": "custom"},
                "authors": [{"name": "Alice"}]
            },
            "cells": [
                {
                    "id": "md-1",
                    "cell_type": "markdown",
                    "metadata": {"tags": ["intro"]},
                    "source": ["# Title\n", "Hello world"]
                },
                {
                    "id": "code-1",
                    "cell_type": "code",
                    "execution_count": 3,
                    "metadata": {},
                    "source": ["x = 1\n", "x + 41"],
                    "outputs": [
                        {"output_type": "stream", "name": "stdout", "text": ["hi\n"]},
                        {
                            "output_type": "execute_result",
                            "execution_count": 3,
                            "data": {
                                "text/plain": ["42"],
                                "image/png": format!("{png}\n")
                            },
                            "metadata": {}
                        },
                        {
                            "output_type": "display_data",
                            "data": {"text/plain": ["plot"]},
                            "metadata": {}
                        },
                        {
                            "output_type": "error",
                            "ename": "ValueError",
                            "evalue": "boom",
                            "traceback": ["Traceback...\n", "ValueError: boom\n"]
                        }
                    ]
                },
                {
                    "id": "code-1",
                    "cell_type": "raw",
                    "metadata": {},
                    "source": "raw content"
                }
            ]
        });
        fs::write(&input, serde_json::to_vec_pretty(&doc)?)?;

        let imported = import_ipynb(&input, Some(&tb), false)?;
        assert_eq!(imported.cells, 3);
        // Noclobber without --force
        assert!(import_ipynb(&input, Some(&tb), false).is_err());
        assert!(import_ipynb(&input, Some(&tb), true).is_ok());

        let (notebook, _) = storage::read_notebook(&tb)?;
        assert_eq!(notebook.cells[0].id, "md-1");
        assert_eq!(notebook.cells[0].kind, CellKind::Markdown);
        assert_eq!(notebook.cells[0].source, "# Title\nHello world");
        assert_eq!(notebook.cells[1].id, "code-1");
        assert_eq!(notebook.cells[1].kind, CellKind::Code);
        assert_eq!(notebook.cells[1].exec_count(), Some(3));
        assert_eq!(notebook.cells[1].outputs.len(), 4);
        assert_eq!(notebook.cells[1].outputs[1].data["image/png"], png);
        // Duplicate ID on raw cell must be replaced with a fresh unique ID
        assert_ne!(notebook.cells[2].id, "code-1");
        assert_eq!(notebook.cells[2].kind, CellKind::Markdown);
        assert_eq!(
            notebook.cells[2]
                .meta
                .get("ipynb_cell_type")
                .and_then(Value::as_str),
            Some("raw")
        );

        let exported = export_ipynb(&tb, Some(&roundtrip), false)?;
        assert_eq!(exported.cells, 3);
        assert!(export_ipynb(&tb, Some(&roundtrip), false).is_err());

        let out: Value = serde_json::from_slice(&fs::read(&roundtrip)?)?;
        assert_eq!(out["nbformat"], 4);
        assert_eq!(out["nbformat_minor"], 5);
        assert_eq!(out["metadata"]["kernelspec"]["name"], "custom");
        assert_eq!(out["metadata"]["authors"][0]["name"], "Alice");
        assert_eq!(out["cells"][0]["cell_type"], "markdown");
        assert_eq!(
            out["cells"][0]["source"],
            json!(["# Title\n", "Hello world"])
        );
        assert_eq!(out["cells"][1]["execution_count"], 3);
        assert_eq!(out["cells"][1]["outputs"][0]["output_type"], "stream");
        assert_eq!(
            out["cells"][1]["outputs"][1]["data"]["text/plain"],
            json!(["42"])
        );
        assert_eq!(out["cells"][1]["outputs"][1]["data"]["image/png"], png);
        assert_eq!(out["cells"][1]["outputs"][2]["output_type"], "display_data");
        assert_eq!(out["cells"][1]["outputs"][3]["ename"], "ValueError");
        assert_eq!(out["cells"][2]["cell_type"], "raw");
        Ok(())
    }

    #[test]
    fn ipynb_round_trips_json_mime_arrays_strings_objects_and_null() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("json-outputs.ipynb");
        let doc = json!({
            "nbformat": 4,
            "nbformat_minor": 5,
            "metadata": {},
            "cells": [
                {
                    "id": "j1",
                    "cell_type": "code",
                    "execution_count": 1,
                    "metadata": {},
                    "source": ["[1, 2, 3]"],
                    "outputs": [
                        {
                            "output_type": "display_data",
                            "data": {
                                "application/json": [1, 2, 3],
                                "application/vnd.custom+json": ["a", "b"],
                                "application/x-null+json": null,
                                "application/x-str+json": "hello"
                            },
                            "metadata": {}
                        }
                    ]
                }
            ]
        });
        fs::write(&path, serde_json::to_vec_pretty(&doc)?)?;
        let (nb, _) = storage::read_notebook(&path)?;
        let data = &nb.cells[0].outputs[0].data;
        assert_eq!(data["application/json"], "[1,2,3]");
        assert_eq!(data["application/vnd.custom+json"], "[\"a\",\"b\"]");
        assert_eq!(data["application/x-null+json"], "null");
        assert_eq!(data["application/x-str+json"], "\"hello\"");

        let reexported: Value = serde_json::from_str(&build_ipynb_string(&nb)?)?;
        let out_data = &reexported["cells"][0]["outputs"][0]["data"];
        assert_eq!(out_data["application/json"], json!([1, 2, 3]));
        assert_eq!(out_data["application/vnd.custom+json"], json!(["a", "b"]));
        assert_eq!(out_data["application/x-null+json"], Value::Null);
        assert_eq!(out_data["application/x-str+json"], json!("hello"));
        Ok(())
    }

    #[test]
    fn ipynb_round_trips_colab_metadata_accelerator_and_cell_view() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("colab_demo.ipynb");
        let doc = json!({
            "nbformat": 4,
            "nbformat_minor": 0,
            "metadata": {
                "colab": {"provenance": [], "gpuType": "T4"},
                "kernelspec": {"name": "python3", "display_name": "Python 3"},
                "accelerator": "GPU"
            },
            "cells": [
                {
                    "id": "form-1",
                    "cell_type": "code",
                    "execution_count": null,
                    "metadata": {
                        "cellView": "form",
                        "colab": {"base_uri": "https://localhost:8080/"}
                    },
                    "source": [
                        "#@title Params\n",
                        "epochs = 5 #@param {type:\"integer\"}\n"
                    ],
                    "outputs": []
                }
            ]
        });
        fs::write(&path, serde_json::to_vec_pretty(&doc)?)?;
        let (nb, _) = storage::read_notebook(&path)?;
        assert_eq!(nb.cells[0].cell_view().as_deref(), Some("form"));
        let view = nb.cells[0].view(1, None, false);
        assert_eq!(view.cell_view.as_deref(), Some("form"));

        let reexported: Value = serde_json::from_str(&build_ipynb_string(&nb)?)?;
        assert_eq!(reexported["metadata"]["accelerator"], "GPU");
        assert_eq!(reexported["metadata"]["colab"]["gpuType"], "T4");
        assert_eq!(reexported["cells"][0]["metadata"]["cellView"], "form");
        assert_eq!(
            reexported["cells"][0]["metadata"]["colab"]["base_uri"],
            "https://localhost:8080/"
        );
        Ok(())
    }

    #[test]
    fn ipynb_round_trips_result_revision_without_result_actor() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("authorless_stale.ipynb");

        let mut authorless_zero = StoredCell::new("x = 2  # edited after import".into());
        authorless_zero.id = "cell-authorless-zero".into();
        authorless_zero.set_source_revision(1);
        authorless_zero.set_result_revision(0);
        authorless_zero.outputs.push(Output {
            kind: "stream".into(),
            name: Some("stdout".into()),
            text: Some("1\n".into()),
            ..Default::default()
        });

        let mut authorless_rev = StoredCell::new("y = 10".into());
        authorless_rev.id = "cell-authorless-rev".into();
        authorless_rev.set_source_revision(5);
        authorless_rev.set_result_revision(3);

        let mut with_actor = StoredCell::new("z = 99".into());
        with_actor.id = "cell-with-actor".into();
        with_actor.set_source_revision(4);
        with_actor.record_result(
            4,
            &crate::protocol::Actor {
                id: "editor-1".into(),
                kind: crate::protocol::ActorKind::Mac,
            },
        );

        let nb = Notebook {
            cells: vec![authorless_zero, authorless_rev, with_actor],
            ..Notebook::default()
        };
        let exported = build_ipynb_string(&nb)?;
        let exported_json: Value = serde_json::from_str(&exported)?;
        assert_eq!(
            exported_json["cells"][0]["metadata"]["turbobook"]["result_revision"],
            json!(0)
        );
        assert!(
            exported_json["cells"][0]["metadata"]["turbobook"]
                .get("result_actor")
                .is_none()
        );
        assert_eq!(
            exported_json["cells"][1]["metadata"]["turbobook"]["result_revision"],
            json!(3)
        );
        assert_eq!(
            exported_json["cells"][2]["metadata"]["turbobook"]["result_revision"],
            json!(4)
        );
        assert_eq!(
            exported_json["cells"][2]["metadata"]["turbobook"]["result_actor"]["id"],
            json!("editor-1")
        );

        fs::write(&path, exported)?;
        let (reopened, _) = storage::read_notebook(&path)?;
        assert_eq!(reopened.cells[0].source_revision(), 1);
        assert_eq!(reopened.cells[0].result_revision(), Some(0));
        assert_eq!(reopened.cells[0].result_actor(), None);
        assert_eq!(reopened.cells[1].source_revision(), 5);
        assert_eq!(reopened.cells[1].result_revision(), Some(3));
        assert_eq!(reopened.cells[1].result_actor(), None);
        assert_eq!(reopened.cells[2].source_revision(), 4);
        assert_eq!(reopened.cells[2].result_revision(), Some(4));
        assert_eq!(
            reopened.cells[2].result_actor().map(|a| a.id),
            Some("editor-1".into())
        );
        Ok(())
    }
}
