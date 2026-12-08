//! keys into the bytes an app reads: xterm's legacy forms, modifyOtherKeys
//! and the kitty keyboard protocol, picked by what the app asked for.
//!
//! the host says which key went down, with which modifiers, and the text it
//! typed (after layout and ime). [`encode`] gives the bytes, or none.

/// a key, by what it is and not by what it types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    /// a key that types: its char with no shift, lower case (`a`, `1`, `;`).
    Char(char),
    Enter,
    Tab,
    Backspace,
    Escape,
    Space,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    Insert,
    Delete,
    PageUp,
    PageDown,
    /// f1 to f35.
    F(u8),
    /// a modifier key on its own; only the kitty protocol tells apps.
    Modifier(ModifierKey),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModifierKey {
    LeftShift,
    LeftCtrl,
    LeftAlt,
    LeftSuper,
    RightShift,
    RightCtrl,
    RightAlt,
    RightSuper,
    CapsLock,
    NumLock,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mods {
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
    /// the windows or command key.
    pub logo: bool,
    pub caps_lock: bool,
    pub num_lock: bool,
}

impl Mods {
    fn any(self) -> bool {
        self.shift || self.alt || self.ctrl || self.logo
    }

    /// xterm's code: 1 plus shift 1, alt 2, ctrl 4, super 8.
    fn xterm(self) -> u32 {
        1 + u32::from(self.shift)
            + 2 * u32::from(self.alt)
            + 4 * u32::from(self.ctrl)
            + 8 * u32::from(self.logo)
    }

    /// kitty's code: xterm's, plus caps lock 64 and num lock 128.
    fn kitty(self, locks: bool) -> u32 {
        let mut code = self.xterm();
        if locks {
            code += 64 * u32::from(self.caps_lock) + 128 * u32::from(self.num_lock);
        }
        code
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Action {
    #[default]
    Press,
    Repeat,
    Release,
}

/// one key event from the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyEvent<'a> {
    pub key: Key,
    pub mods: Mods,
    pub action: Action,
    /// what the key typed, layout and shift applied; none for keys that
    /// type nothing.
    pub text: Option<&'a str>,
    /// the char with shift, for kitty's alternate keys (`A` for `a`).
    pub shifted: Option<char>,
}

impl<'a> KeyEvent<'a> {
    pub fn press(key: Key, mods: Mods) -> Self {
        Self {
            key,
            mods,
            action: Action::Press,
            text: None,
            shifted: None,
        }
    }

    pub fn with_text(mut self, text: &'a str) -> Self {
        self.text = Some(text);
        self
    }
}

/// kitty keyboard flags.
pub const DISAMBIGUATE: u8 = 1;
pub const EVENT_TYPES: u8 = 2;
pub const ALTERNATE_KEYS: u8 = 4;
pub const ALL_AS_ESCAPES: u8 = 8;
pub const ASSOCIATED_TEXT: u8 = 16;
/// every flag this encoder knows.
pub const KITTY_FLAGS: u8 = 31;

/// what the app asked for, from [`crate::Vt::key_modes`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyModes {
    /// DECCKM: plain arrows, home and end as `ESC O x`.
    pub app_cursor: bool,
    /// kitty keyboard flags in force, 0 for none.
    pub kitty: u8,
    /// xterm modifyOtherKeys level, 0 to 2.
    pub modify_other: u8,
}

/// the bytes for `event` under `modes`; empty when the app gets nothing
/// (a release it did not ask for, a lone modifier).
pub fn encode(event: &KeyEvent, modes: KeyModes) -> Vec<u8> {
    if modes.kitty != 0 {
        return kitty(event, modes);
    }
    if event.action == Action::Release || matches!(event.key, Key::Modifier(_)) {
        return Vec::new();
    }
    legacy(event, modes).unwrap_or_default()
}

/// the final byte and number of keys xterm sends as `CSI 1;m x` or
/// `CSI n;m ~`.
enum Csi {
    /// `CSI x`, or `CSI 1;m x` with modifiers.
    Letter(char),
    /// `CSI n ~`.
    Tilde(u32),
}

fn functional(key: Key) -> Option<Csi> {
    Some(match key {
        Key::Up => Csi::Letter('A'),
        Key::Down => Csi::Letter('B'),
        Key::Right => Csi::Letter('C'),
        Key::Left => Csi::Letter('D'),
        Key::Home => Csi::Letter('H'),
        Key::End => Csi::Letter('F'),
        Key::Insert => Csi::Tilde(2),
        Key::Delete => Csi::Tilde(3),
        Key::PageUp => Csi::Tilde(5),
        Key::PageDown => Csi::Tilde(6),
        Key::F(1) => Csi::Letter('P'),
        Key::F(2) => Csi::Letter('Q'),
        Key::F(3) => Csi::Letter('R'),
        Key::F(4) => Csi::Letter('S'),
        Key::F(5) => Csi::Tilde(15),
        Key::F(6) => Csi::Tilde(17),
        Key::F(7) => Csi::Tilde(18),
        Key::F(8) => Csi::Tilde(19),
        Key::F(9) => Csi::Tilde(20),
        Key::F(10) => Csi::Tilde(21),
        Key::F(11) => Csi::Tilde(23),
        Key::F(12) => Csi::Tilde(24),
        _ => return None,
    })
}

fn legacy(event: &KeyEvent, modes: KeyModes) -> Option<Vec<u8>> {
    let mods = event.mods;
    let code = mods.xterm();
    if let Some(csi) = functional(event.key) {
        let f1_to_f4 = matches!(event.key, Key::F(1..=4));
        return Some(
            match csi {
                Csi::Letter(x) if code > 1 => format!("\x1b[1;{code}{x}"),
                Csi::Letter(x) if f1_to_f4 || modes.app_cursor => format!("\x1bO{x}"),
                Csi::Letter(x) => format!("\x1b[{x}"),
                Csi::Tilde(n) if code > 1 => format!("\x1b[{n};{code}~"),
                Csi::Tilde(n) => format!("\x1b[{n}~"),
            }
            .into_bytes(),
        );
    }
    // f13 and up have no xterm form worth sending
    if matches!(event.key, Key::F(_)) {
        return None;
    }
    if modes.modify_other > 0
        && let Some(bytes) = modify_other(event, modes.modify_other)
    {
        return Some(bytes);
    }
    let base: Vec<u8> = match event.key {
        Key::Enter => b"\r".to_vec(),
        // ctrl+backspace is ^H, the word rub-out some shells use
        Key::Backspace if mods.ctrl => b"\x08".to_vec(),
        Key::Backspace => b"\x7f".to_vec(),
        Key::Tab if mods.shift && (mods.ctrl || mods.alt) => {
            return Some(format!("\x1b[1;{code}Z").into_bytes());
        }
        Key::Tab if mods.shift => return Some(b"\x1b[Z".to_vec()),
        Key::Tab => b"\t".to_vec(),
        Key::Escape => b"\x1b".to_vec(),
        Key::Space if mods.ctrl => b"\0".to_vec(),
        Key::Space => b" ".to_vec(),
        Key::Char(c) if mods.ctrl => vec![control(c, mods.shift)?],
        Key::Char(c) if mods.alt => {
            event
                .text
                .map(|t| t.as_bytes().to_vec())
                .unwrap_or_else(|| {
                    let c = if mods.shift {
                        c.to_ascii_uppercase()
                    } else {
                        c
                    };
                    c.to_string().into_bytes()
                })
        }
        Key::Char(_) => return event.text.map(|t| t.as_bytes().to_vec()),
        _ => return None,
    };
    // alt is ESC in front: alt+backspace rubs out a word
    Some(if mods.alt {
        let mut out = vec![0x1b];
        out.extend(base);
        out
    } else {
        base
    })
}

/// ctrl with a key, the way xterm sends it on a us layout.
fn control(c: char, shift: bool) -> Option<u8> {
    Some(match c {
        'a'..='z' => c as u8 - b'a' + 1,
        '[' => 0x1b,
        '\\' => 0x1c,
        ']' => 0x1d,
        '6' | '^' => 0x1e,
        '/' | '_' => 0x1f,
        // ctrl+minus alone is often zoom in the host; with shift it is ^_
        '-' if shift => 0x1f,
        '2' | '@' | ' ' => 0,
        '3' => 0x1b,
        '4' => 0x1c,
        '5' => 0x1d,
        '7' => 0x1f,
        '8' => 0x7f,
        _ => return None,
    })
}

/// xterm's `CSI 27 ; m ; code ~` for keys with modifiers. level 1 only for
/// the ones with no other form; level 2 for every modified key but a plain
/// shifted char.
fn modify_other(event: &KeyEvent, level: u8) -> Option<Vec<u8>> {
    let mods = event.mods;
    if !mods.any() {
        return None;
    }
    let code: u32 = match event.key {
        Key::Char(c) => c as u32,
        Key::Enter => 13,
        Key::Tab => 9,
        Key::Backspace => 127,
        Key::Escape => 27,
        Key::Space => 32,
        _ => return None,
    };
    let only_shift = mods.shift && !mods.alt && !mods.ctrl && !mods.logo;
    if only_shift && matches!(event.key, Key::Char(_) | Key::Space) {
        return None;
    }
    if level < 2 {
        let plain = match event.key {
            Key::Char(c) if mods.ctrl && !mods.shift => control(c, false).is_some(),
            Key::Char(_) => !mods.ctrl && !mods.logo,
            Key::Tab => only_shift,
            Key::Space => mods.ctrl && !mods.shift && !mods.alt,
            _ => !mods.ctrl && !mods.shift && !mods.logo,
        };
        if plain {
            return None;
        }
    }
    Some(format!("\x1b[27;{};{code}~", mods.xterm()).into_bytes())
}

/// the kitty code of a key that is not a typing key.
fn kitty_code(key: Key) -> Option<u32> {
    Some(match key {
        Key::Enter => 13,
        Key::Tab => 9,
        Key::Backspace => 127,
        Key::Escape => 27,
        Key::Space => 32,
        Key::Char(c) => c as u32,
        Key::F(n @ 13..=35) => 57376 + u32::from(n) - 13,
        Key::Modifier(m) => match m {
            ModifierKey::CapsLock => 57358,
            ModifierKey::NumLock => 57360,
            ModifierKey::LeftShift => 57441,
            ModifierKey::LeftCtrl => 57442,
            ModifierKey::LeftAlt => 57443,
            ModifierKey::LeftSuper => 57444,
            ModifierKey::RightShift => 57447,
            ModifierKey::RightCtrl => 57448,
            ModifierKey::RightAlt => 57449,
            ModifierKey::RightSuper => 57450,
        },
        _ => return None,
    })
}

fn kitty(event: &KeyEvent, modes: KeyModes) -> Vec<u8> {
    let flags = modes.kitty;
    let all = flags & ALL_AS_ESCAPES != 0;
    let types = flags & EVENT_TYPES != 0;
    let mods = event.mods;
    if event.action == Action::Release && !types {
        return Vec::new();
    }
    if matches!(event.key, Key::Modifier(_)) && !all {
        return Vec::new();
    }
    let is_text_key = matches!(event.key, Key::Char(_) | Key::Space);
    let enter_tab_bs = matches!(event.key, Key::Enter | Key::Tab | Key::Backspace);
    // unmodified enter, tab and backspace stay legacy, so `reset` can be
    // typed after an app dies with the flags still pushed
    if !all {
        if event.action == Action::Release && enter_tab_bs {
            return Vec::new();
        }
        let text_alone = is_text_key && !mods.alt && !mods.ctrl && !mods.logo;
        if text_alone || (enter_tab_bs && !mods.any()) {
            if event.action == Action::Release {
                return Vec::new();
            }
            return legacy(event, KeyModes::default()).unwrap_or_default();
        }
    }
    let code = mods.kitty(all);
    let kind = match event.action {
        Action::Press => 1,
        Action::Repeat => 2,
        Action::Release => 3,
    };
    let mut tail = String::new();
    if code > 1 || (types && kind > 1) {
        tail.push_str(&code.to_string());
        if types && kind > 1 {
            tail.push(':');
            tail.push_str(&kind.to_string());
        }
    }
    // f3 as `CSI R` would read as a cursor report
    let csi = if event.key == Key::F(3) {
        Some(Csi::Tilde(13))
    } else {
        functional(event.key)
    };
    if let Some(csi) = csi {
        let mut out = String::from("\x1b[");
        match csi {
            Csi::Letter(x) => {
                if !tail.is_empty() {
                    out.push_str("1;");
                    out.push_str(&tail);
                }
                out.push(x);
            }
            Csi::Tilde(n) => {
                out.push_str(&n.to_string());
                if !tail.is_empty() {
                    out.push(';');
                    out.push_str(&tail);
                }
                out.push('~');
            }
        }
        return out.into_bytes();
    }
    let Some(key) = kitty_code(event.key) else {
        return Vec::new();
    };
    let mut out = format!("\x1b[{key}");
    if flags & ALTERNATE_KEYS != 0
        && mods.shift
        && let Some(s) = event.shifted.filter(|&s| s as u32 != key)
    {
        out.push(':');
        out.push_str(&(s as u32).to_string());
    }
    let text: Vec<u32> = if all && flags & ASSOCIATED_TEXT != 0 && event.action != Action::Release {
        event
            .text
            .unwrap_or_default()
            .chars()
            .filter(|&c| c as u32 >= 0x20 && c != '\u{7f}')
            .map(|c| c as u32)
            .collect()
    } else {
        Vec::new()
    };
    if !tail.is_empty() || !text.is_empty() {
        out.push(';');
        out.push_str(if tail.is_empty() { "1" } else { &tail });
    }
    if !text.is_empty() {
        out.push(';');
        let parts: Vec<String> = text.iter().map(u32::to_string).collect();
        out.push_str(&parts.join(":"));
    }
    out.push('u');
    out.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mods(shift: bool, alt: bool, ctrl: bool) -> Mods {
        Mods {
            shift,
            alt,
            ctrl,
            ..Mods::default()
        }
    }

    fn legacy_of(key: Key, m: Mods) -> Vec<u8> {
        encode(&KeyEvent::press(key, m), KeyModes::default())
    }

    fn kitty_of(event: KeyEvent, flags: u8) -> String {
        let modes = KeyModes {
            kitty: flags,
            ..KeyModes::default()
        };
        String::from_utf8(encode(&event, modes)).expect("ascii")
    }

    #[test]
    fn legacy_cursor_and_function_keys() {
        let none = Mods::default();
        assert_eq!(legacy_of(Key::Up, none), b"\x1b[A");
        let app = KeyModes {
            app_cursor: true,
            ..KeyModes::default()
        };
        assert_eq!(encode(&KeyEvent::press(Key::Up, none), app), b"\x1bOA");
        assert_eq!(legacy_of(Key::Left, mods(false, false, true)), b"\x1b[1;5D");
        assert_eq!(legacy_of(Key::F(1), none), b"\x1bOP");
        assert_eq!(
            legacy_of(Key::F(5), mods(true, false, false)),
            b"\x1b[15;2~"
        );
        assert_eq!(legacy_of(Key::Delete, none), b"\x1b[3~");
    }

    #[test]
    fn legacy_control_alt_and_text() {
        let none = Mods::default();
        assert_eq!(legacy_of(Key::Char('c'), mods(false, false, true)), b"\x03");
        assert_eq!(legacy_of(Key::Char('['), mods(false, false, true)), b"\x1b");
        assert_eq!(
            legacy_of(Key::Backspace, mods(false, true, false)),
            b"\x1b\x7f"
        );
        assert_eq!(legacy_of(Key::Tab, mods(true, false, false)), b"\x1b[Z");
        assert_eq!(legacy_of(Key::Space, mods(false, false, true)), b"\0");
        let typed = KeyEvent::press(Key::Char('a'), none).with_text("가");
        assert_eq!(encode(&typed, KeyModes::default()), "가".as_bytes());
        let alt_b = KeyEvent::press(Key::Char('b'), mods(false, true, false)).with_text("b");
        assert_eq!(encode(&alt_b, KeyModes::default()), b"\x1bb");
        let release = KeyEvent {
            action: Action::Release,
            ..KeyEvent::press(Key::Enter, none)
        };
        assert!(encode(&release, KeyModes::default()).is_empty());
    }

    #[test]
    fn modify_other_keys_levels() {
        let level = |n| KeyModes {
            modify_other: n,
            ..KeyModes::default()
        };
        let ctrl_shift_a = KeyEvent::press(Key::Char('a'), mods(true, false, true));
        assert_eq!(encode(&ctrl_shift_a, level(1)), b"\x1b[27;6;97~");
        let ctrl_a = KeyEvent::press(Key::Char('a'), mods(false, false, true));
        assert_eq!(encode(&ctrl_a, level(1)), b"\x01");
        assert_eq!(encode(&ctrl_a, level(2)), b"\x1b[27;5;97~");
        let ctrl_enter = KeyEvent::press(Key::Enter, mods(false, false, true));
        assert_eq!(encode(&ctrl_enter, level(1)), b"\x1b[27;5;13~");
        let shift_a = KeyEvent::press(Key::Char('a'), mods(true, false, false)).with_text("A");
        assert_eq!(encode(&shift_a, level(2)), b"A");
    }

    #[test]
    fn kitty_disambiguate() {
        let none = Mods::default();
        let k = |e| kitty_of(e, DISAMBIGUATE);
        assert_eq!(k(KeyEvent::press(Key::Escape, none)), "\x1b[27u");
        assert_eq!(
            k(KeyEvent::press(Key::Char('c'), mods(false, false, true))),
            "\x1b[99;5u"
        );
        assert_eq!(
            k(KeyEvent::press(Key::Char('x'), mods(false, true, false))),
            "\x1b[120;3u"
        );
        assert_eq!(k(KeyEvent::press(Key::Enter, none)), "\r");
        assert_eq!(
            k(KeyEvent::press(Key::Enter, mods(true, false, false))),
            "\x1b[13;2u"
        );
        assert_eq!(k(KeyEvent::press(Key::Char('a'), none).with_text("a")), "a");
        assert_eq!(
            k(KeyEvent::press(Key::Char('a'), mods(true, false, false)).with_text("A")),
            "A"
        );
        assert_eq!(k(KeyEvent::press(Key::Up, none)), "\x1b[A");
        assert_eq!(
            k(KeyEvent::press(Key::Up, mods(false, false, true))),
            "\x1b[1;5A"
        );
        assert_eq!(k(KeyEvent::press(Key::F(3), none)), "\x1b[13~");
        assert_eq!(k(KeyEvent::press(Key::F(13), none)), "\x1b[57376u");
        // korean from the ime is text, never a key code
        let hangul = KeyEvent::press(Key::Char('한'), none).with_text("한");
        assert_eq!(k(hangul), "한");
    }

    #[test]
    fn kitty_event_types_and_all_keys() {
        let none = Mods::default();
        let release = |key| KeyEvent {
            action: Action::Release,
            ..KeyEvent::press(key, none)
        };
        assert_eq!(kitty_of(release(Key::Char('a')), DISAMBIGUATE), "");
        assert_eq!(
            kitty_of(release(Key::Escape), DISAMBIGUATE | EVENT_TYPES),
            "\x1b[27;1:3u"
        );
        assert_eq!(
            kitty_of(release(Key::Up), DISAMBIGUATE | EVENT_TYPES),
            "\x1b[1;1:3A"
        );
        assert_eq!(
            kitty_of(release(Key::Enter), DISAMBIGUATE | EVENT_TYPES),
            ""
        );
        let repeat = KeyEvent {
            action: Action::Repeat,
            ..KeyEvent::press(Key::Char('j'), mods(false, false, true))
        };
        assert_eq!(
            kitty_of(repeat, DISAMBIGUATE | EVENT_TYPES),
            "\x1b[106;5:2u"
        );
        let all = DISAMBIGUATE | ALL_AS_ESCAPES;
        assert_eq!(
            kitty_of(KeyEvent::press(Key::Char('a'), none).with_text("a"), all),
            "\x1b[97u"
        );
        assert_eq!(kitty_of(KeyEvent::press(Key::Enter, none), all), "\x1b[13u");
        assert_eq!(
            kitty_of(
                KeyEvent::press(
                    Key::Modifier(ModifierKey::LeftShift),
                    mods(true, false, false)
                ),
                all
            ),
            "\x1b[57441;2u"
        );
        assert_eq!(
            kitty_of(
                KeyEvent::press(Key::Char('a'), mods(true, false, false)).with_text("A"),
                all | ASSOCIATED_TEXT
            ),
            "\x1b[97;2;65u"
        );
    }

    #[test]
    fn kitty_alternate_keys() {
        let ev = KeyEvent {
            shifted: Some('A'),
            ..KeyEvent::press(Key::Char('a'), mods(true, false, true))
        };
        assert_eq!(kitty_of(ev, DISAMBIGUATE | ALTERNATE_KEYS), "\x1b[97:65;6u");
        assert_eq!(kitty_of(ev, DISAMBIGUATE), "\x1b[97;6u");
    }
}
