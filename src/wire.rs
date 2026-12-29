//! Messages between the plugin and the host process: length-prefixed frames over its
//! standard input and output.

use std::io::{self, Read, Write};

use crate::item::{Entry, Item};
use crate::url::{Address, valid_name};

const MAX_FRAME: u32 = 256 << 20;

#[derive(Clone, Debug, PartialEq)]
pub enum Listing {
    Dir(Vec<Entry>),
    /// The address names a file, not a folder.
    File,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    List,
    /// Everything below a folder, for copying it.
    Tree,
    Read { offset: u64, len: u32 },
    /// Open it with its usual program. Answered as soon as that has started.
    Open,
    /// Download it and let the person choose a program.
    OpenWith,
    // The rest act on items in the folder the request names.
    /// Answered with the name it got, which differs when this one is taken.
    Create { name: String, is_folder: bool },
    Rename { from: String, to: String },
    /// Asks first.
    Delete(Vec<String>),
    /// Copies files and folders from this PC, given by their full paths.
    Put(Vec<String>),
    /// Copies or moves items here from another folder, given as an address.
    Bring { from: String, names: Vec<String>, moving: bool },
    /// Shows a window about the named items, or about the folder itself when none are named.
    Properties(Vec<String>),
    /// Starts an SSH session in the folder the request names.
    Terminal,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Answer {
    Listing(Listing),
    /// Paths relative to the requested folder, each folder before its contents.
    Tree(Vec<(String, Entry)>),
    /// Empty at the end of the file.
    Data(Vec<u8>),
    Done,
    /// The name of a new item.
    Name(String),
}

pub type Reply = Result<Answer, String>;

pub fn write_frame(out: &mut impl Write, payload: &[u8]) -> io::Result<()> {
    let mut frame = (payload.len() as u32).to_le_bytes().to_vec();
    frame.extend(payload);
    out.write_all(&frame)?;
    out.flush()
}

/// `Ok(None)` when the other side has closed the pipe.
pub fn read_frame(input: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut len = [0; 4];
    match input.read_exact(&mut len) {
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        other => other?,
    }
    let len = u32::from_le_bytes(len);
    if len > MAX_FRAME {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut payload = vec![0; len as usize];
    input.read_exact(&mut payload)?;
    Ok(Some(payload))
}

pub fn encode_request(id: u32, op: &Op, address: &Address) -> Vec<u8> {
    let mut out = id.to_le_bytes().to_vec();
    let mut texts: Vec<&str> = Vec::new();
    let (code, offset, len) = match op {
        Op::List => (0, 0, 0),
        Op::Tree => (1, 0, 0),
        Op::Read { offset, len } => (2, *offset, *len),
        Op::Open => (3, 0, 0),
        Op::OpenWith => (4, 0, 0),
        Op::Create { name, is_folder } => {
            texts.push(name);
            (5, *is_folder as u64, 0)
        }
        Op::Rename { from, to } => {
            texts.extend([from.as_str(), to]);
            (6, 0, 0)
        }
        Op::Delete(names) => {
            texts.extend(names.iter().map(String::as_str));
            (7, 0, 0)
        }
        Op::Put(paths) => {
            texts.extend(paths.iter().map(String::as_str));
            (8, 0, 0)
        }
        Op::Bring { from, names, moving } => {
            texts.push(from);
            texts.extend(names.iter().map(String::as_str));
            (9, *moving as u64, 0)
        }
        Op::Properties(names) => {
            texts.extend(names.iter().map(String::as_str));
            (10, 0, 0)
        }
        Op::Terminal => (11, 0, 0),
    };
    out.push(code);
    out.extend(offset.to_le_bytes());
    out.extend(len.to_le_bytes());
    put_texts(&mut out, &texts);
    put_address(&mut out, address);
    out
}

fn put_address(out: &mut Vec<u8>, address: &Address) {
    put_item(out, &Item::Conn(address.conn.clone()));
    for part in &address.parts {
        put_item(out, &Item::Entry(Entry::unknown(part.clone())));
    }
}

fn address(bytes: &[u8]) -> Option<Address> {
    let mut items = items(bytes)?.into_iter();
    let Item::Conn(conn) = items.next()? else { return None };
    let parts = items
        .map(|item| match item {
            Item::Entry(entry) => Some(entry.name),
            Item::Conn(_) => None,
        })
        .collect::<Option<_>>()?;
    Some(Address { conn, parts })
}

fn put_texts(out: &mut Vec<u8>, texts: &[&str]) {
    out.extend((texts.len() as u32).to_le_bytes());
    for text in texts {
        out.extend((text.len() as u32).to_le_bytes());
        out.extend(text.as_bytes());
    }
}

fn texts(bytes: &[u8]) -> Option<(Vec<String>, &[u8])> {
    let (count, mut rest) = split_id(bytes)?;
    let mut out = Vec::new();
    for _ in 0..count {
        let (len, tail) = split_id(rest)?;
        let (text, tail) = tail.split_at_checked(len as usize)?;
        out.push(std::str::from_utf8(text).ok()?.to_owned());
        rest = tail;
    }
    Some((out, rest))
}

/// Items of one folder, as kept on the clipboard.
pub fn encode_selection(folder: &Address, names: &[String]) -> Vec<u8> {
    let mut out = Vec::new();
    put_texts(&mut out, &names.iter().map(String::as_str).collect::<Vec<_>>());
    put_address(&mut out, folder);
    out
}

pub fn decode_selection(bytes: &[u8]) -> Option<(Address, Vec<String>)> {
    let (names, rest) = texts(bytes)?;
    let folder = address(rest)?;
    (!names.is_empty() && names.iter().all(|n| valid_name(n))).then_some((folder, names))
}

pub fn decode_request(bytes: &[u8]) -> Option<(u32, Op, Address)> {
    let (id, rest) = split_id(bytes)?;
    let (head, rest) = rest.split_at_checked(13)?;
    let offset = u64::from_le_bytes(head[1..9].try_into().ok()?);
    let len = u32::from_le_bytes(head[9..13].try_into().ok()?);
    let (mut texts, rest) = texts(rest)?;
    let op = match head[0] {
        0 => Op::List,
        1 => Op::Tree,
        2 => Op::Read { offset, len },
        3 => Op::Open,
        4 => Op::OpenWith,
        5 => Op::Create { name: texts.pop()?, is_folder: offset != 0 },
        6 => {
            let to = texts.pop()?;
            Op::Rename { from: texts.pop()?, to }
        }
        7 => Op::Delete(texts),
        8 => Op::Put(texts),
        9 if !texts.is_empty() => {
            Op::Bring { from: texts.remove(0), names: texts, moving: offset != 0 }
        }
        10 => Op::Properties(texts),
        11 => Op::Terminal,
        _ => return None,
    };
    Some((id, op, address(rest)?))
}

pub fn encode_reply(id: u32, reply: &Reply) -> Vec<u8> {
    let mut out = id.to_le_bytes().to_vec();
    match reply {
        Ok(Answer::Listing(Listing::Dir(entries))) => {
            out.push(0);
            for entry in entries {
                put_item(&mut out, &Item::Entry(entry.clone()));
            }
        }
        Ok(Answer::Listing(Listing::File)) => out.push(1),
        Ok(Answer::Tree(entries)) => {
            out.push(3);
            for (path, entry) in entries {
                out.extend((path.len() as u32).to_le_bytes());
                out.extend(path.as_bytes());
                put_item(&mut out, &Item::Entry(entry.clone()));
            }
        }
        Ok(Answer::Data(data)) => {
            out.push(4);
            out.extend(data);
        }
        Ok(Answer::Done) => out.push(5),
        Ok(Answer::Name(name)) => {
            out.push(6);
            out.extend(name.as_bytes());
        }
        Err(reason) => {
            out.push(2);
            out.extend(reason.as_bytes());
        }
    }
    out
}

pub fn decode_reply(bytes: &[u8]) -> Option<(u32, Reply)> {
    let (id, rest) = split_id(bytes)?;
    let (kind, rest) = rest.split_first()?;
    let reply = match kind {
        0 => Ok(Answer::Listing(Listing::Dir(
            items(rest)?
                .into_iter()
                .map(|item| match item {
                    Item::Entry(entry) => Some(entry),
                    Item::Conn(_) => None,
                })
                .collect::<Option<_>>()?,
        ))),
        1 => Ok(Answer::Listing(Listing::File)),
        3 => Ok(Answer::Tree(tree(rest)?)),
        4 => Ok(Answer::Data(rest.to_vec())),
        5 => Ok(Answer::Done),
        6 => Ok(Answer::Name(String::from_utf8(rest.to_vec()).ok()?)),
        2 => Err(String::from_utf8_lossy(rest).into_owned()),
        _ => return None,
    };
    Some((id, reply))
}

fn split_id(bytes: &[u8]) -> Option<(u32, &[u8])> {
    let (id, rest) = bytes.split_at_checked(4)?;
    Some((u32::from_le_bytes(id.try_into().ok()?), rest))
}

fn put_item(out: &mut Vec<u8>, item: &Item) {
    let bytes = item.encode();
    out.extend((bytes.len() as u16).to_le_bytes());
    out.extend(bytes);
}

fn tree(mut bytes: &[u8]) -> Option<Vec<(String, Entry)>> {
    let mut out = Vec::new();
    while !bytes.is_empty() {
        let (len, rest) = split_id(bytes)?;
        let (path, rest) = rest.split_at_checked(len as usize)?;
        let (len, rest) = rest.split_at_checked(2)?;
        let len = u16::from_le_bytes(len.try_into().ok()?) as usize;
        let (item, rest) = rest.split_at_checked(len)?;
        let Item::Entry(entry) = Item::decode(item)? else { return None };
        out.push((std::str::from_utf8(path).ok()?.to_owned(), entry));
        bytes = rest;
    }
    Some(out)
}

fn items(mut bytes: &[u8]) -> Option<Vec<Item>> {
    let mut out = Vec::new();
    while !bytes.is_empty() {
        let (len, rest) = bytes.split_at_checked(2)?;
        let len = u16::from_le_bytes(len.try_into().ok()?) as usize;
        let (item, rest) = rest.split_at_checked(len)?;
        out.push(Item::decode(item)?);
        bytes = rest;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item::Kind;
    use crate::url::parse;

    #[test]
    fn requests_and_replies_round_trip() {
        let address = parse("ssh://me@h:22/a b/ü").unwrap();
        for op in [Op::List, Op::Tree, Op::Read { offset: 1 << 40, len: 9 }, Op::Open, Op::OpenWith,
            Op::Create { name: "n".into(), is_folder: true },
            Op::Rename { from: "a".into(), to: "ü".into() }, Op::Delete(vec!["a".into(), "b".into()]),
            Op::Put(vec!["C:\\x".into()]), Op::Properties(vec![]), Op::Terminal,
            Op::Bring { from: "ssh://h/".into(), names: vec!["a".into()], moving: true }] {
            let request = encode_request(7, &op, &address);
            assert_eq!(decode_request(&request), Some((7, op, address.clone())));
        }
        let entry = Entry { name: "x".into(), kind: Kind::File, size: 9, mtime: 1 };
        for reply in [
            Ok(Answer::Listing(Listing::Dir(vec![entry.clone()]))),
            Ok(Answer::Listing(Listing::File)),
            Ok(Answer::Tree(vec![("d/x".into(), entry.clone()), ("ü".into(), entry)])),
            Ok(Answer::Data(vec![1, 2, 3])),
            Ok(Answer::Done),
            Ok(Answer::Name("ü".into())),
            Err("no".to_owned()),
        ] {
            assert_eq!(decode_reply(&encode_reply(3, &reply)), Some((3, reply)));
        }
    }

    #[test]
    fn frames() {
        let mut pipe = Vec::new();
        write_frame(&mut pipe, b"abc").unwrap();
        let mut input = pipe.as_slice();
        assert_eq!(read_frame(&mut input).unwrap().as_deref(), Some(&b"abc"[..]));
        assert_eq!(read_frame(&mut input).unwrap(), None);
        assert!(read_frame(&mut &[255u8, 255, 255, 255][..]).is_err());
    }

    #[test]
    fn selections() {
        let folder = parse("ssh://h/~/a").unwrap();
        let names = vec!["x".to_owned(), "y z".to_owned()];
        let bytes = encode_selection(&folder, &names);
        assert_eq!(decode_selection(&bytes), Some((folder.clone(), names)));
        assert_eq!(decode_selection(&bytes[..9]), None);
        assert_eq!(decode_selection(&encode_selection(&folder, &["..".to_owned()])), None);
    }

    #[test]
    fn damaged_messages_are_refused() {
        let bytes = encode_request(7, &Op::List, &parse("ssh://h/a").unwrap());
        assert_eq!(decode_request(&bytes[..bytes.len() - 1]), None);
        assert_eq!(decode_reply(&[1, 0, 0, 0, 9]), None);
    }
}
