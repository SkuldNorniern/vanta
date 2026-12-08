//! Scrollback rows packed down. Lines that left the screen don't change, so
//! they keep their text as utf-8 and their style as runs, not a full `Cell`
//! per column. A plain 120 column line goes from 6.7 KB to about 200 bytes.

use std::sync::Arc;

use super::reflow::Row;
use super::{Attrs, Cell, CellKind, Color};

/// What a run of cells holds. The `u8` is the cell width.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Shape {
    /// `len` blank cells, no text.
    Empty(u8),
    /// `len` cells, one scalar each.
    Char(u8),
    /// `len` wide glyphs, one scalar each, each with its plain continuation.
    Pair,
    /// One cell, `len` bytes of text.
    Cluster(u8),
    /// `len` continuation cells that lost their glyph.
    Continuation(u8),
}

#[derive(Clone, PartialEq, Debug)]
struct Run {
    shape: Shape,
    len: u32,
    /// Index into `links` plus one, 0 for none.
    link: u32,
    attrs: Attrs,
    fg: Color,
    bg: Color,
    underline_color: Color,
}

impl Run {
    fn same_style(&self, other: &Run) -> bool {
        self.link == other.link
            && self.attrs == other.attrs
            && self.fg == other.fg
            && self.bg == other.bg
            && self.underline_color == other.underline_color
    }
}

/// A [`Row`] at rest. Unpacks to the same cells it came from.
#[derive(Clone, Debug)]
pub(crate) struct Packed {
    text: Box<str>,
    runs: Box<[Run]>,
    links: Box<[Arc<str>]>,
    cols: u32,
    wrapped: bool,
}

impl Packed {
    pub(crate) fn new(row: &Row) -> Self {
        let cells = &row.cells;
        let blank = Cell::blank();
        // past `used` every cell is blank already
        let end = row
            .used_cells()
            .iter()
            .rposition(|c| *c != blank)
            .map_or(0, |i| i + 1);
        let mut text = String::new();
        let mut runs: Vec<Run> = Vec::new();
        let mut links: Vec<Arc<str>> = Vec::new();
        let mut i = 0;
        while i < end {
            let cell = &cells[i];
            let mut step = 1;
            let (shape, len) = match &cell.kind {
                CellKind::Empty => (Shape::Empty(cell.width), 1),
                CellKind::Char(c) if pairs(cells, i) => {
                    text.push(*c);
                    step = 2;
                    (Shape::Pair, 1)
                }
                CellKind::Char(c) => {
                    text.push(*c);
                    (Shape::Char(cell.width), 1)
                }
                CellKind::Cluster(s) => {
                    text.push_str(s);
                    (Shape::Cluster(cell.width), s.len() as u32)
                }
                CellKind::Continuation => (Shape::Continuation(cell.width), 1),
            };
            let link = cell.hyperlink.as_ref().map_or(0, |uri| {
                let at = links.iter().position(|l| l == uri).unwrap_or_else(|| {
                    links.push(Arc::clone(uri));
                    links.len() - 1
                });
                at as u32 + 1
            });
            let run = Run {
                shape,
                len,
                link,
                attrs: cell.attrs,
                fg: cell.fg,
                bg: cell.bg,
                underline_color: cell.underline_color,
            };
            match runs.last_mut() {
                Some(last)
                    if last.same_style(&run)
                        && last.shape == shape
                        && !matches!(shape, Shape::Cluster(_)) =>
                {
                    last.len += 1;
                }
                _ => runs.push(run),
            }
            i += step;
        }
        Self {
            text: text.into_boxed_str(),
            runs: runs.into_boxed_slice(),
            links: links.into_boxed_slice(),
            cols: cells.len() as u32,
            wrapped: row.wrapped,
        }
    }

    pub(crate) fn wrapped(&self) -> bool {
        self.wrapped
    }

    /// The row's cells into `out`, so a walk over many rows can reuse one
    /// buffer.
    pub(crate) fn unpack_into(&self, out: &mut Vec<Cell>) {
        out.clear();
        out.reserve(self.cols as usize);
        let mut rest: &str = &self.text;
        let mut next = || {
            let mut chars = rest.chars();
            let c = chars.next().unwrap_or(' ');
            rest = chars.as_str();
            c
        };
        for run in &self.runs {
            let styled = |kind: CellKind, width: u8| Cell {
                kind,
                width,
                fg: run.fg,
                bg: run.bg,
                underline_color: run.underline_color,
                hyperlink: match run.link {
                    0 => None,
                    n => self.links.get(n as usize - 1).cloned(),
                },
                attrs: run.attrs,
            };
            match run.shape {
                Shape::Empty(w) => out.extend((0..run.len).map(|_| styled(CellKind::Empty, w))),
                Shape::Continuation(w) => {
                    out.extend((0..run.len).map(|_| styled(CellKind::Continuation, w)));
                }
                Shape::Char(w) => {
                    for _ in 0..run.len {
                        out.push(styled(CellKind::Char(next()), w));
                    }
                }
                Shape::Pair => {
                    for _ in 0..run.len {
                        out.push(styled(CellKind::Char(next()), 2));
                        out.push(Cell::continuation());
                    }
                }
                Shape::Cluster(w) => {
                    let mut s = String::with_capacity(run.len as usize);
                    let mut left = run.len as usize;
                    while left > 0 {
                        let c = next();
                        left = left.saturating_sub(c.len_utf8());
                        s.push(c);
                    }
                    out.push(styled(CellKind::Cluster(s.into_boxed_str()), w));
                }
            }
        }
        out.resize(self.cols as usize, Cell::blank());
    }

    pub(crate) fn row(&self) -> Row {
        let mut cells = Vec::new();
        self.unpack_into(&mut cells);
        Row::new(cells, self.wrapped)
    }
}

/// Whether the wide glyph at `i` has its plain continuation right after it.
fn pairs(cells: &[Cell], i: usize) -> bool {
    cells[i].width == 2 && cells.get(i + 1).is_some_and(|c| *c == Cell::continuation())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn char_cell(c: char, width: u8) -> Cell {
        Cell {
            kind: CellKind::Char(c),
            width,
            ..Cell::blank()
        }
    }

    fn round_trip(cells: Vec<Cell>, wrapped: bool) {
        let row = Row::new(cells, wrapped);
        assert_eq!(Packed::new(&row).row(), row);
    }

    #[test]
    fn blank_and_padded_rows() {
        round_trip(vec![Cell::blank(); 8], false);
        round_trip(Vec::new(), false);
        let mut cells = vec![Cell::blank(); 8];
        cells[2] = char_cell('x', 1);
        round_trip(cells, true);
    }

    #[test]
    fn wide_glyphs_clusters_and_strays() {
        let cluster = Cell {
            kind: CellKind::Cluster("e\u{301}".into()),
            ..Cell::blank()
        };
        let lone_scalar = Cell {
            kind: CellKind::Cluster("e".into()),
            ..Cell::blank()
        };
        let stray = Cell {
            bg: Color::Indexed(3),
            ..Cell::continuation()
        };
        round_trip(
            vec![
                char_cell('가', 2),
                Cell::continuation(),
                char_cell('나', 2),
                Cell::continuation(),
                cluster.clone(),
                cluster,
                lone_scalar,
                char_cell('다', 2),
                stray,
                Cell::continuation(),
                char_cell('라', 2),
            ],
            false,
        );
    }

    #[test]
    fn styles_and_links_survive() {
        let link: Arc<str> = "https://x.dev".into();
        let mut cells = vec![Cell::blank(); 6];
        cells[0] = Cell {
            fg: Color::Rgb(1, 2, 3),
            attrs: Attrs::BOLD,
            hyperlink: Some(Arc::clone(&link)),
            ..char_cell('a', 1)
        };
        cells[1] = Cell {
            hyperlink: Some(link),
            ..cells[0].clone()
        };
        cells[2] = Cell {
            hyperlink: Some("https://y.dev".into()),
            underline_color: Color::Indexed(9),
            ..char_cell('b', 1)
        };
        // a coloured blank is no plain blank
        cells[4].bg = Color::Indexed(1);
        round_trip(cells, false);
    }

    #[test]
    fn random_rows_come_back_whole() {
        let mut seed = 0x2545_f491u32;
        let mut roll = move |n: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed % n
        };
        for _ in 0..500 {
            let mut cells = Vec::new();
            for _ in 0..roll(40) {
                let mut cell = match roll(6) {
                    0 => Cell::blank(),
                    1 => Cell::continuation(),
                    2 => char_cell('한', 2),
                    3 => Cell {
                        kind: CellKind::Cluster("🧑\u{200d}💻".into()),
                        width: 2,
                        ..Cell::blank()
                    },
                    _ => char_cell(char::from(b'a' + roll(26) as u8), 1),
                };
                if roll(3) == 0 {
                    cell.fg = Color::Indexed(roll(4) as u8);
                }
                if roll(9) == 0 {
                    cell.hyperlink = Some(format!("https://{}.dev", roll(3)).into());
                }
                cells.push(cell);
            }
            round_trip(cells, roll(2) == 0);
        }
    }

    #[test]
    fn a_plain_line_stays_small() {
        let mut cells = vec![Cell::blank(); 120];
        for cell in &mut cells[..80] {
            *cell = char_cell('x', 1);
        }
        let packed = Packed::new(&Row::new(cells, false));
        assert_eq!(packed.runs.len(), 1);
        assert_eq!(packed.text.len(), 80);
    }
}
