//! Display sanitization for untrusted strings rendered in operator terminals
//! or logs.

/// Remove ANSI escape sequences (CSI, OSC, DCS, APC, PM), terminal control
/// characters (C0/C1, DEL), zero-width format characters, and Unicode bidi
/// override characters from untrusted text before rendering it.
pub fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{001B}' {
            match chars.peek().copied() {
                // Skip CSI sequence: ESC [ <params> <final byte 0x40..=0x7E>
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                // Skip OSC/DCS/APC/PM payloads up to BEL (\x07) or ST (ESC \).
                Some(']' | 'P' | '_' | '^') => {
                    chars.next();
                    let mut saw_esc = false;
                    for next in chars.by_ref() {
                        if next == '\u{0007}' {
                            break;
                        }
                        if saw_esc && next == '\\' {
                            break;
                        }
                        saw_esc = next == '\u{001B}';
                    }
                }
                _ => {}
            }
            continue;
        }
        let code = c as u32;
        let is_ctrl = matches!(code, 0x00..=0x1F | 0x7F..=0x9F);
        let is_bidi = matches!(
            code,
            0x061C | 0x200E | 0x200F | 0x202A..=0x202E | 0x2066..=0x2069
        );
        let is_zero_width = matches!(code, 0x200B..=0x200D | 0x2060..=0x2064 | 0xFEFF);
        if is_bidi || is_zero_width {
            continue;
        } else if is_ctrl {
            if matches!(c, '\t' | '\n' | '\r') {
                out.push(' ');
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_control_and_bidi_chars() {
        let raw = "hello\u{001b}[31m\u{202e}world\u{0085}!\nnext";
        let cleaned = sanitize(raw);
        assert!(!cleaned.contains('\u{001b}'));
        assert!(!cleaned.contains('\u{202e}'));
        assert!(!cleaned.contains('\u{0085}'));
        assert!(cleaned.contains("helloworld!"));
        assert!(cleaned.contains("next"));
    }

    #[test]
    fn sanitize_strips_zero_width_and_osc_dcs_apc_pm_sequences() {
        let raw = concat!(
            "A",
            "\u{200B}\u{200C}\u{200D}\u{2060}\u{2064}\u{FEFF}",
            "B",
            "\u{001B}]0;evil title\u{0007}",
            "C",
            "\u{001B}]52;c;ZXZpbA==\u{001B}\\",
            "D",
            "\u{001B}P1+qpayload\u{001B}\\",
            "E",
            "\u{001B}_apc\u{0007}",
            "F",
            "\u{001B}^pm\u{001B}\\",
            "G",
            "\u{001B}]unterminated",
        );
        assert_eq!(sanitize(raw), "ABCDEFG");
    }
}
