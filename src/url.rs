//! Parsing and formatting of `ssh://[user@]host[:port][/path]` addresses.

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Conn {
    pub user: Option<String>,
    pub host: String,
    pub port: Option<u16>,
    /// True for `ssh://host` (remote home), false for `ssh://host/...` (remote root).
    pub home: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Address {
    pub conn: Conn,
    pub parts: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UrlError {
    NotSsh,
    BadUser,
    PasswordInAddress,
    BadHost,
    BadPort,
    BadPath,
}

pub const MAX_NAME: usize = 1024;

pub fn parse(text: &str) -> Result<Address, UrlError> {
    let text = text.trim();
    let rest = match text.get(..6) {
        Some(scheme) if scheme.eq_ignore_ascii_case("ssh://") => &text[6..],
        _ => return Err(UrlError::NotSsh),
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], Some(&rest[i..])),
        None => (rest, None),
    };
    // `/~` and `/~/x` mean the remote home. A folder really named `~` is written `%7E`.
    let below_home = path.and_then(|p| p.strip_prefix("/~")).filter(|p| p.is_empty() || p.starts_with('/'));
    let (user, host_port) = match authority.rsplit_once('@') {
        Some((user, host)) => (Some(parse_user(user)?), host),
        None => (None, authority),
    };
    let (host, port) = split_port(host_port)?;
    // Kept as typed: ssh compares the names in ~/.ssh/config exactly.
    let host = host.strip_suffix('.').unwrap_or(host).to_owned();
    if !valid_host(&host) {
        return Err(UrlError::BadHost);
    }
    Ok(Address {
        conn: Conn { user, host, port, home: path.is_none() || below_home.is_some() },
        parts: parse_path(below_home.or(path).unwrap_or(""))?,
    })
}

/// Splits a slash-separated path into names, resolving `.` and `..`.
pub fn parse_path(path: &str) -> Result<Vec<String>, UrlError> {
    let mut parts: Vec<String> = Vec::new();
    for raw in path.split('/') {
        let name = decode_percent(raw).ok_or(UrlError::BadPath)?;
        match name.as_str() {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ if valid_name(&name) => parts.push(name),
            _ => return Err(UrlError::BadPath),
        }
    }
    Ok(parts)
}

pub fn format(conn: &Conn, parts: &[String]) -> String {
    let mut out = String::from("ssh://");
    out.push_str(&authority(conn));
    if parts.is_empty() {
        if !conn.home {
            out.push('/');
        }
        return out;
    }
    if conn.home {
        out.push_str("/~");
    }
    for (i, part) in parts.iter().enumerate() {
        out.push('/');
        if i == 0 && !conn.home && part == "~" {
            out.push_str("%7E");
        } else {
            out.push_str(&part.replace('%', "%25"));
        }
    }
    // `parse` drops spaces after an address, which must not change a name.
    let kept = out.trim_end().len();
    for byte in out.split_off(kept).bytes() {
        out.push_str(&format!("%{byte:02X}"));
    }
    out
}

/// `[user@]host[:port]`, also used as the display name of a server.
pub fn authority(conn: &Conn) -> String {
    let mut out = String::new();
    if let Some(user) = &conn.user {
        out.push_str(user);
        out.push('@');
    }
    if conn.host.contains(':') {
        out.push('[');
        out.push_str(&conn.host);
        out.push(']');
    } else {
        out.push_str(&conn.host);
    }
    if let Some(port) = conn.port {
        out.push_str(&format!(":{port}"));
    }
    out
}

/// A remote name that is safe to use as one path component.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name != "."
        && name != ".."
        && !name.chars().any(|c| c == '/' || c == '\\' || c.is_control())
}

pub fn valid_user(user: &str) -> bool {
    !user.is_empty()
        && user.len() <= 256
        && !user.starts_with('-')
        && user.chars().all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | '@'))
}

pub fn valid_host(host: &str) -> bool {
    if host.contains(':') {
        // IPv6, optionally with a zone such as fe80::1%eth0.
        let (ip, zone) = host.split_once('%').unwrap_or((host, "0"));
        return ip.parse::<std::net::Ipv6Addr>().is_ok()
            && !zone.is_empty()
            && zone.len() <= 64
            && zone.chars().all(|c| c.is_ascii_alphanumeric());
    }
    !host.is_empty()
        && host.len() <= 253
        && !host.starts_with(['-', '.'])
        && host.chars().all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

fn parse_user(raw: &str) -> Result<String, UrlError> {
    if raw.contains(':') {
        return Err(UrlError::PasswordInAddress);
    }
    let user = decode_percent(raw).ok_or(UrlError::BadUser)?;
    if valid_user(&user) { Ok(user) } else { Err(UrlError::BadUser) }
}

fn split_port(text: &str) -> Result<(&str, Option<u16>), UrlError> {
    let (host, port) = if let Some(rest) = text.strip_prefix('[') {
        let (host, tail) = rest.split_once(']').ok_or(UrlError::BadHost)?;
        if !host.contains(':') {
            return Err(UrlError::BadHost);
        }
        match tail.strip_prefix(':') {
            Some(port) => (host, port),
            None if tail.is_empty() => return Ok((host, None)),
            None => return Err(UrlError::BadHost),
        }
    } else {
        match text.split_once(':') {
            Some((host, port)) => (host, port),
            None => return Ok((text, None)),
        }
    };
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return Err(UrlError::BadPort);
    }
    match port.parse::<u16>() {
        Ok(n) if n != 0 => Ok((host, Some(n))),
        _ => Err(UrlError::BadPort),
    }
}

/// Decodes `%XX`. A `%` that does not start a valid escape is kept as typed.
fn decode_percent(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push(high << 4 | low);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(url: &str) -> Vec<String> {
        parse(url).unwrap().parts
    }

    #[test]
    fn plain_address() {
        let a = parse("ssh://10.0.0.1/mnt/data").unwrap();
        assert_eq!(a.conn, Conn { user: None, host: "10.0.0.1".into(), port: None, home: false });
        assert_eq!(a.parts, ["mnt", "data"]);
    }

    #[test]
    fn trailing_dot_and_slash_are_dropped() {
        let a = parse("ssh://a.b.c.d./mnt/data/").unwrap();
        assert_eq!(a.conn.host, "a.b.c.d");
        assert_eq!(a.parts, ["mnt", "data"]);
    }

    #[test]
    fn home_and_root_differ() {
        assert!(parse("ssh://test").unwrap().conn.home);
        assert!(!parse("ssh://test/").unwrap().conn.home);
        assert_ne!(parse("ssh://test"), parse("ssh://test/"));
    }

    #[test]
    fn user_port_and_case() {
        let a = parse("SSH://Root@Server:2222/x").unwrap();
        assert_eq!(a.conn.user.as_deref(), Some("Root"));
        assert_eq!(a.conn.host, "Server");
        assert_eq!(a.conn.port, Some(2222));
    }

    #[test]
    fn ipv6() {
        let a = parse("ssh://[::1]:22/x").unwrap();
        assert_eq!((a.conn.host.as_str(), a.conn.port), ("::1", Some(22)));
        assert_eq!(format(&a.conn, &a.parts), "ssh://[::1]:22/x");
        assert!(parse("ssh://::1/x").is_err());
    }

    #[test]
    fn dot_segments_stay_inside_the_root() {
        assert_eq!(parts("ssh://h/a/./b/../c"), ["a", "c"]);
        assert_eq!(parts("ssh://h/../../etc"), ["etc"]);
        assert_eq!(parts("ssh://h/a/%2e%2e/b"), ["b"]);
    }

    #[test]
    fn unsafe_input_is_rejected() {
        for bad in [
            "ssh://-oProxyCommand=x/a",
            "ssh://-l@host/a",
            "ssh://%2doX@host/a",
            "ssh://ho st/a",
            "ssh://host;calc/a",
            "ssh://$(x)/a",
            "ssh:///a",
            "ssh://host:0/a",
            "ssh://host:70000/a",
            "ssh://host:/a",
            "ssh://host/a%2fb",
            "ssh://host/a%5cb",
            "ssh://host/a\\b",
            "ssh://host/a%00b",
            "http://host/a",
            "ssh",
            "",
        ] {
            assert!(parse(bad).is_err(), "accepted {bad}");
        }
        assert_eq!(parse("ssh://me:secret@host/a"), Err(UrlError::PasswordInAddress));
    }

    #[test]
    fn home_relative_paths_round_trip() {
        let a = parse("ssh://h/~/docs").unwrap();
        assert!(a.conn.home);
        assert_eq!(a.parts, ["docs"]);
        assert_eq!(format(&a.conn, &a.parts), "ssh://h/~/docs");
        assert_eq!(parse("ssh://h/~"), parse("ssh://h"));

        let literal = parse("ssh://h/%7E/docs").unwrap();
        assert!(!literal.conn.home);
        assert_eq!(literal.parts, ["~", "docs"]);
        assert_eq!(format(&literal.conn, &literal.parts), "ssh://h/%7E/docs");
        assert_eq!(parts("ssh://h/~bob"), ["~bob"]);
    }

    #[test]
    fn unusual_names_round_trip() {
        for name in ["a b", "100%", "%20", "#1?", "φάκελος", "日本語", "~", "a ", " a", "a \u{a0}\u{3000}"] {
            let address = Address {
                conn: Conn { user: None, host: "h".into(), port: None, home: false },
                parts: vec!["x".into(), name.into()],
            };
            assert_eq!(parse(&format(&address.conn, &address.parts)), Ok(address));
        }
        assert_eq!(parts("ssh://h/a%20b"), ["a b"]);
    }
}
