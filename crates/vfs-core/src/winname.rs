//! Mapping between Unix file names and names Windows accepts.
//!
//! Forbidden characters move to the private-use area U+F000..U+F07F, the
//! convention WSL and Cygwin use.

const FORBIDDEN: &str = r#"<>:"|?*\"#;

fn shift(c: char) -> char {
    char::from_u32(0xF000 + c as u32).unwrap_or(c)
}

/// Turns any single path component into one that Windows can represent.
pub fn encode(name: &str) -> String {
    let mut out: String = name.chars().map(|c| if c < ' ' || FORBIDDEN.contains(c) { shift(c) } else { c }).collect();
    // Win32 strips trailing dots and spaces, which would make the file unreachable.
    if let Some(last @ ('.' | ' ')) = out.chars().last() {
        out.pop();
        out.push(shift(last));
    }
    out
}

/// Undoes [`encode`].
pub fn decode(name: &str) -> String {
    name.chars()
        .map(|c| match (c as u32).checked_sub(0xF000).and_then(char::from_u32) {
            Some(low) if low <= ' ' || low == '.' || FORBIDDEN.contains(low) => low,
            _ => c,
        })
        .collect()
}

/// Device names such as `NUL` that Win32 will not open as files.
pub fn is_reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let port = stem.strip_prefix("COM").or_else(|| stem.strip_prefix("LPT"));
    matches!(&*stem, "CON" | "PRN" | "AUX" | "NUL")
        || port.is_some_and(|n| n.chars().count() == 1 && "123456789¹²³".contains(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        for name in ["a.txt", "12:30?", "a\\..\\b", "dot.", "space ", "tab\t", "O‘zbek", "...", " "] {
            let encoded = encode(name);
            assert!(!encoded.contains(|c: char| c < ' ' || FORBIDDEN.contains(c)), "{encoded:?}");
            assert!(!encoded.ends_with(['.', ' ']));
            assert_eq!(decode(&encoded), name);
        }
        assert_eq!(encode("a.txt"), "a.txt");
        assert_eq!(encode("12:30?"), "12\u{F03A}30\u{F03F}");
    }

    #[test]
    fn reserved() {
        for name in ["nul.txt", "COM1", "lpt9.x", "Con"] {
            assert!(is_reserved(name));
        }
        for name in ["COMMON", "COM", "COM0", "null"] {
            assert!(!is_reserved(name));
        }
    }
}
