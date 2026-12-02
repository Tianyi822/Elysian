use std::collections::VecDeque;

const CAPACITY: usize = 512 * 1024;
const BLOCK: usize = 16 * 1024;

pub(super) struct Replay {
    bytes: Box<[u8]>,
    pub(super) base: u64,
    pub(super) end: u64,
    modes: Modes,
}

impl Replay {
    pub(super) fn new() -> Self {
        Self {
            bytes: vec![0; CAPACITY].into_boxed_slice(),
            base: 0,
            end: 0,
            modes: Modes::default(),
        }
    }

    pub(super) fn push(&mut self, bytes: &[u8]) {
        debug_assert!(bytes.len() <= CAPACITY);
        while self.end - self.base + bytes.len() as u64 > CAPACITY as u64 {
            let start = index(self.base);
            self.modes.feed(&self.bytes[start..start + BLOCK]);
            self.base += BLOCK as u64;
        }
        let start = index(self.end);
        let first = bytes.len().min(CAPACITY - start);
        self.bytes[start..start + first].copy_from_slice(&bytes[..first]);
        self.bytes[..bytes.len() - first].copy_from_slice(&bytes[first..]);
        self.end += bytes.len() as u64;
    }

    pub(super) fn read(&self, from: u64, count: usize) -> Vec<u8> {
        debug_assert!(self.base <= from && from + count as u64 <= self.end);
        let start = index(from);
        let first = count.min(CAPACITY - start);
        let mut bytes = Vec::with_capacity(count);
        bytes.extend_from_slice(&self.bytes[start..start + first]);
        bytes.extend_from_slice(&self.bytes[..count - first]);
        bytes
    }

    pub(super) fn prefix(&self) -> Vec<u8> {
        self.modes.prefix()
    }
}

fn index(offset: u64) -> usize {
    (offset % CAPACITY as u64) as usize
}

#[derive(Default)]
enum Parser {
    #[default]
    Ground,
    Escape,
    Csi,
    String(usize),
}

// Only evicted bytes feed this parser. Emit the supported modes at the oldest
// retained offset, without interpreting or rewriting the data in the ring.
struct Modes {
    parser: Parser,
    params: Vec<u8>,
    cursor_keys: bool,
    origin: bool,
    wrap: bool,
    cursor: bool,
    paste: bool,
    alternate: Option<u16>,
    mouse: Option<u16>,
    mouse_encoding: Option<u16>,
    sgr: VecDeque<Vec<u8>>,
    sgr_bytes: usize,
}

impl Default for Modes {
    fn default() -> Self {
        Self {
            parser: Parser::Ground,
            params: Vec::new(),
            cursor_keys: false,
            origin: false,
            wrap: true,
            cursor: true,
            paste: false,
            alternate: None,
            mouse: None,
            mouse_encoding: None,
            sgr: VecDeque::new(),
            sgr_bytes: 0,
        }
    }
}

impl Modes {
    fn feed(&mut self, mut bytes: &[u8]) {
        while let Some((&byte, rest)) = bytes.split_first() {
            if matches!(self.parser, Parser::Ground) {
                let Some(escape) = bytes.iter().position(|&byte| byte == 0x1b) else {
                    return;
                };
                self.parser = Parser::Escape;
                bytes = &bytes[escape + 1..];
                continue;
            }
            bytes = rest;
            if byte == 0x1b {
                self.parser = Parser::Escape;
                continue;
            }
            self.parser = match self.parser {
                Parser::Escape => match byte {
                    b'[' => {
                        self.params.clear();
                        Parser::Csi
                    }
                    b']' | b'P' | b'X' | b'^' | b'_' => Parser::String(0),
                    b'c' => {
                        *self = Self::default();
                        Parser::Ground
                    }
                    _ => Parser::Ground,
                },
                Parser::Csi => match byte {
                    0x18 | 0x1a | 0x80..=0xff => Parser::Ground,
                    0x40..=0x7e => {
                        self.finish_csi(byte);
                        Parser::Ground
                    }
                    _ => {
                        if self.params.len() <= 61 {
                            self.params.push(byte);
                        }
                        Parser::Csi
                    }
                },
                Parser::String(n) => match byte {
                    0x07 | 0x18 | 0x1a => Parser::Ground,
                    _ if n + 1 >= 4096 => Parser::Ground,
                    _ => Parser::String(n + 1),
                },
                Parser::Ground => unreachable!(),
            };
        }
    }

    fn finish_csi(&mut self, final_byte: u8) {
        if self.params.len() > 61 {
            return;
        }
        let params = self.params.as_slice();
        match final_byte {
            b'm' if sgr_parameters(params) => {
                let mut sequence = Vec::from(b"\x1b[");
                sequence.extend_from_slice(if params.is_empty() { b"0" } else { params });
                sequence.push(b'm');
                self.sgr_bytes += sequence.len();
                self.sgr.push_back(sequence);
                while self.sgr_bytes > 448 {
                    self.sgr_bytes -= self.sgr.pop_front().unwrap().len();
                }
            }
            b'p' if params.strip_suffix(b"!").is_some_and(sgr_parameters) => {
                self.cursor_keys = false;
                self.origin = false;
                self.wrap = true;
                self.cursor = true;
                self.paste = false;
                self.sgr.clear();
                self.sgr_bytes = 0;
            }
            b'h' | b'l'
                if params.first() == Some(&b'?')
                    && params[1..].iter().all(|x| x.is_ascii_digit() || *x == b';') =>
            {
                let set = final_byte == b'h';
                for entry in params[1..]
                    .split(|&x| x == b';')
                    .filter(|part| !part.is_empty())
                {
                    let mode = entry.iter().fold(0_u16, |n, digit| {
                        n.saturating_mul(10)
                            .saturating_add(u16::from(*digit - b'0'))
                    });
                    match mode {
                        1 => self.cursor_keys = set,
                        6 => self.origin = set,
                        7 => self.wrap = set,
                        25 => self.cursor = set,
                        47 | 1047 | 1049 => self.alternate = set.then_some(mode),
                        2004 => self.paste = set,
                        9 | 1000 | 1002 | 1003 => self.mouse = set.then_some(mode),
                        1005 | 1006 | 1015 => self.mouse_encoding = set.then_some(mode),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn prefix(&self) -> Vec<u8> {
        let mut prefix = Vec::new();
        if let Some(mode) = self.alternate {
            append_mode(&mut prefix, mode, true);
        }
        for sequence in &self.sgr {
            prefix.extend_from_slice(sequence);
        }
        for (mode, set) in [(1, self.cursor_keys), (6, self.origin), (2004, self.paste)] {
            if set {
                append_mode(&mut prefix, mode, true);
            }
        }
        if prefix.is_empty()
            && self.wrap
            && self.cursor
            && self.mouse.is_none()
            && self.mouse_encoding.is_none()
        {
            return prefix;
        }
        append_mode(&mut prefix, 7, self.wrap);
        append_mode(&mut prefix, 25, self.cursor);
        for mode in [self.mouse, self.mouse_encoding].into_iter().flatten() {
            append_mode(&mut prefix, mode, true);
        }
        prefix
    }
}

fn sgr_parameters(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .all(|byte| byte.is_ascii_digit() || matches!(byte, b';' | b':'))
}

fn append_mode(bytes: &mut Vec<u8>, mode: u16, set: bool) {
    bytes.extend_from_slice(b"\x1b[?");
    bytes.extend_from_slice(mode.to_string().as_bytes());
    bytes.push(if set { b'h' } else { b'l' });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_keeps_original_bytes_and_tracks_only_evictions() {
        let mut ring = Replay::new();
        let mut first = vec![b'a'; BLOCK];
        first[..12].copy_from_slice(b"\x1b[?1h\x1b[?25l!");
        ring.push(&first);
        for _ in 1..32 {
            ring.push(&[b'b'; BLOCK]);
        }
        assert!(ring.prefix().is_empty());
        ring.push(&[0xff, 0, 0xf0]);
        assert_eq!(ring.base, BLOCK as u64);
        assert_eq!(ring.prefix(), b"\x1b[?1h\x1b[?7h\x1b[?25l");
        assert_eq!(ring.read(CAPACITY as u64 - 1, 4), [b'b', 0xff, 0, 0xf0]);
    }

    #[test]
    fn parser_ignores_unsupported_modes_and_preserves_split_sequences() {
        let mut modes = Modes::default();
        modes.feed(b"\x1b[?104");
        modes.feed(b"9h\x1b[31m\x1b[?1003h\x1b[?1006h\x1b[?1004h");
        assert_eq!(
            modes.prefix(),
            b"\x1b[?1049h\x1b[31m\x1b[?7h\x1b[?25h\x1b[?1003h\x1b[?1006h"
        );
        modes.feed(b"\x1b[!p\x1b]ignored\x07\x1bc");
        assert!(modes.prefix().is_empty());
    }
}
