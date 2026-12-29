//! Everything that changes files on a server.
//!
//! Nothing here is repeated by itself after a lost connection, and a file only gets its final
//! name once all of it has arrived.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use ssh_explorer::sftp::{Attrs, Child, Error};
use ssh_explorer::url::{Address, Conn, valid_name};
use ssh_explorer::wire::Listing;

use crate::connection::Connection;
use crate::on;

const BLOCK: u32 = 1 << 20;
const DENIED: &str = "Permission denied";

#[derive(Debug, PartialEq)]
pub enum Stop {
    /// By the person, so there is nothing to report.
    Cancelled,
    Failed(String),
}

impl From<String> for Stop {
    fn from(reason: String) -> Self {
        Stop::Failed(reason)
    }
}

impl From<&str> for Stop {
    fn from(reason: &str) -> Self {
        Stop::Failed(reason.into())
    }
}

type Result<T> = std::result::Result<T, Stop>;

#[derive(Clone, Copy, PartialEq)]
pub enum Choice {
    Replace,
    Skip,
    Cancel,
}

/// The questions and progress a person sees.
pub trait Ui {
    fn confirm_delete(&self, names: &[String], conn: &Conn) -> bool;
    /// These files exist at the destination already.
    fn replace(&self, names: &[String]) -> Choice;
    /// False stops the work.
    fn step(&self, text: &str, done: u64, total: u64) -> bool;
}

fn step(ui: &dyn Ui, text: &str, done: u64, total: u64) -> Result<()> {
    if ui.step(text, done, total) { Ok(()) } else { Err(Stop::Cancelled) }
}

/// Work that only looks, and may run again after reconnecting.
fn look<T: Send + 'static>(
    conn: &Conn,
    work: impl FnMut(&mut Connection) -> std::result::Result<T, Error> + Send + 'static,
) -> Result<T> {
    Ok(on(conn, true, work)?)
}

/// Work that changes something, and must run at most once.
fn act<T: Send + 'static>(
    conn: &Conn,
    work: impl FnMut(&mut Connection) -> std::result::Result<T, Error> + Send + 'static,
) -> Result<T> {
    Ok(on(conn, false, work)?)
}

/// The full path of a folder, with links resolved.
pub fn real_path(folder: &Address) -> Result<String> {
    let address = folder.clone();
    look(&folder.conn, move |c| {
        let path = c.path_of(&address)?;
        c.sftp.real_path(&path)
    })
}

pub fn join(folder: &str, name: &str) -> String {
    format!("{}/{name}", folder.trim_end_matches('/'))
}

fn lstat(conn: &Conn, path: &str) -> Result<Option<Attrs>> {
    let path = path.to_owned();
    look(conn, move |c| c.sftp.lstat(&path))
}

pub fn scan(conn: &Conn, path: &str) -> Result<Vec<Child>> {
    let path = path.to_owned();
    look(conn, move |c| c.sftp.scan(&path))
}

fn check_name(name: &str) -> Result<()> {
    if valid_name(name) {
        Ok(())
    } else {
        Err("A name can't be empty, and can't contain / or \\.".into())
    }
}

/// `make(1)` is the plain name, `make(2)` the next to try, and so on.
fn free_name(taken: &HashSet<String>, make: impl Fn(u32) -> String) -> Result<String> {
    (1..10_000).map(make).find(|n| !taken.contains(n)).ok_or("No free name was found.".into())
}

/// Makes a folder or an empty file. Never touches an existing item: a taken name gets a number.
pub fn create(folder: &Address, name: &str, is_folder: bool) -> Result<String> {
    check_name(name)?;
    let base = real_path(folder)?;
    let taken = scan(&folder.conn, &base)?.into_iter().map(|c| c.name).collect();
    let (stem, extension) = split_name(name, is_folder);
    let name = free_name(&taken, |n| match n {
        1 => name.to_owned(),
        n => format!("{stem} ({n}){extension}"),
    })?;
    let path = join(&base, &name);
    act(&folder.conn, move |c| {
        if is_folder {
            return c.sftp.make_dir(&path, None);
        }
        let handle = c.sftp.create(&path, None)?.ok_or_else(|| Error::Refused(DENIED.into()))?;
        c.sftp.finish(&handle)
    })?;
    Ok(name)
}

/// The extension comes with its dot, and is empty for folders and names like `.profile`.
fn split_name(name: &str, is_folder: bool) -> (&str, &str) {
    match name.rfind('.') {
        Some(at) if at > 0 && !is_folder => name.split_at(at),
        _ => (name, ""),
    }
}

pub fn rename(folder: &Address, from: &str, to: &str) -> Result<()> {
    check_name(from)?;
    check_name(to)?;
    if from == to {
        return Ok(());
    }
    let base = real_path(folder)?;
    let (old, new) = (join(&base, from), join(&base, to));
    if lstat(&folder.conn, &new)?.is_some() {
        // A server that ignores case finds the item itself when only the case changes.
        let same = from.to_lowercase() == to.to_lowercase()
            && !scan(&folder.conn, &base)?.iter().any(|c| c.name == to);
        if !same {
            return Err(format!("There is already an item named {to} here.").into());
        }
    }
    if from.to_lowercase() == to.to_lowercase() {
        // Some servers refuse to change only the case, so go through another name.
        let middle = join(&base, &temporary_name());
        let (a, b) = (old.clone(), middle.clone());
        act(&folder.conn, move |c| c.sftp.rename(&a, &b))?;
        let a = middle.clone();
        return act(&folder.conn, move |c| c.sftp.rename(&a, &new)).inspect_err(|_| {
            let _ = act(&folder.conn, move |c| c.sftp.rename(&middle, &old));
        });
    }
    act(&folder.conn, move |c| c.sftp.rename(&old, &new))
}

/// Deletes for good. Links are removed themselves, never what they point to.
pub fn delete(folder: &Address, names: &[String], ui: &dyn Ui) -> Result<()> {
    for name in names {
        check_name(name)?;
    }
    if names.is_empty() {
        return Ok(());
    }
    if !ui.confirm_delete(names, &folder.conn) {
        return Err(Stop::Cancelled);
    }
    let conn = &folder.conn;
    let base = real_path(folder)?;
    let mut problems = Vec::new();
    let mut deleted = 0;
    for name in names {
        let path = join(&base, name);
        match lstat(conn, &path)? {
            None => {} // gone already
            Some(attrs) if attrs.is_dir() => {
                delete_folder(conn, &path, ui, &mut deleted, &mut problems)?;
            }
            Some(_) => delete_file(conn, path, ui, &mut deleted, &mut problems)?,
        }
    }
    if problems.is_empty() { Ok(()) } else { Err(summary("deleted", &problems).into()) }
}

fn delete_file(
    conn: &Conn,
    path: String,
    ui: &dyn Ui,
    deleted: &mut u64,
    problems: &mut Vec<String>,
) -> Result<()> {
    step(ui, &path, *deleted, 0)?;
    let target = path.clone();
    match act(conn, move |c| c.sftp.remove(&target)) {
        Ok(()) => *deleted += 1,
        Err(Stop::Failed(reason)) => note(problems, path, reason)?,
        Err(stop) => return Err(stop),
    }
    Ok(())
}

fn delete_folder(
    conn: &Conn,
    path: &str,
    ui: &dyn Ui,
    deleted: &mut u64,
    problems: &mut Vec<String>,
) -> Result<()> {
    let before = problems.len();
    // Folders found so far, each before what it contains.
    let mut folders = vec![path.to_owned()];
    let mut next = 0;
    while let Some(folder) = folders.get(next).cloned() {
        next += 1;
        step(ui, &folder, *deleted, 0)?;
        // Windows servers show a link to a folder as a plain folder. Removing it before looking
        // inside takes away such a link by itself, and is refused for a folder with contents.
        let target = folder.clone();
        if act(conn, move |c| match c.sftp.remove_dir(&target) {
            Err(Error::Refused(_)) => Ok(false),
            other => other.map(|()| true),
        })? {
            *deleted += 1;
            folders[next - 1].clear();
            continue;
        }
        let target = folder.clone();
        if look(conn, move |c| c.sftp.points_elsewhere(&target))? {
            note(problems, folder, "This link could not be removed.".into())?;
            continue;
        }
        let children = match scan(conn, &folder) {
            Ok(children) => children,
            Err(Stop::Failed(reason)) => {
                note(problems, folder, reason)?;
                continue;
            }
            Err(stop) => return Err(stop),
        };
        for child in children {
            let path = join(&folder, &child.name);
            // `scan` does not follow links, so a link to a folder is not a folder here.
            if child.attrs.is_dir() {
                folders.push(path);
            } else {
                delete_file(conn, path, ui, deleted, problems)?;
            }
        }
    }
    for folder in folders.into_iter().rev().filter(|f| !f.is_empty()) {
        step(ui, &folder, *deleted, 0)?;
        let target = folder.clone();
        match act(conn, move |c| c.sftp.remove_dir(&target)) {
            Ok(()) => *deleted += 1,
            // Something inside could not be deleted, which has been noted already.
            Err(Stop::Failed(_)) if problems.len() > before => {}
            Err(Stop::Failed(reason)) => note(problems, folder, reason)?,
            Err(stop) => return Err(stop),
        }
    }
    Ok(())
}

/// Remembers a problem and lets the work go on, unless the connection is what failed.
fn note(problems: &mut Vec<String>, path: String, reason: String) -> Result<()> {
    if reason == crate::connection::LOST {
        return Err(reason.into());
    }
    problems.push(format!("{path}: {reason}"));
    Ok(())
}

fn summary(done: &str, problems: &[String]) -> String {
    const SHOWN: usize = 8;
    let mut text = format!("These items could not be {done}:\n\n");
    text += &problems[..problems.len().min(SHOWN)].join("\n");
    if problems.len() > SHOWN {
        text += &format!("\nand {} more", problems.len() - SHOWN);
    }
    text
}

// Copying

#[derive(Clone)]
enum Source {
    Local(PathBuf),
    Remote(Address),
}

/// One file or folder to create, folders before what they contain.
struct Item {
    source: Source,
    /// Path below the destination.
    target: Vec<String>,
    is_folder: bool,
    size: u64,
}

pub fn put(folder: &Address, paths: &[String], ui: &dyn Ui) -> Result<()> {
    let mut items = Vec::new();
    let mut problems = Vec::new();
    for path in paths {
        let path = PathBuf::from(path);
        let name = path.file_name().ok_or("A whole drive can't be copied.")?.to_owned();
        let mut pending = vec![(path, name, Vec::new())];
        while let Some((path, name, above)) = pending.pop() {
            step(ui, &path.to_string_lossy(), 0, 0)?;
            let shown = path.display().to_string();
            let name = name.to_str().filter(|n| valid_name(n));
            let name = name.ok_or_else(|| format!("This name can't be used on the server:\n\n{shown}"))?;
            let mut target: Vec<String> = above;
            target.push(name.to_owned());
            let metadata = match fs::metadata(&path) {
                Ok(metadata) => metadata,
                Err(e) => {
                    problems.push(format!("{shown}: {e}"));
                    continue;
                }
            };
            let is_folder = metadata.is_dir();
            if is_folder {
                // A link inside a folder could lead back up, so those are not followed.
                if target.len() > 1 && fs::symlink_metadata(&path).is_ok_and(|m| m.is_symlink()) {
                    problems.push(format!("{shown}: This is a link to a folder."));
                    continue;
                }
                let children = fs::read_dir(&path).and_then(|all| all.collect::<std::io::Result<Vec<_>>>());
                match children {
                    Ok(children) => pending.extend(
                        children.into_iter().map(|c| (c.path(), c.file_name(), target.clone())),
                    ),
                    Err(e) => problems.push(format!("{shown}: {e}")),
                }
            }
            items.push(Item { source: Source::Local(path), target, is_folder, size: metadata.len() });
        }
    }
    copy(folder, &real_path(folder)?, items, problems, ui)
}

/// Sends one file to exactly this address, for saving an edited copy.
pub fn put_file(address: &Address, file: &Path, replacing: bool) -> Result<()> {
    let size = fs::metadata(file).map_err(|e| Stop::Failed(e.to_string()))?.len();
    let source = Source::Local(file.to_owned());
    let item = Item { source, target: Vec::new(), is_folder: false, size };
    let (name, parent) = address.parts.split_last().ok_or("This is not a file.")?;
    let folder = Address { conn: address.conn.clone(), parts: parent.to_vec() };
    let path = join(&real_path(&folder)?, name);
    copy_file(&address.conn, &item, path, replacing, &mut |_| Ok(()))
}

/// Copies or moves `names` from one server folder to another.
pub fn bring(
    folder: &Address,
    from: &Address,
    names: &[String],
    moving: bool,
    ui: &dyn Ui,
) -> Result<()> {
    for name in names {
        check_name(name)?;
    }
    let server = |conn: &Conn| Conn { home: false, ..conn.clone() };
    let same_server = server(&from.conn) == server(&folder.conn);
    let (source, target) = (real_path(from)?, real_path(folder)?);
    if same_server {
        for name in names {
            let inside = join(&source, name);
            if target == inside || target.starts_with(&format!("{inside}/")) {
                return Err(format!("{name} can't be copied or moved into itself.").into());
            }
        }
        if moving {
            return if source == target { Ok(()) } else { relocate(folder, &source, &target, names, ui) };
        }
    }
    let mut taken: HashSet<String> = if same_server && source == target {
        scan(&folder.conn, &target)?.into_iter().map(|c| c.name).collect()
    } else {
        HashSet::new()
    };
    let mut items = Vec::new();
    let mut problems = Vec::new();
    for name in names {
        let mut address = from.clone();
        address.parts.push(name.clone());
        let path = join(&source, name);
        let attrs = match look(&from.conn, move |c| c.sftp.stat(&path)) {
            Ok(attrs) => attrs,
            Err(Stop::Failed(reason)) if names.len() > 1 && is_alive(&from.conn) => {
                problems.push(format!("{name}: {reason}"));
                continue;
            }
            Err(stop) => return Err(stop),
        };
        // A copy next to the original needs a name of its own.
        let (stem, extension) = split_name(name, attrs.is_dir());
        let top = free_name(&taken, |n| match n {
            1 => name.clone(),
            2 => format!("{stem} - Copy{extension}"),
            n => format!("{stem} - Copy ({}){extension}", n - 1),
        })?;
        taken.insert(top.clone());
        let item = |address: Address, target, is_folder, size| Item {
            source: Source::Remote(address),
            target,
            is_folder,
            size,
        };
        items.push(item(address.clone(), vec![top.clone()], attrs.is_dir(), attrs.size));
        if attrs.is_dir() {
            step(ui, name, 0, 0)?;
            let path = join(&source, name);
            let tree = look(&from.conn, move |c| c.sftp.tree(&path))?;
            if let Some(folder) = tree.unreadable.first() {
                return Err(format!("The server does not let you read {name}/{folder}. Nothing was copied.").into());
            }
            problems.extend(
                tree.skipped.iter().map(|path| format!("{name}/{path}: This name can't be used here.")),
            );
            for (path, entry) in tree.entries {
                let mut address = address.clone();
                let mut target = vec![top.clone()];
                address.parts.extend(path.split('/').map(str::to_owned));
                target.extend(path.split('/').map(str::to_owned));
                items.push(item(address, target, entry.is_folder(), entry.size));
            }
        }
    }
    copy(folder, &target, items, problems, ui)
}

/// Moves items within one server by renaming them.
fn relocate(
    folder: &Address,
    source: &str,
    target: &str,
    names: &[String],
    ui: &dyn Ui,
) -> Result<()> {
    let conn = &folder.conn;
    let mut existing = Vec::new();
    for name in names {
        let Some(there) = lstat(conn, &join(target, name))? else { continue };
        let moved = lstat(conn, &join(source, name))?;
        if there.is_dir() || moved.is_some_and(|m| m.is_dir()) {
            return Err(format!("There is already an item named {name} there. Nothing was moved.").into());
        }
        existing.push(name.clone());
    }
    let choice = if existing.is_empty() { Choice::Skip } else { ui.replace(&existing) };
    if choice == Choice::Cancel {
        return Err(Stop::Cancelled);
    }
    for (done, name) in names.iter().enumerate() {
        step(ui, name, done as u64, names.len() as u64)?;
        let (from, to) = (join(source, name), join(target, name));
        let result = if !existing.contains(name) {
            act(conn, move |c| c.sftp.rename(&from, &to))
        } else if choice == Choice::Replace {
            swap_in(conn, from, to)
        } else {
            continue;
        };
        if let Err(Stop::Failed(reason)) = result {
            // All that servers say when the two folders are on different disks.
            let advice = if reason == "Failure" {
                "\n\nIf the two folders are on different disks, copy it instead and then delete the original."
            } else {
                ""
            };
            return Err(format!("{name} could not be moved: {reason}{advice}").into());
        }
    }
    Ok(())
}

/// Puts a complete file in the place of an existing one.
fn swap_in(conn: &Conn, from: String, to: String) -> Result<()> {
    let (a, b) = (from.clone(), to.clone());
    if act(conn, move |c| c.sftp.replace(&a, &b))? {
        return Ok(());
    }
    // Without a one-step way, the old file is set aside until the new one is in place.
    let parent = to.rsplit_once('/').map_or("", |(parent, _)| parent);
    let aside = join(parent, &temporary_name());
    let (a, b) = (to.clone(), aside.clone());
    act(conn, move |c| c.sftp.rename(&a, &b))?;
    let (a, b) = (from, to.clone());
    if let Err(stop) = act(conn, move |c| c.sftp.rename(&a, &b)) {
        act(conn, move |c| c.sftp.rename(&aside, &to))?;
        return Err(stop);
    }
    act(conn, move |c| c.sftp.remove(&aside))
}

fn temporary_name() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    format!(".sshx-{now:x}-{:x}-{}.part", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}

/// False when the server can't be reached any more, so that going on makes no sense.
fn is_alive(conn: &Conn) -> bool {
    look(conn, |c| c.sftp.real_path(".")).is_ok()
}

/// Copies everything it can. `problems` are items that were left out already.
fn copy(
    folder: &Address,
    base: &str,
    items: Vec<Item>,
    mut problems: Vec<String>,
    ui: &dyn Ui,
) -> Result<()> {
    let conn = &folder.conn;
    let path_of = |target: &[String]| target.iter().fold(base.to_owned(), |path, name| join(&path, name));
    // What each destination folder holds already; true for folders.
    let mut present: HashMap<Vec<String>, HashMap<String, bool>> = HashMap::new();
    present.insert(Vec::new(), contents(conn, base)?);
    let mut conflicts = Vec::new();
    let mut new_folders = HashSet::new();
    let mut used = HashSet::new();
    for item in &items {
        step(ui, "Checking the destination", 0, 0)?;
        let shown = item.target.join("/");
        if !used.insert(&item.target) {
            return Err(format!("Two of these items are both named {shown}. Nothing was copied.").into());
        }
        let (name, above) = item.target.split_last().ok_or("Unexpected item.")?;
        let there = present.get(above).and_then(|names| names.get(name)).copied();
        match (item.is_folder, there) {
            (true, Some(true)) => {
                let inside = contents(conn, &path_of(&item.target))?;
                present.insert(item.target.clone(), inside);
            }
            (true, None) => {
                new_folders.insert(item.target.clone());
            }
            (false, Some(false)) => conflicts.push(shown),
            (false, None) => {}
            (true, Some(false)) => {
                return Err(format!("There is already a file named {shown}, so a folder can't go there. Nothing was copied.").into());
            }
            (false, Some(true)) => {
                return Err(format!("There is already a folder named {shown}, so a file can't go there. Nothing was copied.").into());
            }
        }
    }
    let choice = if conflicts.is_empty() { Choice::Skip } else { ui.replace(&conflicts) };
    if choice == Choice::Cancel {
        return Err(Stop::Cancelled);
    }
    let conflicts: HashSet<String> = conflicts.into_iter().collect();
    let files = || items.iter().filter(|i| !i.is_folder);
    let total: u64 = files().map(|i| i.size).sum();
    let (mut done, mut copied) = (0, 0);
    let mut failed_folders: HashSet<Vec<String>> = HashSet::new();
    let mut protect = Vec::new();
    for item in &items {
        let shown = item.target.join("/");
        step(ui, &shown, done, total)?;
        let after = if item.is_folder { done } else { done + item.size };
        if (1..item.target.len()).any(|n| failed_folders.contains(&item.target[..n])) {
            done = after;
            continue;
        }
        let path = path_of(&item.target);
        let result = if item.is_folder {
            if !new_folders.contains(&item.target) {
                continue;
            }
            make_folder(conn, &item.source, path, &mut protect)
        } else {
            let replacing = conflicts.contains(&shown);
            if replacing && choice == Choice::Skip {
                done += item.size;
                continue;
            }
            copy_file(conn, item, path, replacing, &mut |part| {
                done += part;
                step(ui, &shown, done, total)
            })
        };
        match result {
            Ok(()) => copied += u64::from(!item.is_folder),
            Err(Stop::Cancelled) => return Err(Stop::Cancelled),
            Err(Stop::Failed(reason)) => {
                let source_alive = || match &item.source {
                    Source::Local(_) => true,
                    Source::Remote(address) => is_alive(&address.conn),
                };
                if reason == crate::connection::LOST || !is_alive(conn) || !source_alive() {
                    return Err(format!(
                        "Copying stopped at {shown}\n\n{reason}\n\n{copied} of {} files were copied.",
                        files().count()
                    )
                    .into());
                }
                problems.push(format!("{shown}: {reason}"));
                if item.is_folder {
                    failed_folders.insert(item.target.clone());
                }
                done = after;
            }
        }
    }
    // Only now, as nothing could have been put into these before.
    for (path, mode) in protect.into_iter().rev() {
        let target = path.clone();
        if let Err(Stop::Failed(reason)) = act(conn, move |c| c.sftp.set_mode(&target, mode)) {
            problems.push(format!("{path}: {reason}"));
        }
    }
    if problems.is_empty() { Ok(()) } else { Err(summary("copied", &problems).into()) }
}

/// Makes a folder that is no more open to others than the one it is a copy of. When that one is
/// closed even to its owner, the copy is only closed at the end, by way of `protect`.
fn make_folder(
    conn: &Conn,
    source: &Source,
    path: String,
    protect: &mut Vec<(String, u32)>,
) -> Result<()> {
    let mode = match source {
        Source::Local(_) => None,
        Source::Remote(address) => {
            let from = address.clone();
            let attrs = look(&address.conn, move |c| {
                let path = c.path_of(&from)?;
                c.sftp.stat(&path)
            })?;
            attrs.mode.map(|mode| mode & 0o777)
        }
    };
    let target = path.clone();
    act(conn, move |c| c.sftp.make_dir(&target, mode.map(|m| m | 0o700)))?;
    protect.extend(mode.filter(|m| m & 0o700 != 0o700).map(|m| (path, m)));
    Ok(())
}

/// Gives the next block of a file, which starts at the given place. Empty at the end.
type Reader = Box<dyn FnMut(u64) -> Result<Vec<u8>>>;

/// Names in a folder, with links counted as what they point to.
fn contents(conn: &Conn, path: &str) -> Result<HashMap<String, bool>> {
    let path = path.to_owned();
    match look(conn, move |c| c.sftp.list(&path))? {
        Listing::Dir(entries) => {
            Ok(entries.into_iter().map(|e| (e.name.clone(), e.is_folder())).collect())
        }
        Listing::File => Err("The destination is not a folder.".into()),
    }
}

/// Opens what is to be copied. Also gives its date and, for a file on a server, its permissions.
fn open_source(source: &Source) -> Result<(Reader, i64, Option<u32>)> {
    match source {
        Source::Local(local) => {
            let fail = |e: std::io::Error| Stop::Failed(e.to_string());
            let mut file = File::open(local).map_err(fail)?;
            let modified = file.metadata().and_then(|m| m.modified()).map_err(fail)?;
            let mtime = modified.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
            let read = move |_| {
                let mut data = Vec::new();
                file.by_ref().take(BLOCK as u64).read_to_end(&mut data).map_err(fail)?;
                Ok(data)
            };
            Ok((Box::new(read), mtime, None))
        }
        Source::Remote(address) => {
            let from = address.clone();
            let attrs = look(&address.conn, move |c| {
                let path = c.path_of(&from)?;
                c.sftp.stat(&path)
            })?;
            let address = address.clone();
            let size = attrs.size;
            let read = move |offset| {
                let from = address.clone();
                let data = look(&address.conn, move |c| {
                    let path = c.path_of(&from)?;
                    c.read(path, offset, BLOCK)
                })?;
                if data.is_empty() && offset < size {
                    return Err("The file became shorter while it was copied.".into());
                }
                Ok(data)
            };
            Ok((Box::new(read), attrs.mtime, attrs.mode))
        }
    }
}

/// Runs `work` on the connection a file was opened on. On another one the same handle could be
/// some other file.
fn act_on<T: Send + 'static>(
    conn: &Conn,
    id: u64,
    mut work: impl FnMut(&mut Connection) -> std::result::Result<T, Error> + Send + 'static,
) -> Result<T> {
    act(conn, move |c| {
        if c.id != id {
            return Err(Error::Refused(crate::connection::LOST.into()));
        }
        work(c)
    })
}

/// For steps some servers refuse although nothing is wrong. False when it was refused.
fn accepted(result: std::result::Result<(), Error>) -> std::result::Result<bool, Error> {
    match result {
        Ok(()) => Ok(true),
        Err(Error::Refused(_)) => Ok(false),
        Err(Error::Lost) => Err(Error::Lost),
    }
}

fn copy_file(
    conn: &Conn,
    item: &Item,
    path: String,
    replacing: bool,
    advance: &mut dyn FnMut(u64) -> Result<()>,
) -> Result<()> {
    // Replacing what a link points to keeps the link; the old owner and permissions are kept too.
    let (path, old) = if replacing {
        look(conn, move |c| {
            let real = c.sftp.real_path(&path)?;
            let attrs = c.sftp.stat(&real)?;
            Ok((real, attrs))
        })?
    } else {
        (path, Attrs::default())
    };
    let (mut read, mtime, source_mode) = open_source(&item.source)?;
    // The bits above 0777 let a program run as its owner, so they must not pass to a new one.
    let mode = match old.mode {
        Some(mode) if old.owner.is_some() => Some(mode & 0o7777),
        Some(mode) => Some(mode & 0o777),
        None => source_mode.map(|mode| mode & 0o777),
    };
    let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
    let part = join(parent, &temporary_name());
    let target = part.clone();
    // Nobody else may read it until it has its real permissions.
    let first = mode.map(|_| 0o600);
    let (id, handle) = act(conn, move |c| Ok((c.id, c.sftp.create(&target, first)?)))?;
    let Some(handle) = handle else {
        // Being allowed to change a file does not include making new ones next to it.
        return match item.source {
            Source::Local(_) if replacing => write_over(conn, &path, &mut read, mtime, advance),
            _ => Err(DENIED.into()),
        };
    };
    let open = handle.clone();
    let result = (|| {
        let mut same_owner = true;
        if let Some(owner) = old.owner {
            let target = part.clone();
            same_owner = act_on(conn, id, move |c| {
                let now = c.sftp.stat(&target)?.owner;
                if now.is_none() || now == Some(owner) {
                    return Ok(true);
                }
                accepted(c.sftp.set_owner(&target, owner.0, owner.1))
            })?;
        }
        if !same_owner {
            // It will have to be written into, so find out now whether that is allowed.
            let target = path.clone();
            act(conn, move |c| {
                let handle = c.sftp.open_for_writing(&target, false)?;
                c.sftp.finish(&handle)
            })?;
        }
        let mut offset = 0;
        loop {
            let data = read(offset)?;
            if data.is_empty() {
                break;
            }
            let len = data.len() as u64;
            let handle = handle.clone();
            act_on(conn, id, move |c| c.sftp.write(&handle, offset, &data))?;
            offset += len;
            advance(len)?;
        }
        let target = part.clone();
        let same_mode = act_on(conn, id, move |c| {
            c.sftp.finish(&handle)?;
            // Nice to have; the contents are what matters.
            if mtime > 0 {
                accepted(c.sftp.set_modified(&target, mtime))?;
            }
            let Some(mode) = mode.filter(|_| same_owner) else { return Ok(true) };
            if accepted(c.sftp.set_mode(&target, mode))? {
                return Ok(true);
            }
            Ok(c.sftp.stat(&target)?.mode.is_none_or(|now| now & 0o777 == mode & 0o777))
        })?;
        if replacing && !(same_owner && same_mode) {
            // A new file would take it away from the people who can use it now.
            let (from, on) = (part.clone(), conn.clone());
            let mut read: Reader = Box::new(move |offset| {
                let from = from.clone();
                look(&on, move |c| c.read(from.clone(), offset, BLOCK))
            });
            write_over(conn, &path, &mut read, mtime, &mut |_| Ok(()))?;
            let target = part.clone();
            act(conn, move |c| c.sftp.remove(&target))
        } else if replacing {
            swap_in(conn, part.clone(), path)
        } else {
            let target = part.clone();
            act(conn, move |c| c.sftp.rename(&target, &path))
        }
    })();
    if result.is_err() {
        let _ = act(conn, move |c| {
            if c.id == id {
                // Fails when it was closed already, which is fine.
                accepted(c.sftp.finish(&open))?;
            }
            c.sftp.remove(&part)
        });
    }
    result
}

/// Writes into an existing file, which keeps its owner and permissions. Stopping half way would
/// leave a damaged file, so once started only a failure ends it early.
fn write_over(
    conn: &Conn,
    path: &str,
    read: &mut Reader,
    mtime: i64,
    advance: &mut dyn FnMut(u64) -> Result<()>,
) -> Result<()> {
    let mut data = read(0)?;
    let target = path.to_owned();
    let (id, handle) = act(conn, move |c| Ok((c.id, c.sftp.open_for_writing(&target, true)?)))?;
    let mut stopped = Ok(());
    let written = (|| {
        let mut offset = 0;
        while !data.is_empty() {
            let len = data.len() as u64;
            let handle = handle.clone();
            let block = std::mem::take(&mut data);
            act_on(conn, id, move |c| c.sftp.write(&handle, offset, &block))?;
            offset += len;
            if stopped.is_ok() {
                stopped = advance(len);
            }
            data = read(offset)?;
        }
        Ok(())
    })();
    let target = path.to_owned();
    let closed = act_on(conn, id, move |c| {
        c.sftp.finish(&handle)?;
        if mtime > 0 {
            accepted(c.sftp.set_modified(&target, mtime))?;
        }
        Ok(())
    });
    match written.and(closed) {
        Err(Stop::Failed(reason)) => {
            Err(format!("{reason}\n\nThe file on the server may be incomplete now.").into())
        }
        Err(stop) => Err(stop),
        Ok(()) => stopped,
    }
}

/// The answers of a real person.
pub struct Person {
    progress: crate::progress::Progress,
    title: Cell<bool>,
}

impl Person {
    pub fn new(title: &str, measured: bool) -> Self {
        Person { progress: crate::progress::Progress::start(title, measured), title: Cell::new(measured) }
    }
}

impl Ui for Person {
    fn confirm_delete(&self, names: &[String], conn: &Conn) -> bool {
        crate::prompt::confirm_delete(names, conn)
    }

    fn replace(&self, names: &[String]) -> Choice {
        crate::prompt::replace(names)
    }

    fn step(&self, text: &str, done: u64, total: u64) -> bool {
        self.progress.show(text);
        if self.title.get() && total > 0 {
            self.progress.advance(done, total);
        }
        !self.progress.cancelled()
    }
}

#[cfg(test)]
pub mod tests;
