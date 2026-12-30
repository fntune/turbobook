//! Parser and lossless source rewriter for Google Colab `#@title` and `#@param` form cells.
//!
//! Supports the full Colab form specification:
//! - `#@title <Heading>` with optional `{ run: "auto", display-mode: "form" | "code" | "both" }`
//! - `#@param {type:"string"}` (+ optional `placeholder`)
//! - `#@param {type:"integer"}`
//! - `#@param {type:"number"}`
//! - `#@param {type:"boolean"}`
//! - `#@param {type:"slider", min:0, max:100, step:1}`
//! - `#@param {type:"date"}`
//! - `#@param {type:"raw"}`
//! - `#@param ["opt1", "opt2"]` (+ optional `{allow-input: true}`)

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FormDisplayMode {
    #[default]
    Both,
    Form,
    Code,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ColabParamKind {
    String {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        placeholder: Option<String>,
    },
    Integer,
    Number,
    Boolean,
    Slider {
        min: f64,
        max: f64,
        step: f64,
    },
    Date,
    Raw,
    Dropdown {
        options: Vec<String>,
        allow_input: bool,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ColabParam {
    pub name: String,
    pub line_index: usize,
    pub value: String,
    pub kind: ColabParamKind,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct ColabForm {
    pub title: Option<String>,
    pub run_auto: bool,
    pub display_mode: FormDisplayMode,
    pub params: Vec<ColabParam>,
}

impl ColabForm {
    pub fn is_empty(&self) -> bool {
        self.title.is_none() && self.params.is_empty()
    }
}

/// Parse a Python cell's source for Google Colab `#@title` and `#@param` form definitions.
///
/// `metadata_cell_view` should be `Some("form")` when `.ipynb` cell metadata has
/// `"cellView": "form"`.
pub fn parse_colab_form(source: &str, metadata_cell_view: Option<&str>) -> Option<ColabForm> {
    let mut form = ColabForm {
        display_mode: match metadata_cell_view {
            Some("form") => FormDisplayMode::Form,
            Some("code") => FormDisplayMode::Code,
            _ => FormDisplayMode::Both,
        },
        ..Default::default()
    };

    for (line_index, raw_line) in source.lines().enumerate() {
        let trimmed = raw_line.trim();
        if let Some(rest) = strip_directive(trimmed, "title") {
            let (title_text, opts) = split_trailing_braces(rest);
            let title_clean = title_text.trim();
            if !title_clean.is_empty() {
                form.title = Some(title_clean.to_owned());
            }
            if let Some(opts) = opts {
                apply_header_options(&mut form, opts);
            }
            continue;
        }
        if let Some(rest) = strip_directive(trimmed, "markdown") {
            if form.title.is_none() && !rest.trim().is_empty() {
                form.title = Some(rest.trim().to_owned());
            }
            continue;
        }
        if let Some(rest) = strip_directive(trimmed, "param") {
            // Standalone `# @param {cellView: "form"}` header directive without assignment.
            if let Some(opts) = rest
                .trim()
                .strip_prefix('{')
                .and_then(|s| s.strip_suffix('}'))
            {
                apply_header_options(&mut form, opts);
            }
            continue;
        }

        if let Some(param) = parse_param_line(raw_line, line_index) {
            form.params.push(param);
        }
    }

    if form.is_empty() { None } else { Some(form) }
}

/// Rewrite the value of a `#@param` variable on its line while preserving indentation,
/// assignment formatting, and the exact trailing `#@param ...` comment.
pub fn rewrite_colab_param(
    source: &str,
    param_name: &str,
    new_value: &str,
    kind: &ColabParamKind,
) -> Option<String> {
    let mut changed = false;
    let has_trailing_nl = source.ends_with('\n');
    let mut out_lines: Vec<String> = Vec::new();

    for raw_line in source.lines() {
        if !changed
            && let Some(param) = parse_param_line(raw_line, 0)
            && param.name == param_name
            && let Some(rewritten) = rewrite_line_rhs(raw_line, new_value, kind)
        {
            out_lines.push(rewritten);
            changed = true;
            continue;
        }
        out_lines.push(raw_line.to_owned());
    }

    if !changed {
        return None;
    }
    let mut result = out_lines.join("\n");
    if has_trailing_nl {
        result.push('\n');
    }
    Some(result)
}

fn rewrite_line_rhs(line: &str, new_value: &str, kind: &ColabParamKind) -> Option<String> {
    let comment_pos = find_param_comment_start(line)?;
    let code_part = &line[..comment_pos];
    let comment_part = &line[comment_pos..];
    let eq_pos = code_part.find('=')?;
    let lhs_and_eq = &code_part[..=eq_pos];
    let after_eq = &code_part[eq_pos + 1..];
    let leading_ws_len = after_eq.len() - after_eq.trim_start().len();
    let leading_ws = &after_eq[..leading_ws_len];
    let trailing_ws_len = after_eq.len() - after_eq.trim_end().len();
    let trailing_ws = if trailing_ws_len > 0 {
        &after_eq[after_eq.len() - trailing_ws_len..]
    } else {
        " "
    };

    let formatted = format_python_value(new_value, kind, after_eq.trim())?;
    Some(format!(
        "{lhs_and_eq}{leading_ws}{formatted}{trailing_ws}{comment_part}"
    ))
}

fn format_python_value(value: &str, kind: &ColabParamKind, existing_rhs: &str) -> Option<String> {
    match kind {
        ColabParamKind::String { .. } | ColabParamKind::Date => {
            let quote = if existing_rhs.starts_with('\'') && existing_rhs.ends_with('\'') {
                '\''
            } else {
                '"'
            };
            Some(quote_python_string(value, quote))
        }
        ColabParamKind::Boolean => {
            let low = value.trim().to_ascii_lowercase();
            Some(if matches!(low.as_str(), "true" | "1" | "yes" | "on") {
                "True".to_owned()
            } else {
                "False".to_owned()
            })
        }
        ColabParamKind::Integer => value.trim().parse::<i64>().ok().map(|n| n.to_string()),
        ColabParamKind::Number | ColabParamKind::Slider { .. } => {
            let trimmed = value.trim();
            trimmed
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .map(|_| trimmed.to_owned())
        }
        ColabParamKind::Raw => {
            let trimmed = value.trim();
            Some(if trimmed.is_empty() {
                "None".to_owned()
            } else {
                trimmed.to_owned()
            })
        }
        ColabParamKind::Dropdown { options, .. } => {
            let trimmed = value.trim();
            // Keep numeric/boolean literals unquoted if existing RHS was non-string
            // and the new value parses as a finite literal.
            let existing_is_quoted = (existing_rhs.starts_with('"') && existing_rhs.ends_with('"'))
                || (existing_rhs.starts_with('\'') && existing_rhs.ends_with('\''));
            if !existing_is_quoted {
                if let Ok(parsed) = trimmed.parse::<f64>() {
                    if !parsed.is_finite() {
                        if options.iter().any(|opt| opt == trimmed) {
                            return Some(quote_python_string(value, '"'));
                        }
                        return None;
                    }
                    return Some(trimmed.to_owned());
                }
                if trimmed.parse::<i64>().is_ok() || matches!(trimmed, "True" | "False" | "None") {
                    return Some(trimmed.to_owned());
                }
            }
            let quote = if existing_rhs.starts_with('\'') && existing_rhs.ends_with('\'') {
                '\''
            } else {
                '"'
            };
            Some(quote_python_string(value, quote))
        }
    }
}

fn quote_python_string(s: &str, quote: char) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(quote);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn strip_directive<'a>(trimmed: &'a str, name: &str) -> Option<&'a str> {
    let after_hash = trimmed.strip_prefix('#')?.trim_start();
    let after_at = after_hash.strip_prefix('@')?;
    let rest = after_at.strip_prefix(name)?;
    if rest.is_empty() || rest.starts_with(char::is_whitespace) || rest.starts_with('{') {
        Some(rest.trim_start())
    } else {
        None
    }
}

fn split_trailing_braces(text: &str) -> (&str, Option<&str>) {
    let trimmed = text.trim_end();
    if let Some(without_end) = trimmed.strip_suffix('}')
        && let Some(open) = without_end.rfind('{')
    {
        return (&without_end[..open], Some(&without_end[open + 1..]));
    }
    (trimmed, None)
}

fn apply_header_options(form: &mut ColabForm, opts: &str) {
    let props = parse_loose_props(opts);
    for (k, v) in props {
        match k.as_str() {
            "run" if v.eq_ignore_ascii_case("auto") => form.run_auto = true,
            "display-mode" | "cellView" | "cellview" => match v.to_ascii_lowercase().as_str() {
                "form" => form.display_mode = FormDisplayMode::Form,
                "code" => form.display_mode = FormDisplayMode::Code,
                "both" => form.display_mode = FormDisplayMode::Both,
                _ => {}
            },
            _ => {}
        }
    }
}

fn find_param_comment_start(line: &str) -> Option<usize> {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if (in_single || in_double) && ch == '\\' {
            escaped = true;
            continue;
        }
        if !in_double && ch == '\'' {
            in_single = !in_single;
            continue;
        }
        if !in_single && ch == '"' {
            in_double = !in_double;
            continue;
        }
        if !in_single && !in_double && ch == '#' {
            let tail = &line[idx..];
            if strip_directive(tail, "param").is_some() {
                return Some(idx);
            }
        }
    }
    None
}

fn parse_param_line(line: &str, line_index: usize) -> Option<ColabParam> {
    let comment_pos = find_param_comment_start(line)?;
    let code_part = line[..comment_pos].trim();
    let param_spec = strip_directive(line[comment_pos..].trim(), "param")?;
    let eq_pos = code_part.find('=')?;
    // Ignore comparisons like `==`, `!=`, `<=`, `>=`.
    if code_part.as_bytes().get(eq_pos + 1) == Some(&b'=') {
        return None;
    }
    let lhs = code_part[..eq_pos].trim();
    // Strip optional Python type annotation (`x: int = 5`).
    let name = lhs.split(':').next()?.trim();
    if name.is_empty()
        || !name.chars().enumerate().all(|(i, c)| {
            (i == 0 && (c.is_alphabetic() || c == '_'))
                || (i > 0 && (c.is_alphanumeric() || c == '_'))
        })
    {
        return None;
    }
    let rhs = code_part[eq_pos + 1..].trim();
    let kind = parse_param_spec(param_spec, rhs)?;
    let value = unquote_python_value(rhs, &kind);

    Some(ColabParam {
        name: name.to_owned(),
        line_index,
        value,
        kind,
    })
}

fn parse_param_spec(spec: &str, rhs: &str) -> Option<ColabParamKind> {
    let spec = spec.trim();
    if spec.starts_with('[') {
        let close = find_matching_bracket(spec)?;
        let list_inner = &spec[1..close];
        let options = parse_option_list(list_inner);
        let tail = spec[close + 1..].trim();
        let mut allow_input = false;
        if let Some(opts) = tail.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
            for (k, v) in parse_loose_props(opts) {
                if k == "allow-input" && v.eq_ignore_ascii_case("true") {
                    allow_input = true;
                }
            }
        }
        return Some(ColabParamKind::Dropdown {
            options,
            allow_input,
        });
    }

    if let Some(inner) = spec.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        let props = parse_loose_props(inner);
        let ty = props
            .iter()
            .find(|(k, _)| k == "type")
            .map(|(_, v)| v.to_ascii_lowercase());
        return match ty.as_deref() {
            Some("string") => {
                let placeholder = props
                    .iter()
                    .find(|(k, _)| k == "placeholder")
                    .map(|(_, v)| v.clone());
                Some(ColabParamKind::String { placeholder })
            }
            Some("integer") => Some(ColabParamKind::Integer),
            Some("number") => Some(ColabParamKind::Number),
            Some("boolean") => Some(ColabParamKind::Boolean),
            Some("date") => Some(ColabParamKind::Date),
            Some("raw") => Some(ColabParamKind::Raw),
            Some("slider") => {
                let min = props
                    .iter()
                    .find(|(k, _)| k == "min")
                    .and_then(|(_, v)| v.parse::<f64>().ok())
                    .unwrap_or(0.0);
                let max = props
                    .iter()
                    .find(|(k, _)| k == "max")
                    .and_then(|(_, v)| v.parse::<f64>().ok())
                    .unwrap_or(100.0);
                let step = props
                    .iter()
                    .find(|(k, _)| k == "step")
                    .and_then(|(_, v)| v.parse::<f64>().ok())
                    .filter(|s| *s > 0.0)
                    .unwrap_or(1.0);
                Some(ColabParamKind::Slider { min, max, step })
            }
            _ => None,
        };
    }

    // Bare `#@param` infers type from the Python RHS literal.
    if spec.is_empty() {
        if matches!(rhs, "True" | "False") {
            return Some(ColabParamKind::Boolean);
        }
        if rhs.parse::<i64>().is_ok() {
            return Some(ColabParamKind::Integer);
        }
        if rhs.parse::<f64>().is_ok() {
            return Some(ColabParamKind::Number);
        }
        if (rhs.starts_with('"') && rhs.ends_with('"'))
            || (rhs.starts_with('\'') && rhs.ends_with('\''))
        {
            return Some(ColabParamKind::String { placeholder: None });
        }
        return Some(ColabParamKind::Raw);
    }

    None
}

fn find_matching_bracket(s: &str) -> Option<usize> {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut depth = 0usize;
    for (idx, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if (in_single || in_double) && ch == '\\' {
            escaped = true;
            continue;
        }
        if !in_double && ch == '\'' {
            in_single = !in_single;
            continue;
        }
        if !in_single && ch == '"' {
            in_double = !in_double;
            continue;
        }
        if !in_single && !in_double {
            if ch == '[' {
                depth += 1;
            } else if ch == ']' {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(idx);
                }
            }
        }
    }
    None
}

fn parse_option_list(inner: &str) -> Vec<String> {
    split_top_level(inner, ',')
        .into_iter()
        .map(|item| unquote_loose(item.trim()))
        .filter(|s| !s.is_empty())
        .collect()
}

fn parse_loose_props(inner: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for entry in split_top_level(inner, ',') {
        let Some((k, v)) = entry.split_once(':') else {
            continue;
        };
        let key = unquote_loose(k.trim());
        let val = unquote_loose(v.trim());
        if !key.is_empty() {
            out.push((key, val));
        }
    }
    out
}

fn split_top_level(s: &str, delim: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut start = 0usize;
    for (idx, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if (in_single || in_double) && ch == '\\' {
            escaped = true;
            continue;
        }
        if !in_double && ch == '\'' {
            in_single = !in_single;
            continue;
        }
        if !in_single && ch == '"' {
            in_double = !in_double;
            continue;
        }
        if !in_single && !in_double && ch == delim {
            parts.push(&s[start..idx]);
            start = idx + ch.len_utf8();
        }
    }
    parts.push(&s[start..]);
    parts
}

fn unquote_loose(s: &str) -> String {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        let inner = &s[1..s.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\'
                && let Some(next) = chars.next()
            {
                match next {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    '\'' => out.push('\''),
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
            } else {
                out.push(ch);
            }
        }
        return out;
    }
    s.to_owned()
}

fn unquote_python_value(rhs: &str, kind: &ColabParamKind) -> String {
    match kind {
        ColabParamKind::Raw => rhs.to_owned(),
        _ => unquote_loose(rhs),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_colab_param_types_title_and_options() {
        let src = r#"#@title Model Training Configuration { run: "auto", display-mode: "form" }
model = "ResNet"  # @param ["ResNet", "MobileNet", "EfficientNet"] {allow-input: true}
prompt = "Hello \"world\""  #@param {type:"string", placeholder:"Enter prompt"}
epochs: int = 10  #@param {type:"integer"}
lr = 0.001  #@param {type:"number"}
batch = 32  #@param {type:"slider", min:8, max:128, step:8}
use_gpu = True  #@param {type:"boolean"}
start_date = '2026-12-05'  #@param {type:"date"}
extra = {"a": 1}  #@param {type:"raw"}
"#;
        let form = parse_colab_form(src, None).expect("form parsed");
        assert_eq!(form.title.as_deref(), Some("Model Training Configuration"));
        assert!(form.run_auto);
        assert_eq!(form.display_mode, FormDisplayMode::Form);
        assert_eq!(form.params.len(), 8);

        assert_eq!(form.params[0].name, "model");
        assert_eq!(form.params[0].value, "ResNet");
        assert_eq!(
            form.params[0].kind,
            ColabParamKind::Dropdown {
                options: vec!["ResNet".into(), "MobileNet".into(), "EfficientNet".into()],
                allow_input: true,
            }
        );

        assert_eq!(form.params[1].name, "prompt");
        assert_eq!(form.params[1].value, "Hello \"world\"");
        assert_eq!(
            form.params[1].kind,
            ColabParamKind::String {
                placeholder: Some("Enter prompt".into())
            }
        );

        assert_eq!(form.params[2].kind, ColabParamKind::Integer);
        assert_eq!(form.params[2].value, "10");
        assert_eq!(form.params[3].kind, ColabParamKind::Number);
        assert_eq!(form.params[3].value, "0.001");
        assert_eq!(
            form.params[4].kind,
            ColabParamKind::Slider {
                min: 8.0,
                max: 128.0,
                step: 8.0
            }
        );
        assert_eq!(form.params[5].kind, ColabParamKind::Boolean);
        assert_eq!(form.params[5].value, "True");
        assert_eq!(form.params[6].kind, ColabParamKind::Date);
        assert_eq!(form.params[6].value, "2026-12-05");
        assert_eq!(form.params[7].kind, ColabParamKind::Raw);
        assert_eq!(form.params[7].value, "{\"a\": 1}");
    }

    #[test]
    fn rewrites_param_values_losslessly_preserving_quotes_and_comments() {
        let src = "#@title Config\nname = 'Alice'  #@param {type:\"string\"}\ncount = 5  #@param {type:\"integer\"}\nflag = True  #@param {type:\"boolean\"}\nchoice = \"A\"  #@param [\"A\", \"B\"]\n";

        let s1 = rewrite_colab_param(
            src,
            "name",
            "Bob's \"Lab\"",
            &ColabParamKind::String { placeholder: None },
        )
        .unwrap();
        assert!(s1.contains("name = 'Bob\\'s \"Lab\"'  #@param {type:\"string\"}"));

        let s2 = rewrite_colab_param(&s1, "count", "42", &ColabParamKind::Integer).unwrap();
        assert!(s2.contains("count = 42  #@param {type:\"integer\"}"));

        let s3 = rewrite_colab_param(&s2, "flag", "false", &ColabParamKind::Boolean).unwrap();
        assert!(s3.contains("flag = False  #@param {type:\"boolean\"}"));

        let s4 = rewrite_colab_param(
            &s3,
            "choice",
            "B",
            &ColabParamKind::Dropdown {
                options: vec!["A".into(), "B".into()],
                allow_input: false,
            },
        )
        .unwrap();
        assert!(s4.contains("choice = \"B\"  #@param [\"A\", \"B\"]"));
        assert!(s4.ends_with('\n'));
    }

    #[test]
    fn ignores_hash_inside_strings_and_plain_code_cells() {
        let plain = "x = \"#@param {type:'string'}\"\nif x == 'a':\n    pass\n";
        assert!(parse_colab_form(plain, None).is_none());
    }

    #[test]
    fn rejects_non_finite_and_invalid_numeric_param_rewrites() {
        let src = concat!(
            "lr = 0.01  #@param {type:\"number\"}\n",
            "batch = 32  #@param {type:\"slider\", min:1, max:128, step:1}\n",
            "epochs = 5  #@param {type:\"integer\"}\n",
            "scale = 1.0  #@param [1.0, 2.0] {allow-input: true}\n",
            "mode = \"inf\"  #@param [\"inf\", \"finite\"]\n",
        );
        for bad in ["inf", "-inf", "+inf", "Infinity", "NaN", "nan", "not_a_num"] {
            assert_eq!(
                rewrite_colab_param(src, "lr", bad, &ColabParamKind::Number),
                None,
                "Number should reject {bad}"
            );
            assert_eq!(
                rewrite_colab_param(
                    src,
                    "batch",
                    bad,
                    &ColabParamKind::Slider {
                        min: 1.0,
                        max: 128.0,
                        step: 1.0,
                    },
                ),
                None,
                "Slider should reject {bad}"
            );
            assert_eq!(
                rewrite_colab_param(src, "epochs", bad, &ColabParamKind::Integer),
                None,
                "Integer should reject {bad}"
            );
        }
        let numeric_dd = ColabParamKind::Dropdown {
            options: vec!["1.0".into(), "2.0".into()],
            allow_input: true,
        };
        for bad in ["inf", "-inf", "NaN"] {
            assert_eq!(
                rewrite_colab_param(src, "scale", bad, &numeric_dd),
                None,
                "Numeric dropdown should reject {bad}"
            );
        }
        assert!(
            rewrite_colab_param(src, "scale", "2.5", &numeric_dd)
                .unwrap()
                .contains("scale = 2.5  #@param")
        );
        // Quoted string dropdowns still allow literal option text like "inf".
        let string_dd = ColabParamKind::Dropdown {
            options: vec!["inf".into(), "finite".into()],
            allow_input: false,
        };
        assert!(
            rewrite_colab_param(src, "mode", "inf", &string_dd)
                .unwrap()
                .contains("mode = \"inf\"  #@param")
        );
    }
}
