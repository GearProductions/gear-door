//! Secrets: the door's token, the assistant's conversation ids.

/// `N` bytes from the system's random source (ProcessPrng on Windows, getrandom elsewhere): fit for secrets. It does
/// not fail on the systems the apps run on; a door that cannot have a secret must not open, hence the panic.
fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("the system's random source is unavailable");
    b
}

/// A new token: 32 random bytes as 64 hex digits.
pub fn new_token() -> String {
    random::<32>().iter().map(|b| format!("{b:02x}")).collect()
}

/// The tokens are equal, compared in a time that does not depend on where they differ (only on the length).
pub fn same_token(given: &str, token: &str) -> bool {
    let (a, b) = (given.as_bytes(), token.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// A new conversation's id for Claude Code (`--session-id`): a random UUID v4.
pub fn new_session() -> String {
    let mut b = random::<16>();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_long_and_differ() {
        let (a, b) = (new_token(), new_token());
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn tokens_are_compared_whole() {
        assert!(same_token("abc123", "abc123"));
        for other in ["abc124", "abc12", "", "abc1234", "ABC123"] {
            assert!(!same_token(other, "abc123"), "{other}");
        }
    }

    #[test]
    fn sessions_are_uuids() {
        let s = new_session();
        let parts: Vec<&str> = s.split('-').collect();
        assert_eq!(parts.iter().map(|p| p.len()).collect::<Vec<_>>(), [8, 4, 4, 4, 12]);
        assert!(parts[2].starts_with('4') && ["8", "9", "a", "b"].contains(&&parts[3][..1]));
        assert!(s.chars().all(|c| c == '-' || c.is_ascii_hexdigit()));
        assert_ne!(s, new_session());
    }
}
