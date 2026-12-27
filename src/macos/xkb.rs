//! Minimal pure-Rust XKB keymap text parser for translating forwarded Linux
//! keyboard layouts (e.g. German QWERTZ, French AZERTY, Colemak) into exact
//! Unicode characters on macOS via `CGEventKeyboardSetUnicodeString`.

use std::collections::HashMap;

/// Parsed XKB keymap mapping raw Linux `evdev` keycodes to up to 4 shift/AltGr
/// levels: `[base, Shift, AltGr, Shift+AltGr]`.
#[derive(Debug, Default, Clone)]
pub struct XkbKeymap {
    levels: HashMap<u32, [Option<char>; 4]>,
}

impl XkbKeymap {
    /// Parse an XKB text keymap blob (as sent by `wl_keyboard::Event::Keymap`).
    /// Returns `None` if the keymap is empty or contains no usable symbol mappings.
    pub fn parse(raw: &[u8]) -> Option<Self> {
        let trimmed = raw.split(|&b| b == 0).next().unwrap_or(raw);
        let text = std::str::from_utf8(trimmed).ok()?;
        if text.trim().is_empty() {
            return None;
        }

        let keycodes = parse_xkb_keycodes(text);
        if keycodes.is_empty() {
            return None;
        }

        let levels = parse_xkb_symbols(text, &keycodes);
        if levels.is_empty() {
            None
        } else {
            Some(Self { levels })
        }
    }

    /// Look up the printable Unicode character for a raw Linux `evdev` keycode
    /// under the active Shift, Caps Lock, and AltGr (Mod5) modifier state.
    pub fn lookup(&self, evdev_code: u32, shift: bool, caps_lock: bool, altgr: bool) -> Option<char> {
        let syms = self.levels.get(&evdev_code)?;
        let base_idx = if altgr { 2 } else { 0 };
        let base_ch = syms[base_idx];
        let shifted_ch = syms[base_idx + 1];

        let effective_shift = if caps_lock && base_ch.is_some_and(char::is_alphabetic) {
            shift ^ caps_lock
        } else {
            shift
        };

        let ch = if effective_shift {
            shifted_ch.or_else(|| base_ch.map(|c| c.to_uppercase().next().unwrap_or(c)))
        } else {
            base_ch
        }?;

        (!ch.is_control()).then_some(ch)
    }
}

/// Extract a named top-level `xkb_<section> ... { ... };` block body.
fn extract_section<'a>(text: &'a str, section_kw: &str) -> Option<&'a str> {
    let start = text.find(section_kw)?;
    let rest = &text[start + section_kw.len()..];
    let open = rest.find('{')?;
    let body_start = open + 1;
    let mut depth = 1usize;
    let mut in_quotes = false;
    for (idx, b) in rest[body_start..].bytes().enumerate() {
        match b {
            b'"' => in_quotes = !in_quotes,
            b'{' if !in_quotes => depth += 1,
            b'}' if !in_quotes => {
                depth -= 1;
                if depth == 0 {
                    return Some(&rest[body_start..body_start + idx]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Parse `<NAME> = <xkb_code>;` entries in `xkb_keycodes`, converting XKB
/// keycodes (`evdev + 8`) to raw Linux `evdev` codes.
fn parse_xkb_keycodes(text: &str) -> HashMap<String, u32> {
    let mut map = HashMap::new();
    let Some(section) = extract_section(text, "xkb_keycodes") else {
        return map;
    };

    // Strip `//` line comments, then split statements by `;` so both multi-line
    // and single-line `xkb_keycodes` blocks parse cleanly.
    let stripped: String = section
        .lines()
        .map(|l| l.split("//").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");

    let mut aliases = Vec::new();
    for raw_stmt in stripped.split(';') {
        let stmt = raw_stmt.trim();
        if stmt.is_empty() {
            continue;
        }
        if let Some(rest) = stmt.strip_prefix("alias") {
            aliases.push(rest);
            continue;
        }
        let Some(lt) = stmt.find('<') else { continue };
        let Some(gt_rel) = stmt[lt + 1..].find('>') else { continue };
        let name = &stmt[lt + 1..lt + 1 + gt_rel];
        let after = stmt[lt + 1 + gt_rel + 1..].trim();
        let Some(rhs) = after.strip_prefix('=') else { continue };
        if let Ok(xkb_code) = rhs.trim().parse::<u32>()
            && let Some(evdev_code) = xkb_code.checked_sub(8)
        {
            map.insert(name.to_string(), evdev_code);
        }
    }

    for rest in aliases {
        let mut parts = rest.split('=');
        let (Some(lhs), Some(rhs)) = (parts.next(), parts.next()) else { continue };
        let new_name = lhs.trim().trim_matches(|c| c == '<' || c == '>');
        let old_name = rhs.trim().trim_matches(|c| c == '<' || c == '>');
        if let Some(&ev) = map.get(old_name) {
            map.entry(new_name.to_string()).or_insert(ev);
        }
    }

    map
}

/// Parse `key <NAME> { ... [ sym0, sym1, sym2, sym3 ] ... };` in `xkb_symbols`.
fn parse_xkb_symbols(text: &str, keycodes: &HashMap<String, u32>) -> HashMap<u32, [Option<char>; 4]> {
    let mut out = HashMap::new();
    let Some(section) = extract_section(text, "xkb_symbols") else {
        return out;
    };

    let bytes = section.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let Some(pos) = section[i..].find("key ") else { break };
        let start = i + pos + 4;
        let rest = &section[start..];
        let trimmed = rest.trim_start();
        let leading_ws = rest.len() - trimmed.len();
        if !trimmed.starts_with('<') {
            i = start;
            continue;
        }
        let Some(gt) = trimmed.find('>') else { break };
        let name = &trimmed[1..gt];
        let after_name = &trimmed[gt + 1..];
        let Some(open) = after_name.find('{') else { break };
        let body_start = open + 1;
        let mut depth = 1usize;
        let mut close = None;
        for (idx, b) in after_name[body_start..].bytes().enumerate() {
            match b {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(body_start + idx);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(close_idx) = close else { break };
        let body = &after_name[body_start..close_idx];

        if let Some(&evdev_code) = keycodes.get(name)
            && let Some(bracket_inner) = extract_group1_symbols(body)
        {
            let mut arr = [None; 4];
            for (slot, tok) in bracket_inner.split(',').take(4).enumerate() {
                arr[slot] = keysym_to_char(tok.trim());
            }
            if arr.iter().any(Option::is_some) {
                out.insert(evdev_code, arr);
            }
        }

        i = start + leading_ws + gt + 1 + close_idx + 1;
    }

    out
}

/// Extract the first group's `[ sym0, sym1, ... ]` list inside a `key <NAME> { ... }` body.
fn extract_group1_symbols(body: &str) -> Option<&str> {
    let search = if let Some(pos) = body.find("symbols[Group1]") {
        &body[pos + "symbols[Group1]".len()..]
    } else if let Some(pos) = body.find("symbols[group1]") {
        &body[pos + "symbols[group1]".len()..]
    } else {
        body
    };
    let open = search.find('[')?;
    let close = search[open + 1..].find(']')?;
    Some(&search[open + 1..open + 1 + close])
}

/// Convert an X11/XKB keysym name into its Unicode `char` if printable.
pub fn keysym_to_char(sym: &str) -> Option<char> {
    if sym.is_empty() || sym == "NoSymbol" || sym == "VoidSymbol" {
        return None;
    }
    // Single ASCII letter or digit (e.g. `a`, `Z`, `5`)
    let mut chars = sym.chars();
    if let (Some(c), None) = (chars.next(), chars.next())
        && c.is_ascii_alphanumeric()
    {
        return Some(c);
    }

    // Explicit Unicode keysyms: `U00FC` or `0x010000fc`
    if let Some(hex) = sym.strip_prefix('U')
        && hex.len() >= 4
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
        && let Ok(cp) = u32::from_str_radix(hex, 16)
    {
        return char::from_u32(cp).filter(|c| !c.is_control());
    }
    if let Some(hex) = sym.strip_prefix("0x").or_else(|| sym.strip_prefix("0X"))
        && let Ok(val) = u32::from_str_radix(hex, 16)
        && (0x0100_0000..=0x0110_FFFF).contains(&val)
    {
        return char::from_u32(val - 0x0100_0000).filter(|c| !c.is_control());
    }

    // Standard X11 printable keysym names (ASCII punctuation + common Latin-1/Euro)
    match sym {
        "space" | "nobreakspace" => Some(' '),
        "exclam" => Some('!'),
        "quotedbl" => Some('"'),
        "numbersign" => Some('#'),
        "dollar" => Some('$'),
        "percent" => Some('%'),
        "ampersand" => Some('&'),
        "apostrophe" | "quoteright" => Some('\''),
        "parenleft" => Some('('),
        "parenright" => Some(')'),
        "asterisk" => Some('*'),
        "plus" => Some('+'),
        "comma" => Some(','),
        "minus" => Some('-'),
        "period" => Some('.'),
        "slash" => Some('/'),
        "colon" => Some(':'),
        "semicolon" => Some(';'),
        "less" => Some('<'),
        "equal" => Some('='),
        "greater" => Some('>'),
        "question" => Some('?'),
        "at" => Some('@'),
        "bracketleft" => Some('['),
        "backslash" => Some('\\'),
        "bracketright" => Some(']'),
        "asciicircum" => Some('^'),
        "underscore" => Some('_'),
        "grave" | "quoteleft" => Some('`'),
        "braceleft" => Some('{'),
        "bar" => Some('|'),
        "braceright" => Some('}'),
        "asciitilde" => Some('~'),
        // Latin-1 / European layouts (German, French, Spanish, Nordic, UK)
        "exclamdown" => Some('¡'),
        "cent" => Some('¢'),
        "sterling" => Some('£'),
        "currency" => Some('¤'),
        "yen" => Some('¥'),
        "brokenbar" => Some('¦'),
        "section" => Some('§'),
        "diaeresis" => Some('¨'),
        "copyright" => Some('©'),
        "ordfeminine" => Some('ª'),
        "guillemotleft" => Some('«'),
        "notsign" => Some('¬'),
        "registered" => Some('®'),
        "macron" => Some('¯'),
        "degree" => Some('°'),
        "plusminus" => Some('±'),
        "twosuperior" => Some('²'),
        "threesuperior" => Some('³'),
        "acute" => Some('´'),
        "mu" => Some('µ'),
        "paragraph" => Some('¶'),
        "periodcentered" => Some('·'),
        "cedilla" => Some('¸'),
        "onesuperior" => Some('¹'),
        "masculine" => Some('º'),
        "guillemotright" => Some('»'),
        "onequarter" => Some('¼'),
        "onehalf" => Some('½'),
        "threequarters" => Some('¾'),
        "questiondown" => Some('¿'),
        "Agrave" => Some('À'),
        "Aacute" => Some('Á'),
        "Acircumflex" => Some('Â'),
        "Atilde" => Some('Ã'),
        "Adiaeresis" => Some('Ä'),
        "Aring" => Some('Å'),
        "AE" => Some('Æ'),
        "Ccedilla" => Some('Ç'),
        "Egrave" => Some('È'),
        "Eacute" => Some('É'),
        "Ecircumflex" => Some('Ê'),
        "Ediaeresis" => Some('Ë'),
        "Igrave" => Some('Ì'),
        "Iacute" => Some('Í'),
        "Icircumflex" => Some('Î'),
        "Idiaeresis" => Some('Ï'),
        "ETH" => Some('Ð'),
        "Ntilde" => Some('Ñ'),
        "Ograve" => Some('Ò'),
        "Oacute" => Some('Ó'),
        "Ocircumflex" => Some('Ô'),
        "Otilde" => Some('Õ'),
        "Odiaeresis" => Some('Ö'),
        "multiply" => Some('×'),
        "Oslash" | "Ooblique" => Some('Ø'),
        "Ugrave" => Some('Ù'),
        "Uacute" => Some('Ú'),
        "Ucircumflex" => Some('Û'),
        "Udiaeresis" => Some('Ü'),
        "Yacute" => Some('Ý'),
        "THORN" => Some('Þ'),
        "ssharp" => Some('ß'),
        "agrave" => Some('à'),
        "aacute" => Some('á'),
        "acircumflex" => Some('â'),
        "atilde" => Some('ã'),
        "adiaeresis" => Some('ä'),
        "aring" => Some('å'),
        "ae" => Some('æ'),
        "ccedilla" => Some('ç'),
        "egrave" => Some('è'),
        "eacute" => Some('é'),
        "ecircumflex" => Some('ê'),
        "ediaeresis" => Some('ë'),
        "igrave" => Some('ì'),
        "iacute" => Some('í'),
        "icircumflex" => Some('î'),
        "idiaeresis" => Some('ï'),
        "eth" => Some('ð'),
        "ntilde" => Some('ñ'),
        "ograve" => Some('ò'),
        "oacute" => Some('ó'),
        "ocircumflex" => Some('ô'),
        "otilde" => Some('õ'),
        "odiaeresis" => Some('ö'),
        "division" => Some('÷'),
        "oslash" | "ooblique" => Some('ø'),
        "ugrave" => Some('ù'),
        "uacute" => Some('ú'),
        "ucircumflex" => Some('û'),
        "udiaeresis" => Some('ü'),
        "yacute" => Some('ý'),
        "thorn" => Some('þ'),
        "ydiaeresis" => Some('ÿ'),
        "EuroSign" => Some('€'),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::macos::keys::evdev;

    const GERMAN_QWERTZ_KEYMAP: &str = r#"
xkb_keymap {
    xkb_keycodes "evdev+aliases(qwertz)" {
        <AD01> = 24;
        <AD03> = 26;
        <AD06> = 29;
        <AD11> = 34;
        <AB01> = 52;
    };
    xkb_symbols "pc+de+inet(evdev)" {
        key <AD01> { [ q, Q, at, Greek_OMEGA ] };
        key <AD03> { [ e, E, EuroSign, EuroSign ] };
        key <AD06> {
            type= "FOUR_LEVEL_ALPHABETIC",
            symbols[Group1]= [ z, Z, leftarrow, yen ]
        };
        key <AD11> { [ udiaeresis, Udiaeresis, dead_diaeresis, dead_abovering ] };
        key <AB01> { [ y, Y, guillemotright, U203A ] };
    };
};
"#;

    #[test]
    fn parses_german_qwertz_layout_and_maps_z_y_umlauts_and_altgr() {
        let km = XkbKeymap::parse(GERMAN_QWERTZ_KEYMAP.as_bytes()).expect("should parse German keymap");

        // Physical US 'Y' position (evdev 21, XKB 29 = <AD06>) types 'z'/'Z' on German QWERTZ
        assert_eq!(km.lookup(evdev::KEY_Y, false, false, false), Some('z'));
        assert_eq!(km.lookup(evdev::KEY_Y, true, false, false), Some('Z'));
        assert_eq!(km.lookup(evdev::KEY_Y, false, true, false), Some('Z')); // Caps Lock

        // Physical US 'Z' position (evdev 44, XKB 52 = <AB01>) types 'y'/'Y' on German QWERTZ
        assert_eq!(km.lookup(evdev::KEY_Z, false, false, false), Some('y'));
        assert_eq!(km.lookup(evdev::KEY_Z, true, false, false), Some('Y'));
        // AltGr+Shift on <AB01> uses explicit U203A Unicode keysym
        assert_eq!(km.lookup(evdev::KEY_Z, true, false, true), Some('\u{203A}'));

        // German umlaut ü / Ü on <AD11> (evdev 26 = KEY_LEFTBRACE)
        assert_eq!(km.lookup(evdev::KEY_LEFTBRACE, false, false, false), Some('ü'));
        assert_eq!(km.lookup(evdev::KEY_LEFTBRACE, true, false, false), Some('Ü'));

        // AltGr+Q -> '@', AltGr+E -> '€'
        assert_eq!(km.lookup(evdev::KEY_Q, false, false, true), Some('@'));
        assert_eq!(km.lookup(evdev::KEY_E, false, false, true), Some('€'));
    }

    #[test]
    fn empty_keymap_returns_none() {
        assert!(XkbKeymap::parse(b"").is_none());
        assert!(XkbKeymap::parse(b"\0").is_none());
    }
}
