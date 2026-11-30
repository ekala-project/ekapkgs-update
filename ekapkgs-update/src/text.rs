//! Truncating text without splitting a UTF-8 character.
//!
//! `&s[..n]` / `&s[s.len() - n..]` panic when `n` falls inside a multi-byte
//! character, which build logs and LLM output routinely contain.

/// The first at most `max_bytes` bytes of `s`, ending on a char boundary.
pub fn head(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// The last at most `max_bytes` bytes of `s`, starting on a char boundary.
pub fn tail(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut start = s.len() - max_bytes;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cuts_on_char_boundaries() {
        // "é" is two bytes, "→" three.
        let s = "aé→b";
        let heads = [
            (0, ""),
            (1, "a"),
            (2, "a"),
            (3, "aé"),
            (5, "aé"),
            (6, "aé→"),
            (99, s),
        ];
        for (n, expected) in heads {
            assert_eq!(head(s, n), expected, "head {n}");
        }
        let tails = [
            (0, ""),
            (1, "b"),
            (2, "b"),
            (4, "→b"),
            (5, "→b"),
            (6, "é→b"),
            (99, s),
        ];
        for (n, expected) in tails {
            assert_eq!(tail(s, n), expected, "tail {n}");
        }
    }
}
