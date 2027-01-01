use gpui_kit::{
    AnyElement, App, ClipboardItem, Context, Div, ElementId, Focusable as _, FontWeight,
    HighlightStyle, Hsla, InteractiveElement as _, IntoElement, MouseButton, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, StyledText, WeakEntity, Window,
    assets::IconName,
    base::TestSupportExt as _,
    base::input::RopeExt as _,
    component::{
        ActiveTheme as _, Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::{Editor as NativeEditor, Input},
        menu::{DropdownMenu as _, PopupMenuItem},
        text::TextView,
        tooltip::Tooltip,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};
use turbobook::{
    editor::Mode,
    lsp::LspSeverity,
    protocol::{
        Cell, CellKind, MoveTarget, Outcome, OutputOwner, Pause, PauseReason, Request, Resolution,
        Run, RunScope,
    },
};

use crate::{
    appearance::{Colors, PANE_HEADER_HEIGHT, PANE_INSET},
    completion::cell_diagnostic_summary,
    notebook::{BranchCommand, Notebook, OutputItem, PendingChord},
    preferences::EditingMode,
    transcript::{Pane, Transcript},
    ui_primitives::{output_button, row},
};

use super::{
    SOURCE_INSET, SPACE,
    chrome::{format_duration, result_provenance},
    column, command_button, icon_button, label, make_button,
    outputs::{code_region, output_list, output_text},
};

fn reveal_find_match(book: &Notebook, id: &str, window: &mut Window, cx: &App) {
    let Some(bar) = &book.find_bar else { return };
    let Some(matched) = bar.current_match().filter(|matched| matched.cell_id == id) else {
        return;
    };
    if !bar.reveal_pending.get() {
        return;
    }
    let input = book.fields[id].input.read(cx);
    if let Some(mut bounds) = input.display_row_bounds_for_range(&matched.byte_range)
        && let Some(line) = input.line_height()
    {
        bar.reveal_pending.set(false);
        bounds.origin.y -= line;
        bounds.size.height += line * 2;
        window.request_autoscroll(bounds);
    }
}

// Track the native layout in the same paint pass. A wheel gesture can
// leave the caret off screen. Only a changed caret should bring it back.
fn editor_cursor(notebook: WeakEntity<Notebook>, color: Hsla) -> impl IntoElement {
    gpui_kit::canvas(
        |_, _, _| (),
        move |_, _, window, cx| {
            let Some(entity) = notebook.upgrade() else {
                return;
            };
            let book = entity.read(cx);
            let Some(field) = book.fields.get(&book.active) else {
                return;
            };
            let input = field.input.read(cx);
            if !input.focus_handle(cx).is_focused(window) {
                field.painted_cursor.set(None);
                return;
            }
            let offset = input.cursor();
            if field
                .painted_cursor
                .replace(Some(offset))
                .is_some_and(|old| old != offset)
                && let Some(caret) = input.prepaint_caret_geometry()
            {
                let top = caret.cursor_bounds().top() + caret.scroll_offset().y;
                let bottom = top + caret.line_height();
                let viewport = book.scroll.viewport_bounds();
                let dy = if top < viewport.top() {
                    top - viewport.top() - caret.line_height()
                } else if bottom > viewport.bottom() {
                    bottom - viewport.bottom() + caret.line_height()
                } else {
                    px(0.)
                };
                if dy != px(0.) && viewport.size.height > caret.line_height() {
                    let scroll = book.scroll.clone();
                    let content = book.content_view.clone();
                    cx.defer(move |cx| {
                        scroll.scroll_by(dy);
                        if let Some(view) = content {
                            view.update(cx, |_, cx| cx.notify());
                        }
                    });
                    return;
                }
            }
            if book.editing_mode != EditingMode::Vim {
                return;
            }
            let Some(editor) = book.active_editor() else {
                return;
            };
            let mode = editor.mode();
            // Vim's inclusive head may be at either end of a half-open selection.
            let offset = match mode {
                Mode::Normal if input.selected_range().is_empty() => offset,
                Mode::Visual => editor.cursor(),
                _ => return,
            };
            let end = offset + input.text().char_at(offset).map_or(0, char::len_utf8);
            let Some(mut bounds) = input.range_to_bounds(&(offset..end)) else {
                return;
            };
            let Some(line) = input.line_height() else {
                return;
            };
            if bounds.size.height > line || bounds.size.width <= px(0.) {
                let font = gpui_kit::font(cx.theme().mono_font_family.clone());
                let system = window.text_system();
                bounds.size.width =
                    system.layout_width(system.resolve_font(&font), cx.theme().mono_font_size, 'm');
            }
            bounds.origin += input.scroll_offset();
            if mode == Mode::Visual {
                bounds.origin.y += line - px(3.);
                bounds.size.height = px(2.);
                window.paint_quad(gpui_kit::fill(bounds, color));
            } else {
                bounds.origin.y += px(1.);
                bounds.size.height = line - px(2.);
                window.paint_quad(gpui_kit::fill(bounds, color.opacity(0.36)).corner_radii(px(1.)));
            }
        },
    )
    .absolute()
    .inset_0()
    .size_full()
}

pub(super) fn source_change(
    run: Option<&Run>,
    pause: &Pause,
    current: Option<&Cell>,
    colors: Colors,
    cx: &mut Context<Notebook>,
) -> Div {
    let token = pause.id.clone();
    let original = run.map(|run| run.source.as_str());
    let current_source = current.map(|cell| cell.source.as_str());
    let (original_view, updated_view) =
        if let (Some(original), Some(updated)) = (original, current_source) {
            let diff = similar::TextDiff::configure()
                .timeout(std::time::Duration::from_millis(8))
                .diff_lines(original, updated);
            (
                code_diff(&diff, true, colors, cx),
                code_diff(&diff, false, colors, cx),
            )
        } else {
            (
                original.map_or_else(
                    || label("Original code is unavailable.", colors.muted).into_any_element(),
                    |code| output_text(code.to_owned(), colors, cx),
                ),
                current_source.map_or_else(
                    || label("The cell was deleted.", colors.muted).into_any_element(),
                    |code| output_text(code.to_owned(), colors, cx),
                ),
            )
        };
    let submitted = column()
        .child(label("Original code", colors.foreground))
        .child(original_view);
    let runnable_revision = current
        .filter(|cell| cell.kind.is_executable())
        .and(pause.current_revision);
    let current = column()
        .child(label("Updated code", colors.foreground))
        .child(updated_view)
        .children(runnable_revision.map(|revision| {
            row().child(command_button(
                "run-current",
                "Run updated code",
                Request::Resolve {
                    pause: token.clone(),
                    choice: Resolution::Current,
                    revision: Some(revision),
                },
                cx,
            ))
        }));
    column()
        .p_3()
        .bg(colors.panel)
        .child(label("Cell changed while waiting to run", colors.warning))
        .child(
            row()
                .items_start()
                .gap(px(SPACE))
                .child(
                    div()
                        .id("submitted-source")
                        .flex_1()
                        .min_w_0()
                        .child(submitted),
                )
                .child(div().id("current-source").flex_1().min_w_0().child(current)),
        )
        .child(row().child(command_button(
            "cancel-paused-run",
            "Cancel Run",
            Request::Resolve {
                pause: token,
                choice: Resolution::Cancel,
                revision: None,
            },
            cx,
        )))
}

fn code_diff<'source>(
    diff: &similar::TextDiff<'source, 'source, 'source, str>,
    original: bool,
    colors: Colors,
    cx: &App,
) -> AnyElement {
    use similar::ChangeTag::{Delete, Equal, Insert};

    let (changed, prefix, color) = if original {
        (Delete, "− ", colors.danger)
    } else {
        (Insert, "+ ", cx.theme().success)
    };
    let mut highlights = Vec::new();
    let mut text = String::new();
    for change in diff
        .iter_all_changes()
        .filter(|line| matches!(line.tag(), Equal) || line.tag() == changed)
    {
        let start = text.len();
        if change.tag() == changed {
            text.push_str(prefix);
        } else {
            text.push_str("  ");
        }
        text.push_str(change.value());
        if change.tag() == changed {
            highlights.push((
                start..text.len(),
                HighlightStyle {
                    color: Some(color),
                    background_color: Some(color.opacity(0.12)),
                    ..Default::default()
                },
            ));
        }
    }
    code_region("queue-code", colors, cx)
        .child(StyledText::new(text).with_highlights(highlights))
        .into_any_element()
}

struct CellToolsArgs<'a> {
    cell: Option<&'a Cell>,
    index: usize,
    cell_count: usize,
    inherited: bool,
    cell_collapsed: bool,
    active: bool,
    focused: bool,
    group: SharedString,
    details: Option<String>,
}

struct CellSourceArgs<'a> {
    id: &'a str,
    position: usize,
    lines: usize,
    active: bool,
    inherited: bool,
    cell_collapsed: bool,
    is_markdown: bool,
    is_sql: bool,
    markdown_editing: bool,
}

struct CellHeaderLeftArgs<'a> {
    id: &'a str,
    position: usize,
    active: bool,
    selected: bool,
    focused: bool,
    inherited: bool,
    deleted: bool,
    compact: bool,
    cell_collapsed: bool,
    is_markdown: bool,
    is_sql: bool,
    sql_connection: Option<String>,
    sql_into: Option<String>,
    sql_connections: Vec<String>,
    interrupt: Option<String>,
    exec_count: Option<u64>,
    showing_previous: bool,
    is_stale: bool,
    is_saved_session: bool,
    elapsed_label: Option<String>,
    diag_info: Option<(bool, usize, usize, String)>,
    hint: SharedString,
}

struct CellOutputWellArgs<'a> {
    id: &'a str,
    output_collapsed: bool,
    pull_active: bool,
    output_copy_range: Option<turbobook::protocol::OutputRange>,
    run_summary: Option<AnyElement>,
    output: Option<AnyElement>,
    stdin_bar: Option<AnyElement>,
    activity: Option<AnyElement>,
}

impl Notebook {
    fn render_cell_tools(&self, args: CellToolsArgs<'_>, cx: &mut Context<Self>) -> Div {
        let active = args.active;
        let focused = args.focused;
        let group = args.group;
        let cell_collapsed = args.cell_collapsed;
        let secondary = |control: Button| {
            control.when(!active && !focused, |item| {
                item.opacity(0.)
                    .group_hover(group.clone(), |item| item.opacity(1.))
                    .focus(|item| item.opacity(1.))
            })
        };
        let mut tools = row().gap(px(2.));
        if let Some(cell) = args.cell.filter(|_| !args.inherited) {
            let target = cell.id.clone();
            let revision = cell.revision;
            let cell_kind = cell.kind;
            let can_move_up = args.index > self.inherited_count();
            let can_move_down = args.index + 1 < args.cell_count;
            let can_merge_below = args.index + 1 < args.cell_count;
            let weak = cx.weak_entity();
            let toggle_id = target.clone();
            let next_kind = match cell_kind {
                CellKind::Code => CellKind::Markdown,
                CellKind::Markdown => CellKind::Code,
                CellKind::Sql => CellKind::Code,
            };
            tools = tools.child(
                secondary(
                    Button::new("toggle-cell-kind")
                        .small()
                        .ghost()
                        .label(match cell_kind {
                            CellKind::Code => "Py",
                            CellKind::Markdown => "MD",
                            CellKind::Sql => "SQL",
                        })
                        .accessibility_label(match cell_kind {
                            CellKind::Code => "Convert to Markdown",
                            CellKind::Markdown | CellKind::Sql => "Convert to Code",
                        })
                        .tooltip(match cell_kind {
                            CellKind::Code => "Convert to Markdown (m)",
                            CellKind::Markdown | CellKind::Sql => "Convert to Code (c)",
                        }),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.set_cell_kind(&toggle_id, next_kind, window, cx);
                })),
            );
            tools = tools.child(
                secondary(icon_button(
                    "cell-actions",
                    IconName::Ellipsis,
                    "Cell actions",
                ))
                .dropdown_menu_with_anchor(
                    gpui_kit::Anchor::TopRight,
                    move |menu, _, cx| {
                        let insert_above = target.clone();
                        let insert_below = target.clone();
                        let move_up = target.clone();
                        let move_down = target.clone();
                        let duplicate = target.clone();
                        let split_id = target.clone();
                        let merge_id = target.clone();
                        let collapse_id = target.clone();
                        let convert_code = target.clone();
                        let convert_md = target.clone();
                        let convert_sql = target.clone();
                        let run_above = target.clone();
                        let run_below = target.clone();
                        let clear = target.clone();
                        let ask = target.clone();
                        let delete = target.clone();
                        let w1 = weak.clone();
                        let w2 = weak.clone();
                        let w3 = weak.clone();
                        let w4 = weak.clone();
                        let w5 = weak.clone();
                        let w6_code = weak.clone();
                        let w6_md = weak.clone();
                        let w6_sql = weak.clone();
                        let w7 = weak.clone();
                        let w8 = weak.clone();
                        let w9 = weak.clone();
                        let w10 = weak.clone();
                        let w11 = weak.clone();
                        let w12 = weak.clone();
                        let w13 = weak.clone();
                        let w14 = weak.clone();
                        let collapse_label = if cell_collapsed {
                            "Expand Cell"
                        } else {
                            "Collapse Cell"
                        };
                        let mut menu = menu
                            .item(PopupMenuItem::new("Insert Cell Above").on_click(
                                move |_, window, cx| {
                                    let _ = w1.update(cx, |this, cx| {
                                        this.insert_cell_above(&insert_above, window, cx)
                                    });
                                },
                            ))
                            .item(PopupMenuItem::new("Insert Cell Below").on_click(
                                move |_, window, cx| {
                                    let _ = w2.update(cx, |this, cx| {
                                        this.insert_cell_below(&insert_below, window, cx)
                                    });
                                },
                            ))
                            .separator()
                            .item(
                                PopupMenuItem::new("Move Cell Up")
                                    .disabled(!can_move_up)
                                    .on_click(move |_, window, cx| {
                                        let _ = w3.update(cx, |this, cx| {
                                            this.move_cell(
                                                move_up.clone(),
                                                MoveTarget::Up,
                                                window,
                                                cx,
                                            )
                                        });
                                    }),
                            )
                            .item(
                                PopupMenuItem::new("Move Cell Down")
                                    .disabled(!can_move_down)
                                    .on_click(move |_, window, cx| {
                                        let _ = w4.update(cx, |this, cx| {
                                            this.move_cell(
                                                move_down.clone(),
                                                MoveTarget::Down,
                                                window,
                                                cx,
                                            )
                                        });
                                    }),
                            )
                            .item(PopupMenuItem::new("Duplicate Cell").on_click(
                                move |_, window, cx| {
                                    let _ = w5.update(cx, |this, cx| {
                                        this.duplicate_cell(duplicate.clone(), window, cx)
                                    });
                                },
                            ))
                            .item(PopupMenuItem::new("Split Cell at Cursor").on_click(
                                move |_, window, cx| {
                                    let _ = w12.update(cx, |this, cx| {
                                        this.split_cell(&split_id, window, cx)
                                    });
                                },
                            ))
                            .item(
                                PopupMenuItem::new("Merge Cell Below")
                                    .disabled(!can_merge_below)
                                    .on_click(move |_, window, cx| {
                                        let _ = w13.update(cx, |this, cx| {
                                            this.merge_cell_below(&merge_id, window, cx)
                                        });
                                    }),
                            )
                            .item(
                                PopupMenuItem::new(collapse_label)
                                    .disabled(
                                        weak.read_with(cx, |this, _| {
                                            this.has_pending_destructive_pull()
                                        })
                                        .unwrap_or(false),
                                    )
                                    .on_click(move |_, _, cx| {
                                        let _ = w14.update(cx, |this, cx| {
                                            this.toggle_cell_collapsed(&collapse_id, cx)
                                        });
                                    }),
                            )
                            .separator();
                        if cell_kind != CellKind::Code {
                            menu = menu.item(PopupMenuItem::new("Convert to Code").on_click(
                                move |_, window, cx| {
                                    let _ = w6_code.update(cx, |this, cx| {
                                        this.set_cell_kind(
                                            &convert_code,
                                            CellKind::Code,
                                            window,
                                            cx,
                                        )
                                    });
                                },
                            ));
                        }
                        if cell_kind != CellKind::Markdown {
                            menu = menu.item(PopupMenuItem::new("Convert to Markdown").on_click(
                                move |_, window, cx| {
                                    let _ = w6_md.update(cx, |this, cx| {
                                        this.set_cell_kind(
                                            &convert_md,
                                            CellKind::Markdown,
                                            window,
                                            cx,
                                        )
                                    });
                                },
                            ));
                        }
                        if cell_kind != CellKind::Sql {
                            menu = menu.item(PopupMenuItem::new("Convert to SQL").on_click(
                                move |_, window, cx| {
                                    let _ = w6_sql.update(cx, |this, cx| {
                                        this.set_cell_kind(&convert_sql, CellKind::Sql, window, cx)
                                    });
                                },
                            ));
                        }
                        if cell_kind.is_executable() {
                            menu = menu.separator();
                            for command in [
                                BranchCommand::Mark,
                                BranchCommand::Save,
                                BranchCommand::Fork,
                            ] {
                                let weak = weak.clone();
                                let cell = target.clone();
                                menu = menu.item(PopupMenuItem::new(command.label()).on_click(
                                    move |_, window, cx| {
                                        let _ = weak.update(cx, |this, cx| {
                                            this.branch_command(command, cell.clone(), window, cx)
                                        });
                                    },
                                ));
                            }
                        }
                        let menu = if cell_kind.is_executable() {
                            menu.separator()
                                .item(PopupMenuItem::new("Run Above").on_click(
                                    move |_, window, cx| {
                                        let _ = w7.update(cx, |this, cx| {
                                            this.run_range(
                                                RunScope::Above,
                                                Some(run_above.clone()),
                                                window,
                                                cx,
                                            )
                                        });
                                    },
                                ))
                                .item(PopupMenuItem::new("Run Below").on_click(
                                    move |_, window, cx| {
                                        let _ = w8.update(cx, |this, cx| {
                                            this.run_range(
                                                RunScope::Below,
                                                Some(run_below.clone()),
                                                window,
                                                cx,
                                            )
                                        });
                                    },
                                ))
                                .item(PopupMenuItem::new("Clear Output").on_click(
                                    move |_, window, cx| {
                                        let _ = w9.update(cx, |this, cx| {
                                            this.clear_outputs(Some(clear.clone()), window, cx)
                                        });
                                    },
                                ))
                        } else {
                            menu
                        };
                        menu.separator()
                            .item(PopupMenuItem::new("Ask Agent…").on_click(
                                move |_, window, cx| {
                                    let _ = w10
                                        .update(cx, |this, cx| this.open_inline(&ask, window, cx));
                                },
                            ))
                            .separator()
                            .item(PopupMenuItem::new("Delete Cell…").on_click(
                                move |_, window, cx| {
                                    let _ = w11.update(cx, |this, cx| {
                                        this.delete_cell(delete.clone(), revision, window, cx)
                                    });
                                },
                            ))
                    },
                ),
            );
        }
        if let Some(details) = args.details {
            tools = tools.child(secondary(self.details_button(
                "result-details",
                "Result technical details",
                details,
                cx,
            )));
        }
        tools
    }

    fn render_cell_source(
        &self,
        args: CellSourceArgs<'_>,
        colors: Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let field = &self.fields[args.id];
        let click_target = args.id.to_owned();
        if args.cell_collapsed {
            let source = field.input.read(cx).text();
            let total_lines = source.lines_len().max(1);
            let preview_line = source
                .iter_lines()
                .find_map(|line| {
                    let mut chars = line.chars().skip_while(|c| c.is_whitespace()).peekable();
                    chars.peek()?;
                    Some(chars.take(120).collect::<String>())
                })
                .unwrap_or_else(|| "Empty cell".into());
            let line_badge = if total_lines == 1 {
                "1 line".to_owned()
            } else {
                format!("{total_lines} lines")
            };
            let expand_id = args.id.to_owned();
            let pull_blocking = self.has_pending_destructive_pull();
            div()
                .id((
                    ElementId::from("collapsed-cell-preview"),
                    SharedString::from(args.id.to_owned()),
                ))
                .min_w_0()
                .flex_1()
                .h(px(26.))
                .pl(px(SOURCE_INSET))
                .pr(px(PANE_INSET))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .when(pull_blocking, |el| el.opacity(0.6))
                .when(!pull_blocking, |el| {
                    el.cursor_pointer()
                        .hover(|s| s.bg(colors.ink(0.04)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_cell_collapsed(&expand_id, false, cx);
                        }))
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_size(px(12.))
                        .text_color(colors.muted)
                        .child(preview_line),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .px(px(5.))
                        .py(px(1.))
                        .bg(colors.ink(0.05))
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_size(px(10.))
                        .text_color(colors.muted)
                        .child(line_badge),
                )
                .into_any_element()
        } else if args.is_markdown && !args.markdown_editing {
            let source = field.input.read(cx).value();
            let preview: AnyElement = if source.trim().is_empty() {
                div()
                    .text_sm()
                    .text_color(colors.muted)
                    .child("Markdown…")
                    .into_any_element()
            } else {
                TextView::markdown(
                    (
                        ElementId::from("md-preview"),
                        SharedString::from(args.id.to_owned()),
                    ),
                    source,
                )
                .selectable(false)
                .into_any_element()
            };
            let inherited = args.inherited;
            div()
                .id((
                    ElementId::from("md-preview-box"),
                    SharedString::from(args.id.to_owned()),
                ))
                .min_w_0()
                .flex_1()
                .px_2()
                .py_1()
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        if inherited {
                            this.select_cell_command_mode(&click_target, window, cx);
                        } else {
                            this.edit_markdown(&click_target, true, window, cx);
                        }
                    }),
                )
                .child(preview)
                .into_any_element()
        } else {
            let line_height = field
                .input
                .read(cx)
                .line_height()
                .unwrap_or_else(|| (cx.theme().mono_font_size * 1.5).round());
            let editor_height = line_height * (args.lines as f32) + px(18.);
            let inherited = args.inherited;
            div()
                .relative()
                .min_w_0()
                .overflow_hidden()
                .flex_1()
                .capture_any_mouse_down(cx.listener(
                    move |this, event: &gpui_kit::MouseDownEvent, window, cx| {
                        if event.button == MouseButton::Left {
                            this.click_source(&click_target, window, cx);
                            if inherited {
                                window.prevent_default();
                                cx.stop_propagation();
                            }
                        }
                    },
                ))
                .child(
                    NativeEditor::new(&field.input)
                        .appearance(false)
                        .bordered(false)
                        .readonly(self.source_readonly(args.id))
                        .h(editor_height)
                        .aria_label(if args.is_markdown {
                            format!("Markdown source for cell {}", args.position)
                        } else if args.is_sql {
                            format!("SQL source for cell {}", args.position)
                        } else {
                            format!("Python source for cell {}", args.position)
                        }),
                )
                .when(args.active && !self.source_readonly(args.id), |el| {
                    el.child(editor_cursor(cx.weak_entity(), colors.accent))
                })
                .when(
                    self.find_bar
                        .as_ref()
                        .and_then(|bar| bar.current_match())
                        .is_some_and(|matched| matched.cell_id == args.id),
                    |el| {
                        let notebook = cx.weak_entity();
                        let id = args.id.to_owned();
                        el.on_children_prepainted(move |_, window, cx| {
                            if let Some(book) = notebook.upgrade() {
                                reveal_find_match(book.read(cx), &id, window, cx);
                            }
                        })
                    },
                )
                .into_any_element()
        }
    }

    fn render_cell_conflict_body(
        &self,
        id: &str,
        active: bool,
        deleted: bool,
        colors: Colors,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let field = &self.fields[id];
        let has_body = deleted
            || field.conflict.is_some()
            || (active && self.editing_mode == EditingMode::Vim && self.active_prompt().is_some());
        if !has_body {
            return None;
        }
        let mut body = column().min_w_0();
        if active
            && self.editing_mode == EditingMode::Vim
            && let Some((prompt, search)) = self.active_prompt()
        {
            body = body.child(label(format!("{prompt}{search}"), colors.foreground).px_2());
        }
        if deleted || field.conflict.is_some() {
            let keep = id.to_owned();
            let discard = id.to_owned();
            let published = field
                .conflict
                .as_ref()
                .and_then(|conflict| conflict.published.clone());
            let note = if deleted {
                "This cell was deleted in another window."
            } else {
                "Edit conflict"
            };
            let keep_btn_id = (
                ElementId::from("keep-draft"),
                SharedString::from(id.to_owned()),
            );
            let discard_btn_id = (
                ElementId::from("discard-draft"),
                SharedString::from(id.to_owned()),
            );
            let actions = row()
                .child(
                    make_button(
                        keep_btn_id,
                        if deleted {
                            "Keep as new cell"
                        } else {
                            "Keep my edits"
                        },
                        move |this, window, cx| this.resolve_draft(&keep, true, window, cx),
                        cx,
                    )
                    .disabled(!self.connected()),
                )
                .child(make_button(
                    discard_btn_id,
                    if deleted {
                        "Discard edits"
                    } else {
                        "Use latest"
                    },
                    move |this, window, cx| this.resolve_draft(&discard, false, window, cx),
                    cx,
                ));
            body = body.child(
                column()
                    .p_3()
                    .bg(colors.panel)
                    .child(label(note, colors.warning))
                    .children(published.map(|source| {
                        column()
                            .child(label("Latest version", colors.muted))
                            .child(output_text(source, colors, cx))
                    }))
                    .child(actions),
            );
        }
        Some(body)
    }

    fn render_cell_stdin_bar(
        &mut self,
        prompt: turbobook::protocol::StdinPrompt,
        colors: Colors,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Stateful<Div> {
        let input_entity = self.ensure_stdin_input(
            &prompt.run,
            prompt.sequence,
            &prompt.prompt,
            prompt.password,
            window,
            cx,
        );
        let run_id = prompt.run.clone();
        let prompt_seq = prompt.sequence;
        let prompt_key = SharedString::from(format!("{}:{}", prompt.run, prompt.sequence));
        let mono = cx.theme().mono_font_family.clone();
        let prompt_label = if prompt.prompt.trim().is_empty() {
            if prompt.password {
                "getpass".to_owned()
            } else {
                "stdin".to_owned()
            }
        } else {
            prompt.prompt.trim().to_owned()
        };
        div()
            .id((ElementId::from("stdin-prompt-bar"), prompt_key.clone()))
            .flex()
            .items_center()
            .gap(px(8.))
            .px_2()
            .py(px(6.))
            .rounded(px(9.))
            .border_1()
            .border_color(colors.accent.opacity(0.55))
            .bg(colors.surface)
            .child(
                div()
                    .font_family(mono.clone())
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(colors.accent)
                    .flex_shrink_0()
                    .child(prompt_label),
            )
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&input_entity)
                        .small()
                        .bg(colors.card_fill(false))
                        .aria_label("Standard input"),
                ),
            )
            .child(
                div()
                    .id((ElementId::from("stdin-submit"), prompt_key))
                    .h(px(24.))
                    .px_2()
                    .flex()
                    .items_center()
                    .rounded(px(9.))
                    .border_1()
                    .border_color(colors.accent.opacity(0.6))
                    .bg(colors.accent.opacity(0.14))
                    .cursor_pointer()
                    .font_family(mono)
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(colors.accent)
                    .hover(|s| s.bg(colors.accent.opacity(0.24)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.submit_stdin_reply(run_id.clone(), prompt_seq, window, cx);
                    }))
                    .child("Send ↩"),
            )
    }

    fn render_cell_header_left(
        &self,
        args: CellHeaderLeftArgs<'_>,
        colors: Colors,
        cx: &mut Context<Self>,
    ) -> Div {
        let id = args.id;
        let gutter_label = if args.is_markdown {
            format!("{:02}", args.position)
        } else if args.interrupt.is_some() {
            "[*]".into()
        } else if let Some(count) = args.exec_count {
            format!("[{count}]")
        } else {
            format!("{:02}", args.position)
        };
        let mono = cx.theme().mono_font_family.clone();
        let gutter_target = id.to_owned();
        let collapse_target = id.to_owned();
        let pull_active = self.has_pending_destructive_pull();
        let cell_collapsed = args.cell_collapsed;
        let mut header_left = row()
            .gap(px(5.))
            .min_w_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    this.select_cell_command_mode(&gutter_target, window, cx);
                }),
            )
            .when(!id.is_empty(), |r| {
                r.child(
                    div()
                        .id((
                            ElementId::from("toggle-cell-collapse"),
                            SharedString::from(id.to_owned()),
                        ))
                        .role(gpui_kit::Role::Button)
                        .aria_label(if pull_active {
                            "Waiting for Google Drive pull to finish"
                        } else if cell_collapsed {
                            "Expand cell source"
                        } else {
                            "Fold cell source"
                        })
                        .size(px(22.))
                        .rounded(px(5.))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(if cell_collapsed {
                            colors.accent
                        } else {
                            colors.muted
                        })
                        .when(pull_active, |el| el.opacity(0.45))
                        .when(!pull_active, |el| {
                            el.cursor_pointer()
                                .hover(|s| s.bg(colors.ink(0.09)).text_color(colors.foreground))
                        })
                        .tooltip(move |w, cx| {
                            Tooltip::new(if pull_active {
                                "Waiting for Google Drive pull to finish"
                            } else if cell_collapsed {
                                "Expand cell (zo)"
                            } else {
                                "Collapse cell (zc)"
                            })
                            .build(w, cx)
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .when(!pull_active, |el| {
                            el.on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.toggle_cell_collapsed(&collapse_target, cx);
                            }))
                        })
                        .child(
                            Icon::new(if cell_collapsed {
                                IconName::ChevronRight
                            } else {
                                IconName::ChevronDown
                            })
                            .xsmall(),
                        )
                        .test_support(),
                )
            })
            .child(
                div()
                    .px(px(5.))
                    .py(px(1.))
                    .rounded(px(5.))
                    .when(
                        args.selected || args.active || args.interrupt.is_some(),
                        |badge| {
                            badge.bg(if args.selected {
                                colors.accent.opacity(0.24)
                            } else if args.interrupt.is_some() {
                                colors.accent.opacity(0.14)
                            } else {
                                colors.ink(0.07)
                            })
                        },
                    )
                    .font_family(mono.clone())
                    .text_size(px(11.))
                    .text_color(if args.interrupt.is_some() {
                        colors.accent
                    } else if args.active {
                        colors.foreground
                    } else {
                        colors.muted
                    })
                    .child(gutter_label),
            );
        if args.inherited {
            header_left = header_left.child(label("Inherited · Read only", colors.muted));
        } else if let Some(badge) = self.checkpoint_badge(id) {
            let cell = id.to_owned();
            header_left = header_left.child(
                Button::new("checkpoint-badge")
                    .small()
                    .ghost()
                    .label(badge)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.branch_command(BranchCommand::Fork, cell.clone(), window, cx)
                    })),
            );
        }
        if !args.is_markdown && !args.deleted && !args.inherited {
            let run = id.to_owned();
            let interrupt = args.interrupt;
            let pull_blocking = interrupt.is_none() && self.has_pending_destructive_pull();
            let (icon, title) = if interrupt.is_some() {
                (IconName::Square, "Interrupt cell")
            } else if pull_blocking {
                (IconName::Play, "Waiting for Google Drive pull to finish")
            } else {
                (IconName::Play, "Run cell (⇧↩ or ⌘↩)")
            };
            header_left = header_left.child(
                icon_button("run", icon, title)
                    .disabled(pull_blocking)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(id) = &interrupt {
                            this.command(Request::Interrupt { id: id.clone() }, window, cx);
                        } else {
                            this.run_cell(&run, window, cx);
                        }
                    })),
            );
        }
        if args.is_sql && !args.inherited {
            let active_conn = args.sql_connection.unwrap_or_else(|| "local".to_owned());
            let sql_cell_id = id.to_owned();
            let sql_connections = args.sql_connections;
            let weak_sql = cx.weak_entity();
            header_left = header_left
                .child(
                    div()
                        .id((
                            ElementId::from("sql-badge"),
                            SharedString::from(id.to_owned()),
                        ))
                        .test_support()
                        .px(px(5.))
                        .py(px(1.))
                        .bg(colors.accent.opacity(0.14))
                        .font_family(mono.clone())
                        .text_size(px(10.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.accent)
                        .child("SQL"),
                )
                .child(
                    div()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            Button::new((
                                ElementId::from("sql-conn-picker"),
                                SharedString::from(id.to_owned()),
                            ))
                            .small()
                            .ghost()
                            .h(px(20.))
                            .px(px(5.))
                            .rounded(px(9.))
                            .border_1()
                            .border_color(colors.stroke())
                            .bg(colors.ink(0.04))
                            .dropdown_caret(true)
                            .disabled(pull_active)
                            .label(format!("@{active_conn}"))
                            .tooltip(if pull_active {
                                "Waiting for Google Drive pull to finish"
                            } else {
                                "SQL connection"
                            })
                            .dropdown_menu_with_anchor(
                                gpui_kit::Anchor::TopLeft,
                                move |menu, _, _| {
                                    sql_connections.iter().fold(menu, |menu, name| {
                                        let is_cur = *name == active_conn;
                                        let cid = sql_cell_id.clone();
                                        let conn_val = name.clone();
                                        let wk = weak_sql.clone();
                                        menu.item(
                                            PopupMenuItem::new(if is_cur {
                                                format!("✓ @{name}")
                                            } else {
                                                format!("@{name}")
                                            })
                                            .on_click(move |_, window, cx| {
                                                let _ = wk.update(cx, |this, cx| {
                                                    this.set_sql_connection(
                                                        cid.clone(),
                                                        conn_val.clone(),
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            }),
                                        )
                                    })
                                },
                            ),
                        ),
                );
            if let Some(into_input) = self
                .sql_into_edit
                .as_ref()
                .filter(|edit| edit.cell_id == id)
                .map(|edit| edit.input.clone())
            {
                header_left = header_left.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(3.))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            div()
                                .font_family(mono.clone())
                                .text_size(px(10.))
                                .text_color(colors.muted)
                                .child("→"),
                        )
                        .child(
                            div().w(px(90.)).child(
                                Input::new(&into_input)
                                    .small()
                                    .bg(colors.surface)
                                    .aria_label("SQL target variable"),
                            ),
                        ),
                );
            } else {
                let edit_cell_id = id.to_owned();
                let current_into = args.sql_into.clone();
                let chip_text = match args.sql_into.as_deref().filter(|s| !s.is_empty()) {
                    Some(var) => format!("→ {var}"),
                    None => "→ var".to_owned(),
                };
                let has_into = args.sql_into.as_deref().is_some_and(|s| !s.is_empty());
                header_left = header_left.child(
                    div()
                        .id((
                            ElementId::from("sql-into-chip"),
                            SharedString::from(id.to_owned()),
                        ))
                        .h(px(20.))
                        .px(px(6.))
                        .flex()
                        .items_center()
                        .rounded(px(9.))
                        .border_1()
                        .border_color(colors.hairline())
                        .bg(colors.ink(0.04))
                        .font_family(mono.clone())
                        .text_size(px(10.))
                        .text_color(if has_into {
                            colors.foreground
                        } else {
                            colors.muted
                        })
                        .when(pull_active, |el| el.opacity(0.45))
                        .when(!pull_active, |el| {
                            el.cursor_pointer().hover(|s| {
                                s.bg(colors.ink(0.09))
                                    .border_color(colors.stroke())
                                    .text_color(colors.foreground)
                            })
                        })
                        .tooltip(move |w, cx| {
                            Tooltip::new(if pull_active {
                                "Waiting for Google Drive pull to finish"
                            } else {
                                "Assign query result to Python variable"
                            })
                            .build(w, cx)
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .when(!pull_active, |el| {
                            el.on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.start_edit_sql_into(
                                    &edit_cell_id,
                                    current_into.as_deref(),
                                    window,
                                    cx,
                                );
                            }))
                        })
                        .child(chip_text),
                );
            }
        }
        if args.showing_previous && !args.compact {
            header_left = header_left.child(label("Previous result", colors.muted));
        }
        if args.is_stale {
            header_left = header_left.child(
                div()
                    .id((
                        ElementId::from("stale-output-dot"),
                        SharedString::from(id.to_owned()),
                    ))
                    .flex_shrink_0()
                    .child(label("Earlier code", colors.warning))
                    .tooltip(|w, cx| Tooltip::new("Source edited since last run").build(w, cx)),
            );
        }
        if args.is_saved_session {
            header_left = header_left.child(
                div()
                    .px(px(4.))
                    .py(px(1.))
                    .rounded_full()
                    .bg(colors.ink(0.05))
                    .font_family(mono.clone())
                    .text_size(px(10.))
                    .text_color(colors.muted)
                    .child("saved"),
            );
        }
        if let Some(ms) = args.elapsed_label {
            header_left = header_left.child(
                div()
                    .font_family(mono.clone())
                    .text_size(px(11.))
                    .text_color(colors.muted)
                    .truncate()
                    .child(ms),
            );
        }
        if let Some((has_err, errs, warns, tip)) = args.diag_info {
            let badge_color = if has_err {
                colors.danger
            } else {
                colors.warning
            };
            let diag_label = match (errs, warns) {
                (e, w) if e > 0 && w > 0 => format!("E:{e} W:{w}"),
                (e, _) if e > 0 => format!("E:{e}"),
                (_, w) if w > 0 => format!("W:{w}"),
                _ => "LSP".to_owned(),
            };
            header_left = header_left.child(
                div()
                    .id((
                        ElementId::from("lsp-diag-badge"),
                        SharedString::from(id.to_owned()),
                    ))
                    .px(px(5.))
                    .py(px(1.))
                    .bg(badge_color.opacity(0.14))
                    .font_family(mono)
                    .text_size(px(10.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(badge_color)
                    .tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx))
                    .child(diag_label),
            );
        }
        if !args.hint.is_empty() {
            header_left = header_left.child(
                div()
                    .px(px(6.))
                    .py(px(1.))
                    .rounded(px(4.))
                    .font_weight(FontWeight::MEDIUM)
                    .bg(
                        if args.active && self.is_pending_chord(PendingChord::Delete) {
                            colors.warning.opacity(0.14)
                        } else if args.focused {
                            colors.accent.opacity(0.10)
                        } else {
                            colors.ink(0.05)
                        },
                    )
                    .text_size(px(11.))
                    .text_color(
                        if args.active && self.is_pending_chord(PendingChord::Delete) {
                            colors.warning
                        } else if args.focused {
                            colors.foreground
                        } else {
                            colors.muted
                        },
                    )
                    .child(args.hint),
            );
        }
        header_left
    }

    fn render_cell_output_well(
        &self,
        args: CellOutputWellArgs<'_>,
        colors: Colors,
        cx: &mut Context<Self>,
    ) -> Div {
        let id = args.id;
        let mono = cx.theme().mono_font_family.clone();
        let pull_active = args.pull_active;
        let output_toggle_id = id.to_owned();
        if args.output_collapsed && args.stdin_bar.is_none() {
            let clear_collapsed_id = id.to_owned();
            row()
                .h(px(24.))
                .pr_3()
                .border_t_1()
                .border_color(colors.hairline())
                .bg(colors.ink(if colors.dark { 0.02 } else { 0.014 }))
                .child(
                    output_button(
                        (
                            ElementId::from("toggle-output-collapse"),
                            SharedString::from(id.to_owned()),
                        ),
                        if pull_active {
                            "Waiting for Google Drive pull to finish"
                        } else {
                            "Expand output"
                        },
                        colors,
                    )
                    .role(gpui_kit::Role::DisclosureTriangle)
                    .aria_expanded(false)
                    .h_full()
                    .flex()
                    .flex_1()
                    .items_center()
                    .px_3()
                    .gap(px(5.))
                    .when(pull_active, |el| el.opacity(0.45).cursor_default())
                    .when(!pull_active, |el| {
                        el.hover(|s| s.bg(colors.ink(0.05))).on_click(cx.listener(
                            move |this, _, _, cx| {
                                this.toggle_output_collapsed(&output_toggle_id, cx);
                            },
                        ))
                    })
                    .child(
                        div()
                            .text_color(colors.muted)
                            .child(Icon::new(IconName::ChevronRight).xsmall()),
                    )
                    .child(
                        div()
                            .font_family(mono.clone())
                            .text_size(px(11.))
                            .text_color(colors.muted)
                            .child("Output hidden"),
                    )
                    .test_support(),
                )
                .when(!id.is_empty(), |bar| {
                    bar.child(
                        output_button(
                            (
                                ElementId::from("clear-collapsed-output"),
                                SharedString::from(id.to_owned()),
                            ),
                            "Clear output",
                            colors,
                        )
                        .px(px(4.))
                        .py(px(1.))
                        .font_family(mono)
                        .text_size(px(10.))
                        .text_color(colors.muted)
                        .hover(|s| s.bg(colors.ink(0.09)).text_color(colors.foreground))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.clear_outputs(Some(clear_collapsed_id.clone()), window, cx);
                        }))
                        .child("Clear"),
                    )
                })
        } else {
            let output_clear_id = id.to_owned();
            column()
                .relative()
                .min_w_0()
                .gap(px(6.))
                .pl(px(SOURCE_INSET))
                .pr(px(PANE_INSET))
                .py_2()
                .border_t_1()
                .border_color(colors.hairline())
                .bg(colors.ink(if colors.dark { 0.02 } else { 0.014 }))
                .child(
                    div()
                        .absolute()
                        .left(px(20.))
                        .top(px(9.))
                        .text_xs()
                        .text_color(colors.muted)
                        .child("↳"),
                )
                .child(
                    row()
                        .gap(px(2.))
                        .self_end()
                        .p(px(1.))
                        .rounded(px(9.))
                        .border_1()
                        .border_color(colors.stroke())
                        .bg(colors.overlay)
                        .when_some(args.output_copy_range, |bar, copy_range| {
                            bar.child(
                                output_button(
                                    (
                                        ElementId::from("copy-cell-output"),
                                        SharedString::from(id.to_owned()),
                                    ),
                                    "Copy output text",
                                    colors,
                                )
                                .size(px(18.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(colors.muted)
                                .hover(|s| s.bg(colors.ink(0.09)).text_color(colors.foreground))
                                .tooltip(|w, cx| Tooltip::new("Copy output text").build(w, cx))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(text) = this.copy_cell_output_text(&copy_range) {
                                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                                    }
                                }))
                                .child(Icon::new(IconName::Copy).size(px(11.)))
                                .test_support(),
                            )
                        })
                        .child(
                            output_button(
                                (
                                    ElementId::from("toggle-output-collapse"),
                                    SharedString::from(id.to_owned()),
                                ),
                                if pull_active {
                                    "Waiting for Google Drive pull to finish"
                                } else {
                                    "Collapse output"
                                },
                                colors,
                            )
                            .role(gpui_kit::Role::DisclosureTriangle)
                            .aria_expanded(true)
                            .size(px(18.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_color(colors.muted)
                            .when(pull_active, |el| el.opacity(0.45).cursor_default())
                            .when(!pull_active, |el| {
                                el.hover(|s| s.bg(colors.ink(0.09)).text_color(colors.foreground))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle_output_collapsed(&output_toggle_id, cx);
                                    }))
                            })
                            .tooltip(move |w, cx| {
                                Tooltip::new(if pull_active {
                                    "Waiting for Google Drive pull to finish"
                                } else {
                                    "Collapse output"
                                })
                                .build(w, cx)
                            })
                            .child(Icon::new(IconName::ChevronDown).xsmall())
                            .test_support(),
                        )
                        .when(!id.is_empty(), |bar| {
                            bar.child(
                                output_button(
                                    (
                                        ElementId::from("clear-cell-output"),
                                        SharedString::from(id.to_owned()),
                                    ),
                                    "Clear output",
                                    colors,
                                )
                                .size(px(18.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(colors.muted)
                                .hover(|s| {
                                    s.bg(colors.danger.opacity(0.14)).text_color(colors.danger)
                                })
                                .tooltip(|w, cx| Tooltip::new("Clear output").build(w, cx))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.clear_outputs(Some(output_clear_id.clone()), window, cx);
                                }))
                                .child(Icon::new(IconName::Close).size(px(11.))),
                            )
                        }),
                )
                .children(args.run_summary)
                .children(args.output)
                .children(args.stdin_bar)
                .children(args.activity)
        }
    }

    fn render_cell_add_bar(&self, colors: Colors, cx: &mut Context<Self>) -> Div {
        div()
            .w_full()
            .px_3()
            .pt_2()
            .pb_4()
            .flex()
            .items_center()
            .justify_center()
            .gap_2()
            .child(
                Button::new("add-code-cell")
                    .small()
                    .ghost()
                    .h(px(26.))
                    .px(px(10.))
                    .rounded(px(9.))
                    .border_1()
                    .border_color(colors.hairline())
                    .icon(IconName::Plus)
                    .label("Code")
                    .tooltip("Add Code Cell")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.add_cell_with_kind(None, CellKind::Code, window, cx);
                    })),
            )
            .child(
                Button::new("add-markdown-cell")
                    .small()
                    .ghost()
                    .h(px(26.))
                    .px(px(10.))
                    .rounded(px(9.))
                    .border_1()
                    .border_color(colors.hairline())
                    .icon(IconName::Plus)
                    .label("Markdown")
                    .tooltip("Add Markdown Cell")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.add_cell_with_kind(None, CellKind::Markdown, window, cx);
                    })),
            )
            .child(
                Button::new("add-sql-cell")
                    .small()
                    .ghost()
                    .h(px(26.))
                    .px(px(10.))
                    .rounded(px(9.))
                    .border_1()
                    .border_color(colors.hairline())
                    .icon(IconName::Plus)
                    .label("SQL")
                    .tooltip("Add SQL Cell")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.add_cell_with_kind(None, CellKind::Sql, window, cx);
                    })),
            )
    }

    pub(super) fn render_cell(
        &mut self,
        index: usize,
        colors: Colors,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = self.rows[index].clone();
        self.render_field(&id, window, cx);
        let active = self.active == id;
        let inherited = self.inherited_cell(&id);
        let selected = self.focus.is_focused(window) && self.selection().contains(&index);
        let compact = self.controls.compact.contains(&id);
        let position = index + 1;
        let cell_count = self.state.as_ref().map_or(0, |state| state.cells.len());
        let cell_collapsed = self.is_cell_collapsed(&id);
        let output_collapsed = self.is_output_collapsed(&id);
        let is_markdown = self
            .cell(&id)
            .is_some_and(|cell| cell.kind == CellKind::Markdown);
        let is_sql = self
            .cell(&id)
            .is_some_and(|cell| cell.kind == CellKind::Sql);
        let sql_connection = self.cell(&id).and_then(|cell| cell.sql_connection.clone());
        let sql_into = self.cell(&id).and_then(|cell| cell.sql_into.clone());
        let sql_connections = if is_sql {
            self.available_sql_connections(window, cx)
        } else {
            Vec::new()
        };
        let markdown_editing = is_markdown && self.is_markdown_editing(&id) && !cell_collapsed;
        let lines = if !cell_collapsed && (!is_markdown || markdown_editing) {
            self.sync_visual_lines(&id, window, cx)
        } else {
            self.fields[&id].lines
        };
        let diag_info = if !is_markdown && !is_sql {
            self.lsp
                .diagnostics
                .get(&id)
                .filter(|d| !d.is_empty())
                .map(|d| {
                    let has_error = d.iter().any(|item| item.severity == LspSeverity::Error);
                    let (errors, warnings, tip) = cell_diagnostic_summary(d);
                    (has_error, errors, warnings, tip)
                })
        } else {
            None
        };
        let field = &self.fields[&id];
        let cell = self.cell(&id);
        let deleted = !id.is_empty() && cell.is_none();
        let mode = match field.mode() {
            Mode::Normal => "Normal",
            Mode::Insert => "Insert",
            Mode::Visual => "Visual",
            Mode::Other => "Command",
        };
        let focused = field.focus.contains_focused(window, cx);
        let group = SharedString::from(format!("cell-tools-{id}"));
        let hint: SharedString = if active && self.is_pending_chord(PendingChord::Delete) {
            "d again to delete".into()
        } else if active && self.is_pending_chord(PendingChord::Yank) {
            "y again to yank".into()
        } else if active && self.is_pending_chord(PendingChord::Fold) {
            "zc / zo".into()
        } else if field.conflict.is_some() || deleted {
            "Conflict".into()
        } else if active && self.focus.is_focused(window) {
            if compact {
                format!("{} · Space", self.result_status(&id)).into()
            } else {
                "Cell · ↩ Edit".into()
            }
        } else if compact {
            format!("{} · Space", self.result_status(&id)).into()
        } else if markdown_editing {
            if self.editing_mode == EditingMode::Vim {
                format!("{mode} · ⇧↩").into()
            } else {
                "⇧↩".into()
            }
        } else if active && self.editing_mode == EditingMode::Vim && !is_markdown && focused {
            mode.into()
        } else {
            "".into()
        };

        let code = self.render_cell_source(
            CellSourceArgs {
                id: &id,
                position,
                lines,
                active,
                inherited,
                cell_collapsed,
                is_markdown,
                is_sql,
                markdown_editing,
            },
            colors,
            cx,
        );
        let conflict_body = self.render_cell_conflict_body(&id, active, deleted, colors, cx);

        let indexed = self.runs_by_cell.get(&id);
        let running = self
            .state
            .as_ref()
            .and_then(|state| state.active.as_ref())
            .and_then(|id| self.runs.get(id))
            .filter(|run| run.run.cell.as_deref() == Some(&id));
        let latest = indexed
            .and_then(|index| index.latest.as_ref())
            .and_then(|id| self.runs.get(id));
        let result = cell.filter(|cell| {
            cell.result_revision.is_some()
                || cell.previous_session
                || self
                    .cell_outputs
                    .get(&id)
                    .is_some_and(|range| range.count != 0)
        });
        let earlier_source = self.has_cell_draft(&id)
            || field.conflict.is_some()
            || result.is_some_and(|cell| {
                cell.result_revision
                    .is_some_and(|revision| cell.revision != revision)
            });
        let matching_run = latest.filter(|view| {
            result.is_some_and(|cell| {
                !cell.previous_session
                    && cell.result_revision.is_some()
                    && view.run.revision == cell.result_revision
                    && cell
                        .result_actor
                        .as_ref()
                        .is_some_and(|actor| actor.id == view.run.actor)
            })
        });
        let latest_problem = latest.filter(|view| {
            matches!(
                view.run.outcome,
                Some(Outcome::Failed | Outcome::Interrupted | Outcome::Unknown)
            )
        });
        let run = running
            .or(latest_problem)
            .or_else(|| latest.filter(|_| result.is_none()));
        let details = if let Some(cell) = result.filter(|_| running.is_none()) {
            let mut text = result_provenance(
                Some(&id),
                cell.result_actor.as_ref().map(|actor| actor.id.as_str()),
                matching_run.map(|view| view.run.id.as_str()),
                cell.result_revision,
            );
            if let Some(problem) = latest_problem.filter(|_| matching_run.is_none()) {
                text = format!(
                    "Displayed result\n{text}\n\nLatest run\n{}",
                    self.run_details(&problem.run)
                );
            }
            Some(text)
        } else {
            run.map(|view| self.run_details(&view.run))
        };
        let tools = self.render_cell_tools(
            CellToolsArgs {
                cell,
                index,
                cell_count,
                inherited,
                cell_collapsed,
                active,
                focused,
                group: group.clone(),
                details,
            },
            cx,
        );

        let is_stale = (!is_markdown) && running.is_none() && result.is_some() && earlier_source;
        let is_saved_session =
            (!is_markdown) && running.is_none() && result.is_some_and(|cell| cell.previous_session);
        let elapsed_label = (!is_markdown && running.is_none())
            .then(|| {
                cell.and_then(|c| c.exec_ms)
                    .or_else(|| matching_run.and_then(|view| view.run.duration_ms))
                    .map(format_duration)
            })
            .flatten();
        // The header owns transient state. A separate running row changes
        // the height of every result when Python finishes.
        let run_summary = (!is_markdown && running.is_none())
            .then(|| run.map(|run| self.run_summary(run, Pane::Cell, colors, cx)))
            .flatten();
        let old_range = self.cell_outputs.get(&id).filter(|r| r.count > 0).cloned();
        let previous_result = running.is_some_and(|r| r.outputs.count == 0) && old_range.is_some();
        let range = self.current_cell_output_range(&id);
        let stdin_prompt = running.and_then(|r| {
            self.state
                .as_ref()
                .and_then(|s| s.stdin_prompt.as_ref())
                .filter(|p| p.run == r.run.id)
                .cloned()
        });
        let mut activity = column();
        let mut has_activity = false;
        for run in indexed
            .into_iter()
            .flat_map(|index| &index.waiting)
            .filter_map(|id| self.runs.get(id))
        {
            has_activity = true;
            let run_id = SharedString::from(run.run.id.clone());
            activity = activity.child(
                div()
                    .id((ElementId::from("waiting"), run_id))
                    .child(self.run_summary(run, Pane::Cell, colors, cx)),
            );
        }
        if let Some(pause) = self.state.as_ref().and_then(|state| state.pause.as_ref())
            && let Some(run) = self
                .runs
                .get(&pause.run)
                .filter(|view| view.run.cell.as_deref() == Some(&id))
        {
            if pause.reason == PauseReason::SourceChanged {
                has_activity = true;
                activity = activity.child(source_change(Some(&run.run), pause, cell, colors, cx));
            } else if pause.reason == PauseReason::RunFailed {
                has_activity = true;
                activity = activity.child(
                    row()
                        .child(label("Paused after error", colors.warning))
                        .child(command_button(
                            "resume",
                            "Resume Queue",
                            Request::Resume {
                                pause: pause.id.clone(),
                            },
                            cx,
                        )),
                );
            }
        }
        let interrupt = running.map(|view| view.run.id.clone());
        let exec_count = cell.and_then(|c| c.exec_count);
        let mut output_copy_range = range.filter(|r| r.count != 0);
        let mut showing_previous = previous_result;
        let output = if !compact
            && !output_collapsed
            && let Some(mut range) = output_copy_range.clone()
        {
            let mut view = self.output(&range, window, cx);
            if interrupt.is_none()
                && let OutputOwner::Run { id: run_id } = &range.owner
                && self.is_run_output_expired(run_id)
                && let Some(fallback) = self.cell_fallback_range_for_run(&id, run_id)
            {
                range = fallback;
                view = self.output(&range, window, cx);
                output_copy_range = Some(range.clone());
            }
            if view.loading
                && interrupt.is_some()
                && let Some(old) = &old_range
                && old.owner != range.owner
            {
                range = old.clone();
                view = self.output(&range, window, cx);
                showing_previous = true;
                output_copy_range = Some(range.clone());
            }
            let prior_lines = if interrupt.is_some() {
                old_range
                    .as_ref()
                    .and_then(|r| self.stream_lines.get(&r.owner))
                    .copied()
                    .unwrap_or(0)
            } else {
                0
            };
            let same_log = matches!(view.values.as_slice(), [OutputItem::Stream(..)]);
            Some(
                output_list(
                    self,
                    &range,
                    view,
                    Pane::Cell,
                    (!id.is_empty()).then_some(id.as_str()),
                    colors,
                    window,
                    cx,
                )
                .when(same_log && prior_lines > 0, |list| {
                    list.min_h(Transcript::visible_height(prior_lines))
                }),
            )
        } else {
            None
        };
        let stdin_bar = stdin_prompt.map(|p| self.render_cell_stdin_bar(p, colors, window, cx));
        let pull_active = self.has_pending_destructive_pull();
        let diag_rail_color = diag_info.as_ref().map(|(has_err, _, _, _)| {
            if *has_err {
                colors.danger
            } else {
                colors.warning
            }
        });
        let header_left = self.render_cell_header_left(
            CellHeaderLeftArgs {
                id: &id,
                position,
                active,
                selected,
                focused,
                inherited,
                deleted,
                compact,
                cell_collapsed,
                is_markdown,
                is_sql,
                sql_connection,
                sql_into,
                sql_connections,
                interrupt,
                exec_count,
                showing_previous,
                is_stale,
                is_saved_session,
                elapsed_label,
                diag_info,
                hint,
            },
            colors,
            cx,
        );
        let plain_markdown_preview =
            is_markdown && !markdown_editing && !active && !focused && !cell_collapsed;
        let (header, preview_tools) = if plain_markdown_preview {
            (None, Some(tools))
        } else {
            (
                Some(
                    row()
                        .h(px(PANE_HEADER_HEIGHT))
                        .pl(px(16.))
                        .pr(px(PANE_INSET))
                        .justify_between()
                        .child(header_left)
                        .child(tools),
                ),
                None,
            )
        };
        let has_output_well = run_summary.is_some()
            || output.is_some()
            || output_collapsed && output_copy_range.is_some()
            || has_activity
            || stdin_bar.is_some();
        let output_copy_range = output_copy_range.filter(|range| self.has_cell_output_text(range));
        let output_well = (has_output_well && (!compact || stdin_bar.is_some())).then(|| {
            self.render_cell_output_well(
                CellOutputWellArgs {
                    id: &id,
                    output_collapsed,
                    pull_active,
                    output_copy_range,
                    run_summary: run_summary.map(IntoElement::into_any_element),
                    output: output.map(IntoElement::into_any_element),
                    stdin_bar: stdin_bar.map(IntoElement::into_any_element),
                    activity: has_activity.then(|| activity.into_any_element()),
                },
                colors,
                cx,
            )
        });
        let edits = self.render_edits(&id, window, cx);
        let completion_popover = (!cell_collapsed && active)
            .then(|| self.render_completion_popover(&id, colors, cx))
            .flatten();
        let hover_popup = (!cell_collapsed && active)
            .then(|| self.render_hover_popup(&id, colors, cx))
            .flatten();
        let colab_form = (!cell_collapsed)
            .then(|| self.colab_form_for_cell(&id, cx))
            .flatten();
        let colab_form_mode = colab_form
            .as_ref()
            .map(|form| self.colab_forms.effective_mode(&id, form));
        let show_code_editor =
            colab_form_mode != Some(turbobook::colab_forms::FormDisplayMode::Form);
        let colab_form_card = colab_form
            .as_ref()
            .zip(colab_form_mode)
            .map(|(form, mode)| self.render_colab_form_card(&id, form, mode, colors, window, cx));
        let card = column()
            .relative()
            .gap_0()
            .min_w_0()
            .border_b_1()
            .border_color(colors.stroke())
            .when(active || selected, |cell| {
                cell.bg(colors.accent.opacity(if selected {
                    0.10
                } else if colors.dark {
                    0.055
                } else {
                    0.035
                }))
            })
            .when(!active && !selected, |cell| {
                cell.hover(|s| s.bg(colors.ink(0.018)))
            })
            .children(header)
            .children(colab_form_card)
            .when(show_code_editor, |card| {
                card.child(
                    div()
                        .flex()
                        .items_start()
                        .when(cell_collapsed, |body| body.py_0())
                        .when(
                            !cell_collapsed && is_markdown && !markdown_editing,
                            |body| body.px_2().py_1(),
                        )
                        .child(code)
                        .children(preview_tools.map(|t| div().pt_1().child(t))),
                )
            })
            .when(
                completion_popover.is_some() || hover_popup.is_some(),
                |card| {
                    card.child(
                        column()
                            .px_3()
                            .pb_2()
                            .gap(px(4.))
                            .children(completion_popover)
                            .children(hover_popup),
                    )
                },
            )
            .children(conflict_body.map(|body| div().px_3().pb_2().child(body)))
            .children(output_well)
            .when(edits.is_some(), |card| {
                card.child(column().px_3().pb_2().children(edits))
            })
            .when_some(
                diag_rail_color.or_else(|| (active || selected).then_some(colors.accent)),
                |cell, rail| {
                    cell.child(
                        div()
                            .absolute()
                            .left_0()
                            .top_0()
                            .bottom_0()
                            .w(px(2.))
                            .bg(rail.opacity(0.85)),
                    )
                },
            );
        let is_last = index + 1 == self.rows.len();
        let show_add_bar = is_last && self.connected() && self.state.is_some();
        div()
            .w_full()
            .flex()
            .flex_col()
            .items_center()
            .when(is_last, |cell| cell.pb(px(SPACE)))
            .child(
                div()
                    .id((ElementId::from("cell"), SharedString::from(id.clone())))
                    .group(group)
                    .track_focus(&self.fields[&id].focus)
                    .w_full()
                    .child(card),
            )
            .when(show_add_bar, |container| {
                container.child(self.render_cell_add_bar(colors, cx))
            })
            .into_any_element()
    }
}
