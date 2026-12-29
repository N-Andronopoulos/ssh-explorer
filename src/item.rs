//! The data stored inside one shell item, and its byte format.
//!
//! Item bytes can come back from disk (Quick access, history, shortcuts), so decoding
//! treats them as untrusted.

use crate::url::{Conn, valid_host, valid_name, valid_user};

const MAGIC: &[u8; 4] = b"SSHX";
const VERSION: u8 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Came from a typed address; not checked with the server yet.
    Unknown,
    Dir,
    File,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub kind: Kind,
    pub size: u64,
    /// Seconds since 1970, UTC. 0 when not known.
    pub mtime: i64,
}

impl Entry {
    pub fn unknown(name: String) -> Self {
        Entry { name, kind: Kind::Unknown, size: 0, mtime: 0 }
    }

    pub fn is_folder(&self) -> bool {
        self.kind != Kind::File
    }

    pub fn is_hidden(&self) -> bool {
        self.name.starts_with('.')
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    Conn(Conn),
    Entry(Entry),
}

impl Item {
    pub fn is_folder(&self) -> bool {
        match self {
            Item::Conn(_) => true,
            Item::Entry(entry) => entry.is_folder(),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        out.push(VERSION);
        match self {
            Item::Conn(conn) => {
                out.push(0);
                out.push(conn.home as u8);
                out.extend(conn.port.unwrap_or(0).to_le_bytes());
                put_str(&mut out, conn.user.as_deref().unwrap_or(""));
                put_str(&mut out, &conn.host);
            }
            Item::Entry(entry) => {
                out.push(1);
                out.push(match entry.kind {
                    Kind::Unknown => 0,
                    Kind::Dir => 1,
                    Kind::File => 2,
                });
                out.extend(entry.size.to_le_bytes());
                out.extend(entry.mtime.to_le_bytes());
                put_str(&mut out, &entry.name);
            }
        }
        out
    }

    /// Trailing bytes are allowed because allocations may be padded.
    pub fn decode(bytes: &[u8]) -> Option<Item> {
        let mut r = Reader(bytes);
        if r.take(4)? != MAGIC || r.u8()? != VERSION {
            return None;
        }
        match r.u8()? {
            0 => {
                let home = r.u8()? != 0;
                let port = u16::from_le_bytes(r.take(2)?.try_into().ok()?);
                let user = r.str()?;
                let host = r.str()?;
                if !valid_host(host) || !(user.is_empty() || valid_user(user)) {
                    return None;
                }
                Some(Item::Conn(Conn {
                    user: (!user.is_empty()).then(|| user.to_owned()),
                    host: host.to_owned(),
                    port: (port != 0).then_some(port),
                    home,
                }))
            }
            1 => {
                let kind = match r.u8()? {
                    0 => Kind::Unknown,
                    1 => Kind::Dir,
                    2 => Kind::File,
                    _ => return None,
                };
                let size = u64::from_le_bytes(r.take(8)?.try_into().ok()?);
                let mtime = i64::from_le_bytes(r.take(8)?.try_into().ok()?);
                let name = r.str()?;
                valid_name(name)
                    .then(|| Item::Entry(Entry { name: name.to_owned(), kind, size, mtime }))
            }
            _ => None,
        }
    }
}

fn put_str(out: &mut Vec<u8>, text: &str) {
    // Every stored string is limited to MAX_NAME bytes by validation.
    out.extend((text.len() as u16).to_le_bytes());
    out.extend(text.as_bytes());
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(n)?;
        self.0 = tail;
        Some(head)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    fn str(&mut self) -> Option<&'a str> {
        let len = u16::from_le_bytes(self.take(2)?.try_into().ok()?);
        std::str::from_utf8(self.take(len as usize)?).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples() -> Vec<Item> {
        vec![
            Item::Conn(Conn { user: None, host: "test".into(), port: None, home: true }),
            Item::Conn(Conn { user: Some("me".into()), host: "::1".into(), port: Some(22), home: false }),
            Item::Entry(Entry { name: "日本 語.txt".into(), kind: Kind::File, size: 1 << 40, mtime: -5 }),
            Item::Entry(Entry::unknown("a".into())),
        ]
    }

    #[test]
    fn round_trip_with_padding() {
        for item in samples() {
            let mut bytes = item.encode();
            bytes.extend([0, 0, 0]);
            assert_eq!(Item::decode(&bytes), Some(item));
        }
    }

    #[test]
    fn truncated_items_are_refused() {
        for item in samples() {
            let bytes = item.encode();
            for n in 0..bytes.len() {
                assert_eq!(Item::decode(&bytes[..n]), None);
            }
        }
    }

    #[test]
    fn foreign_or_unsafe_items_are_refused() {
        assert_eq!(Item::decode(b"something else entirely"), None);
        let mut newer = samples()[0].encode();
        newer[4] = VERSION + 1;
        assert_eq!(Item::decode(&newer), None);
        let option = Item::Conn(Conn { user: None, host: "-oX".into(), port: None, home: false });
        assert_eq!(Item::decode(&option.encode()), None);
        assert_eq!(Item::decode(&Item::Entry(Entry::unknown("..".into())).encode()), None);
    }
}
