use super::*;
use crate::appearance::{Colors, Shell};
use gpui_kit::{
    Anchor, Div, ElementId, InteractiveElement as _, KeyDownEvent, MouseButton, ParentElement as _,
    Role, SharedString, StatefulInteractiveElement as _, Styled as _, WeakEntity,
    assets::IconName,
    component::{
        ActiveTheme as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::{Input, InputState},
        menu::{DropdownMenu as _, PopupMenuItem},
        tooltip::Tooltip,
    },
    div,
    prelude::FluentBuilder as _,
};

fn row() -> Div {
    div().flex().items_center().flex_wrap().gap(px(5.))
}

impl Notebook {
    pub(super) fn begin_rename_file(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let initial = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let input = cx.new(|cx| InputState::new(window, cx).default_value(initial));
        input.read(cx).focus_handle(cx).focus(window, cx);
        self.agents.set_rename_file(path, input);
        cx.notify();
    }

    pub(super) fn cancel_rename_file(&mut self, cx: &mut Context<Self>) {
        if self.agents.take_rename_file().is_some() {
            cx.notify();
        }
    }

    fn commit_rename_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((old_path, input)) = self.agents.take_rename_file() else {
            return;
        };
        let new_name = input.read(cx).value().to_string();
        if let Some(workspace) = self.workspace.as_ref().and_then(WeakEntity::upgrade) {
            let weak = cx.weak_entity();
            window.defer(cx, move |window, cx| {
                let result = workspace.update(cx, |ws, cx| {
                    ws.rename_notebook_file(&old_path, &new_name, window, cx)
                });
                if let Err(error) = result {
                    let _ = weak.update(cx, |this, cx| {
                        this.message = Some(error.to_string());
                        cx.notify();
                    });
                }
            });
        }
        cx.notify();
    }

    fn duplicate_file(
        &mut self,
        path: PathBuf,
        project: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(workspace) = self.workspace.as_ref().and_then(WeakEntity::upgrade) {
            let weak = cx.weak_entity();
            window.defer(cx, move |window, cx| {
                let result = workspace.update(cx, |ws, cx| {
                    ws.duplicate_notebook_file(&path, project, window, cx)
                });
                if let Err(error) = result {
                    let _ = weak.update(cx, |this, cx| {
                        this.message = Some(error.to_string());
                        cx.notify();
                    });
                }
            });
        }
    }

    fn reveal_file_in_finder(&mut self, path: &Path, cx: &mut Context<Self>) {
        #[cfg(target_os = "macos")]
        {
            if let Err(error) = std::process::Command::new("open")
                .arg("-R")
                .arg(path)
                .spawn()
            {
                self.message = Some(format!("Reveal failed: {error}"));
                cx.notify();
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (path, cx);
        }
    }

    fn confirm_delete_file(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let answer = window.prompt(
            PromptLevel::Warning,
            "Delete notebook?",
            Some(&name),
            &["Delete", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |weak, cx| {
            if answer.await.ok() != Some(0) {
                return;
            }
            let _ = weak.update_in(cx, |this, window, cx| {
                if let Some(workspace) = this.workspace.as_ref().and_then(WeakEntity::upgrade) {
                    let weak_nb = cx.weak_entity();
                    window.defer(cx, move |window, cx| {
                        let result = workspace
                            .update(cx, |ws, cx| ws.delete_notebook_file(&path, window, cx));
                        if let Err(error) = result {
                            let _ = weak_nb.update(cx, |this, cx| {
                                this.message = Some(error.to_string());
                                cx.notify();
                            });
                        }
                    });
                }
            });
        })
        .detach();
    }

    fn render_file_menu_button(
        &self,
        id: impl Into<ElementId>,
        row_group: SharedString,
        file_path: PathBuf,
        project: Option<PathBuf>,
        cx: &Context<Self>,
    ) -> Div {
        let weak = cx.weak_entity();
        div()
            .flex_shrink_0()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                Button::new(id)
                    .xsmall()
                    .ghost()
                    .icon(IconName::Ellipsis)
                    .accessibility_label("Notebook actions")
                    .opacity(0.)
                    .group_hover(row_group, |el| el.opacity(1.))
                    .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                        let p1 = file_path.clone();
                        let p2 = file_path.clone();
                        let p3 = file_path.clone();
                        let p4 = file_path.clone();
                        let proj = project.clone();
                        let w1 = weak.clone();
                        let w2 = weak.clone();
                        let w3 = weak.clone();
                        let w4 = weak.clone();
                        menu.item(
                            PopupMenuItem::new("Rename…").on_click(move |_, window, cx| {
                                let _ = w1.update(cx, |this, cx| {
                                    this.begin_rename_file(p1.clone(), window, cx)
                                });
                            }),
                        )
                        .item(
                            PopupMenuItem::new("Duplicate").on_click(move |_, window, cx| {
                                let _ = w2.update(cx, |this, cx| {
                                    this.duplicate_file(p2.clone(), proj.clone(), window, cx)
                                });
                            }),
                        )
                        .item(
                            PopupMenuItem::new("Reveal in Finder").on_click(move |_, _, cx| {
                                let _ =
                                    w3.update(cx, |this, cx| this.reveal_file_in_finder(&p3, cx));
                            }),
                        )
                        .separator()
                        .item(
                            PopupMenuItem::new("Delete…").on_click(move |_, window, cx| {
                                let _ = w4.update(cx, |this, cx| {
                                    this.confirm_delete_file(p4.clone(), window, cx)
                                });
                            }),
                        )
                    }),
            )
    }

    fn render_inline_rename(
        &self,
        input: &Entity<InputState>,
        colors: Colors,
        cx: &Context<Self>,
    ) -> Div {
        div()
            .flex_1()
            .min_w_0()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if !event.keystroke.modifiers.modified() {
                    if event.keystroke.key == "enter" {
                        this.commit_rename_file(window, cx);
                        window.prevent_default();
                        cx.stop_propagation();
                    } else if event.keystroke.key == "escape" {
                        this.cancel_rename_file(cx);
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                }
            }))
            .child(
                Input::new(input)
                    .small()
                    .bg(colors.ink(0.05))
                    .aria_label("Rename notebook"),
            )
    }

    pub(super) fn render_projects_section(
        &self,
        workspace: Option<Entity<crate::workspace::Workspace>>,
        project_root: Option<&PathBuf>,
        rename_target: Option<&(PathBuf, Entity<InputState>)>,
        colors: Colors,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::Stateful<Div>> {
        if let Some(workspace) = workspace {
            Some(self.render_workspace_projects_tree(workspace, rename_target, colors, cx))
        } else {
            self.render_open_notebooks_list(project_root, colors, window, cx)
        }
    }

    fn render_workspace_projects_tree(
        &self,
        workspace: Entity<crate::workspace::Workspace>,
        rename_target: Option<&(PathBuf, Entity<InputState>)>,
        colors: Colors,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Stateful<Div> {
        let projects = workspace.read(cx).projects(cx);
        let active_project = workspace.read(cx).active_project().map(Path::to_path_buf);
        let has_scratch = workspace.read(cx).has_scratch_tabs();
        let mut tree = div()
            .id("workspace-projects-tree")
            .role(Role::List)
            .aria_label("Projects")
            .max_h(px(260.))
            .overflow_y_scroll()
            .px_2()
            .py_2()
            .flex()
            .flex_col()
            .gap(px(2.));
        for (project_idx, root) in projects.into_iter().enumerate() {
            let is_active_project = active_project.as_ref() == Some(&root);
            let collapsed = workspace.read(cx).is_project_collapsed(&root);
            let name = root.file_name().map_or_else(
                || root.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            );
            let open_tabs = workspace.read(cx).tabs_for_project_for(
                Some(&root),
                cx.entity().entity_id(),
                self,
                cx,
            );
            let disk_files = if collapsed {
                Vec::new()
            } else {
                workspace.update(cx, |ws, _| ws.project_notebooks(&root))
            };
            tree = tree.child(render_project_group_row(
                &workspace,
                project_idx,
                &root,
                name,
                is_active_project,
                collapsed,
                colors,
            ));
            if !collapsed {
                for tab in &open_tabs {
                    tree = tree.child(self.render_open_tab_row(
                        &workspace,
                        &root,
                        tab,
                        rename_target,
                        colors,
                        cx,
                    ));
                }
                for (file_idx, file_path) in disk_files.into_iter().enumerate() {
                    if open_tabs.iter().any(|tab| {
                        crate::workspace::same_notebook_path(tab.path.as_deref(), &file_path)
                    }) {
                        continue;
                    }
                    let file_key = project_idx * 1024 + file_idx;
                    tree = tree.child(self.render_disk_file_row(
                        &workspace,
                        &root,
                        file_key,
                        file_path,
                        rename_target,
                        colors,
                        cx,
                    ));
                }
            }
        }
        if has_scratch {
            tree = self.append_scratch_section(tree, &workspace, colors, cx);
        }
        if !self.agents.has_project() {
            tree = tree.child(
                div()
                    .id("navigator-open-folder")
                    .mt_1()
                    .h(px(28.))
                    .px(px(8.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .cursor_pointer()
                    .text_size(px(12.))
                    .text_color(colors.muted)
                    .hover(|s| s.bg(colors.ink(0.07)).text_color(colors.foreground))
                    .on_click(cx.listener(|this, _, window, cx| this.pick_project(window, cx)))
                    .child(Icon::new(IconName::FolderOpen).xsmall())
                    .child("Open folder…"),
            );
        }
        tree
    }

    fn render_open_tab_row(
        &self,
        workspace: &Entity<crate::workspace::Workspace>,
        root: &Path,
        tab: &crate::workspace::TabInfo,
        rename_target: Option<&(PathBuf, Entity<InputState>)>,
        colors: Colors,
        cx: &Context<Self>,
    ) -> gpui_kit::Stateful<Div> {
        let tab_id = tab.id;
        let renaming = tab.path.as_ref().and_then(|p| {
            rename_target
                .filter(|(rp, _)| crate::workspace::same_notebook_path(Some(rp.as_path()), p))
                .map(|(_, input)| input)
        });
        if let Some(rename_input) = renaming {
            return div()
                .id(("sidebar-tab-rename", tab_id))
                .h(px(28.))
                .pl(px(22.))
                .pr(px(6.))
                .flex()
                .items_center()
                .child(self.render_inline_rename(rename_input, colors, cx));
        }
        let ws_tab = workspace.clone();
        let is_active = tab.active;
        let is_ipynb = tab
            .path
            .as_deref()
            .is_some_and(crate::workspace::is_ipynb_path);
        let row_group = SharedString::from(format!("sidebar-tab-grp-{tab_id}"));
        let menu_btn = tab.path.clone().map(|file_path| {
            self.render_file_menu_button(
                ("sidebar-tab-menu", tab_id),
                row_group.clone(),
                file_path,
                Some(root.to_path_buf()),
                cx,
            )
        });
        div()
            .id(("sidebar-tab", tab_id))
            .group(row_group)
            .h(px(26.))
            .pl(px(22.))
            .pr(px(6.))
            .flex()
            .items_center()
            .gap(px(5.))
            .cursor_pointer()
            .rounded(px(7.))
            .when(is_active, |el| el.bg(colors.plate_fill(true)))
            .hover(|el| el.bg(colors.ink(0.07)))
            .on_click(move |_, window, cx| {
                ws_tab.update(cx, |ws, cx| {
                    ws.select_tab(tab_id, window, cx);
                });
            })
            .child(
                div()
                    .flex_shrink_0()
                    .text_color(if is_active {
                        colors.accent
                    } else {
                        colors.muted
                    })
                    .child(Icon::new(IconName::FileText).xsmall()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.))
                    .font_weight(if is_active {
                        gpui_kit::FontWeight::MEDIUM
                    } else {
                        gpui_kit::FontWeight::NORMAL
                    })
                    .text_color(if is_active {
                        colors.foreground
                    } else {
                        colors.ink(0.82)
                    })
                    .child(tab.title.clone()),
            )
            .when(is_ipynb, |el| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .px(px(4.))
                        .bg(colors.ink(0.06))
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_size(px(9.))
                        .text_color(colors.muted)
                        .child("ipynb"),
                )
            })
            .when(tab.dirty, |el| {
                el.child(
                    div()
                        .size(px(6.))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(colors.accent),
                )
            })
            .children(menu_btn)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_disk_file_row(
        &self,
        workspace: &Entity<crate::workspace::Workspace>,
        root: &Path,
        file_key: usize,
        file_path: PathBuf,
        rename_target: Option<&(PathBuf, Entity<InputState>)>,
        colors: Colors,
        cx: &Context<Self>,
    ) -> gpui_kit::Stateful<Div> {
        let renaming = rename_target
            .filter(|(rp, _)| crate::workspace::same_notebook_path(Some(rp.as_path()), &file_path))
            .map(|(_, input)| input);
        if let Some(rename_input) = renaming {
            return div()
                .id(("sidebar-file-rename", file_key))
                .h(px(28.))
                .pl(px(22.))
                .pr(px(6.))
                .flex()
                .items_center()
                .child(self.render_inline_rename(rename_input, colors, cx));
        }
        let file_name = file_path.file_name().map_or_else(
            || file_path.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        let is_ipynb = crate::workspace::is_ipynb_path(&file_path);
        let ws_open = workspace.clone();
        let open_path = file_path.clone();
        let open_root = root.to_path_buf();
        let row_group = SharedString::from(format!("sidebar-file-grp-{file_key}"));
        let menu_btn = self.render_file_menu_button(
            ("sidebar-file-menu", file_key),
            row_group.clone(),
            file_path,
            Some(root.to_path_buf()),
            cx,
        );
        div()
            .id(("sidebar-file", file_key))
            .group(row_group)
            .h(px(26.))
            .pl(px(22.))
            .pr(px(6.))
            .flex()
            .items_center()
            .gap(px(5.))
            .cursor_pointer()
            .hover(|el| el.bg(colors.ink(0.06)))
            .on_click(move |_, window, cx| {
                ws_open.update(cx, |ws, cx| {
                    ws.open_path_in_tab(open_path.clone(), Some(open_root.clone()), window, cx);
                });
            })
            .child(
                div()
                    .flex_shrink_0()
                    .text_color(colors.ink(0.35))
                    .child(Icon::new(IconName::FileText).xsmall()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.))
                    .text_color(colors.muted)
                    .child(file_name),
            )
            .when(is_ipynb, |el| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .px(px(4.))
                        .bg(colors.ink(0.06))
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_size(px(9.))
                        .text_color(colors.muted)
                        .child("ipynb"),
                )
            })
            .child(menu_btn)
    }

    fn append_scratch_section(
        &self,
        mut tree: gpui_kit::Stateful<Div>,
        workspace: &Entity<crate::workspace::Workspace>,
        colors: Colors,
        cx: &Context<Self>,
    ) -> gpui_kit::Stateful<Div> {
        let scratch_tabs =
            workspace
                .read(cx)
                .tabs_for_project_for(None, cx.entity().entity_id(), self, cx);
        let ws_scratch_new = workspace.clone();
        tree = tree.child(
            row()
                .justify_between()
                .px(px(6.))
                .pt(px(4.))
                .pb(px(2.))
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(colors.muted)
                        .child("Scratch"),
                )
                .child(
                    div()
                        .id("scratch-new-tab")
                        .size(px(18.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .text_color(colors.muted)
                        .hover(|s| s.bg(colors.ink(0.1)).text_color(colors.foreground))
                        .tooltip(|w, cx| Tooltip::new("New Tab (⌘T)").build(w, cx))
                        .on_click(move |_, window, cx| {
                            ws_scratch_new.update(cx, |ws, cx| {
                                ws.new_tab(None, None, window, cx);
                            });
                        })
                        .child(Icon::new(IconName::Plus).xsmall()),
                ),
        );
        for tab in scratch_tabs {
            let ws_tab = workspace.clone();
            let tab_id = tab.id;
            let is_active = tab.active;
            tree = tree.child(
                div()
                    .id(("scratch-tab", tab_id))
                    .h(px(26.))
                    .px(px(8.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .cursor_pointer()
                    .rounded(px(7.))
                    .when(is_active, |el| el.bg(colors.plate_fill(true)))
                    .hover(|el| el.bg(colors.ink(0.07)))
                    .on_click(move |_, window, cx| {
                        ws_tab.update(cx, |ws, cx| {
                            ws.select_tab(tab_id, window, cx);
                        });
                    })
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(if is_active {
                                colors.accent
                            } else {
                                colors.muted
                            })
                            .child(Icon::new(IconName::FileText).xsmall()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.))
                            .font_weight(if is_active {
                                gpui_kit::FontWeight::MEDIUM
                            } else {
                                gpui_kit::FontWeight::NORMAL
                            })
                            .text_color(if is_active {
                                colors.foreground
                            } else {
                                colors.ink(0.82)
                            })
                            .child(tab.title),
                    )
                    .when(tab.dirty, |el| {
                        el.child(
                            div()
                                .size(px(6.))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(colors.accent),
                        )
                    }),
            );
        }
        tree
    }

    fn render_open_notebooks_list(
        &self,
        project_root: Option<&PathBuf>,
        colors: Colors,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<gpui_kit::Stateful<Div>> {
        let notebooks = crate::notebook_windows(cx)
            .filter(|(handle, path)| {
                *handle == window.window_handle()
                    || path
                        .as_ref()
                        .zip(project_root)
                        .is_some_and(|(p, root)| p.starts_with(root))
            })
            .map(|(handle, path)| {
                let current = handle == window.window_handle();
                let title = path.as_ref().and_then(|p| p.file_name()).map_or_else(
                    || "Untitled".to_owned(),
                    |name| name.to_string_lossy().into_owned(),
                );
                Button::new(SharedString::from(format!(
                    "notebook-window-{}",
                    handle.window_id().as_u64()
                )))
                .small()
                .ghost()
                .w_full()
                .h(px(26.))
                .px_2()
                .justify_start()
                .when(current, |button| button.bg(colors.plate_fill(true)))
                .accessibility_label(title.clone())
                .child(
                    row()
                        .gap(px(6.))
                        .min_w_0()
                        .w_full()
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_color(if current { colors.accent } else { colors.muted })
                                .child(Icon::new(IconName::FileText).xsmall()),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .text_size(px(12.))
                                .font_weight(if current {
                                    gpui_kit::FontWeight::MEDIUM
                                } else {
                                    gpui_kit::FontWeight::NORMAL
                                })
                                .text_color(if current {
                                    colors.foreground
                                } else {
                                    colors.ink(0.82)
                                })
                                .child(title),
                        ),
                )
                .toggled(current)
                .on_click(cx.listener(move |notebook, _, w, cx| {
                    if current && !Shell::navigator_pinned(w) {
                        notebook.close_project_picker(w, cx);
                    } else {
                        crate::focus_notebook(handle, cx);
                    }
                }))
            })
            .collect::<Vec<_>>();
        (!notebooks.is_empty()).then(|| {
            div()
                .id("open-notebooks")
                .role(Role::List)
                .aria_label("Open notebooks")
                .max_h(px(140.))
                .overflow_y_scroll()
                .px_2()
                .py_2()
                .flex()
                .flex_col()
                .gap(px(2.))
                .children(notebooks)
        })
    }
}

fn render_project_group_row(
    workspace: &Entity<crate::workspace::Workspace>,
    project_idx: usize,
    root: &Path,
    name: String,
    is_active_project: bool,
    collapsed: bool,
    colors: Colors,
) -> gpui_kit::Stateful<Div> {
    let ws_toggle = workspace.clone();
    let ws_select = workspace.clone();
    let ws_new_tab = workspace.clone();
    let ws_remove = workspace.clone();
    let root_toggle = root.to_path_buf();
    let root_select = root.to_path_buf();
    let root_new = root.to_path_buf();
    let root_remove = root.to_path_buf();
    let group = SharedString::from(format!("proj-row-{project_idx}"));
    let tooltip_root = root.display().to_string();
    div()
        .id(("project-group-row", project_idx))
        .group(group.clone())
        .h(px(28.))
        .px(px(6.))
        .flex()
        .items_center()
        .gap(px(5.))
        .cursor_pointer()
        .rounded(px(7.))
        .when(is_active_project, |el| el.bg(colors.ink(0.06)))
        .hover(|el| el.bg(colors.ink(0.08)))
        .tooltip(move |w, cx| Tooltip::new(tooltip_root.clone()).build(w, cx))
        .on_click(move |_, window, cx| {
            ws_select.update(cx, |ws, cx| {
                ws.select_project(Some(root_select.clone()), window, cx);
            });
        })
        .child(
            div()
                .id(("project-chevron", project_idx))
                .size(px(16.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .text_color(colors.muted)
                .hover(|s| s.bg(colors.ink(0.1)).text_color(colors.foreground))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    ws_toggle.update(cx, |ws, cx| {
                        ws.toggle_project_collapsed(root_toggle.clone(), cx);
                    });
                })
                .child(
                    Icon::new(if collapsed {
                        IconName::ChevronRight
                    } else {
                        IconName::ChevronDown
                    })
                    .xsmall(),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .text_color(if is_active_project {
                    colors.accent
                } else {
                    colors.muted
                })
                .child(
                    Icon::new(if collapsed {
                        IconName::Folder
                    } else {
                        IconName::FolderOpen
                    })
                    .xsmall(),
                ),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(12.))
                .font_weight(if is_active_project {
                    gpui_kit::FontWeight::MEDIUM
                } else {
                    gpui_kit::FontWeight::NORMAL
                })
                .text_color(if is_active_project {
                    colors.foreground
                } else {
                    colors.ink(0.8)
                })
                .child(name),
        )
        .child(
            div()
                .id(("project-new-tab", project_idx))
                .size(px(18.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .text_color(colors.muted)
                .opacity(0.)
                .group_hover(group.clone(), |d| d.opacity(1.))
                .hover(|s| s.bg(colors.ink(0.12)).text_color(colors.foreground))
                .tooltip(|w, cx| Tooltip::new("New Notebook Tab").build(w, cx))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    ws_new_tab.update(cx, |ws, cx| {
                        ws.new_tab(None, Some(root_new.clone()), window, cx);
                    });
                })
                .child(Icon::new(IconName::Plus).xsmall()),
        )
        .child(
            div()
                .id(("project-remove", project_idx))
                .size(px(18.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .text_color(colors.muted)
                .opacity(0.)
                .group_hover(group, |d| d.opacity(1.))
                .hover(|s| s.bg(colors.ink(0.12)).text_color(colors.foreground))
                .tooltip(|w, cx| Tooltip::new("Remove project").build(w, cx))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    ws_remove.update(cx, |ws, cx| {
                        ws.remove_project_folder(root_remove.clone(), cx);
                    });
                })
                .child(Icon::new(IconName::Close).xsmall()),
        )
}
