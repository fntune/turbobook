//! Interpret Python color and emphasis as Ratatui styles. Only the renderer writes to the terminal.
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

use super::visible_text;

pub(super) fn styled_lines(text: &str, base: Style, style: &mut Style) -> Vec<Line<'static>> {
    text.split_terminator('\n')
        .map(|line| {
            let mut spans = Vec::new();
            let mut rest = line;
            while let Some((plain, escape)) = rest.split_once('\x1b') {
                if !plain.is_empty() {
                    spans.push(Span::styled(visible_text(plain), *style));
                }
                if let Some(args) = escape.strip_prefix('[') {
                    let end = args
                        .find(|c: char| !c.is_ascii_digit() && c != ';')
                        .unwrap_or(args.len());
                    if end <= 96 && args[end..].starts_with('m') {
                        apply_sgr(&args[..end], base, style);
                        rest = &args[end + 1..];
                        continue;
                    }
                }
                spans.push(Span::styled("\\u{1b}", *style));
                rest = escape;
            }
            if !rest.is_empty() {
                spans.push(Span::styled(visible_text(rest), *style));
            }
            Line::from(spans)
        })
        .collect()
}

fn apply_sgr(parameters: &str, base: Style, style: &mut Style) {
    let mut params = parameters.split(';').map(|p| {
        if p.is_empty() {
            Some(0)
        } else {
            p.parse::<u16>().ok()
        }
    });
    while let Some(Some(code)) = params.next() {
        match code {
            0 => *style = base,
            1 => *style = style.add_modifier(Modifier::BOLD),
            2 => *style = style.add_modifier(Modifier::DIM),
            3 => *style = style.add_modifier(Modifier::ITALIC),
            4 => *style = style.add_modifier(Modifier::UNDERLINED),
            7 => *style = style.add_modifier(Modifier::REVERSED),
            9 => *style = style.add_modifier(Modifier::CROSSED_OUT),
            22 => *style = style.remove_modifier(Modifier::BOLD | Modifier::DIM),
            23 => *style = style.remove_modifier(Modifier::ITALIC),
            24 => *style = style.remove_modifier(Modifier::UNDERLINED),
            27 => *style = style.remove_modifier(Modifier::REVERSED),
            29 => *style = style.remove_modifier(Modifier::CROSSED_OUT),
            30..=37 => style.fg = Some(Color::Indexed((code - 30) as u8)),
            40..=47 => style.bg = Some(Color::Indexed((code - 40) as u8)),
            90..=97 => style.fg = Some(Color::Indexed((code - 90 + 8) as u8)),
            100..=107 => style.bg = Some(Color::Indexed((code - 100 + 8) as u8)),
            39 => style.fg = base.fg,
            49 => style.bg = base.bg,
            38 | 48 => {
                let mode = params.next().flatten();
                let mut component = || params.next().flatten().and_then(|n| u8::try_from(n).ok());
                let color = match mode {
                    Some(5) => component().map(Color::Indexed),
                    Some(2) => match (component(), component(), component()) {
                        (Some(r), Some(g), Some(b)) => Some(Color::Rgb(r, g, b)),
                        _ => None,
                    },
                    _ => return,
                };
                if let Some(color) = color {
                    if code == 38 {
                        style.fg = Some(color)
                    } else {
                        style.bg = Some(color)
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_span_lines_and_other_control_sequences_remain_text() {
        let base = Style::new();
        let mut style = base;
        let lines = styled_lines(
            "\x1b[31mfirst\nsecond\x1b[0m!\x1b]52;c;x\x07",
            base,
            &mut style,
        );
        assert_eq!(lines[1].spans[0].style.fg, Some(Color::Indexed(1)));
        assert_eq!(lines[1].spans[1].style.fg, None);
        assert_eq!(lines[1].to_string(), "second!\\u{1b}]52;c;x\\u{7}");
    }
}
