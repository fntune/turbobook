use super::*;
use crate::appearance::{Colors, NavigatorTab, Shell};
use gpui_kit::{
    Div, InteractiveElement as _, ParentElement as _, Role, StatefulInteractiveElement as _,
    Styled as _,
    assets::IconName,
    component::{ActiveTheme as _, Icon, Sizable as _},
    div,
    prelude::FluentBuilder as _,
};

/// Parse an opening CommonMark fenced code block delimiter (3+ backticks or tildes,
/// up to 3 leading spaces; backtick fences cannot contain backticks in the info string).
pub(crate) fn parse_fence_open(line: &str) -> Option<(char, usize, Option<String>)> {
    let stripped = line.strip_suffix('\r').unwrap_or(line);
    let leading = stripped.bytes().take_while(|&b| b == b' ').count();
    if leading > 3 {
        return None;
    }
    let rest = &stripped[leading..];
    let fence_char = rest.chars().next()?;
    if fence_char != '`' && fence_char != '~' {
        return None;
    }
    let fence_len = rest.bytes().take_while(|&b| b == fence_char as u8).count();
    if fence_len < 3 {
        return None;
    }
    let info = rest[fence_len..].trim();
    if fence_char == '`' && info.contains('`') {
        return None;
    }
    let language = info
        .split_whitespace()
        .next()
        .filter(|token| !token.is_empty())
        .map(str::to_owned);
    Some((fence_char, fence_len, language))
}

/// Check whether `line` closes a CommonMark fenced code block opened with `(fence_char, fence_len)`.
pub(crate) fn is_fence_close(line: &str, fence_char: char, fence_len: usize) -> bool {
    let stripped = line.strip_suffix('\r').unwrap_or(line);
    let leading = stripped.bytes().take_while(|&b| b == b' ').count();
    if leading > 3 {
        return false;
    }
    let rest = &stripped[leading..];
    let count = rest.bytes().take_while(|&b| b == fence_char as u8).count();
    count >= fence_len && rest[count..].bytes().all(|b| b == b' ' || b == b'\t')
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct OutlineHeading {
    pub cell_id: String,
    pub cell_index: usize,
    pub level: u8,
    pub title: String,
}

pub(crate) fn extract_outline_from_cells(
    cells: &[(String, CellKind, String)],
) -> Vec<OutlineHeading> {
    let mut headings = Vec::new();
    for (cell_index, (cell_id, kind, source)) in cells.iter().enumerate() {
        if *kind != CellKind::Markdown {
            continue;
        }
        let mut active_fence: Option<(char, usize)> = None;
        for line in source.lines() {
            if let Some((fence_char, fence_len)) = active_fence {
                if is_fence_close(line, fence_char, fence_len) {
                    active_fence = None;
                }
                continue;
            }
            if let Some((fence_char, fence_len, _)) = parse_fence_open(line) {
                active_fence = Some((fence_char, fence_len));
                continue;
            }
            let stripped = line.strip_suffix('\r').unwrap_or(line);
            let trimmed_start = stripped.trim_start_matches(' ');
            let leading_spaces = stripped.len() - trimmed_start.len();
            if leading_spaces > 3 {
                continue;
            }
            let hashes = trimmed_start.bytes().take_while(|&b| b == b'#').count();
            if !(1..=6).contains(&hashes) {
                continue;
            }
            let rest = &trimmed_start[hashes..];
            if !rest.is_empty() && !rest.starts_with(' ') && !rest.starts_with('\t') {
                continue;
            }
            let mut title = rest.trim();
            let without_hashes = title.trim_end_matches('#');
            if without_hashes.len() < title.len()
                && (without_hashes.is_empty() || without_hashes.ends_with([' ', '\t']))
            {
                title = without_hashes.trim();
            }
            if !title.is_empty() {
                headings.push(OutlineHeading {
                    cell_id: cell_id.clone(),
                    cell_index,
                    level: hashes as u8,
                    title: title.to_owned(),
                });
            }
        }
    }
    headings
}

impl Notebook {
    pub(crate) fn outline_headings(&self, cx: &App) -> Vec<OutlineHeading> {
        let Some(state) = &self.state else {
            return Vec::new();
        };
        let cells: Vec<(String, CellKind, String)> = state
            .cells
            .iter()
            .map(|cell| {
                let source = self
                    .fields
                    .get(&cell.id)
                    .map(|field| field.input.read(cx).value().to_string())
                    .unwrap_or_else(|| cell.source.clone());
                (cell.id.clone(), cell.kind, source)
            })
            .collect();
        extract_outline_from_cells(&cells)
    }

    pub(crate) fn show_outline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.agents.navigator_open() && self.shell.navigator_tab == NavigatorTab::Outline {
            self.close_project_picker(window, cx);
            return;
        }
        self.shell.navigator_tab = NavigatorTab::Outline;
        if !self.agents.navigator_open() {
            self.show_project_picker(window, cx);
        } else {
            self.persist_workspace_chrome(cx);
            cx.notify();
        }
    }

    pub(crate) fn jump_to_cell(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.collapsed_cells.remove(id) {
            self.remeasure(id);
        }
        self.reveal_row(id, cx);
        self.select_cell_command_mode(id, window, cx);
        if self.agents.navigator_open() && !Shell::navigator_pinned(window) {
            self.close_project_picker(window, cx);
        }
    }

    pub(super) fn render_outline(
        &self,
        colors: Colors,
        cx: &Context<Self>,
    ) -> gpui_kit::Stateful<Div> {
        let headings = self.outline_headings(cx);
        if headings.is_empty() {
            return div()
                .id("notebook-outline-empty")
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .px_3()
                .child(
                    div()
                        .size(px(28.))
                        .bg(colors.ink(0.05))
                        .rounded(px(9.))
                        .border_1()
                        .border_color(colors.stroke())
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(colors.muted)
                        .child(Icon::new(IconName::BookOpen).xsmall()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(colors.muted)
                        .child("No headings"),
                );
        }
        let mut list = div()
            .id("notebook-outline-list")
            .role(Role::List)
            .aria_label("Document outline")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px_2()
            .py_2()
            .flex()
            .flex_col()
            .gap(px(1.));
        for (idx, heading) in headings.into_iter().enumerate() {
            let active = self.active == heading.cell_id;
            let cell_id = heading.cell_id.clone();
            let indent = px(6. + f32::from(heading.level.saturating_sub(1).min(3)) * 12.);
            let level_tag = match heading.level {
                1 => "#",
                2 => "##",
                3 => "###",
                _ => "####",
            };
            let cell_badge = format!("{:02}", heading.cell_index + 1);
            list = list.child(
                div()
                    .id(("outline-heading", idx))
                    .h(px(26.))
                    .pl(indent)
                    .pr(px(8.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .cursor_pointer()
                    .rounded(px(7.))
                    .when(active, |el| el.bg(colors.plate_fill(true)))
                    .hover(|el| el.bg(colors.ink(0.07)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.jump_to_cell(&cell_id, window, cx);
                    }))
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_size(px(10.))
                            .text_color(if active {
                                colors.accent
                            } else {
                                colors.ink(0.38)
                            })
                            .child(level_tag),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.))
                            .font_weight(if heading.level == 1 || active {
                                gpui_kit::FontWeight::MEDIUM
                            } else {
                                gpui_kit::FontWeight::NORMAL
                            })
                            .text_color(if active {
                                colors.foreground
                            } else {
                                colors.ink(0.84)
                            })
                            .child(heading.title),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_size(px(10.))
                            .text_color(colors.muted)
                            .child(cell_badge),
                    ),
            );
        }
        list
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outline_respects_commonmark_backtick_in_info_string_rule() {
        let cells = vec![(
            "c1".into(),
            CellKind::Markdown,
            "```inline``` code span\n## Real Heading\n```python\n## Inside Fence\n```\n### After Fence"
                .into(),
        )];
        let headings = extract_outline_from_cells(&cells);
        assert_eq!(
            headings,
            vec![
                OutlineHeading {
                    cell_id: "c1".into(),
                    cell_index: 0,
                    level: 2,
                    title: "Real Heading".into(),
                },
                OutlineHeading {
                    cell_id: "c1".into(),
                    cell_index: 0,
                    level: 3,
                    title: "After Fence".into(),
                },
            ]
        );
    }
}
