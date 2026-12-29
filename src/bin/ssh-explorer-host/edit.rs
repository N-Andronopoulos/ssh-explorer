//! Saving in a program saves on the server: watches the copies of opened files and sends each
//! change back.
//!
//! A change that could not be sent is never thrown away. What is needed to send it later is
//! kept next to the copy, see `opened::Origin`.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use ssh_explorer::opened::{self, Origin, Stamp};
use ssh_explorer::url::{self, Address};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::UI::Shell::{
    ILFree, SHCNE_UPDATEDIR, SHCNF_IDLIST, SHChangeNotify, SHParseDisplayName,
};
use windows_core::HSTRING;

use crate::change::{self, Stop};
use crate::{on, prompt};

const TICK: Duration = Duration::from_millis(500);
/// How long a copy is watched after it was opened or last saved.
const WATCH: Duration = Duration::from_secs(24 * 60 * 60);

/// Size and date of the file on the server. A difference means someone else changed it.
pub type Version = (u64, i64);

struct Watched {
    address: Address,
    file: PathBuf,
    origin: Origin,
    /// Held open for as long as it is watched, which tells other helpers to stay away.
    record: File,
    last_seen: Stamp,
    unchanged_ticks: u32,
    /// Do not try to send this state again.
    given_up: Option<Stamp>,
    busy: bool,
    active: Instant,
}

static WATCHED: Mutex<Vec<Watched>> = Mutex::new(Vec::new());

fn watched() -> MutexGuard<'static, Vec<Watched>> {
    WATCHED.lock().unwrap_or_else(|e| e.into_inner())
}

/// The questions a person gets.
pub trait Ask {
    /// The file on the server is not the one that was opened. True replaces it.
    fn conflict(&self, name: &str, missing: bool) -> bool;
    /// The file on the server is marked read-only. True replaces it anyway.
    fn read_only(&self, name: &str) -> bool;
}

struct Person;

impl Ask for Person {
    fn conflict(&self, name: &str, missing: bool) -> bool {
        prompt::save_conflict(name, missing)
    }

    fn read_only(&self, name: &str) -> bool {
        prompt::save_read_only(name)
    }
}

pub fn version(address: &Address) -> Result<Version, String> {
    let from = address.clone();
    on(&address.conn, true, move |c| {
        let path = c.path_of(&from)?;
        c.sftp.stat(&path).map(|attrs| (attrs.size, attrs.mtime))
    })
}

/// The copy that is open already, unless the server has a newer file.
pub fn existing(address: &Address, now: Version) -> Option<PathBuf> {
    let all = watched();
    let found = all.iter().find(|w| w.address == *address)?;
    let stamp = Stamp::of(&found.file)?;
    let unsent = stamp != found.origin.local;
    (unsent || found.origin.version() == now).then(|| found.file.clone())
}

/// Starts watching a fresh copy.
pub fn watch(address: &Address, file: &Path, version: Version) -> Result<(), String> {
    let local = Stamp::of(file).ok_or("The copy was not found.")?;
    let url = url::format(&address.conn, &address.parts);
    let origin = Origin { url, size: version.0, mtime: version.1, local };
    let mut record = opened::claim(file).map_err(|e| e.to_string())?;
    origin.write(&mut record).map_err(|e| e.to_string())?;
    add(address.clone(), file.to_owned(), origin, record, None);
    Ok(())
}

/// `held_back` is a state of the copy that must not be sent.
fn add(
    address: Address,
    file: PathBuf,
    origin: Origin,
    record: File,
    held_back: Option<Stamp>,
) {
    let last_seen = origin.local;
    watched().push(Watched {
        address,
        file,
        origin,
        record,
        last_seen,
        unchanged_ticks: 0,
        given_up: held_back,
        busy: false,
        active: Instant::now(),
    });
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        std::thread::spawn(|| {
            loop {
                std::thread::sleep(TICK);
                tick();
            }
        });
    });
}

/// Takes over copies whose helper is gone, for example after a restart of the computer.
pub fn resume() {
    for (file, origin, record) in opened::abandoned(&opened::base()) {
        let Ok(address) = url::parse(&origin.url) else { continue };
        let unsent = Stamp::of(&file).filter(|s| *s != origin.local);
        let name = address.parts.last().cloned().unwrap_or_default();
        // Watched from now on, but what is in it already waits for an answer.
        add(address, file.clone(), origin, record, unsent);
        if unsent.is_some() && prompt::save_now(&name, &file.display().to_string()) {
            release(&file);
        }
    }
}

fn release(file: &Path) {
    if let Some(w) = watched().iter_mut().find(|w| w.file == file) {
        w.given_up = None;
    }
}

/// Keeps the helper running while files are open or work is unfinished, even when Explorer has
/// gone.
pub fn linger() {
    while !watched().is_empty() || crate::is_working() {
        std::thread::sleep(TICK);
    }
}

fn tick() {
    let mut ready = Vec::new();
    watched().retain_mut(|w| {
        if w.busy {
            return true;
        }
        let Some(now) = Stamp::of(&w.file) else {
            // Some programs replace the file when saving, so it may be back in a moment.
            return w.active.elapsed() < WATCH;
        };
        if now != w.last_seen {
            w.last_seen = now;
            w.unchanged_ticks = 0;
            w.active = Instant::now();
            return true;
        }
        w.unchanged_ticks = w.unchanged_ticks.saturating_add(1);
        if now == w.origin.local || w.given_up == Some(now) {
            if w.active.elapsed() < WATCH {
                return true;
            }
            // From here on a save would go nowhere, so make the program say it can't.
            let _ = set_read_only(&w.file);
            return false;
        }
        // Wait until the program has finished writing. An empty file is often half a save.
        let wait = if now.len == 0 { 10 } else { 2 };
        if w.unchanged_ticks >= wait {
            w.busy = true;
            ready.push((w.address.clone(), w.file.clone(), w.origin.version()));
        }
        true
    });
    for (address, file, known) in ready {
        std::thread::spawn(move || send(&address, &file, known));
    }
}

fn set_read_only(file: &Path) -> std::io::Result<()> {
    let mut permissions = fs::metadata(file)?.permissions();
    permissions.set_readonly(true);
    fs::set_permissions(file, permissions)
}

fn send(address: &Address, file: &Path, known: Version) {
    let name = address.parts.last().cloned().unwrap_or_default();
    let result = loop {
        match save(address, file, known, &Person) {
            Err(Stop::Failed(reason)) => {
                if !prompt::save_failed(&name, &reason, &file.display().to_string()) {
                    break None;
                }
            }
            Err(Stop::Cancelled) => break None,
            Ok(done) => break Some(done),
        }
    };
    let now = Stamp::of(file);
    if let Some(w) = watched().iter_mut().find(|w| w.file == file) {
        match result {
            Some((version, local)) => {
                w.origin = Origin { size: version.0, mtime: version.1, local, ..w.origin.clone() };
                let _ = w.origin.write(&mut w.record);
            }
            None => w.given_up = now,
        }
        w.active = Instant::now();
        w.busy = false;
    }
    if result.is_some() {
        let mut folder = address.clone();
        folder.parts.pop();
        refresh(&folder);
    }
}

/// Sends the copy to the server. Returns what is there now, and which state of the copy it is.
pub fn save(
    address: &Address,
    file: &Path,
    known: Version,
    ask: &dyn Ask,
) -> Result<(Version, Stamp), Stop> {
    let name = address.parts.last().ok_or("This is not a file.")?;
    let from = address.clone();
    let there = on(&address.conn, true, move |c| {
        let path = c.path_of(&from)?;
        match c.sftp.lstat(&path)? {
            Some(_) => c.sftp.stat(&path).map(|a| Some(((a.size, a.mtime), a.mode))),
            None => Ok(None),
        }
    })?;
    // Taken before reading: when it changes meanwhile, it simply gets sent once more.
    let local = Stamp::of(file).ok_or("The copy was not found.")?;
    // What a sent copy looks like there. An earlier try may have arrived although the connection
    // was lost before the server could say so.
    let ours = (local.len, local.seconds());
    let now = there.map(|(version, _)| version);
    if now != Some(known) && now != Some(ours) && !ask.conflict(name, there.is_none()) {
        return Err(Stop::Cancelled);
    }
    let read_only = there.and_then(|(_, mode)| mode).is_some_and(|mode| mode & 0o222 == 0);
    if read_only && !ask.read_only(name) {
        return Err(Stop::Cancelled);
    }
    change::put_file(address, file, there.is_some())?;
    // It has arrived, so failing to look at it is not a failure to save.
    Ok((version(address).unwrap_or(ours), local))
}

/// Shows the change in open windows.
pub fn refresh(folder: &Address) {
    let text = HSTRING::from(url::format(&folder.conn, &folder.parts));
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let mut pidl = std::ptr::null_mut();
        if SHParseDisplayName(&text, None, &mut pidl, 0, None).is_ok() {
            SHChangeNotify(SHCNE_UPDATEDIR, SHCNF_IDLIST, Some(pidl as *const _), None);
            ILFree(Some(pidl));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::change::tests::Place;
    use crate::fake::{Fake, What};
    use std::cell::Cell;

    struct Robot(bool, Cell<u32>);

    impl Ask for Robot {
        fn conflict(&self, _: &str, _: bool) -> bool {
            self.1.set(self.1.get() + 1);
            self.0
        }

        fn read_only(&self, _: &str) -> bool {
            self.1.set(self.1.get() + 1);
            self.0
        }
    }

    #[test]
    fn an_upload_that_arrived_is_not_a_conflict() {
        let p = Place::new("arrived");
        let (there, copy) = (p.server("a.txt"), p.pc("a.txt"));
        fs::write(&there, "old").unwrap();
        let address = p.address("a.txt");
        let known = version(&address).unwrap();
        fs::write(&copy, "edited").unwrap();
        let no = Robot(false, Cell::new(0));
        save(&address, &copy, known, &no).unwrap();
        // As if the answer to that had been lost, so that `known` is still the old one.
        save(&address, &copy, known, &no).unwrap();
        assert_eq!(no.1.get(), 0);
    }

    #[test]
    fn read_only_files_need_a_yes() {
        let s = Fake::new("readonly", 2, &[10]);
        let p = Place::new("readonly");
        s.add("/h", What::Folder, 0o755, (2, 10));
        s.add("/h/a", What::File("old".into()), 0o444, (2, 10));
        fs::write(p.pc("a"), "new").unwrap();
        let address = s.address("h/a");
        let known = version(&address).unwrap();
        let no = Robot(false, Cell::new(0));
        assert!(matches!(save(&address, &p.pc("a"), known, &no), Err(Stop::Cancelled)));
        assert_eq!((s.text("/h/a").as_str(), no.1.get()), ("old", 1));
        save(&address, &p.pc("a"), known, &Robot(true, Cell::new(0))).unwrap();
        assert_eq!((s.text("/h/a").as_str(), s.get("/h/a").unwrap().mode), ("new", 0o444));
    }

    #[test]
    fn leftover_changes_wait_for_an_answer() {
        let p = Place::new("leftover");
        let (there, copy) = (p.server("a.txt"), p.pc("a.txt"));
        fs::write(&there, "old").unwrap();
        fs::write(&copy, "old").unwrap();
        let address = p.address("a.txt");
        let (size, mtime) = version(&address).unwrap();
        let url = url::format(&address.conn, &address.parts);
        let origin = Origin { url, size, mtime, local: Stamp::of(&copy).unwrap() };
        fs::write(&copy, "left over").unwrap();
        let record = File::create(p.pc("record")).unwrap();
        add(address, copy.clone(), origin, record, Stamp::of(&copy));
        std::thread::sleep(TICK * 6);
        assert_eq!(fs::read_to_string(&there).unwrap(), "old");
        release(&copy);
        let mut all = watched();
        let i = all.iter().position(|w| w.file == copy).unwrap();
        assert!(all.swap_remove(i).given_up.is_none());
    }

    #[test]
    fn saving_goes_back_and_notices_other_changes() {
        let p = Place::new("edit");
        let (there, copy) = (p.server("a.txt"), p.pc("a.txt"));
        fs::write(&there, "old").unwrap();
        let address = p.address("a.txt");
        let first = version(&address).unwrap();

        fs::write(&copy, "edited").unwrap();
        let no = Robot(false, Cell::new(0));
        let (second, local) = save(&address, &copy, first, &no).unwrap();
        assert_eq!((fs::read_to_string(&there).unwrap(), no.1.get()), ("edited".into(), 0));
        assert_eq!(Some(local), Stamp::of(&copy));

        // Saving again must not mistake our own change for someone else's.
        fs::write(&copy, "edited twice").unwrap();
        let (third, _) = save(&address, &copy, second, &no).unwrap();
        assert_eq!((fs::read_to_string(&there).unwrap(), no.1.get()), ("edited twice".into(), 0));

        fs::write(&there, "someone else was here").unwrap();
        assert!(matches!(save(&address, &copy, third, &no), Err(Stop::Cancelled)));
        assert_eq!(fs::read_to_string(&there).unwrap(), "someone else was here");
        let yes = Robot(true, Cell::new(0));
        save(&address, &copy, third, &yes).unwrap();
        assert_eq!((fs::read_to_string(&there).unwrap(), yes.1.get()), ("edited twice".into(), 1));

        fs::remove_file(&there).unwrap();
        assert!(save(&address, &copy, third, &no).is_err());
        assert!(!there.exists());
        save(&address, &copy, third, &yes).unwrap();
        assert_eq!(fs::read_to_string(&there).unwrap(), "edited twice");
        assert_eq!(fs::read_dir(p.server("")).unwrap().count(), 1, "leftovers");
    }
}
