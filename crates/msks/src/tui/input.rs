//! Terminal input: bytes from stdin → keys and mouse events (SGR mode).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Ctrl(char),
    Enter,
    Tab,
    BackTab,
    Esc,
    Backspace,
    Delete,
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
    /// Left click at column, row (0-based).
    Click(u16, u16),
    WheelUp,
    WheelDown,
}

/// Parse every complete key in `buf`, leaving an incomplete tail in it.
/// A lone ESC counts as the Escape key only when `flush` is set (nothing
/// else arrived after it).
pub fn parse(buf: &mut Vec<u8>, flush: bool) -> Vec<Key> {
    let mut keys = Vec::new();
    let mut i = 0;
    while i < buf.len() {
        let b = buf[i];
        match b {
            0x1b => {
                let rest = &buf[i + 1..];
                if rest.is_empty() {
                    if flush {
                        keys.push(Key::Esc);
                        i += 1;
                        continue;
                    }
                    break;
                }
                if rest[0] != b'[' && rest[0] != b'O' {
                    keys.push(Key::Esc);
                    i += 1;
                    continue;
                }
                // CSI / SS3: params then a final byte in 0x40..=0x7e
                let Some(end) = rest[1..].iter().position(|c| (0x40..=0x7e).contains(c)) else {
                    if flush {
                        i = buf.len();
                    }
                    break;
                };
                let body = &rest[1..end + 1];
                let fin = rest[end + 1];
                if let Some(k) = csi(rest[0], body, fin) {
                    keys.push(k);
                }
                i += 1 + 1 + end + 1;
            }
            0x0d | 0x0a => {
                keys.push(Key::Enter);
                i += 1;
            }
            0x09 => {
                keys.push(Key::Tab);
                i += 1;
            }
            0x7f | 0x08 => {
                keys.push(Key::Backspace);
                i += 1;
            }
            0x01..=0x1a => {
                keys.push(Key::Ctrl((b + 0x60) as char));
                i += 1;
            }
            0x20..=0x7e => {
                keys.push(Key::Char(b as char));
                i += 1;
            }
            _ if b >= 0xc0 => {
                let n = if b >= 0xf0 {
                    4
                } else if b >= 0xe0 {
                    3
                } else {
                    2
                };
                if buf.len() - i < n {
                    break;
                }
                if let Ok(s) = std::str::from_utf8(&buf[i..i + n]) {
                    keys.extend(s.chars().next().map(Key::Char));
                }
                i += n;
            }
            _ => i += 1,
        }
    }
    buf.drain(..i);
    keys
}

fn csi(intro: u8, body: &[u8], fin: u8) -> Option<Key> {
    let s = std::str::from_utf8(body).unwrap_or("");
    if intro == b'[' && s.starts_with('<') && (fin == b'M' || fin == b'm') {
        let mut p = s[1..].split(';').map(|n| n.parse::<u16>().unwrap_or(0));
        let (b, x, y) = (p.next()?, p.next()?, p.next()?);
        return match (b, fin) {
            (0, b'M') => Some(Key::Click(x.saturating_sub(1), y.saturating_sub(1))),
            (64, b'M') => Some(Key::WheelUp),
            (65, b'M') => Some(Key::WheelDown),
            _ => None,
        };
    }
    Some(match (fin, s) {
        (b'A', _) => Key::Up,
        (b'B', _) => Key::Down,
        (b'C', _) => Key::Right,
        (b'D', _) => Key::Left,
        (b'H', _) => Key::Home,
        (b'F', _) => Key::End,
        (b'Z', _) => Key::BackTab,
        (b'~', "3") => Key::Delete,
        (b'~', "5") => Key::PageUp,
        (b'~', "6") => Key::PageDown,
        (b'~', "1") | (b'~', "7") => Key::Home,
        (b'~', "4") | (b'~', "8") => Key::End,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(b: &[u8]) -> Vec<Key> {
        parse(&mut b.to_vec(), true)
    }

    #[test]
    fn plain_and_control_keys() {
        assert_eq!(
            p(b"a\r\t\x03\x13"),
            [
                Key::Char('a'),
                Key::Enter,
                Key::Tab,
                Key::Ctrl('c'),
                Key::Ctrl('s')
            ]
        );
        assert_eq!(p("ñ漢".as_bytes()), [Key::Char('ñ'), Key::Char('漢')]);
    }

    #[test]
    fn arrows_and_mouse() {
        assert_eq!(
            p(b"\x1b[A\x1b[B\x1b[C\x1b[D\x1b[Z"),
            [Key::Up, Key::Down, Key::Right, Key::Left, Key::BackTab]
        );
        assert_eq!(p(b"\x1bOA"), [Key::Up]);
        assert_eq!(
            p(b"\x1b[<0;10;5M\x1b[<0;10;5m\x1b[<64;1;1M\x1b[<65;1;1M"),
            [Key::Click(9, 4), Key::WheelUp, Key::WheelDown]
        );
        assert_eq!(p(b"\x1b[5~\x1b[3~"), [Key::PageUp, Key::Delete]);
    }

    #[test]
    fn lone_escape_and_split_sequences() {
        assert_eq!(p(b"\x1b"), [Key::Esc]);
        let mut b = b"\x1b".to_vec();
        assert!(parse(&mut b, false).is_empty() && b == b"\x1b");
        let mut b = b"\x1b[".to_vec();
        assert!(parse(&mut b, false).is_empty());
        b.extend_from_slice(b"A");
        assert_eq!(parse(&mut b, false), [Key::Up]);
        assert!(b.is_empty());
        // a split UTF-8 character waits for its tail
        let mut b = vec![0xe6, 0xbc];
        assert!(parse(&mut b, false).is_empty() && b.len() == 2);
    }
}
