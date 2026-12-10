//! A small text screen for the GUI console: bytes from the guest's serial
//! console in, plain lines out. It keeps a bounded scrollback, honours
//! `\n`, `\r`, backspace and the erase/cursor-move CSI codes shells use for
//! line editing, and drops every other escape sequence (colours, titles).
//! It is not a full terminal: no cursor addressing, no alternate screen.

#[derive(Clone, Copy, PartialEq)]
enum Esc {
    None,
    /// After ESC.
    Start,
    /// Inside `ESC [ …`.
    Csi,
    /// Inside `ESC ] …` until BEL or `ESC \`.
    Osc,
    /// ESC seen inside an OSC (maybe the `\` terminator).
    #[allow(clippy::enum_variant_names)]
    OscEsc,
}

pub struct Screen {
    lines: Vec<Vec<char>>,
    col: usize,
    esc: Esc,
    csi: String,
    /// An incomplete UTF-8 tail carried to the next feed.
    pending: Vec<u8>,
    max_lines: usize,
}

impl Screen {
    pub fn new(max_lines: usize) -> Self {
        Screen {
            lines: vec![Vec::new()],
            col: 0,
            esc: Esc::None,
            csi: String::new(),
            pending: Vec::new(),
            max_lines: max_lines.max(1),
        }
    }

    pub fn clear(&mut self) {
        *self = Screen::new(self.max_lines);
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
        let buf = std::mem::take(&mut self.pending);
        let (text, rest) = match std::str::from_utf8(&buf) {
            Ok(s) => (s.to_string(), Vec::new()),
            Err(e) => {
                let ok = e.valid_up_to();
                let tail = &buf[ok..];
                // Up to 3 bytes of a split character wait for the next feed;
                // anything else is invalid and becomes U+FFFD.
                if e.error_len().is_none() && tail.len() < 4 {
                    (
                        String::from_utf8_lossy(&buf[..ok]).into_owned(),
                        tail.to_vec(),
                    )
                } else {
                    (String::from_utf8_lossy(&buf).into_owned(), Vec::new())
                }
            }
        };
        self.pending = rest;
        for ch in text.chars() {
            self.put(ch);
        }
    }

    fn line(&mut self) -> &mut Vec<char> {
        self.lines.last_mut().expect("a line")
    }

    fn put(&mut self, ch: char) {
        match self.esc {
            Esc::Start => {
                self.esc = match ch {
                    '[' => {
                        self.csi.clear();
                        Esc::Csi
                    }
                    ']' => Esc::Osc,
                    _ => Esc::None,
                };
                return;
            }
            Esc::Csi => {
                if ('\u{40}'..='\u{7e}').contains(&ch) {
                    self.esc = Esc::None;
                    self.csi_final(ch);
                } else {
                    self.csi.push(ch);
                }
                return;
            }
            Esc::Osc => {
                match ch {
                    '\u{7}' => self.esc = Esc::None,
                    '\u{1b}' => self.esc = Esc::OscEsc,
                    _ => {}
                }
                return;
            }
            Esc::OscEsc => {
                self.esc = if ch == '\\' { Esc::None } else { Esc::Osc };
                return;
            }
            Esc::None => {}
        }
        match ch {
            '\u{1b}' => self.esc = Esc::Start,
            '\n' => {
                self.lines.push(Vec::new());
                self.col = 0;
                if self.lines.len() > self.max_lines {
                    self.lines.remove(0);
                }
            }
            '\r' => self.col = 0,
            '\u{8}' => self.col = self.col.saturating_sub(1),
            '\u{7}' => {}
            c if c.is_control() && c != '\t' => {}
            c => {
                let col = self.col;
                let line = self.line();
                while line.len() < col {
                    line.push(' ');
                }
                if col < line.len() {
                    line[col] = c;
                } else {
                    line.push(c);
                }
                self.col += 1;
            }
        }
    }

    fn csi_final(&mut self, f: char) {
        let n: usize = self
            .csi
            .trim_start_matches('?')
            .split(';')
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or(1)
            .max(1);
        match f {
            // Erase in line: to the end (0), to the start (1), all (2).
            'K' => {
                let mode: usize = self.csi.parse().unwrap_or(0);
                let col = self.col;
                let line = self.line();
                match mode {
                    0 => line.truncate(col),
                    1 => {
                        for c in line.iter_mut().take(col + 1) {
                            *c = ' ';
                        }
                    }
                    _ => line.clear(),
                }
            }
            'C' => self.col += n,
            'D' => self.col = self.col.saturating_sub(n),
            'G' => self.col = n - 1,
            // `P`: delete characters at the cursor (readline's backspace).
            'P' => {
                let col = self.col;
                let line = self.line();
                if col < line.len() {
                    let end = (col + n).min(line.len());
                    line.drain(col..end);
                }
            }
            _ => {}
        }
    }

    pub fn text(&self) -> String {
        self.lines
            .iter()
            .map(|l| l.iter().collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_cr_and_backspace() {
        let mut s = Screen::new(100);
        s.feed(b"login: \r\nroot\r\nabc\x08\x08X");
        assert_eq!(s.text(), "login: \nroot\naXc");
    }

    #[test]
    fn colours_and_titles_vanish_erase_works() {
        let mut s = Screen::new(100);
        s.feed(b"\x1b[1;32mok\x1b[0m \x1b]0;title\x07done\r\x1b[Kfresh");
        assert_eq!(s.text(), "fresh");
        // Readline's redraw: back up, delete, retype.
        let mut s = Screen::new(100);
        s.feed(b"$ ls\x08\x08\x1b[Kcat");
        assert_eq!(s.text(), "$ cat");
    }

    #[test]
    fn utf8_split_across_feeds_and_scrollback_cap() {
        let mut s = Screen::new(3);
        let e = "é".as_bytes();
        s.feed(&[b'a', e[0]]);
        s.feed(&[e[1], b'\n']);
        assert_eq!(s.text(), "aé\n");
        for i in 0..10 {
            s.feed(format!("l{i}\n").as_bytes());
        }
        assert_eq!(s.text(), "l8\nl9\n");
    }
}
