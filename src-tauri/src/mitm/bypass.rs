//! Host bypass matching for TLS interception.
//!
//! Hosts that match the bypass list are never intercepted: their CONNECT tunnel
//! stays opaque bytes.
//!
//! # Pattern semantics
//!
//! Patterns are matched against the normalized host (see [`normalize_host`]), so
//! matching is case-insensitive and one trailing `.` is ignored on both sides.
//! `[` `]` around an IPv6 literal are stripped on both sides as well.
//!
//! | Pattern | Matches | Does not match |
//! | --- | --- | --- |
//! | `*` | every host | — |
//! | `*.example.com` | `a.example.com`, `a.b.example.com` | `example.com`, `notexample.com` |
//! | `.example.com` | `example.com`, `a.b.example.com` | `notexample.com` |
//! | `example.com` | `example.com` | `a.example.com` |
//!
//! `*.` needs at least one extra label, `.` also covers the apex host, and any
//! other pattern is an exact match. Suffix patterns are label-aligned (the byte
//! before the suffix must be `.`), so `.example.com` can never match
//! `notexample.com`.
//!
//! Empty, whitespace-only and control-character patterns are skipped. An empty
//! host, an unusable host or an empty pattern list matches nothing. Matching
//! allocates at most the normalized host once per call and cannot panic on
//! arbitrary input.

/// True when `host` matches any bypass pattern.
pub(crate) fn is_bypassed(host: &str, patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let Some(host) = normalize_host(host) else {
        return false;
    };
    patterns
        .iter()
        .any(|pattern| parse_pattern(pattern).is_some_and(|pattern| matches(&pattern, &host)))
}

/// Normalize a host the same way for bypass checks and certificate minting:
/// trim, lowercase, strip one trailing '.', strip '[' ']' around IPv6 literals.
/// Returns None for empty / whitespace / control-character input.
pub(crate) fn normalize_host(host: &str) -> Option<String> {
    let trimmed = host.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    let text = strip_brackets(strip_trailing_dot(trimmed));
    if text.is_empty() {
        return None;
    }
    Some(text.to_lowercase())
}

/// Borrowed, already validated view of one bypass pattern.
enum Pattern<'a> {
    /// `*`
    Any,
    /// `*.example.com`
    Subdomain(&'a str),
    /// `.example.com`
    Suffix(&'a str),
    /// `example.com`
    Exact(&'a str),
}

/// Parse one raw pattern without allocating; `None` means "skip this pattern".
fn parse_pattern(raw: &str) -> Option<Pattern<'_>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    if trimmed == "*" {
        return Some(Pattern::Any);
    }
    if let Some(rest) = trimmed.strip_prefix("*.") {
        let suffix = strip_brackets(strip_trailing_dot(rest));
        return (!suffix.is_empty()).then_some(Pattern::Subdomain(suffix));
    }
    if let Some(rest) = trimmed.strip_prefix('.') {
        let suffix = strip_trailing_dot(rest);
        return (!suffix.is_empty()).then_some(Pattern::Suffix(suffix));
    }
    let exact = strip_brackets(strip_trailing_dot(trimmed));
    (!exact.is_empty()).then_some(Pattern::Exact(exact))
}

/// Match one parsed pattern against an already normalized (lowercase) host.
fn matches(pattern: &Pattern<'_>, host: &str) -> bool {
    match pattern {
        Pattern::Any => true,
        Pattern::Subdomain(suffix) => has_label_before(host, suffix) && is_suffix(host, suffix),
        Pattern::Suffix(suffix) => {
            host.eq_ignore_ascii_case(suffix)
                || (has_label_before(host, suffix) && is_suffix(host, suffix))
        }
        Pattern::Exact(exact) => host.eq_ignore_ascii_case(exact),
    }
}

/// `host` ends with `suffix` compared byte-wise and ASCII-case-insensitively.
fn is_suffix(host: &str, suffix: &str) -> bool {
    host.len() >= suffix.len()
        && host.as_bytes()[host.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

/// `host` is strictly longer than `suffix` and has a `.` right before it.
fn has_label_before(host: &str, suffix: &str) -> bool {
    host.len() > suffix.len() + 1 && host.as_bytes()[host.len() - suffix.len() - 1] == b'.'
}

fn strip_trailing_dot(text: &str) -> &str {
    text.strip_suffix('.').unwrap_or(text)
}

fn strip_brackets(text: &str) -> &str {
    if text.len() >= 2 && text.starts_with('[') && text.ends_with(']') {
        &text[1..text.len() - 1]
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patterns(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn exact_match_is_case_insensitive_and_ignores_trailing_dot() {
        let list = patterns(&["Example.COM"]);
        assert!(is_bypassed("example.com", &list));
        assert!(is_bypassed("EXAMPLE.com.", &list));
        assert!(is_bypassed("example.com", &patterns(&["example.com."])));
        assert!(is_bypassed("Example.Com.", &patterns(&["EXAMPLE.com."])));
        assert!(!is_bypassed("www.example.com", &list));
        assert!(!is_bypassed("example.com.evil", &list));
    }

    #[test]
    fn wildcard_requires_a_real_subdomain() {
        let list = patterns(&["*.example.com"]);
        assert!(is_bypassed("a.example.com", &list));
        assert!(is_bypassed("a.b.example.com", &list));
        assert!(is_bypassed("A.B.Example.com.", &list));
        assert!(!is_bypassed("example.com", &list));
        assert!(!is_bypassed("notexample.com", &list));
        assert!(!is_bypassed("example.com.evil", &list));
    }

    #[test]
    fn dot_pattern_covers_apex_and_subdomains() {
        let list = patterns(&[".example.com"]);
        assert!(is_bypassed("example.com", &list));
        assert!(is_bypassed("deep.a.example.com", &list));
        assert!(is_bypassed("DEEP.a.EXAMPLE.com.", &list));
        assert!(!is_bypassed("notexample.com", &list));
        assert!(!is_bypassed("example.com.evil", &list));
        assert!(!is_bypassed(
            "notexample.com",
            &patterns(&[".example.com."])
        ));
        assert!(is_bypassed("example.com.", &patterns(&[".example.com."])));
        assert!(is_bypassed("Example.com", &patterns(&[".EXAMPLE.com."])));
    }

    #[test]
    fn star_matches_everything() {
        let list = patterns(&["*"]);
        for host in [
            "example.com",
            "a.b.c.example.com.",
            "127.0.0.1",
            "[::1]",
            "localhost",
            "xn--bcher-kva.example",
        ] {
            assert!(is_bypassed(host, &list), "{host} should be bypassed");
        }
        assert!(!is_bypassed("", &list));
        assert!(!is_bypassed("   ", &list));
    }

    #[test]
    fn ipv6_brackets_are_normalized_on_both_sides() {
        assert_eq!(normalize_host("[::1]").as_deref(), Some("::1"));
        assert_eq!(
            normalize_host("[2001:DB8::1]").as_deref(),
            Some("2001:db8::1")
        );
        assert_eq!(normalize_host("[::1").as_deref(), Some("[::1"));
        assert!(is_bypassed("[::1]", &patterns(&["::1"])));
        assert!(is_bypassed("::1", &patterns(&["[::1]"])));
        assert!(is_bypassed("[2001:DB8::1]", &patterns(&["2001:db8::1"])));
        assert!(!is_bypassed("[::1]", &patterns(&["::2"])));
        assert!(!is_bypassed("[::1]", &patterns(&["1"])));
    }

    #[test]
    fn invalid_patterns_are_skipped() {
        for bad in ["", " ", "\t", "exa mple.com", "\u{0}", "\u{7f}host"] {
            let list = patterns(&[bad]);
            assert!(
                !is_bypassed("example.com", &list),
                "pattern {bad:?} should be skipped"
            );
        }
        assert!(!is_bypassed("example.com", &patterns(&["."])));
        assert!(!is_bypassed("example.com", &patterns(&["*."])));
        assert!(!is_bypassed("example.com", &patterns(&["[]"])));
        assert!(!is_bypassed(
            "example.com",
            &patterns(&["exa\u{7f}mple.com"])
        ));
        let mixed = patterns(&["", " ", "exa mple.com", "skipme.example"]);
        assert!(is_bypassed("skipme.example", &mixed));
        assert!(!is_bypassed("example.com", &mixed));
        // Surrounding whitespace is trimmed, not a reason to skip.
        assert!(is_bypassed("example.com", &patterns(&[" example.com\t"])));
    }

    #[test]
    fn empty_inputs_match_nothing() {
        assert!(!is_bypassed("example.com", &[]));
        assert!(!is_bypassed("", &patterns(&["*"])));
        assert!(!is_bypassed("   ", &patterns(&["*"])));
        assert!(!is_bypassed("\u{0}\u{1}", &patterns(&["*"])));
        assert_eq!(normalize_host(""), None);
        assert_eq!(normalize_host(" \t\r\n "), None);
        assert_eq!(normalize_host("a\u{0}b"), None);
        assert_eq!(normalize_host("[]"), None);
    }

    #[test]
    fn normalization_is_stable_for_supported_shapes() {
        assert_eq!(
            normalize_host("  Example.COM.  ").as_deref(),
            Some("example.com")
        );
        assert_eq!(
            normalize_host("example.com..").as_deref(),
            Some("example.com.")
        );
        assert_eq!(normalize_host("localhost").as_deref(), Some("localhost"));
    }

    #[test]
    fn random_inputs_never_panic_and_are_deterministic() {
        const ALPHABET: &[char] = &[
            'a', 'b', 'Z', '.', '.', '-', '_', '*', '[', ']', ':', '1', '9', ' ', '\t', '\u{0}',
            'é', 'ß', '/', '\\',
        ];
        let mut seed = 0x5eed_1234_abcd_9876u64;
        let mut next = |bound: usize| -> usize {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((seed >> 33) as usize) % bound.max(1)
        };
        let mut last: Option<bool> = None;
        for _ in 0..10_000 {
            let host: String = (0..next(18))
                .map(|_| ALPHABET[next(ALPHABET.len())])
                .collect();
            let list: Vec<String> = (0..next(4))
                .map(|_| {
                    let mut raw: String = (0..next(14))
                        .map(|_| ALPHABET[next(ALPHABET.len())])
                        .collect();
                    if next(3) == 0 {
                        raw.push('*');
                    }
                    raw
                })
                .collect();
            let result = is_bypassed(&host, &list);
            assert_eq!(result, is_bypassed(&host, &list), "matching must be pure");
            if let Some(normalized) = normalize_host(&host) {
                assert!(!normalized.is_empty());
                assert_eq!(normalized, normalized.to_lowercase());
                assert!(!normalized.chars().any(char::is_control));
            }
            if result {
                assert!(
                    normalize_host(&host).is_some(),
                    "matched hosts must normalize"
                );
            }
            last = Some(result);
        }
        assert!(last.is_some(), "the loop must actually run");
    }
}
