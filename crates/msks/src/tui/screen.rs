//! A cell buffer with diff output: draw into `Screen`, then `diff` against
//! what is on the terminal and write only the changes.

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Color {
    #[default]
    Default,
    Red,
    Green,
    Yellow,
    Cyan,
    Gray,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Style {
    pub fg: Color,
    pub bold: bool,
    pub rev: bool,
}

impl Style {
    pub const fn fg(fg: Color) -> Self {
        Style {
            fg,
            bold: false,
            rev: false,
        }
    }
    pub const fn bold(mut self) -> Self {
        self.bold = true;
        self
    }
    pub const fn rev(mut self) -> Self {
        self.rev = true;
        self
    }
    fn sgr(self) -> String {
        let mut s = String::from("\x1b[0");
        if self.bold {
            s += ";1";
        }
        if self.rev {
            s += ";7";
        }
        s += match self.fg {
            Color::Default => "",
            Color::Red => ";31",
            Color::Green => ";32",
            Color::Yellow => ";33",
            Color::Cyan => ";36",
            Color::Gray => ";90",
        };
        s + "m"
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Cell {
    /// `'\0'` marks the right half of a double-width character.
    pub ch: char,
    pub style: Style,
}

const BLANK: Cell = Cell {
    ch: ' ',
    style: Style {
        fg: Color::Default,
        bold: false,
        rev: false,
    },
};

/// Display width of one character: 2 for CJK and wide symbols, 0 for
/// combining marks, otherwise 1.
pub fn char_width(c: char) -> usize {
    let u = c as u32;
    match u {
        0x0300..=0x036F | 0x200B..=0x200F | 0xFE00..=0xFE0F => 0,
        0x1100..=0x115F
        | 0x2E80..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE6F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x1F300..=0x1F64F
        | 0x1F900..=0x1F9FF
        | 0x20000..=0x3FFFD => 2,
        _ => 1,
    }
}

pub fn str_width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

/// Cut `s` to at most `w` columns, ending with `…` when it was shortened.
pub fn clip(s: &str, w: usize) -> String {
    if str_width(s) <= w {
        return s.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let cw = char_width(c);
        if used + cw + 1 > w {
            break;
        }
        out.push(c);
        used += cw;
    }
    if w > 0 {
        out.push('…');
    }
    out
}

#[derive(Clone)]
pub struct Screen {
    pub w: u16,
    pub h: u16,
    cells: Vec<Cell>,
}

impl Screen {
    pub fn new(w: u16, h: u16) -> Self {
        Screen {
            w,
            h,
            cells: vec![BLANK; w as usize * h as usize],
        }
    }

    pub fn cell(&self, x: u16, y: u16) -> Cell {
        self.cells[y as usize * self.w as usize + x as usize]
    }

    /// Write `s` at (x, y), clipped to the screen. Returns the column after it.
    pub fn put(&mut self, x: u16, y: u16, s: &str, st: Style) -> u16 {
        let mut x = x;
        if y >= self.h {
            return x;
        }
        for c in s.chars() {
            let cw = char_width(c);
            if cw == 0 {
                continue;
            }
            if x as usize + cw > self.w as usize {
                break;
            }
            let i = y as usize * self.w as usize + x as usize;
            self.cells[i] = Cell { ch: c, style: st };
            if cw == 2 {
                self.cells[i + 1] = Cell {
                    ch: '\0',
                    style: st,
                };
            }
            x += cw as u16;
        }
        x
    }

    pub fn fill(&mut self, x: u16, y: u16, w: u16, h: u16, st: Style) {
        for yy in y..(y + h).min(self.h) {
            for xx in x..(x + w).min(self.w) {
                self.cells[yy as usize * self.w as usize + xx as usize] =
                    Cell { ch: ' ', style: st };
            }
        }
    }

    /// A single-line box.
    pub fn boxed(&mut self, x: u16, y: u16, w: u16, h: u16, st: Style) {
        if w < 2 || h < 2 {
            return;
        }
        let hl = "─".repeat(w as usize - 2);
        self.put(x, y, &format!("╭{hl}╮"), st);
        self.put(x, y + h - 1, &format!("╰{hl}╯"), st);
        for yy in y + 1..y + h - 1 {
            self.put(x, yy, "│", st);
            self.put(x + w - 1, yy, "│", st);
        }
    }

    /// One line per row, trailing blanks trimmed (for tests).
    #[cfg(test)]
    pub fn text(&self) -> Vec<String> {
        (0..self.h)
            .map(|y| {
                let s: String = (0..self.w)
                    .map(|x| self.cell(x, y).ch)
                    .filter(|c| *c != '\0')
                    .collect();
                s.trim_end().to_string()
            })
            .collect()
    }

    /// Escape sequences that turn `prev` into `self`; everything when the
    /// sizes differ.
    pub fn diff(&self, prev: Option<&Screen>) -> String {
        let full = prev.is_none_or(|p| p.w != self.w || p.h != self.h);
        let mut out = String::new();
        if full {
            out.push_str("\x1b[0m\x1b[2J");
        }
        let mut cur: Option<Style> = None;
        let mut at: Option<(u16, u16)> = None;
        for y in 0..self.h {
            for x in 0..self.w {
                let c = self.cell(x, y);
                if c.ch == '\0' {
                    continue;
                }
                if !full && prev.is_some_and(|p| p.cell(x, y) == c) {
                    continue;
                }
                if full && c == BLANK {
                    continue;
                }
                if at != Some((x, y)) {
                    out.push_str(&format!("\x1b[{};{}H", y + 1, x + 1));
                }
                if cur != Some(c.style) {
                    out.push_str(&c.style.sgr());
                    cur = Some(c.style);
                }
                out.push(c.ch);
                at = Some((x + char_width(c.ch).max(1) as u16, y));
            }
        }
        if cur.is_some() {
            out.push_str("\x1b[0m");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_clips_and_wide_chars_take_two_cells() {
        let mut s = Screen::new(6, 1);
        s.put(0, 0, "a漢b", Style::default());
        assert_eq!(s.text(), ["a漢b"]);
        s.put(4, 0, "xyz", Style::default());
        assert_eq!(s.text(), ["a漢bxy"]);
        // a wide char that does not fit is dropped, not split
        let mut s = Screen::new(3, 1);
        s.put(2, 0, "漢", Style::default());
        assert_eq!(s.text(), [""]);
    }

    #[test]
    fn diff_writes_only_changes() {
        let mut a = Screen::new(10, 2);
        a.put(0, 0, "hello", Style::default());
        let mut b = a.clone();
        b.put(1, 0, "E", Style::fg(Color::Red));
        let d = b.diff(Some(&a));
        assert!(
            d.contains("\x1b[1;2H") && d.contains('E') && !d.contains("hello"),
            "{d:?}"
        );
        assert_eq!(a.diff(Some(&a)), "");
        assert!(a.diff(None).contains("\x1b[2J"));
    }

    #[test]
    fn clip_adds_ellipsis() {
        assert_eq!(clip("abcdef", 4), "abc…");
        assert_eq!(clip("abc", 4), "abc");
        assert_eq!(str_width(&clip("漢漢漢", 4)), 3);
    }
}
