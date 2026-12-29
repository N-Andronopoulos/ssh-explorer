//! The temporary folder for files opened from a server, and tidying it up.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub fn base() -> PathBuf {
    std::env::temp_dir().join("ssh-explorer")
}

/// A new, empty folder. Its own folder keeps a file's real name even when two share it.
pub fn new_folder(base: &Path) -> io::Result<PathBuf> {
    fs::create_dir_all(base)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    for n in 0..100 {
        let folder = base.join(format!("{now:x}-{}-{n}", std::process::id()));
        match fs::create_dir(&folder) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            other => return other.map(|()| folder),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

/// Size and date of a copy, to notice changes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stamp {
    pub len: u64,
    /// Nanoseconds since 1970.
    modified: u128,
}

impl Stamp {
    pub fn of(file: &Path) -> Option<Self> {
        let metadata = fs::metadata(file).ok()?;
        let modified = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_nanos();
        Some(Stamp { len: metadata.len(), modified })
    }

    /// Its date as servers keep it, in whole seconds since 1970.
    pub fn seconds(&self) -> i64 {
        (self.modified / 1_000_000_000) as i64
    }
}

/// Where a copy came from, kept in a file next to the copy's folder.
#[derive(Clone, Debug, PartialEq)]
pub struct Origin {
    pub url: String,
    /// The file on the server when it was last the same as the copy.
    pub size: u64,
    pub mtime: i64,
    /// The copy at that time. A copy that looks different has changes the server lacks.
    pub local: Stamp,
}

impl Origin {
    pub fn version(&self) -> (u64, i64) {
        (self.size, self.mtime)
    }

    pub fn write(&self, record: &mut File) -> io::Result<()> {
        let Origin { url, size, mtime, local } = self;
        let text = format!("{url}\n{size}\n{mtime}\n{}\n{}\n", local.len, local.modified);
        record.seek(SeekFrom::Start(0))?;
        record.write_all(text.as_bytes())?;
        record.set_len(text.len() as u64)
    }

    fn read(record: &mut File) -> Option<Self> {
        let mut text = String::new();
        record.read_to_string(&mut text).ok()?;
        let mut lines = text.lines();
        Some(Origin {
            url: lines.next()?.to_owned(),
            size: lines.next()?.parse().ok()?,
            mtime: lines.next()?.parse().ok()?,
            local: Stamp {
                len: lines.next()?.parse().ok()?,
                modified: lines.next()?.parse().ok()?,
            },
        })
    }
}

fn record_of(folder: &Path) -> PathBuf {
    folder.with_extension("origin")
}

fn open_record(path: &Path, create: bool) -> io::Result<File> {
    // No sharing, so only one helper at a time can have it.
    OpenOptions::new().read(true).write(true).create(create).truncate(false).share_mode(0).open(path)
}

/// Creates the record for a copy. Whoever has it open is in charge of the copy.
pub fn claim(file: &Path) -> io::Result<File> {
    open_record(&record_of(file.parent().ok_or(io::ErrorKind::NotFound)?), true)
}

/// Copies nobody is in charge of any more, each now claimed.
pub fn abandoned(base: &Path) -> Vec<(PathBuf, Origin, File)> {
    let mut found = Vec::new();
    for folder in fs::read_dir(base).into_iter().flatten().flatten() {
        let Ok(mut record) = open_record(&record_of(&folder.path()), false) else { continue };
        let Some(origin) = Origin::read(&mut record) else { continue };
        if let Some(file) = copy_in(&folder.path(), &origin) {
            found.push((file, origin, record));
        }
    }
    found
}

/// The copy itself; programs may put other files next to it.
fn copy_in(folder: &Path, origin: &Origin) -> Option<PathBuf> {
    let address = crate::url::parse(&origin.url).ok()?;
    let file = folder.join(crate::local::local_name(address.parts.last()?));
    file.is_file().then_some(file)
}

/// Deletes copies older than `keep`. Ones in use stay, and so do ones with changes that never
/// reached the server.
pub fn clean_up(base: &Path, keep: Duration) {
    for folder in fs::read_dir(base).into_iter().flatten().flatten() {
        let old = folder.metadata().and_then(|m| m.modified()).is_ok_and(|at| {
            SystemTime::now().duration_since(at).unwrap_or_default() >= keep
        });
        if !old || !folder.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let record = record_of(&folder.path());
        match open_record(&record, false) {
            Ok(mut open) => {
                let unsent = Origin::read(&mut open).is_some_and(|origin| {
                    copy_in(&folder.path(), &origin)
                        .is_some_and(|file| Stamp::of(&file) != Some(origin.local))
                });
                if unsent {
                    continue;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => continue, // another helper is in charge
        }
        for file in fs::read_dir(folder.path()).into_iter().flatten().flatten() {
            if let Ok(metadata) = file.metadata() {
                let mut permissions = metadata.permissions();
                #[allow(clippy::permissions_set_readonly_false)] // Windows only
                permissions.set_readonly(false);
                let _ = fs::set_permissions(file.path(), permissions);
            }
            let _ = fs::remove_file(file.path());
        }
        let _ = fs::remove_dir(folder.path());
        let _ = fs::remove_file(record);
    }
    let _ = fs::remove_dir(base); // only goes when empty
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_that_were_not_sent_are_kept() {
        let base = std::env::temp_dir().join(format!("sshx-opened-{}", std::process::id()));
        let copy = |text: &str| {
            let file = new_folder(&base).unwrap().join("a.txt");
            fs::write(&file, text).unwrap();
            let local = Stamp::of(&file).unwrap();
            let origin = Origin { url: "ssh://h/d/a.txt".into(), size: 1, mtime: 2, local };
            let mut record = claim(&file).unwrap();
            origin.write(&mut record).unwrap();
            (file, origin, record)
        };
        let (sent, _, a) = copy("same");
        let (unsent, origin, b) = copy("before");
        let (in_use, _, _c) = copy("in use");
        fs::write(&unsent, "after, longer").unwrap();
        drop((a, b));
        clean_up(&base, Duration::ZERO);
        assert!(!sent.exists() && unsent.exists() && in_use.exists());
        let left = abandoned(&base);
        assert_eq!(left.len(), 1);
        assert_eq!((&left[0].0, &left[0].1), (&unsent, &origin));
        assert!(abandoned(&base).is_empty(), "claimed twice");
        drop((left, _c));
        fs::remove_dir_all(&base).unwrap();
    }
}
