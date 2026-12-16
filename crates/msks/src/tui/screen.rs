//! A cell buffer with diff output: draw into `Screen`, then `diff` against
//! what is on the terminal and write only the changes.

use std::sync::atomic::{AtomicU8, Ordering};

/// How many colors the terminal gets: 0 none (`NO_COLOR`), 1 the basic 16,
/// 2 the 256-color palette.
static DEPTH: AtomicU8 = AtomicU8::new(2);

pub fn set_depth(d: u8) {
    DEPTH.store(d, Ordering::Relaxed);
}

/// Pick the depth from the environment (`NO_COLOR`, `TERM`, `COLORTERM`).
pub fn detect_depth(no_color: Option<&str>, term: Option<&str>, colorterm: Option<&str>) -> u8 {
    if no_color.is_some_and(|v| !v.is_empty()) {
        return 0;
    }
    let term = term.unwrap_or("");
    if term == "dumb" {
        return 0;
    }
    if term.contains("256") || colorterm.is_some_and(|c| c == "truecolor" || c == "24bit") {
        return 2;
    }
    if term == "linux" || term == "vt100" || term == "ansi" {
        return 1;
    }
    // xterm, screen, tmux… nearly all of them do 256 today
    if term.starts_with("xterm") || term.starts_with("screen") || term.starts_with("tmux") {
        return 2;
    }
    1
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Color {
    #[default]
    Default,
    /// An index in the 256-color palette.
    Idx(u8),
}

impl Color {
    pub const RED: Color = Color::Idx(203);
    pub const GREEN: Color = Color::Idx(78);
    pub const YELLOW: Color = Color::Idx(221);
    pub const CYAN: Color = Color::Idx(80);
    pub const BLUE: Color = Color::Idx(75);
    pub const MAGENTA: Color = Color::Idx(176);
    pub const GRAY: Color = Color::Idx(245);
    pub const FAINT: Color = Color::Idx(240);
    pub const BLACK: Color = Color::Idx(16);
    pub const WHITE: Color = Color::Idx(231);
}

/// Nearest of the 16 basic colors for a 256-palette index.
fn to16(i: u8) -> u8 {
    const BASE: [(i32, i32, i32); 16] = [
        (0, 0, 0),
        (205, 49, 49),
        (13, 188, 121),
        (229, 229, 16),
        (36, 114, 200),
        (188, 63, 188),
        (17, 168, 205),
        (229, 229, 229),
        (102, 102, 102),
        (241, 76, 76),
        (35, 209, 139),
        (245, 245, 67),
        (59, 142, 234),
        (214, 112, 214),
        (41, 184, 219),
        (255, 255, 255),
    ];
    if i < 16 {
        return i;
    }
    let (r, g, b) = if i >= 232 {
        let v = 8 + (i as i32 - 232) * 10;
        (v, v, v)
    } else {
        let n = i as i32 - 16;
        let c = |x: i32| if x == 0 { 0 } else { 55 + x * 40 };
        (c(n / 36), c(n / 6 % 6), c(n % 6))
    };
    (0..16u8)
        .min_by_key(|k| {
            let (a, bb, cc) = BASE[*k as usize];
            (a - r).pow(2) + (bb - g).pow(2) + (cc - b).pow(2)
        })
        .unwrap_or(7)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Style {
    pub fg: Color,
    pub bg: Color,
    pub bold: bool,
    pub rev: bool,
    pub ul: bool,
}

impl Style {
    pub const fn fg(fg: Color) -> Self {
        Style {
            fg,
            bg: Color::Default,
            bold: false,
            rev: false,
            ul: false,
        }
    }
    pub const fn on(mut self, bg: Color) -> Self {
        self.bg = bg;
        self
    }
    pub const fn bold(mut self) -> Self {
        self.bold = true;
        self
    }
    pub const fn rev(mut self) -> Self {
        self.rev = true;
        self
    }
    pub const fn ul(mut self) -> Self {
        self.ul = true;
        self
    }
    fn sgr(self) -> String {
        let depth = DEPTH.load(Ordering::Relaxed);
        let mut s = String::from("\x1b[0");
        if self.bold {
            s += ";1";
        }
        if self.ul {
            s += ";4";
        }
        // Without color a filled button still has to look like one.
        if self.rev || (depth == 0 && self.bg != Color::Default) {
            s += ";7";
        }
        let code = |c: Color, base: u8| -> String {
            let Color::Idx(i) = c else {
                return String::new();
            };
            match depth {
                0 => String::new(),
                1 => {
                    let n = to16(i);
                    if n < 8 {
                        format!(";{}", base + n)
                    } else {
                        format!(";{}", base + 60 + n - 8)
                    }
                }
                _ => format!(";{};5;{i}", base + 8),
            }
        };
        s += &code(self.fg, 30);
        s += &code(self.bg, 40);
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
    style: Style::fg(Color::Default),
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
        b.put(1, 0, "E", Style::fg(Color::RED));
        let d = b.diff(Some(&a));
        assert!(
            d.contains("\x1b[1;2H") && d.contains('E') && !d.contains("hello"),
            "{d:?}"
        );
        assert_eq!(a.diff(Some(&a)), "");
        assert!(a.diff(None).contains("\x1b[2J"));
    }

    #[test]
    fn depth_follows_the_environment() {
        assert_eq!(detect_depth(Some("1"), Some("xterm-256color"), None), 0);
        assert_eq!(detect_depth(Some(""), Some("xterm-256color"), None), 2);
        assert_eq!(detect_depth(None, Some("linux"), None), 1);
        assert_eq!(detect_depth(None, Some("xterm"), Some("truecolor")), 2);
        assert_eq!(detect_depth(None, Some("dumb"), None), 0);
    }

    #[test]
    fn basic_colors_are_close() {
        assert_eq!(to16(203), 9); // light red
        assert_eq!(to16(2), 2);
        assert_eq!(to16(16), 0);
        assert_eq!(to16(231), 15);
    }

    #[test]
    fn clip_adds_ellipsis() {
        assert_eq!(clip("abcdef", 4), "abc…");
        assert_eq!(clip("abc", 4), "abc");
        assert_eq!(str_width(&clip("漢漢漢", 4)), 3);
    }
}
