use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use gpui_kit::{
    AnyElement, AppContext as _, Context, ElementId, FontWeight, InteractiveElement as _,
    IntoElement, MouseButton, ParentElement as _, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window,
    assets::IconName,
    component::{
        ActiveTheme as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::{Input, InputEvent, InputState},
        tooltip::Tooltip,
    },
    div, px,
};
use turbobook::{
    connections::{
        ConnectionConfig, SchemaCache, TableSchema, default_local_connection, load_connections,
    },
    protocol::{CellKind, CellSubmission, Reply, Request},
};

use crate::{appearance::Colors, connection::request, notebook::Notebook};

#[derive(Default)]
pub(crate) struct SchemaPanelState {
    pub connections: Vec<ConnectionConfig>,
    pub schemas: HashMap<String, SchemaCache>,
    pub expanded_connections: HashSet<String>,
    pub expanded_tables: HashSet<(String, String)>,
    pub filter: Option<gpui_kit::Entity<InputState>>,
    pub loaded: bool,
    pub loading: bool,
    pub error: Option<String>,
    filter_sub: Option<Subscription>,
}

pub(crate) fn load_connections_and_schemas(
    connections_path: Option<&Path>,
    cache_dir: Option<&Path>,
) -> (
    Vec<ConnectionConfig>,
    HashMap<String, SchemaCache>,
    Option<String>,
) {
    let mut error = None;
    let mut conns = match load_connections(connections_path) {
        Ok(list) => list,
        Err(err) => {
            error = Some(format!("{err:#}"));
            Vec::new()
        }
    };
    if !conns.iter().any(|c| c.name == "local") {
        conns.insert(0, default_local_connection());
    }
    let mut schemas = HashMap::new();
    for conn in &conns {
        let loaded = match cache_dir {
            Some(dir) => SchemaCache::load_from(&SchemaCache::cache_path_in(dir, &conn.name)),
            None => SchemaCache::load(&conn.name),
        };
        if let Ok(Some(cache)) = loaded {
            schemas.insert(conn.name.clone(), cache);
        }
    }
    (conns, schemas, error)
}

pub(crate) fn filter_tables<'a>(tables: &'a [TableSchema], query: &str) -> Vec<&'a TableSchema> {
    let needle = query.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return tables.iter().collect();
    }
    tables
        .iter()
        .filter(|table| {
            table.name.to_ascii_lowercase().contains(&needle)
                || table.columns.iter().any(|col| {
                    col.name.to_ascii_lowercase().contains(&needle)
                        || col.dtype.to_ascii_lowercase().contains(&needle)
                })
        })
        .collect()
}

fn parse_sql_identifier_segments(table: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let chars: Vec<char> = table.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        if chars[i] == '"' {
            let mut seg = String::new();
            let mut j = i + 1;
            let mut closed = false;
            while j < chars.len() {
                if chars[j] == '"' {
                    if j + 1 < chars.len() && chars[j + 1] == '"' {
                        seg.push('"');
                        j += 2;
                    } else {
                        closed = true;
                        j += 1;
                        break;
                    }
                } else {
                    seg.push(chars[j]);
                    j += 1;
                }
            }
            if closed && (j == chars.len() || chars[j] == '.') {
                segments.push(seg);
                if j == chars.len() {
                    break;
                }
                i = j + 1;
                if i == chars.len() {
                    segments.push(String::new());
                }
                continue;
            }
        }
        let mut seg = String::new();
        while i < chars.len() && chars[i] != '.' {
            seg.push(chars[i]);
            i += 1;
        }
        segments.push(seg);
        if i < chars.len() && chars[i] == '.' {
            i += 1;
            if i == chars.len() {
                segments.push(String::new());
            }
        }
    }

    segments
}

pub(crate) fn preview_sql_for_table(table: &str) -> String {
    let segments = parse_sql_identifier_segments(table);
    if segments.is_empty() {
        return "SELECT * FROM \"\" LIMIT 50".into();
    }
    let quoted: Vec<String> = segments
        .into_iter()
        .map(|seg| format!("\"{}\"", seg.replace('"', "\"\"")))
        .collect();
    format!("SELECT * FROM {} LIMIT 50", quoted.join("."))
}

impl Notebook {
    fn ensure_schema_loaded(
        &mut self,
        introspect_after: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.schema_panel.loading && !introspect_after {
            return;
        }
        self.schema_panel.loading = true;
        let bg = cx.background_spawn(async move { load_connections_and_schemas(None, None) });
        cx.spawn_in(window, async move |weak, cx| {
            let (conns, schemas, error) = bg.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                this.schema_panel.loading = false;
                if this.schema_panel.expanded_connections.is_empty()
                    && let Some(first) = conns.first()
                {
                    this.schema_panel
                        .expanded_connections
                        .insert(first.name.clone());
                }
                this.schema_panel.connections = conns;
                this.schema_panel.schemas = schemas;
                this.schema_panel.error = error;
                this.schema_panel.loaded = true;
                if introspect_after && this.connected() {
                    let targets: Vec<String> = this
                        .schema_panel
                        .connections
                        .iter()
                        .filter(|c| this.schema_panel.expanded_connections.contains(&c.name))
                        .map(|c| c.name.clone())
                        .collect();
                    for conn_name in targets {
                        let req_conn = conn_name.clone();
                        this.request_remote(
                            move |client| {
                                request(
                                    &client,
                                    Request::IntrospectSchema {
                                        connection: req_conn,
                                        refresh: true,
                                    },
                                )
                            },
                            move |this, result, _, cx| {
                                match result {
                                    Ok(Reply::Schema(cache)) => {
                                        this.schema_panel.schemas.insert(conn_name, cache);
                                        this.schema_panel.error = None;
                                    }
                                    Ok(_) => {
                                        this.schema_panel.error =
                                            Some("Unexpected reply introspecting schema.".into());
                                    }
                                    Err(err) => {
                                        this.schema_panel.error = Some(format!("{err:#}"));
                                    }
                                }
                                cx.notify();
                            },
                            window,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn refresh_schema_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_schema_loaded(true, window, cx);
        cx.notify();
    }

    pub(crate) fn available_sql_connections(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<String> {
        if !self.schema_panel.loaded && !self.schema_panel.loading {
            self.ensure_schema_loaded(false, window, cx);
        }
        if self.schema_panel.connections.is_empty() {
            vec!["local".into()]
        } else {
            self.schema_panel
                .connections
                .iter()
                .map(|c| c.name.clone())
                .collect()
        }
    }

    pub(crate) fn insert_sql_preview_cell(
        &mut self,
        connection: String,
        table: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let sql = preview_sql_for_table(&table);
        let index = self.positions_index_after_active();
        if !self.connected() {
            self.message = Some("Reconnect before inserting a SQL cell.".into());
            cx.notify();
            return;
        }
        self.add_sql_cell_with_source(index, sql, Some(connection), None, window, cx);
    }

    pub(crate) fn render_schema_panel(
        &mut self,
        colors: Colors,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if !self.schema_panel.loaded && !self.schema_panel.loading {
            self.ensure_schema_loaded(false, window, cx);
        }
        if self.schema_panel.filter.is_none() {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder("Filter tables…"));
            let sub = cx.subscribe_in(&input, window, |_, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            });
            self.schema_panel.filter = Some(input);
            self.schema_panel.filter_sub = Some(sub);
        }

        let filter_input = self.schema_panel.filter.as_ref().unwrap().clone();
        let query = filter_input.read(cx).value().to_string();
        let mono = cx.theme().mono_font_family.clone();

        let toolbar = div()
            .flex()
            .items_center()
            .gap(px(6.))
            .px_2()
            .py(px(6.))
            .border_b_1()
            .border_color(colors.hairline())
            .flex_shrink_0()
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&filter_input)
                        .small()
                        .bg(colors.surface)
                        .aria_label("Filter tables and columns"),
                ),
            )
            .child(
                Button::new("refresh-schemas")
                    .small()
                    .ghost()
                    .icon(IconName::RefreshCw)
                    .tooltip("Reload connections & schemas")
                    .accessibility_label("Reload connections & schemas")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.refresh_schema_panel(window, cx);
                    })),
            );

        let mut tree = div()
            .id("schema-panel-tree")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col();

        if let Some(err) = &self.schema_panel.error {
            tree = tree.child(
                div()
                    .px_2()
                    .py_1()
                    .border_b_1()
                    .border_color(colors.danger.opacity(0.25))
                    .bg(colors.danger.opacity(0.06))
                    .text_xs()
                    .text_color(colors.danger)
                    .child(err.clone()),
            );
        }

        if self.schema_panel.loading && !self.schema_panel.loaded {
            tree = tree.child(
                div()
                    .p_3()
                    .text_xs()
                    .text_color(colors.muted)
                    .child("Loading connections…"),
            );
        }

        let connections = self.schema_panel.connections.clone();
        for conn in connections {
            let conn_name = conn.name.clone();
            let expanded = self.schema_panel.expanded_connections.contains(&conn_name);
            let cached_tables = self
                .schema_panel
                .schemas
                .get(&conn_name)
                .map(|cache| cache.tables.as_slice())
                .unwrap_or(&[]);
            let tables: Vec<TableSchema> = filter_tables(cached_tables, &query)
                .into_iter()
                .cloned()
                .collect();
            let toggle_conn = conn_name.clone();
            let count_badge = if cached_tables.is_empty() {
                "0".to_owned()
            } else {
                tables.len().to_string()
            };

            tree = tree.child(
                div()
                    .id((
                        ElementId::from("schema-conn"),
                        SharedString::from(conn_name.clone()),
                    ))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .h(px(28.))
                    .px_2()
                    .border_b_1()
                    .border_color(colors.hairline())
                    .bg(colors.ink(0.03))
                    .cursor_pointer()
                    .hover(|s| s.bg(colors.ink(0.06)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.schema_panel.expanded_connections.remove(&toggle_conn) {
                            this.schema_panel
                                .expanded_connections
                                .insert(toggle_conn.clone());
                        }
                        cx.notify();
                    }))
                    .child(
                        div().text_color(colors.muted).child(
                            Icon::new(if expanded {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .xsmall(),
                        ),
                    )
                    .child(
                        div()
                            .text_color(colors.accent)
                            .child(Icon::new(IconName::HardDrive).xsmall()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(mono.clone())
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(colors.foreground)
                            .child(format!("@{conn_name}")),
                    )
                    .child(
                        div()
                            .px(px(4.))
                            .py(px(1.))
                            .bg(colors.ink(0.06))
                            .font_family(mono.clone())
                            .text_size(px(10.))
                            .text_color(colors.muted)
                            .child(conn.kind.as_str()),
                    )
                    .child(
                        div()
                            .font_family(mono.clone())
                            .text_size(px(10.))
                            .text_color(colors.muted)
                            .child(count_badge),
                    ),
            );

            if expanded {
                if tables.is_empty() {
                    tree = tree.child(
                        div()
                            .pl(px(26.))
                            .pr_2()
                            .py(px(6.))
                            .border_b_1()
                            .border_color(colors.hairline())
                            .font_family(mono.clone())
                            .text_size(px(10.))
                            .text_color(colors.muted)
                            .child(if cached_tables.is_empty() {
                                "No cached schema"
                            } else {
                                "No matching tables"
                            }),
                    );
                } else {
                    for table in tables {
                        let key = (conn_name.clone(), table.name.clone());
                        let table_expanded = self.schema_panel.expanded_tables.contains(&key);
                        let toggle_key = key.clone();
                        let insert_conn = conn_name.clone();
                        let insert_table = table.name.clone();
                        let row_group = SharedString::from(format!(
                            "schema-table-{}-{}",
                            conn_name, table.name
                        ));

                        tree = tree.child(
                            div()
                                .id((
                                    ElementId::from("schema-table"),
                                    SharedString::from(format!("{conn_name}:{}", table.name)),
                                ))
                                .group(row_group.clone())
                                .flex()
                                .items_center()
                                .gap(px(5.))
                                .h(px(26.))
                                .pl(px(18.))
                                .pr_2()
                                .border_b_1()
                                .border_color(colors.hairline())
                                .cursor_pointer()
                                .hover(|s| s.bg(colors.ink(0.05)))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.insert_sql_preview_cell(
                                        insert_conn.clone(),
                                        insert_table.clone(),
                                        window,
                                        cx,
                                    );
                                }))
                                .child(
                                    div()
                                        .id((
                                            ElementId::from("schema-table-toggle"),
                                            SharedString::from(format!(
                                                "{conn_name}:{}",
                                                table.name
                                            )),
                                        ))
                                        .size(px(16.))
                                        .flex_shrink_0()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_color(colors.muted)
                                        .hover(|s| {
                                            s.bg(colors.ink(0.09)).text_color(colors.foreground)
                                        })
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation()
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            if !this
                                                .schema_panel
                                                .expanded_tables
                                                .remove(&toggle_key)
                                            {
                                                this.schema_panel
                                                    .expanded_tables
                                                    .insert(toggle_key.clone());
                                            }
                                            cx.notify();
                                        }))
                                        .child(
                                            Icon::new(if table_expanded {
                                                IconName::ChevronDown
                                            } else {
                                                IconName::ChevronRight
                                            })
                                            .xsmall(),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .font_family(mono.clone())
                                        .text_size(px(11.))
                                        .text_color(colors.foreground)
                                        .child(table.name.clone()),
                                )
                                .child(
                                    div()
                                        .font_family(mono.clone())
                                        .text_size(px(10.))
                                        .text_color(colors.muted)
                                        .child(format!("{} cols", table.columns.len())),
                                )
                                .child(
                                    div()
                                        .id((
                                            ElementId::from("schema-table-sql"),
                                            SharedString::from(format!(
                                                "{conn_name}:{}",
                                                table.name
                                            )),
                                        ))
                                        .px(px(4.))
                                        .py(px(1.))
                                        .bg(colors.accent.opacity(0.14))
                                        .font_family(mono.clone())
                                        .text_size(px(9.))
                                        .text_color(colors.accent)
                                        .opacity(0.)
                                        .group_hover(row_group, |el| el.opacity(1.))
                                        .tooltip(|w, cx| {
                                            Tooltip::new("Insert SELECT preview cell").build(w, cx)
                                        })
                                        .child("SQL"),
                                ),
                        );

                        if table_expanded {
                            for col in &table.columns {
                                tree = tree.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(6.))
                                        .h(px(22.))
                                        .pl(px(38.))
                                        .pr_2()
                                        .border_b_1()
                                        .border_color(colors.hairline())
                                        .bg(colors.ink(0.018))
                                        .font_family(mono.clone())
                                        .text_size(px(10.))
                                        .child(
                                            div()
                                                .text_color(colors.foreground)
                                                .truncate()
                                                .child(col.name.clone()),
                                        )
                                        .child(
                                            div()
                                                .text_color(colors.muted)
                                                .flex_shrink_0()
                                                .child(col.dtype.clone()),
                                        ),
                                );
                            }
                        }
                    }
                }
            }
        }

        div()
            .id("schema-panel")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(toolbar)
            .child(tree)
            .into_any_element()
    }

    pub(crate) fn add_sql_cell_with_source(
        &mut self,
        index: Option<usize>,
        source: String,
        connection: Option<String>,
        into: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.block_if_destructive_drive_pull_active("adding a SQL cell", cx) {
            return;
        }
        self.pending_delete = false;
        self.publish_and_run(
            false,
            Box::new(move |this, window, cx| {
                if !this.connected() {
                    this.message = Some("Reconnect before adding a SQL cell.".into());
                    cx.notify();
                    return;
                }
                this.submit_sql_add(
                    CellSubmission::Add {
                        kind: CellKind::Sql,
                        source,
                        index,
                        run: None,
                    },
                    connection,
                    into,
                    window,
                    cx,
                );
            }),
            window,
            cx,
        );
    }

    pub(crate) fn plan_set_sql_connection(&self, id: &str, connection: String) -> Option<Request> {
        let cell = self.cell(id)?;
        if cell.kind != CellKind::Sql {
            return None;
        }
        Some(Request::SetSqlMeta {
            id: id.to_owned(),
            connection: Some(connection),
            into: cell.sql_into.clone(),
            expected_revision: Some(cell.revision),
        })
    }

    pub(crate) fn set_sql_connection(
        &mut self,
        id: String,
        connection: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(Request::SetSqlMeta {
            id,
            connection,
            into,
            expected_revision,
        }) = self.plan_set_sql_connection(&id, connection)
        {
            self.set_sql_meta_with_revision(id, connection, into, expected_revision, window, cx);
        }
    }

    pub(crate) fn set_sql_meta(
        &mut self,
        id: String,
        connection: Option<String>,
        into: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let expected_revision = self.cell(&id).map(|cell| cell.revision);
        self.set_sql_meta_with_revision(id, connection, into, expected_revision, window, cx);
    }

    pub(crate) fn set_sql_meta_with_revision(
        &mut self,
        id: String,
        connection: Option<String>,
        into: Option<String>,
        expected_revision: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.connected() {
            return;
        }
        if self.block_if_destructive_drive_pull_active("updating SQL cell settings", cx) {
            return;
        }
        self.command(
            Request::SetSqlMeta {
                id,
                connection,
                into,
                expected_revision,
            },
            window,
            cx,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use turbobook::connections::{ColumnSchema, ConnectionKind, save_connections};

    #[test]
    fn loads_local_and_configured_connections_with_schema_cache_and_filters() {
        let dir = tempfile::tempdir().unwrap();
        let toml_path = dir.path().join("connections.toml");
        let cache_dir = dir.path().join("schemas");
        let pg = ConnectionConfig {
            name: "warehouse".into(),
            kind: ConnectionKind::Postgres,
            path: None,
            host: Some("db.internal".into()),
            port: Some(5432),
            database: Some("analytics".into()),
            user: Some("analyst".into()),
            password_env: None,
            password_cmd: None,
            ssl_mode: None,
            account: None,
            warehouse: None,
            authenticator: None,
            extra: Default::default(),
        };
        save_connections(Some(&toml_path), &[pg]).unwrap();
        let cache = SchemaCache::new(
            "warehouse",
            vec![
                TableSchema::new(
                    "users",
                    vec![
                        ColumnSchema::new("id", "int"),
                        ColumnSchema::new("email", "text"),
                    ],
                ),
                TableSchema::new(
                    "orders",
                    vec![
                        ColumnSchema::new("order_id", "int"),
                        ColumnSchema::new("total_usd", "numeric"),
                    ],
                ),
            ],
        );
        cache
            .save_to(&SchemaCache::cache_path_in(&cache_dir, "warehouse"))
            .unwrap();

        let (conns, schemas, err) =
            load_connections_and_schemas(Some(&toml_path), Some(&cache_dir));
        assert!(err.is_none());
        assert_eq!(conns[0].name, "local");
        assert_eq!(conns[1].name, "warehouse");
        let wh_tables = &schemas["warehouse"].tables;
        assert_eq!(filter_tables(wh_tables, "").len(), 2);
        assert_eq!(filter_tables(wh_tables, "email")[0].name, "users");
        assert_eq!(filter_tables(wh_tables, "numeric")[0].name, "orders");
        assert!(filter_tables(wh_tables, "nope").is_empty());

        assert_eq!(
            preview_sql_for_table("users"),
            "SELECT * FROM \"users\" LIMIT 50"
        );
        assert_eq!(
            preview_sql_for_table("public.events"),
            "SELECT * FROM \"public\".\"events\" LIMIT 50"
        );
        assert_eq!(
            preview_sql_for_table("my table"),
            "SELECT * FROM \"my table\" LIMIT 50"
        );
    }

    #[test]
    fn preview_sql_quotes_multi_segment_table_names_individually() {
        assert_eq!(preview_sql_for_table("t"), "SELECT * FROM \"t\" LIMIT 50");
        assert_eq!(
            preview_sql_for_table("temp.t"),
            "SELECT * FROM \"temp\".\"t\" LIMIT 50"
        );
        assert_eq!(
            preview_sql_for_table("order"),
            "SELECT * FROM \"order\" LIMIT 50"
        );
        assert_eq!(
            preview_sql_for_table("select"),
            "SELECT * FROM \"select\" LIMIT 50"
        );
        assert_eq!(
            preview_sql_for_table("alpha.select"),
            "SELECT * FROM \"alpha\".\"select\" LIMIT 50"
        );
        assert_eq!(
            preview_sql_for_table("alpha.two words"),
            "SELECT * FROM \"alpha\".\"two words\" LIMIT 50"
        );
        assert_eq!(
            preview_sql_for_table("other.main.my \"tbl\""),
            "SELECT * FROM \"other\".\"main\".\"my \"\"tbl\"\"\" LIMIT 50"
        );
        // Already-quoted segments (including dots or escaped quotes) remain intact.
        assert_eq!(
            preview_sql_for_table("\"alpha\".\"two words\""),
            "SELECT * FROM \"alpha\".\"two words\" LIMIT 50"
        );
        assert_eq!(
            preview_sql_for_table("\"my.schema\".\"my \"\"tbl\"\"\""),
            "SELECT * FROM \"my.schema\".\"my \"\"tbl\"\"\" LIMIT 50"
        );
        // Leading-digit segments require quoting.
        assert_eq!(
            preview_sql_for_table("2026_sales"),
            "SELECT * FROM \"2026_sales\" LIMIT 50"
        );
    }

    #[gpui_kit::test]
    fn schema_panel_renders_connections_tables_and_columns(cx: &mut gpui_kit::TestAppContext) {
        use crate::appearance::PaneTab;
        use gpui_kit::{base::Root, size};
        use turbobook::connections::ColumnSchema;

        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(960.), px(620.)), |window, cx| {
            let book = cx.new(|cx| {
                let mut book = Notebook::unconnected(None, cx);
                book.shell.pane_open = true;
                book.shell.tab = PaneTab::Data;
                book.schema_panel.loaded = true;
                book.schema_panel.connections = vec![default_local_connection()];
                book.schema_panel.schemas.insert(
                    "local".into(),
                    SchemaCache::new(
                        "local",
                        vec![TableSchema::new(
                            "metrics",
                            vec![ColumnSchema::new("ts", "timestamp")],
                        )],
                    ),
                );
                book.schema_panel
                    .expanded_connections
                    .insert("local".into());
                book.schema_panel
                    .expanded_tables
                    .insert(("local".into(), "metrics".into()));
                book
            });
            Root::new(book, window, cx)
        });
        cx.update_window(window.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
        })
        .unwrap();
    }
}
