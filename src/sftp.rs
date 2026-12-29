//! The parts of SFTP version 3 this program needs, over any pair of byte streams.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;

use crate::item::{Entry, Kind};
use crate::url::valid_name;
use crate::wire::Listing;

const INIT: u8 = 1;
const VERSION: u8 = 2;
const OPEN: u8 = 3;
const CLOSE: u8 = 4;
const READ: u8 = 5;
const WRITE: u8 = 6;
const LSTAT: u8 = 7;
const SETSTAT: u8 = 9;
const OPENDIR: u8 = 11;
const READDIR: u8 = 12;
const REMOVE: u8 = 13;
const MKDIR: u8 = 14;
const RMDIR: u8 = 15;
const REALPATH: u8 = 16;
const STAT: u8 = 17;
const RENAME: u8 = 18;
const READLINK: u8 = 19;
const EXTENDED: u8 = 200;
const STATUS: u8 = 101;
const HANDLE: u8 = 102;
const DATA: u8 = 103;
const NAME: u8 = 104;
const ATTRS: u8 = 105;

const STATUS_OK: u32 = 0;
const STATUS_EOF: u32 = 1;
const STATUS_MISSING: u32 = 2;
const STATUS_DENIED: u32 = 3;
const STATUS_UNSUPPORTED: u32 = 8;
const MAX_PACKET: u32 = 4 << 20;
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);
/// Requests in flight at once while following links.
const BATCH: usize = 64;
/// Every server must accept reads of this size.
const CHUNK: u32 = 32 * 1024;
const MAX_TREE: usize = 200_000;

/// Everything below one folder.
#[derive(Debug, Default)]
pub struct Tree {
    /// Paths relative to the folder, each folder before its contents.
    pub entries: Vec<(String, Entry)>,
    /// Folders the server would not list.
    pub unreadable: Vec<String>,
    /// Items whose names can't be used here, so they are missing from `entries`.
    pub skipped: Vec<String>,
}

struct Found {
    entry: Entry,
    is_link: bool,
}

struct Folder {
    found: Vec<Found>,
    /// Names that are not UTF-8 or not safe as one path component, made readable.
    unusable: Vec<String>,
}

#[derive(Debug, PartialEq)]
pub enum Error {
    /// The connection is unusable; reconnecting may help.
    Lost,
    /// The server answered with an error.
    Refused(String),
}

type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Attrs {
    pub size: u64,
    /// File type and permission bits, as in Unix.
    pub mode: Option<u32>,
    pub mtime: i64,
    /// When it was last read; 0 when unknown.
    pub atime: i64,
    /// User and group numbers.
    pub owner: Option<(u32, u32)>,
}

/// One item exactly as it is: links are not followed.
#[derive(Clone, Debug, PartialEq)]
pub struct Child {
    pub name: String,
    pub attrs: Attrs,
    /// The server's `ls -l` line for it.
    pub long: String,
}

impl Attrs {
    fn is(&self, kind: u32) -> bool {
        self.mode.is_some_and(|m| m & 0o170000 == kind)
    }

    pub fn is_dir(&self) -> bool {
        self.is(0o040000)
    }

    pub fn is_link(&self) -> bool {
        self.is(0o120000)
    }
}

enum Reply {
    Status(u32, String),
    Handle(Vec<u8>),
    Data(Vec<u8>),
    Names(Vec<(Vec<u8>, Attrs, String)>),
    Attrs(Attrs),
}

impl Reply {
    fn done(self) -> Result<()> {
        if matches!(self, Reply::Status(STATUS_OK, _)) { Ok(()) } else { Err(self.into_error()) }
    }

    fn into_error(self) -> Error {
        match self {
            Reply::Status(code, text) => Error::Refused(if text.is_empty() {
                format!("The server reported error {code}.")
            } else {
                text
            }),
            _ => Error::Lost,
        }
    }
}

pub struct Sftp {
    out: Box<dyn Write + Send>,
    packets: Receiver<Vec<u8>>,
    next_id: u32,
}

impl Sftp {
    /// `patience` covers signing in, which may wait for a person to type a password.
    pub fn start(
        out: impl Write + Send + 'static,
        mut input: impl Read + Send + 'static,
        patience: Duration,
    ) -> Result<Self> {
        let (send, packets) = channel();
        std::thread::spawn(move || {
            while let Some(packet) = read_packet(&mut input) {
                if send.send(packet).is_err() {
                    break;
                }
            }
        });
        let mut sftp = Sftp { out: Box::new(out), packets, next_id: 0 };
        sftp.send(&[INIT, 0, 0, 0, 3])?;
        match sftp.receive(patience)?.first() {
            Some(&VERSION) => Ok(sftp),
            _ => Err(Error::Lost),
        }
    }

    /// The absolute path of `path`; `.` is the home folder.
    pub fn real_path(&mut self, path: &str) -> Result<String> {
        match self.call(REALPATH, path.as_bytes())? {
            Reply::Names(names) => {
                let (name, ..) = names.into_iter().next().ok_or(Error::Lost)?;
                String::from_utf8(name)
                    .map_err(|_| Error::Refused("The home folder's name is not readable.".into()))
            }
            other => Err(other.into_error()),
        }
    }

    pub fn list(&mut self, path: &str) -> Result<Listing> {
        Ok(match self.read_folder(path)? {
            Some(folder) => Listing::Dir(folder.found.into_iter().map(|f| f.entry).collect()),
            None => Listing::File,
        })
    }

    /// Lists a folder and everything below it. Links to folders are followed, except ones
    /// that lead back to a folder they are inside of, which would never end.
    pub fn tree(&mut self, root: &str) -> Result<Tree> {
        let mut tree = Tree::default();
        let mut pending = vec![(String::new(), vec![self.real_path(root)?])];
        while let Some((folder, above)) = pending.pop() {
            let path = if folder.is_empty() { root.to_owned() } else { join(root, &folder) };
            let found = match self.read_folder(&path) {
                Ok(Some(found)) => found,
                Err(Error::Refused(_)) if !folder.is_empty() => {
                    tree.unreadable.push(folder);
                    continue;
                }
                Err(e) => return Err(e),
                Ok(None) if folder.is_empty() => {
                    return Err(Error::Refused("This is a file, not a folder.".into()));
                }
                Ok(None) => continue,
            };
            let below = |name: &str| {
                if folder.is_empty() { name.to_owned() } else { format!("{folder}/{name}") }
            };
            tree.skipped.extend(found.unusable.iter().map(|name| below(name)));
            for Found { entry, is_link } in found.found {
                let name = &entry.name;
                let child = below(name);
                if entry.is_folder() {
                    let real = if is_link {
                        self.real_path(&join(root, &child))?
                    } else {
                        join(above.last().map_or("", String::as_str), name)
                    };
                    if above.contains(&real) {
                        continue;
                    }
                    let mut inside = above.clone();
                    inside.push(real);
                    pending.push((child.clone(), inside));
                }
                tree.entries.push((child, entry));
                if tree.entries.len() > MAX_TREE {
                    return Err(Error::Refused(format!(
                        "This folder holds more than {MAX_TREE} items, which is too many to copy at once."
                    )));
                }
            }
        }
        Ok(tree)
    }

    /// About an item, or what it points to when it is a link.
    pub fn stat(&mut self, path: &str) -> Result<Attrs> {
        match self.call(STAT, path.as_bytes())? {
            Reply::Attrs(attrs) => Ok(attrs),
            other => Err(other.into_error()),
        }
    }

    /// About an item itself, even when it is a link. `None` when there is nothing by that name.
    pub fn lstat(&mut self, path: &str) -> Result<Option<Attrs>> {
        match self.call(LSTAT, path.as_bytes())? {
            Reply::Attrs(attrs) => Ok(Some(attrs)),
            Reply::Status(STATUS_MISSING, _) => Ok(None),
            other => Err(other.into_error()),
        }
    }

    /// The items in a folder, links not followed.
    pub fn scan(&mut self, path: &str) -> Result<Vec<Child>> {
        let handle = match self.call(OPENDIR, path.as_bytes())? {
            Reply::Handle(handle) => handle,
            other => return Err(other.into_error()),
        };
        let names = self.read_names(&handle)?;
        Ok(names
            .into_iter()
            .filter_map(|(name, attrs, long)| {
                Some(Child { name: String::from_utf8(name).ok()?, attrs, long })
            })
            .filter(|child| valid_name(&child.name))
            .collect())
    }

    pub fn make_dir(&mut self, path: &str, mode: Option<u32>) -> Result<()> {
        let mut body = string(path.as_bytes());
        body.extend(permissions(mode));
        self.command(MKDIR, &body)
    }

    /// Removes a file or a link, never what a link points to.
    pub fn remove(&mut self, path: &str) -> Result<()> {
        self.command(REMOVE, &string(path.as_bytes()))
    }

    /// True when the server says this is a link.
    pub fn points_elsewhere(&mut self, path: &str) -> Result<bool> {
        match self.call(READLINK, path.as_bytes())? {
            Reply::Names(names) => Ok(!names.is_empty()),
            Reply::Status(..) => Ok(false),
            other => Err(other.into_error()),
        }
    }

    /// Removes an empty folder.
    pub fn remove_dir(&mut self, path: &str) -> Result<()> {
        self.command(RMDIR, &string(path.as_bytes()))
    }

    /// Fails when `to` exists, on every common server.
    pub fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        let mut body = string(from.as_bytes());
        body.extend(string(to.as_bytes()));
        self.command(RENAME, &body)
    }

    /// Puts `from` in the place of `to` in one step. False when the server cannot do that.
    pub fn replace(&mut self, from: &str, to: &str) -> Result<bool> {
        let mut body = string(b"posix-rename@openssh.com");
        body.extend(string(from.as_bytes()));
        body.extend(string(to.as_bytes()));
        let id = self.request(EXTENDED, &body)?;
        match self.answer_to(id)? {
            Reply::Status(STATUS_UNSUPPORTED, _) => Ok(false),
            other => other.done().map(|()| true),
        }
    }

    /// Creates a file for writing. Fails when it exists. `None` when the server does not let
    /// this person create files there.
    pub fn create(&mut self, path: &str, mode: Option<u32>) -> Result<Option<Vec<u8>>> {
        const WRITE_CREATE_NEW: u32 = 0x02 | 0x08 | 0x20;
        let mut body = string(path.as_bytes());
        body.extend(WRITE_CREATE_NEW.to_be_bytes());
        body.extend(permissions(mode));
        let id = self.request(OPEN, &body)?;
        match self.answer_to(id)? {
            Reply::Handle(handle) => Ok(Some(handle)),
            Reply::Status(STATUS_DENIED, _) => Ok(None),
            other => Err(other.into_error()),
        }
    }

    /// Opens an existing file for writing. With `empty`, its old contents are gone at once.
    pub fn open_for_writing(&mut self, path: &str, empty: bool) -> Result<Vec<u8>> {
        let flags: u32 = if empty { 0x02 | 0x10 } else { 0x02 };
        let mut body = string(path.as_bytes());
        body.extend(flags.to_be_bytes());
        body.extend(permissions(None));
        let id = self.request(OPEN, &body)?;
        match self.answer_to(id)? {
            Reply::Handle(handle) => Ok(handle),
            other => Err(other.into_error()),
        }
    }

    pub fn write(&mut self, handle: &[u8], offset: u64, data: &[u8]) -> Result<()> {
        let mut at = offset;
        let mut sent = 0;
        for part in data.chunks(CHUNK as usize) {
            let mut body = string(handle);
            body.extend(at.to_be_bytes());
            body.extend(string(part));
            self.request(WRITE, &body)?;
            at += part.len() as u64;
            sent += 1;
        }
        // Take every answer before judging any, so that none is left for a later request.
        let mut result = Ok(());
        for _ in 0..sent {
            let done = self.reply()?.1.done();
            result = result.and(done);
        }
        result
    }

    /// Closes a written file. An error means it may be incomplete.
    pub fn finish(&mut self, handle: &[u8]) -> Result<()> {
        self.command(CLOSE, &string(handle))
    }

    pub fn set_mode(&mut self, path: &str, mode: u32) -> Result<()> {
        let mut body = string(path.as_bytes());
        body.extend(4u32.to_be_bytes());
        body.extend((mode & 0o7777).to_be_bytes());
        self.command(SETSTAT, &body)
    }

    pub fn set_owner(&mut self, path: &str, user: u32, group: u32) -> Result<()> {
        let mut body = string(path.as_bytes());
        body.extend(2u32.to_be_bytes());
        body.extend(user.to_be_bytes());
        body.extend(group.to_be_bytes());
        self.command(SETSTAT, &body)
    }

    pub fn set_modified(&mut self, path: &str, mtime: i64) -> Result<()> {
        let time = u32::try_from(mtime).unwrap_or(0).to_be_bytes();
        let mut body = string(path.as_bytes());
        body.extend(8u32.to_be_bytes());
        body.extend(time);
        body.extend(time);
        self.command(SETSTAT, &body)
    }

    fn command(&mut self, kind: u8, body: &[u8]) -> Result<()> {
        let id = self.request(kind, body)?;
        self.answer_to(id)?.done()
    }

    /// Reads all of an open folder and closes it.
    fn read_names(&mut self, handle: &[u8]) -> Result<Vec<(Vec<u8>, Attrs, String)>> {
        let mut found = Vec::new();
        let end = loop {
            match self.call(READDIR, handle)? {
                Reply::Names(names) => found.extend(names),
                Reply::Status(STATUS_EOF, _) => break Ok(()),
                other => break Err(other.into_error()),
            }
        };
        self.call(CLOSE, handle)?;
        end.map(|()| found)
    }

    /// Opens a file for reading.
    pub fn open(&mut self, path: &str) -> Result<Vec<u8>> {
        let mut body = string(path.as_bytes());
        body.extend(1u32.to_be_bytes()); // read only
        body.extend(0u32.to_be_bytes()); // no attributes
        let id = self.request(OPEN, &body)?;
        match self.answer_to(id)? {
            Reply::Handle(handle) => Ok(handle),
            other => Err(other.into_error()),
        }
    }

    pub fn close(&mut self, handle: &[u8]) -> Result<()> {
        self.call(CLOSE, handle).map(drop)
    }

    /// Reads up to `len` bytes. May return fewer, but returns none only at the end.
    pub fn read(&mut self, handle: &[u8], offset: u64, len: u32) -> Result<Vec<u8>> {
        let mut sent = Vec::new();
        let mut asked = 0;
        while asked < len {
            let size = CHUNK.min(len - asked);
            let mut body = string(handle);
            body.extend((offset + asked as u64).to_be_bytes());
            body.extend(size.to_be_bytes());
            sent.push((self.request(READ, &body)?, size));
            asked += size;
        }
        // Take every answer, in whatever order, before judging any of them.
        let mut answers = HashMap::new();
        for _ in &sent {
            let (id, reply) = self.reply()?;
            answers.insert(id, reply);
        }
        let mut data = Vec::new();
        for (id, size) in sent {
            match answers.remove(&id).ok_or(Error::Lost)? {
                Reply::Data(part) if part.len() <= size as usize => {
                    let short = part.len() < size as usize;
                    data.extend(part);
                    if short {
                        break; // what follows would leave a gap
                    }
                }
                Reply::Status(STATUS_EOF, _) => break,
                // Hand over what was read; asking again reports the error.
                _ if !data.is_empty() => break,
                other => return Err(other.into_error()),
            }
        }
        Ok(data)
    }

    /// `None` when `path` is not a folder.
    fn read_folder(&mut self, path: &str) -> Result<Option<Folder>> {
        let handle = match self.call(OPENDIR, path.as_bytes())? {
            Reply::Handle(handle) => handle,
            refused => {
                return match self.call(STAT, path.as_bytes())? {
                    Reply::Attrs(attrs) if attrs.mode.is_some() && !attrs.is_dir() => {
                        Ok(None)
                    }
                    _ => Err(refused.into_error()),
                };
            }
        };
        let found = self.read_names(&handle)?;

        let mut unusable = Vec::new();
        let mut usable: Vec<(String, Attrs)> = Vec::new();
        for (name, attrs, _) in found {
            match String::from_utf8(name) {
                Ok(name) if valid_name(&name) => usable.push((name, attrs)),
                Ok(name) if name == "." || name == ".." => {}
                Ok(name) => unusable.push(name.escape_debug().to_string()),
                Err(e) => unusable.push(String::from_utf8_lossy(e.as_bytes()).into_owned()),
            }
        }
        let mut found = usable;
        let links: Vec<bool> = found.iter().map(|(_, attrs)| attrs.is_link()).collect();
        self.follow_links(path, &mut found)?;
        Ok(Some(Folder {
            unusable,
            found: found
                .into_iter()
                .zip(links)
                .map(|((name, attrs), is_link)| Found {
                    entry: Entry {
                        name,
                        kind: if attrs.is_dir() { Kind::Dir } else { Kind::File },
                        size: attrs.size,
                        mtime: attrs.mtime,
                    },
                    is_link,
                })
                .collect(),
        }))
    }

    /// Replaces links with what they point to. Broken links stay as they are.
    fn follow_links(&mut self, folder: &str, found: &mut [(String, Attrs)]) -> Result<()> {
        let links: Vec<usize> = (0..found.len()).filter(|&i| found[i].1.is_link()).collect();
        for batch in links.chunks(BATCH) {
            let mut waiting = HashMap::new();
            for &i in batch {
                let path = join(folder, &found[i].0);
                waiting.insert(self.request(STAT, &string(path.as_bytes()))?, i);
            }
            while !waiting.is_empty() {
                let (id, reply) = self.reply()?;
                let i = waiting.remove(&id).ok_or(Error::Lost)?;
                if let Reply::Attrs(attrs) = reply {
                    found[i].1 = attrs;
                }
            }
        }
        Ok(())
    }

    /// Sends a request whose only argument is one string.
    fn call(&mut self, kind: u8, argument: &[u8]) -> Result<Reply> {
        let id = self.request(kind, &string(argument))?;
        self.answer_to(id)
    }

    fn answer_to(&mut self, sent: u32) -> Result<Reply> {
        match self.reply()? {
            (id, reply) if id == sent => Ok(reply),
            _ => Err(Error::Lost),
        }
    }

    fn request(&mut self, kind: u8, body: &[u8]) -> Result<u32> {
        let id = self.next_id;
        self.next_id = id.wrapping_add(1);
        let mut packet = vec![kind];
        packet.extend(id.to_be_bytes());
        packet.extend(body);
        self.send(&packet)?;
        Ok(id)
    }

    fn send(&mut self, packet: &[u8]) -> Result<()> {
        let mut bytes = (packet.len() as u32).to_be_bytes().to_vec();
        bytes.extend(packet);
        self.out.write_all(&bytes).and_then(|()| self.out.flush()).map_err(|_| Error::Lost)
    }

    fn receive(&mut self, patience: Duration) -> Result<Vec<u8>> {
        self.packets.recv_timeout(patience).map_err(|e| match e {
            RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected => Error::Lost,
        })
    }

    fn reply(&mut self) -> Result<(u32, Reply)> {
        parse_reply(&self.receive(REPLY_TIMEOUT)?).ok_or(Error::Lost)
    }
}

/// Attributes for a new item; without a mode the server chooses the permissions.
fn permissions(mode: Option<u32>) -> Vec<u8> {
    match mode {
        Some(mode) => [4u32.to_be_bytes(), (mode & 0o7777).to_be_bytes()].concat(),
        None => 0u32.to_be_bytes().to_vec(),
    }
}

fn join(folder: &str, name: &str) -> String {
    format!("{}/{name}", folder.trim_end_matches('/'))
}

fn string(bytes: &[u8]) -> Vec<u8> {
    let mut out = (bytes.len() as u32).to_be_bytes().to_vec();
    out.extend(bytes);
    out
}

fn read_packet(input: &mut impl Read) -> Option<Vec<u8>> {
    let mut len = [0; 4];
    input.read_exact(&mut len).ok()?;
    let len = u32::from_be_bytes(len);
    if len == 0 || len > MAX_PACKET {
        return None;
    }
    let mut packet = vec![0; len as usize];
    input.read_exact(&mut packet).ok()?;
    Some(packet)
}

fn parse_reply(packet: &[u8]) -> Option<(u32, Reply)> {
    let mut r = Reader(packet);
    let kind = r.take(1)?[0];
    let id = r.u32()?;
    let reply = match kind {
        STATUS => {
            let code = r.u32()?;
            let text = r.string().map(|t| String::from_utf8_lossy(t).into_owned());
            Reply::Status(code, text.unwrap_or_default())
        }
        HANDLE => Reply::Handle(r.string()?.to_vec()),
        DATA => Reply::Data(r.string()?.to_vec()),
        NAME => {
            let count = r.u32()?;
            let mut names = Vec::new();
            for _ in 0..count {
                let name = r.string()?.to_vec();
                let long = String::from_utf8_lossy(r.string()?).into_owned();
                let mut attrs = r.attrs()?;
                if attrs.mode.is_none() && long.starts_with('d') {
                    attrs.mode = Some(0o040000);
                }
                names.push((name, attrs, long));
            }
            Reply::Names(names)
        }
        ATTRS => Reply::Attrs(r.attrs()?),
        _ => return None,
    };
    Some((id, reply))
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(n)?;
        self.0 = tail;
        Some(head)
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_be_bytes(self.take(4)?.try_into().ok()?))
    }

    fn string(&mut self) -> Option<&'a [u8]> {
        let len = self.u32()?;
        self.take(len as usize)
    }

    fn attrs(&mut self) -> Option<Attrs> {
        let mut attrs = Attrs::default();
        let flags = self.u32()?;
        if flags & 1 != 0 {
            attrs.size = u64::from_be_bytes(self.take(8)?.try_into().ok()?);
        }
        if flags & 2 != 0 {
            attrs.owner = Some((self.u32()?, self.u32()?));
        }
        if flags & 4 != 0 {
            attrs.mode = Some(self.u32()?);
        }
        if flags & 8 != 0 {
            attrs.atime = self.u32()? as i64;
            attrs.mtime = self.u32()? as i64;
        }
        if flags & 0x8000_0000 != 0 {
            for _ in 0..self.u32()? {
                self.string()?;
                self.string()?;
            }
        }
        Some(attrs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    #[test]
    fn damaged_replies_are_refused() {
        // A name reply that promises more than it holds.
        let mut packet = vec![NAME, 0, 0, 0, 1, 0xff, 0xff, 0xff, 0xff];
        assert!(parse_reply(&packet).is_none());
        packet.extend([0, 0, 0, 200, b'x']);
        assert!(parse_reply(&packet).is_none());
        assert!(parse_reply(&[]).is_none());
        assert!(read_packet(&mut &[0xff, 0xff, 0xff, 0xff, 1][..]).is_none());
    }

    #[test]
    fn silent_server_is_given_up_on() {
        let nothing: &[u8] = &[];
        let result = Sftp::start(std::io::sink(), nothing, Duration::from_secs(5));
        assert_eq!(result.err(), Some(Error::Lost));
    }

    /// Talks to the SFTP server program that Windows ships, with no network involved.
    #[test]
    fn lists_through_a_real_server() {
        let server = r"C:\Windows\System32\OpenSSH\sftp-server.exe";
        if !std::path::Path::new(server).exists() {
            eprintln!("skipped: {server} is not installed");
            return;
        }
        let dir = std::env::temp_dir().join(format!("sshx-sftp-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub folder")).unwrap();
        std::fs::write(dir.join("φ.txt"), b"hello").unwrap();
        std::fs::create_dir_all(dir.join("sub folder/deeper")).unwrap();
        let big: Vec<u8> = (0..700_001u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(dir.join("sub folder/deeper/big"), &big).unwrap();
        for i in 0..300 {
            std::fs::write(dir.join(format!("many-{i}")), b"").unwrap();
        }
        let mut child = Command::new(server)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let (input, output) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        let mut sftp = Sftp::start(input, output, Duration::from_secs(10)).unwrap();
        let remote = format!("/{}", dir.to_str().unwrap().replace('\\', "/"));
        let listing = sftp.list(&remote);
        let file = sftp.list(&format!("{remote}/φ.txt"));
        let missing = sftp.list(&format!("{remote}/missing"));
        let home = sftp.real_path(".");
        let tree = sftp.tree(&remote);
        let handle = sftp.open(&format!("{remote}/sub folder/deeper/big")).unwrap();
        let mut copy = Vec::new();
        loop {
            let part = sftp.read(&handle, copy.len() as u64, 300_000).unwrap();
            if part.is_empty() {
                break;
            }
            copy.extend(part);
        }
        sftp.close(&handle).unwrap();
        let no_file = sftp.open(&format!("{remote}/missing"));
        drop(sftp);
        let _ = child.kill();
        let _ = child.wait();
        std::fs::remove_dir_all(&dir).unwrap();

        assert!(copy == big, "copied {} of {} bytes", copy.len(), big.len());
        assert!(matches!(no_file, Err(Error::Refused(_))), "{no_file:?}");
        let tree = tree.unwrap();
        assert!(tree.unreadable.is_empty());
        assert_eq!(tree.entries.len(), 304);
        let at = |path: &str| tree.entries.iter().position(|(p, _)| p == path).unwrap();
        assert!(at("sub folder") < at("sub folder/deeper"));
        assert!(at("sub folder/deeper") < at("sub folder/deeper/big"));

        let Ok(Listing::Dir(entries)) = listing else { panic!("{listing:?}") };
        assert_eq!(entries.len(), 302);
        let find = |name: &str| entries.iter().find(|e| e.name == name).unwrap();
        assert_eq!(find("sub folder").kind, Kind::Dir);
        assert_eq!((find("φ.txt").kind, find("φ.txt").size), (Kind::File, 5));
        assert!(find("φ.txt").mtime > 1_700_000_000);
        assert_eq!(file, Ok(Listing::File));
        assert!(matches!(missing, Err(Error::Refused(_))), "{missing:?}");
        assert!(home.unwrap().starts_with('/'));
    }
}
