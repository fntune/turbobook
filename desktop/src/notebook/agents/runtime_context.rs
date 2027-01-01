use super::*;

pub(super) const RUNTIME_SCHEMA_CONTEXT_URI: &str = "turbobook://context/runtime-schema";
const SCHEMA_CONTEXT_MAX_CHARS: usize = 2000;
const RUNTIME_VARS_MAX_ITEMS: usize = 40;
const RUNTIME_VARS_MAX_CHARS: usize = 2000;
const RUNTIME_VAR_MAX_COLUMNS: usize = 12;

pub(super) struct RuntimeVarsCache {
    pub(super) session: String,
    pub(super) generation: u64,
    pub(super) vars: Vec<VarInfo>,
}

#[derive(Default)]
pub(super) struct RuntimeContextState {
    pub(super) enabled: bool,
    pub(super) vars: Option<RuntimeVarsCache>,
    pub(super) fetched: Option<(String, u64)>,
    pub(super) loading: Option<(String, u64)>,
    pub(super) schema_connections: usize,
    pub(super) pending_thread_send: Option<u64>,
}

fn format_runtime_var_line(var: &VarInfo) -> String {
    let mut line = format!("- {}: {}", var.name, var.type_name);
    if let Some(shape) = var.shape.as_deref().filter(|s| !s.is_empty()) {
        line.push(' ');
        line.push_str(shape);
    }
    if !var.columns.is_empty() {
        let shown: Vec<String> = var
            .columns
            .iter()
            .take(RUNTIME_VAR_MAX_COLUMNS)
            .map(|(col, dtype)| format!("{col}: {dtype}"))
            .collect();
        line.push_str(" [");
        line.push_str(&shown.join(", "));
        if var.columns.len() > RUNTIME_VAR_MAX_COLUMNS {
            line.push_str(", ...");
        }
        line.push(']');
    }
    line
}

pub(super) fn format_runtime_and_schema_attachment(
    vars: &[VarInfo],
    schemas: &[(String, String)],
    session: Option<String>,
) -> Option<Attachment> {
    let mut sections = Vec::new();
    let has_vars = !vars.is_empty();
    let has_schemas = !schemas.is_empty();
    if !has_vars && !has_schemas {
        return None;
    }

    if has_vars {
        let mut lines = vec!["Runtime variables:".to_owned()];
        let mut used_chars = lines[0].chars().count();
        let mut shown = 0usize;
        for var in vars.iter().take(RUNTIME_VARS_MAX_ITEMS) {
            let line = format_runtime_var_line(var);
            let line_chars = line.chars().count() + 1;
            if shown > 0 && used_chars + line_chars > RUNTIME_VARS_MAX_CHARS {
                break;
            }
            used_chars += line_chars;
            lines.push(line);
            shown += 1;
        }
        if vars.len() > shown {
            lines.push(format!("- ... (+{} more)", vars.len() - shown));
        }
        sections.push(lines.join("\n"));
    }

    if has_schemas {
        let mut lines = vec!["SQL schemas:".to_owned()];
        for (conn, summary) in schemas {
            lines.push(format!("- @{conn}: {summary}"));
        }
        sections.push(lines.join("\n"));
    }

    let title = match (has_vars, has_schemas) {
        (true, true) => "Runtime + Schema",
        (true, false) => "Runtime variables",
        (false, true) => "SQL schema",
        (false, false) => unreachable!(),
    };

    Some(Attachment {
        uri: RUNTIME_SCHEMA_CONTEXT_URI.into(),
        title: title.into(),
        text: sections.join("\n\n"),
        session,
    })
}

impl Notebook {
    fn sql_schema_connection_order(&self) -> Vec<String> {
        let mut names = Vec::new();
        let mut push_unique = |name: &str| {
            let trimmed = name.trim();
            let resolved = if trimmed.is_empty() { "local" } else { trimmed };
            if !names.iter().any(|existing: &String| existing == resolved) {
                names.push(resolved.to_owned());
            }
        };

        let target_cell = self
            .agents
            .inline
            .as_ref()
            .map(|inline| inline.cell.as_str())
            .unwrap_or(self.active.as_str());
        if let Some(cell) = self.cell(target_cell)
            && cell.kind == CellKind::Sql
        {
            push_unique(cell.sql_connection.as_deref().unwrap_or("local"));
        }

        if let Some(state) = &self.state {
            for cell in &state.cells {
                if cell.kind == CellKind::Sql {
                    push_unique(cell.sql_connection.as_deref().unwrap_or("local"));
                }
            }
        }

        if let Ok(connections) = turbobook::connections::load_connections(None) {
            for conn in connections {
                push_unique(&conn.name);
            }
        }
        push_unique("local");
        names
    }

    fn collect_sql_schema_summaries(&self) -> Vec<(String, String)> {
        let mut remaining = SCHEMA_CONTEXT_MAX_CHARS;
        let mut summaries = Vec::new();
        for name in self.sql_schema_connection_order() {
            if remaining == 0 {
                break;
            }
            let Ok(Some(cache)) = turbobook::connections::SchemaCache::load(&name) else {
                continue;
            };
            if cache.tables.is_empty() {
                continue;
            }
            let summary = cache.format_for_ai_context(remaining);
            if summary.is_empty() {
                continue;
            }
            remaining = remaining.saturating_sub(summary.chars().count());
            summaries.push((name, summary));
        }
        summaries
    }

    pub(crate) fn runtime_and_schema_context(&self, _cx: &App) -> Option<Attachment> {
        let session = self.state.as_ref().map(|state| state.id.clone());
        let vars = self
            .agents
            .runtime_context
            .vars
            .as_ref()
            .filter(|cache| session.as_deref() == Some(cache.session.as_str()))
            .map(|cache| cache.vars.as_slice())
            .unwrap_or(&[]);
        let schemas = self.collect_sql_schema_summaries();
        format_runtime_and_schema_attachment(vars, &schemas, session)
    }

    pub(super) fn needs_runtime_vars_refresh(&self) -> bool {
        if !self.connected() {
            return false;
        }
        let Some(state) = self.state.as_ref() else {
            return false;
        };
        if self
            .agents
            .runtime_context
            .vars
            .as_ref()
            .is_some_and(|cache| {
                cache.session == state.id && cache.generation == state.vars_generation
            })
        {
            return false;
        }
        let key = (state.id.clone(), state.vars_generation);
        self.agents.runtime_context.fetched.as_ref() != Some(&key)
            && self.agents.runtime_context.loading.as_ref() != Some(&key)
    }

    pub(super) fn refresh_runtime_context(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.agents.runtime_context.schema_connections = self.collect_sql_schema_summaries().len();
        if !self.needs_runtime_vars_refresh() {
            return;
        }
        self.fetch_runtime_vars_then(Box::new(|_, _, _| {}), window, cx);
    }

    pub(super) fn fetch_runtime_vars_then(
        &mut self,
        finish: Action,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = self.state.as_ref() else {
            return;
        };
        if !self.connected() {
            return;
        }
        let session = state.id.clone();
        let vars_generation = state.vars_generation;
        let key = (session.clone(), vars_generation);
        self.agents.runtime_context.loading = Some(key.clone());
        self.request_remote(
            |client| request(&client, Request::Variables),
            move |this, result, window, cx| {
                if this.agents.runtime_context.loading.as_ref() == Some(&key) {
                    this.agents.runtime_context.loading = None;
                }
                if this.state.as_ref().map(|s| s.id.as_str()) == Some(session.as_str()) {
                    this.agents.runtime_context.fetched = Some(key);
                    if let Ok(Reply::Variables(vars)) = result {
                        this.agents.runtime_context.vars = Some(RuntimeVarsCache {
                            session,
                            generation: vars_generation,
                            vars,
                        });
                    }
                }
                finish(this, window, cx);
                if let Some(detail) = &this.agents.detail {
                    detail.update(cx, |_, cx| cx.notify());
                }
                cx.notify();
            },
            window,
            cx,
        );
    }

    pub(super) fn toggle_runtime_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.agents.runtime_context.enabled = !self.agents.runtime_context.enabled;
        if self.agents.runtime_context.enabled {
            self.refresh_runtime_context(window, cx);
        }
        if let Some(detail) = &self.agents.detail {
            detail.update(cx, |_, cx| cx.notify());
        }
        cx.notify();
    }

    pub(super) fn runtime_context_counts(&self) -> (usize, usize) {
        let session = self.state.as_ref().map(|state| state.id.as_str());
        let var_count = self
            .agents
            .runtime_context
            .vars
            .as_ref()
            .filter(|cache| session == Some(cache.session.as_str()))
            .map_or(0, |cache| cache.vars.len());
        (var_count, self.agents.runtime_context.schema_connections)
    }
}
