//! dcs strings that ask something back: DECRQSS (`DCS $ q`) for the pen,
//! margins and cursor shape, and XTGETTCAP (`DCS + q`) for terminfo caps.
//! everything else in a dcs (sixel and the like) is dropped.

use std::mem;

use super::{Attrs, Color, CursorStyle, Vt};

/// longest dcs kept; a query is a few bytes, a picture is skipped.
pub(super) const MAX_DCS: usize = 1024;

/// the caps XTGETTCAP answers, by terminfo name.
const CAPS: &[(&str, &str)] = &[
    ("TN", "xterm-256color"),
    ("name", "xterm-256color"),
    ("Co", "256"),
    ("colors", "256"),
    ("RGB", "8/8/8"),
    ("Tc", ""),
    ("Ss", "\x1b[%p1%d q"),
    ("Se", "\x1b[2 q"),
    ("Smulx", "\x1b[4:%p1%dm"),
    (
        "Setulc",
        "\x1b[58:2::%p1%{65536}%/%d:%p1%{256}%/%{255}%&%d:%p1%{255}%&%d%;m",
    ),
    ("Sync", "\x1b[?2026%?%p1%{1}%-%tl%eh%;"),
    ("BE", "\x1b[?2004h"),
    ("BD", "\x1b[?2004l"),
    ("PS", "\x1b[200~"),
    ("PE", "\x1b[201~"),
    ("fsl", "\x07"),
    ("tsl", "\x1b]2;"),
    ("smcup", "\x1b[?1049h"),
    ("rmcup", "\x1b[?1049l"),
    ("kmous", "\x1b[<"),
];

fn hex(text: &str) -> String {
    text.bytes().map(|b| format!("{b:02X}")).collect()
}

fn unhex(text: &str) -> Option<String> {
    if text.len() % 2 != 0 {
        return None;
    }
    let bytes: Option<Vec<u8>> = (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect();
    String::from_utf8(bytes?).ok()
}

/// sgr params for a colour: `base` is 30 for fg, 40 for bg, 50 for the
/// underline (which has no short form).
fn color_sgr(out: &mut Vec<String>, color: Color, base: u32) {
    match color {
        Color::Default => {}
        Color::Indexed(i) if i < 8 && base != 50 => out.push((base + u32::from(i)).to_string()),
        Color::Indexed(i) if i < 16 && base != 50 => {
            out.push((base + 60 + u32::from(i) - 8).to_string())
        }
        Color::Indexed(i) => out.push(format!("{}:5:{i}", base + 8)),
        Color::Rgb(r, g, b) => out.push(format!("{}:2::{r}:{g}:{b}", base + 8)),
    }
}

impl Vt {
    /// the dcs string just ended.
    pub(super) fn finish_dcs(&mut self) {
        let buf = mem::take(&mut self.dcs_buf);
        if self.dcs_over {
            self.dcs_over = false;
            return;
        }
        if let Some(query) = buf.strip_prefix("$q") {
            let reply = match self.decrqss(query) {
                Some(value) => format!("\x1bP1$r{value}\x1b\\"),
                None => "\x1bP0$r\x1b\\".to_owned(),
            };
            self.reply(&reply);
        } else if let Some(names) = buf.strip_prefix("+q") {
            for name in names.split(';').take(32) {
                let cap = unhex(name).and_then(|n| CAPS.iter().find(|(k, _)| *k == n));
                let reply = match cap {
                    Some((_, "")) => format!("\x1bP1+r{name}\x1b\\"),
                    Some((_, value)) => format!("\x1bP1+r{name}={}\x1b\\", hex(value)),
                    None => format!("\x1bP0+r{name}\x1b\\"),
                };
                self.reply(&reply);
            }
        }
    }

    /// the setting `query` names, as the sequence that would set it.
    fn decrqss(&self, query: &str) -> Option<String> {
        Some(match query {
            "m" => format!("{}m", self.pen_sgr()),
            "r" => format!("{};{}r", self.scroll_top + 1, self.scroll_bottom + 1),
            " q" => {
                let n = match self.cursor_style {
                    CursorStyle::Default => 0,
                    CursorStyle::BlinkingBlock => 1,
                    CursorStyle::SteadyBlock => 2,
                    CursorStyle::BlinkingUnderline => 3,
                    CursorStyle::SteadyUnderline => 4,
                    CursorStyle::BlinkingBar => 5,
                    CursorStyle::SteadyBar => 6,
                };
                format!("{n} q")
            }
            "\"p" => "62;1\"p".to_owned(),
            "\"q" => "0\"q".to_owned(),
            _ => return None,
        })
    }

    /// the pen as sgr params, `0` first so it sets the pen whole.
    fn pen_sgr(&self) -> String {
        let attrs = self.pen.attrs;
        let mut out = vec!["0".to_owned()];
        let flags: [(Attrs, &str); 8] = [
            (Attrs::BOLD, "1"),
            (Attrs::DIM, "2"),
            (Attrs::ITALIC, "3"),
            (Attrs::BLINK, "5"),
            (Attrs::INVERSE, "7"),
            (Attrs::HIDDEN, "8"),
            (Attrs::STRIKE, "9"),
            (Attrs::OVERLINE, "53"),
        ];
        for (flag, code) in flags {
            if attrs.contains(flag) {
                out.push(code.to_owned());
            }
        }
        if attrs.contains(Attrs::UNDERLINE) {
            let shape = [
                (Attrs::DOUBLE_UNDERLINE, "4:2"),
                (Attrs::CURLY_UNDERLINE, "4:3"),
                (Attrs::DOTTED_UNDERLINE, "4:4"),
                (Attrs::DASHED_UNDERLINE, "4:5"),
            ]
            .into_iter()
            .find(|(f, _)| attrs.contains(*f))
            .map_or("4", |(_, s)| s);
            out.push(shape.to_owned());
        }
        color_sgr(&mut out, self.pen.fg, 30);
        color_sgr(&mut out, self.pen.bg, 40);
        color_sgr(&mut out, self.pen.underline_color, 50);
        out.join(";")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::iter::repeat_n;

    fn ask(vt: &mut Vt, q: &[u8]) -> String {
        vt.process(q);
        String::from_utf8(vt.take_response().unwrap_or_default()).expect("ascii")
    }

    #[test]
    fn decrqss_tells_the_pen_margins_and_cursor() {
        let mut vt = Vt::new(20, 10);
        vt.process(b"\x1b[1;3;4:3;31;48;5;200;58;2;1;2;3m");
        assert_eq!(
            ask(&mut vt, b"\x1bP$qm\x1b\\"),
            "\x1bP1$r0;1;3;4:3;31;48:5:200;58:2::1:2:3m\x1b\\"
        );
        vt.process(b"\x1b[0;91m");
        assert_eq!(ask(&mut vt, b"\x1bP$qm\x1b\\"), "\x1bP1$r0;91m\x1b\\");
        vt.process(b"\x1b[3;8r\x1b[5 q");
        assert_eq!(ask(&mut vt, b"\x1bP$qr\x1b\\"), "\x1bP1$r3;8r\x1b\\");
        assert_eq!(ask(&mut vt, b"\x1bP$q q\x1b\\"), "\x1bP1$r5 q\x1b\\");
        assert_eq!(ask(&mut vt, b"\x1bP$qz\x1b\\"), "\x1bP0$r\x1b\\");
    }

    #[test]
    fn xtgettcap_answers_known_caps_in_hex() {
        let mut vt = Vt::new(20, 10);
        // TN ; Co ; nope
        let reply = ask(&mut vt, b"\x1bP+q544E;436F;6E6F7065\x1b\\");
        assert_eq!(
            reply,
            format!(
                "\x1bP1+r544E={}\x1b\\\x1bP1+r436F=323536\x1b\\\x1bP0+r6E6F7065\x1b\\",
                hex("xterm-256color")
            )
        );
        assert_eq!(ask(&mut vt, b"\x1bP+q5463\x1b\\"), "\x1bP1+r5463\x1b\\");
        assert_eq!(ask(&mut vt, b"\x1bP+qZZ\x1b\\"), "\x1bP0+rZZ\x1b\\");
    }

    #[test]
    fn pictures_and_junk_in_a_dcs_send_nothing_and_print_nothing() {
        let mut vt = Vt::new(20, 3);
        let mut sixel = b"\x1bPq".to_vec();
        sixel.extend(repeat_n(b'#', 5000));
        sixel.extend(b"\x1b\\ok");
        vt.process(&sixel);
        assert!(vt.take_response().is_none());
        assert!(vt.render().starts_with("ok"));
        // one that overflowed must not answer as a query
        let mut long = b"\x1bP$q".to_vec();
        long.extend(repeat_n(b'm', 3000));
        long.extend(b"\x1b\\");
        vt.process(&long);
        assert!(vt.take_response().is_none());
    }
}
