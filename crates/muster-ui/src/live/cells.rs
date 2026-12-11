//! Writes ratatui's cells to the pane as escapes, only those that changed. It never
//! reads the terminal: the spike's black-pane bug came from a backend that asked for
//! the cursor position and raced the input thread for the reply.

use std::fmt::Write as _;

use ratatui_core::buffer::Buffer;
use ratatui_core::style::{Color, Modifier};

/// Writes the escapes that turn `prev` into `next` on the pane, or draw all of `next`
/// when there is no `prev` of its size.
pub(crate) fn draw(out: &mut String, prev: Option<&Buffer>, next: &Buffer) {
    let same_size = prev.is_some_and(|p| p.area == next.area);
    let changed: Vec<(u16, u16, &ratatui_core::buffer::Cell)> = match prev {
        Some(p) if same_size => p.diff(next),
        _ => {
            let area = next.area;
            (area.y..area.bottom())
                .flat_map(|y| (area.x..area.right()).map(move |x| (x, y)))
                .map(|(x, y)| (x, y, &next[(x, y)]))
                .collect()
        }
    };
    let mut cursor: Option<(u16, u16)> = None;
    let mut style: Option<(Color, Color, Modifier)> = None;
    for (x, y, cell) in changed {
        if cursor != Some((x, y)) {
            let _ = write!(out, "\x1b[{};{}H", y + 1, x + 1);
        }
        let want = (cell.fg, cell.bg, cell.modifier);
        if style != Some(want) {
            sgr(out, cell.fg, cell.bg, cell.modifier);
            style = Some(want);
        }
        out.push_str(cell.symbol());
        cursor = Some((x + 1, y));
    }
    out.push_str("\x1b[0m");
}

fn sgr(out: &mut String, fg: Color, bg: Color, modifier: Modifier) {
    out.push_str("\x1b[0");
    if modifier.contains(Modifier::BOLD) {
        out.push_str(";1");
    }
    if modifier.contains(Modifier::UNDERLINED) {
        out.push_str(";4");
    }
    if let Color::Rgb(r, g, b) = fg {
        let _ = write!(out, ";38;2;{r};{g};{b}");
    }
    if let Color::Rgb(r, g, b) = bg {
        let _ = write!(out, ";48;2;{r};{g};{b}");
    }
    out.push('m');
}

#[cfg(test)]
mod tests {
    use ratatui_core::buffer::Buffer;
    use ratatui_core::layout::Rect;
    use ratatui_core::style::{Color, Style};

    use super::draw;

    #[test]
    fn only_changed_cells_are_written_after_the_first_frame() {
        let area = Rect::new(0, 0, 6, 2);
        let mut a = Buffer::empty(area);
        a.set_string(0, 0, "abc", Style::default().fg(Color::Rgb(1, 2, 3)));
        let mut first = String::new();
        draw(&mut first, None, &a);
        assert!(first.contains("38;2;1;2;3"));
        let mut b = a.clone();
        b.set_string(4, 1, "z", Style::default());
        let mut second = String::new();
        draw(&mut second, Some(&a), &b);
        assert_eq!(second, "\x1b[2;5H\x1b[0mz\x1b[0m");
    }
}
