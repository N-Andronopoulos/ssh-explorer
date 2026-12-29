//! A small SFTP server in memory, for tests that need Unix owners, permissions and links, which
//! the server program that Windows ships does not have.

use std::collections::{BTreeMap, HashMap};
use std::io::{PipeReader, PipeWriter, Read, Write, pipe};
use std::sync::{Arc, Mutex, MutexGuard};

use ssh_explorer::url::{Address, Conn};

#[derive(Clone, Debug, PartialEq)]
pub enum What {
    Folder,
    File(Vec<u8>),
    Link(String),
}

#[derive(Clone, Debug)]
pub struct Node {
    pub what: What,
    pub mode: u32,
    pub owner: (u32, u32),
    pub mtime: u32,
}

/// Paths to what is there. A `?` in a name is sent as a byte that is not UTF-8.
pub struct Disk {
    pub nodes: BTreeMap<String, Node>,
    /// Who is signed in: the user, and the groups that user is in.
    pub user: u32,
    pub groups: Vec<u32>,
    /// The permissions unfinished files had each time something was written to them.
    pub unfinished: Vec<u32>,
}

pub struct Fake {
    host: String,
    disk: Arc<Mutex<Disk>>,
}

type Disks = HashMap<String, Arc<Mutex<Disk>>>;
static DISKS: Mutex<Option<Disks>> = Mutex::new(None);

fn disks<T>(f: impl FnOnce(&mut Disks) -> T) -> T {
    f(DISKS.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default())
}

impl Fake {
    pub fn new(name: &str, user: u32, groups: &[u32]) -> Self {
        let host = format!("{name}.fake.invalid");
        let disk = Disk { nodes: BTreeMap::new(), user, groups: groups.into(), unfinished: vec![] };
        let disk = Arc::new(Mutex::new(disk));
        disks(|all| all.insert(host.clone(), Arc::clone(&disk)));
        let fake = Fake { host, disk };
        fake.add("", What::Folder, 0o755, (0, 0));
        fake
    }

    pub fn disk(&self) -> MutexGuard<'_, Disk> {
        self.disk.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn add(&self, path: &str, what: What, mode: u32, owner: (u32, u32)) {
        self.disk().nodes.insert(path.into(), Node { what, mode, owner, mtime: 1000 });
    }

    pub fn get(&self, path: &str) -> Option<Node> {
        self.disk().nodes.get(path).cloned()
    }

    pub fn text(&self, path: &str) -> String {
        match self.get(path).map(|n| n.what) {
            Some(What::File(data)) => String::from_utf8(data).unwrap(),
            other => panic!("{path}: {other:?}"),
        }
    }

    pub fn names(&self) -> Vec<String> {
        self.disk().nodes.keys().cloned().collect()
    }

    pub fn address(&self, path: &str) -> Address {
        let conn = Conn { user: None, host: self.host.clone(), port: None, home: false };
        Address { conn, parts: path.split('/').filter(|p| !p.is_empty()).map(Into::into).collect() }
    }
}

pub fn connect(host: &str) -> Option<(PipeWriter, PipeReader)> {
    let disk = disks(|all| all.get(host).cloned())?;
    let (theirs, input) = pipe().unwrap();
    let (output, ours) = pipe().unwrap();
    std::thread::spawn(move || serve(theirs, ours, &disk));
    Some((input, output))
}

const OK: u32 = 0;
const EOF: u32 = 1;
const MISSING: u32 = 2;
const DENIED: u32 = 3;
const FAILURE: u32 = 4;

struct Request(Vec<u8>, usize);

impl Request {
    fn u32(&mut self) -> u32 {
        self.1 += 4;
        u32::from_be_bytes(self.0[self.1 - 4..self.1].try_into().unwrap())
    }
    fn u64(&mut self) -> u64 {
        (self.u32() as u64) << 32 | self.u32() as u64
    }
    fn bytes(&mut self) -> Vec<u8> {
        let len = self.u32() as usize;
        self.1 += len;
        self.0[self.1 - len..self.1].to_vec()
    }
    fn path(&mut self) -> String {
        String::from_utf8(self.bytes()).unwrap().trim_end_matches('/').to_owned()
    }
}

fn text(bytes: &[u8]) -> Vec<u8> {
    [&(bytes.len() as u32).to_be_bytes()[..], bytes].concat()
}

fn attrs(node: &Node) -> Vec<u8> {
    let (kind, size) = match &node.what {
        What::Folder => (0o040000, 0),
        What::File(data) => (0o100000, data.len()),
        What::Link(to) => (0o120000, to.len()),
    };
    let mut out = 0xFu32.to_be_bytes().to_vec();
    out.extend((size as u64).to_be_bytes());
    for n in [node.owner.0, node.owner.1, kind | node.mode, node.mtime, node.mtime] {
        out.extend(n.to_be_bytes());
    }
    out
}

fn above(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

impl Disk {
    fn follow(&self, path: &str) -> String {
        match self.nodes.get(path).map(|n| &n.what) {
            Some(What::Link(to)) => to.clone(),
            _ => path.to_owned(),
        }
    }

    /// `want` is 4 to read and 2 to write.
    fn allows(&self, path: &str, want: u32) -> Result<(), u32> {
        let node = self.nodes.get(path).ok_or(MISSING)?;
        let bits = if node.owner.0 == self.user {
            node.mode >> 6
        } else if self.groups.contains(&node.owner.1) {
            node.mode >> 3
        } else {
            node.mode
        };
        if self.user == 0 || bits & want != 0 { Ok(()) } else { Err(DENIED) }
    }

    fn make(&mut self, path: String, what: What, mode: u32) -> Result<(), u32> {
        if self.nodes.contains_key(&path) {
            return Err(FAILURE);
        }
        self.allows(above(&path), 2)?;
        let owner = (self.user, self.groups[0]);
        self.nodes.insert(path, Node { what, mode: mode & !0o022, owner, mtime: 2000 });
        Ok(())
    }

    fn set(&mut self, path: &str, r: &mut Request) -> Result<(), u32> {
        let flags = r.u32();
        let (user, groups) = (self.user, self.groups.clone());
        let node = self.nodes.get_mut(path).ok_or(MISSING)?;
        if user != 0 && user != node.owner.0 {
            return Err(DENIED);
        }
        if flags & 2 != 0 {
            let owner = (r.u32(), r.u32());
            if user != 0 && (owner.0 != user || !groups.contains(&owner.1)) {
                return Err(DENIED);
            }
            node.owner = owner;
        }
        if flags & 4 != 0 {
            node.mode = r.u32() & 0o7777;
        }
        if flags & 8 != 0 {
            r.u32();
            node.mtime = r.u32();
        }
        Ok(())
    }

    fn rename(&mut self, from: &str, to: String, replace: bool) -> Result<(), u32> {
        if !replace && self.nodes.contains_key(&to) {
            return Err(FAILURE);
        }
        self.allows(above(from), 2)?;
        self.allows(above(&to), 2)?;
        let node = self.nodes.remove(from).ok_or(MISSING)?;
        self.nodes.insert(to, node);
        Ok(())
    }
}

/// Handles are paths; one that starts with `*` is a folder that has not been read yet.
fn serve(mut input: PipeReader, mut output: PipeWriter, disk: &Mutex<Disk>) {
    loop {
        let mut len = [0; 4];
        if input.read_exact(&mut len).is_err() {
            return;
        }
        let mut packet = vec![0; u32::from_be_bytes(len) as usize];
        input.read_exact(&mut packet).unwrap();
        let mut r = Request(packet, 1);
        let kind = r.0[0];
        let id = r.u32();
        let mut disk = disk.lock().unwrap_or_else(|e| e.into_inner());
        let answer = if kind == 1 { Ok((2, vec![])) } else { answer(&mut disk, kind, &mut r) };
        drop(disk);
        let (kind, body) = answer.unwrap_or_else(|code| {
            let why = ["", "", "No such file", "Permission denied", "Failure"][code as usize];
            (101, [&code.to_be_bytes()[..], &text(why.as_bytes())].concat())
        });
        let packet = [&[kind][..], &id.to_be_bytes(), &body].concat();
        if output.write_all(&text(&packet)).is_err() {
            return;
        }
    }
}

fn answer(disk: &mut Disk, kind: u8, r: &mut Request) -> Result<(u8, Vec<u8>), u32> {
    let done = |result: Result<(), u32>| result.and(Err(OK));
    match kind {
        3 => {
            let path = r.path();
            let path = disk.follow(&path);
            let (flags, has_mode) = (r.u32(), r.u32() & 4 != 0);
            if flags & 8 != 0 {
                let mode = if has_mode { r.u32() } else { 0o666 };
                disk.make(path.clone(), What::File(vec![]), mode)?;
            } else {
                disk.allows(&path, if flags & 2 != 0 { 2 } else { 4 })?;
            }
            if flags & 0x10 != 0 {
                disk.nodes.get_mut(&path).unwrap().what = What::File(vec![]);
            }
            Ok((102, text(path.as_bytes())))
        }
        4 => Err(OK),
        5 => {
            let (path, at, len) = (r.path(), r.u64() as usize, r.u32() as usize);
            match &disk.nodes.get(&path).ok_or(MISSING)?.what {
                What::File(data) if at < data.len() => {
                    Ok((103, text(&data[at..data.len().min(at + len)])))
                }
                _ => Err(EOF),
            }
        }
        6 => {
            let (path, at, new) = (r.path(), r.u64() as usize, r.bytes());
            let node = disk.nodes.get_mut(&path).ok_or(MISSING)?;
            let What::File(data) = &mut node.what else { return Err(FAILURE) };
            data.resize(data.len().max(at + new.len()), 0);
            data[at..at + new.len()].copy_from_slice(&new);
            if path.ends_with(".part") {
                let mode = node.mode;
                disk.unfinished.push(mode);
            }
            Err(OK)
        }
        7 | 17 => {
            let path = r.path();
            let path = if kind == 17 { disk.follow(&path) } else { path };
            Ok((105, attrs(disk.nodes.get(&path).ok_or(MISSING)?)))
        }
        9 => {
            let path = r.path();
            let path = disk.follow(&path);
            done(disk.set(&path, r))
        }
        11 => {
            let path = r.path();
            let path = disk.follow(&path);
            disk.allows(&path, 4)?;
            if disk.nodes[&path].what != What::Folder {
                return Err(FAILURE);
            }
            let handle = format!("*{path}#{}", disk.nodes.len());
            disk.nodes.insert(handle.clone(), Node { what: What::Folder, mode: 0, owner: (0, 0), mtime: 0 });
            Ok((102, text(handle.as_bytes())))
        }
        12 => {
            let handle = r.path();
            disk.nodes.remove(&handle).ok_or(EOF)?;
            let path = handle[1..].rsplit_once('#').unwrap().0;
            let children: Vec<_> = disk
                .nodes
                .iter()
                .filter(|(p, _)| !p.starts_with('*') && !p.is_empty() && above(p) == path)
                .collect();
            let mut out = (children.len() as u32).to_be_bytes().to_vec();
            for (path, node) in children {
                let name = &path.as_bytes()[above(path).len() + 1..];
                let name: Vec<u8> = name.iter().map(|&b| if b == b'?' { 0xE9 } else { b }).collect();
                out.extend(text(&name));
                out.extend(text(b""));
                out.extend(attrs(node));
            }
            Ok((104, out))
        }
        13 | 15 => {
            let path = r.path();
            disk.allows(above(&path), 2)?;
            done(disk.nodes.remove(&path).map(drop).ok_or(MISSING))
        }
        14 => {
            let path = r.path();
            let mode = if r.u32() & 4 != 0 { r.u32() } else { 0o777 };
            done(disk.make(path, What::Folder, mode))
        }
        16 => {
            let path = r.path();
            let path = if path == "." { String::new() } else { disk.follow(&path) };
            let path = if path.is_empty() { "/" } else { &path };
            Ok((104, [&1u32.to_be_bytes()[..], &text(path.as_bytes()), &text(b""), &[0; 4]].concat()))
        }
        18 => {
            let (from, to) = (r.path(), r.path());
            done(disk.rename(&from, to, false))
        }
        200 => {
            assert_eq!(r.bytes(), b"posix-rename@openssh.com");
            let (from, to) = (r.path(), r.path());
            done(disk.rename(&from, to, true))
        }
        _ => Err(FAILURE),
    }
}
