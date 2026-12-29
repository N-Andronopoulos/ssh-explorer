//! Installing and removing, for the current user only.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ssh_explorer::CLSID_SSH_FOLDER;
use windows_registry::{CLASSES_ROOT, CURRENT_USER};

const DLL: &str = "ssh_explorer.dll";
const HOST: &str = "ssh-explorer-host.exe";
const UNINSTALLER: &str = "uninstall.exe";
const LOG: &str = "debug.log";
const ASIDE_PREFIX: &str = "ssh-explorer-old-";

const FILES: [(&str, &[u8]); 2] = [
    (DLL, include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../target/release/ssh_explorer.dll"))),
    (HOST, include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../target/release/ssh-explorer-host.exe"))),
];

type Result<T> = std::result::Result<T, String>;

/// Where everything goes. Tests use a place of their own.
pub struct Place {
    pub folder: PathBuf,
    /// Copies of opened files, made by the helper.
    pub opened: PathBuf,
    /// Files still in use are moved here, so the install folder can go. When it is on another
    /// drive that is impossible, and they go next to the install folder.
    pub aside: PathBuf,
    /// Registry paths under HKEY_CURRENT_USER.
    pub classes: String,
    pub apps: String,
}

impl Place {
    pub fn real() -> Result<Self> {
        let local = std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is not set.")?;
        let temp = std::env::temp_dir();
        Ok(Place {
            folder: PathBuf::from(local).join(r"Programs\ssh-explorer"),
            opened: temp.join("ssh-explorer"),
            aside: temp,
            classes: r"Software\Classes".into(),
            apps: r"Software\Microsoft\Windows\CurrentVersion\Uninstall".into(),
        })
    }

    fn asides(&self) -> impl Iterator<Item = &Path> {
        [Some(self.aside.as_path()), self.folder.parent()].into_iter().flatten()
    }

    fn scheme(&self) -> String {
        format!(r"{}\ssh", self.classes)
    }

    fn class(&self) -> String {
        format!(r"{}\CLSID\{}", self.classes, clsid())
    }

    fn app(&self) -> String {
        format!(r"{}\ssh-explorer", self.apps)
    }
}

fn clsid() -> String {
    format!("{{{CLSID_SSH_FOLDER:?}}}")
}

/// True when some other program handles `ssh://` for this user or the whole PC.
pub fn taken_by_another(place: &Place) -> bool {
    let another = |key: windows_registry::Result<windows_registry::Key>| {
        key.is_ok_and(|k| k.get_string("ShellFolder").ok().as_deref() != Some(clsid().as_str()))
    };
    another(CURRENT_USER.open(place.scheme())) || another(CLASSES_ROOT.open("ssh"))
}

/// Returns true when an older version was in use and stays loaded until Explorer restarts.
pub fn install(place: &Place, setup: &Path, log: bool) -> Result<bool> {
    if taken_by_another(place) {
        return Err("Another program already handles ssh:// addresses. Nothing was changed.".into());
    }
    sweep_aside(place);
    let explain = |e: std::io::Error| format!("The files could not be written: {e}");
    // Each version has its own folder, because Explorer keeps the old one open until it restarts.
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
    let version = place.folder.join(format!("v-{now}"));
    fs::create_dir_all(&version).map_err(explain)?;
    for (name, bytes) in FILES {
        fs::write(version.join(name), bytes).map_err(explain)?;
    }
    let uninstaller = place.folder.join(UNINSTALLER);
    if fs::canonicalize(setup).ok() != fs::canonicalize(&uninstaller).ok() {
        remove_or_move(&uninstaller, place);
        fs::copy(setup, &uninstaller).map_err(explain)?;
    }
    register(place, &version, &uninstaller)
        .map_err(|e| format!("Windows refused the registration: {}", e.message()))?;

    let log_file = place.folder.join(LOG);
    if log {
        fs::write(&log_file, "ssh-explorer log\n").map_err(explain)?;
    } else {
        remove_or_move(&log_file, place);
    }
    Ok(remove_versions(place, Some(&version)))
}

fn register(place: &Place, version: &Path, uninstaller: &Path) -> windows_registry::Result<()> {
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let dll = text(&version.join(DLL));

    let class = CURRENT_USER.create(place.class())?;
    class.set_string("", "SSH folder")?;
    let server = class.create("InProcServer32")?;
    server.set_string("", &dll)?;
    server.set_string("ThreadingModel", "Apartment")?;
    // Puts Windows' own "New" menu in the right-click menu of a folder's empty space.
    class
        .create(r"Background\shellex\ContextMenuHandlers\New")?
        .set_string("", "{D969A300-E7FF-11d0-A93B-00A0C90F2719}")?;
    // SFGAO_FOLDER | SFGAO_BROWSABLE
    class.create("ShellFolder")?.set_u32("Attributes", 0x2800_0000)?;

    let app = CURRENT_USER.create(place.app())?;
    app.set_string("DisplayName", "SSH folders for Explorer")?;
    app.set_string("Publisher", "Nikolas Andronopoulos")?;
    app.set_string("DisplayVersion", env!("CARGO_PKG_VERSION"))?;
    app.set_string("DisplayIcon", r"%SystemRoot%\System32\shell32.dll,9")?;
    app.set_string("InstallLocation", text(&place.folder))?;
    app.set_string("UninstallString", format!("\"{}\" /uninstall", text(uninstaller)))?;
    app.set_string("QuietUninstallString", format!("\"{}\" /uninstall /quiet", text(uninstaller)))?;
    let size: usize = FILES.iter().map(|(_, bytes)| bytes.len()).sum();
    app.set_u32("EstimatedSize", (size / 1024) as u32)?;
    app.set_u32("NoModify", 1)?;
    app.set_u32("NoRepair", 1)?;

    // Last, so that ssh:// never points at something half registered.
    // Same shape as Windows' own ftp:// registration.
    let scheme = CURRENT_USER.create(place.scheme())?;
    scheme.set_string("", "URL:SSH folder")?;
    scheme.set_string("URL Protocol", "")?;
    scheme.set_string("ShellFolder", clsid())
}

/// Returns true when Explorer still has the plugin loaded.
pub fn uninstall(place: &Place) -> Result<bool> {
    sweep_aside(place);
    let mut problems = Vec::new();
    let mut remove_key = |path: String| {
        if CURRENT_USER.open(&path).is_ok()
            && let Err(e) = CURRENT_USER.remove_tree(&path)
        {
            problems.push(format!("{path}: {}", e.message()));
        }
    };
    // Leave ssh:// alone if another program has taken it over since.
    let ours = CURRENT_USER
        .open(place.scheme())
        .is_ok_and(|k| k.get_string("ShellFolder").ok().as_deref() == Some(clsid().as_str()));
    if ours {
        remove_key(place.scheme());
    }
    remove_key(place.class());
    let in_use = remove_versions(place, None);
    for name in [LOG, UNINSTALLER] {
        remove_or_move(&place.folder.join(name), place);
    }
    ssh_explorer::opened::clean_up(&place.opened, Duration::ZERO);
    // Only goes when empty, so nothing that is not ours is ever deleted.
    let _ = fs::remove_dir(&place.folder);
    if place.folder.join(UNINSTALLER).exists() {
        problems.push(format!("{} could not be removed", place.folder.display()));
    } else {
        remove_key(place.app()); // last, so a failed removal can be tried again
    }
    if problems.is_empty() { Ok(in_use) } else { Err(problems.join("\n")) }
}

/// Removes every installed version except `keep`. True if any was still in use.
///
/// After an update (with `keep`), a version in use stays whole: Explorer still starts its helper,
/// and the helper starts itself again to ask for passwords. The next run removes it.
fn remove_versions(place: &Place, keep: Option<&Path>) -> bool {
    let remove = |file: PathBuf| match keep {
        Some(_) => file.exists() && fs::remove_file(&file).is_err(),
        None => remove_or_move(&file, place),
    };
    // The first builds put the plugin straight into the folder.
    let mut in_use = remove(place.folder.join(DLL));
    for entry in fs::read_dir(&place.folder).into_iter().flatten().flatten() {
        let path = entry.path();
        let is_version = entry.file_name().to_string_lossy().starts_with("v-")
            && entry.file_type().is_ok_and(|t| t.is_dir());
        if !is_version || Some(path.as_path()) == keep {
            continue;
        }
        for name in [DLL, HOST] {
            let busy = remove(path.join(name));
            in_use |= busy;
            if busy && keep.is_some() {
                break;
            }
        }
        let _ = fs::remove_dir(&path);
    }
    in_use
}

/// Deletes files an earlier run had to move, now that they are probably no longer in use.
fn sweep_aside(place: &Place) {
    for entry in place.asides().filter_map(|aside| fs::read_dir(aside).ok()).flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(ASIDE_PREFIX) && name.ends_with(".tmp") {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Windows will not delete a program that is running, but it will move it.
/// Returns true if that was needed.
fn remove_or_move(file: &Path, place: &Place) -> bool {
    if !file.exists() || fs::remove_file(file).is_ok() {
        return false;
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let name = format!("{ASIDE_PREFIX}{now}.tmp");
    let _ = place.asides().any(|aside| fs::rename(file, aside.join(&name)).is_ok());
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Sandbox {
        place: Place,
        root: PathBuf,
        key: String,
        setup: PathBuf,
    }

    impl Sandbox {
        fn new(name: &str) -> Self {
            let id = format!("ssh-explorer-setup-test-{name}-{}", std::process::id());
            let root = std::env::temp_dir().join(&id);
            fs::create_dir_all(root.join("aside")).unwrap();
            let setup = root.join("setup.exe");
            fs::write(&setup, "setup").unwrap();
            let key = format!(r"Software\{id}");
            let place = Place {
                folder: root.join("app"),
                opened: root.join("opened"),
                aside: root.join("aside"),
                classes: format!(r"{key}\Classes"),
                apps: format!(r"{key}\Apps"),
            };
            Sandbox { place, root, key, setup }
        }

        fn versions(&self) -> usize {
            fs::read_dir(&self.place.folder)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("v-"))
                .count()
        }

        fn registered_dll(&self) -> PathBuf {
            let key = CURRENT_USER.open(format!(r"{}\InProcServer32", self.place.class())).unwrap();
            key.get_string("").unwrap().into()
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = CURRENT_USER.remove_tree(&self.key);
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn full_cycle_leaves_nothing() {
        let s = Sandbox::new("cycle");
        assert_eq!(install(&s.place, &s.setup, true), Ok(false));
        let first = s.registered_dll();
        assert_eq!(fs::read(&first).unwrap(), FILES[0].1);
        assert!(first.with_file_name(HOST).exists());
        assert!(s.place.folder.join(LOG).exists());

        std::thread::sleep(std::time::Duration::from_millis(5));
        assert_eq!(install(&s.place, &s.setup, false), Ok(false));
        assert_ne!(s.registered_dll(), first);
        assert!(s.registered_dll().exists() && !first.exists());
        assert_eq!(s.versions(), 1);
        assert!(!s.place.folder.join(LOG).exists());

        let parked = s.place.aside.join("ssh-explorer-old-1.tmp");
        fs::write(&parked, "old").unwrap();
        fs::create_dir_all(s.place.opened.join("1")).unwrap();
        fs::write(s.place.opened.join("1/a.txt"), "x").unwrap();
        assert_eq!(uninstall(&s.place), Ok(false));
        assert!(!s.place.folder.exists() && !s.place.opened.exists() && !parked.exists());
        for key in [s.place.scheme(), s.place.class(), s.place.app()] {
            assert!(CURRENT_USER.open(&key).is_err(), "{key} is still there");
        }
    }

    #[test]
    fn a_version_in_use_is_moved_aside() {
        use windows::Win32::System::LibraryLoader::LoadLibraryW;
        let s = Sandbox::new("busy");
        install(&s.place, &s.setup, false).unwrap();
        // Loaded for real, as Explorer would have it.
        let dll = windows_core::HSTRING::from(s.registered_dll().as_os_str());
        unsafe { LoadLibraryW(&dll) }.unwrap();
        assert_eq!(uninstall(&s.place), Ok(true));
        assert_eq!(fs::read_dir(&s.place.aside).unwrap().count(), 1);
        assert!(!s.place.folder.exists());
    }

    /// Uses no registry, unlike the others.
    #[test]
    fn files_in_use_without_registry() {
        use windows::Win32::System::LibraryLoader::LoadLibraryW;
        let mut s = Sandbox::new("files");
        for version in ["v-1", "v-2", "v-3"] {
            fs::create_dir_all(s.place.folder.join(version)).unwrap();
            for (name, bytes) in FILES {
                fs::write(s.place.folder.join(version).join(name), bytes).unwrap();
            }
        }
        let old = s.place.folder.join("v-1");
        let dll = windows_core::HSTRING::from(old.join(DLL).as_os_str());
        unsafe { LoadLibraryW(&dll) }.unwrap();
        assert!(remove_versions(&s.place, Some(&s.place.folder.join("v-3"))));
        assert!(old.join(DLL).exists() && old.join(HOST).exists(), "a version in use must stay whole");
        assert_eq!(s.versions(), 2);

        // As when the Temp folder is on another drive.
        s.place.aside = s.root.join("no-such-folder");
        assert!(remove_versions(&s.place, None));
        assert_eq!(s.versions(), 0);
        let moved = |root: &Path| {
            fs::read_dir(root).unwrap().flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with(ASIDE_PREFIX)).count()
        };
        assert_eq!(moved(&s.root), 1);
    }

    #[test]
    fn another_programs_handler_is_respected() {
        let s = Sandbox::new("other");
        let other = CURRENT_USER.create(s.place.scheme()).unwrap();
        other.set_string("URL Protocol", "").unwrap();
        assert!(install(&s.place, &s.setup, false).is_err());
        assert!(!s.place.folder.exists());
        uninstall(&s.place).unwrap();
        assert!(CURRENT_USER.open(s.place.scheme()).is_ok(), "removed someone else's handler");
    }

    #[test]
    fn unknown_files_are_kept() {
        let s = Sandbox::new("foreign");
        install(&s.place, &s.setup, false).unwrap();
        let mine = s.place.folder.join("my notes.txt");
        fs::write(&mine, "keep").unwrap();
        uninstall(&s.place).unwrap();
        assert_eq!(fs::read_to_string(mine).unwrap(), "keep");
    }
}
