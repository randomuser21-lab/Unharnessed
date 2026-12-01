//! Literal-address URL checks for the MCP catalog validator and the local
//! source loader (port of `packages/ai/src/mcp/url-checks.ts`).
//!
//! Structural checks only: loopback, RFC1918 private, link-local and
//! unspecified IPs, plus plain `localhost` names. This is NOT DNS, redirect
//! or rebinding SSRF enforcement — request-time network policy stays with the
//! host/runtime. DNS names that resolve to private space are out of scope.

use std::net::{Ipv4Addr, Ipv6Addr};

/// True when the host is a literal private, loopback, link-local or
/// unspecified address (structural check only).
pub(crate) fn is_literal_private_or_loopback_host(hostname: &str) -> bool {
    let bare = hostname
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if bare == "localhost" || bare.ends_with(".localhost") {
        return true;
    }
    if let Ok(v4) = bare.parse::<Ipv4Addr>() {
        let [a, b, _, _] = v4.octets();
        return v4.is_loopback()
            || v4.is_unspecified()
            || a == 10
            || (a == 172 && (16..=31).contains(&b))
            || (a == 192 && b == 168)
            || (a == 169 && b == 254);
    }
    if let Ok(v6) = bare.parse::<Ipv6Addr>() {
        if v6.is_loopback() || v6.is_unspecified() {
            return true;
        }
        // IPv4-mapped (::ffff:0:0/96): the embedded v4 decides.
        if let Some(v4) = v6.to_ipv4_mapped() {
            return is_literal_private_or_loopback_host(&v4.to_string());
        }
        let segments = v6.segments();
        // fe80::/10, link-local (the std predicate covers only /64).
        if (segments[0] & 0xffc0) == 0xfe80 {
            return true;
        }
        // IPv6 unique-local fc00::/7.
        return (segments[0] & 0xfe00) == 0xfc00;
    }
    // Fail closed on shape: a quad-shaped host (four all-digit dot parts)
    // that std rejected is out-of-range (e.g. `999.1.1.1`), and a v6-shaped
    // host (a colon) that std rejected is malformed (e.g. `[zz::1]`). The TS
    // parser refused both; a plain DNS name never matches either shape.
    let parts: Vec<&str> = bare.split('.').collect();
    if parts.len() == 4
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.chars().all(|ch| ch.is_ascii_digit()))
    {
        return true;
    }
    if bare.contains(':') {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_hosts_are_refused() {
        for host in [
            "localhost",
            "LocalHost",
            "app.localhost",
            "127.0.0.1",
            "10.0.0.5",
            "0.0.0.0",
            "172.16.1.2",
            "192.168.0.1",
            "169.254.1.1",
            "[::1]",
            "[::]",
            "[fe80::1]",
            "[fc00::1]",
            "[fd12::1]",
            "[::ffff:127.0.0.1]",
            "999.1.1.1", // malformed quads refuse
            "[zz::1]",   // malformed v6 refuses
        ] {
            assert!(
                is_literal_private_or_loopback_host(host),
                "{host} must be refused"
            );
        }
    }

    #[test]
    fn public_hosts_pass() {
        for host in [
            "mcp.linear.app",
            "api.githubcopilot.com",
            "8.8.8.8",
            "172.32.0.1",
            "172.32.1.2",
            "[2606:4700::6810:85e5]",
            "[2001:db8::1]",
        ] {
            assert!(
                !is_literal_private_or_loopback_host(host),
                "{host} must pass"
            );
        }
    }
}
