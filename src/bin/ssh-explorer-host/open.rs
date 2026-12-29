//! Opens a remote file with its usual program. Music and video play straight from the server
//! where the player can do that; everything else gets a downloaded copy,
//! and saving that copy saves on the server, see `edit`.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ssh_explorer::local::local_name;
use ssh_explorer::opened;
use ssh_explorer::url::{self, Address};
use windows::Win32::Foundation::ERROR_CANCELLED;
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx,
};
use windows::Win32::UI::Shell::{
    OAIF_EXEC, OPENASINFO, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, SHOpenWithDialog, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows_core::{HSTRING, PCWSTR};

use crate::progress::Progress;
use crate::{Working, edit, on, player, prompt, web};

const BLOCK: u32 = 1 << 20;
const KEEP: Duration = Duration::from_secs(24 * 60 * 60);

/// Runs on its own thread, so the server's other work continues meanwhile.
/// `choose` lets the person pick the program.
pub fn start(address: Address, choose: bool, working: Working) {
    std::thread::spawn(move || {
        let _working = working;
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        match prepare(&address, choose) {
            Ok(Some(file)) => {
                if let Err(reason) = (if choose { choose_program } else { launch })(&file) {
                    prompt::report(&format!("Could not open {}\n\n{reason}", file.display()));
                }
            }
            Ok(None) => {} // cancelled, or already playing
            Err(reason) => {
                let name = url::format(&address.conn, &address.parts);
                prompt::report(&format!("Could not open {name}\n\n{reason}"));
            }
        }
        clean_up();
    });
}

fn prepare(address: &Address, choose: bool) -> Result<Option<PathBuf>, String> {
    let name = address.parts.last().ok_or("This is not a file.")?;
    if !choose
        && web::is_media(name)
        && let Some(player) = player::find(name) {
        let from = address.clone();
        let size = on(&address.conn, true, move |c| {
            let path = c.path_of(&from)?;
            c.sftp.stat(&path).map(|attrs| attrs.size)
        })?;
        // Finds out now, with a proper message, whether the file may be read at all.
        read(address, 0, 1)?;
        let remote = address.clone();
        let part = Arc::new(move |offset, len| read(&remote, offset, len));
        if size > 0
            && let Ok(url) = web::share(name, size, part)
            && player.play(&url).is_ok()
        {
            return Ok(None);
        }
    }
    let version = edit::version(address)?;
    if let Some(file) = edit::existing(address, version) {
        return Ok(Some(file));
    }
    let file = download(address, |offset| read(address, offset, BLOCK))?;
    if let Some(file) = &file {
        edit::watch(address, file, version)?;
    }
    Ok(file)
}

fn read(address: &Address, offset: u64, len: u32) -> Result<Vec<u8>, String> {
    let from = address.clone();
    on(&address.conn, true, move |c| {
        let path = c.path_of(&from)?;
        c.read(path, offset, len)
    })
}

pub fn clean_up() {
    opened::clean_up(&opened::base(), KEEP);
}

/// `Ok(None)` when the person cancelled.
fn download(
    address: &Address,
    read: impl Fn(u64) -> Result<Vec<u8>, String>,
) -> Result<Option<PathBuf>, String> {
    let name = address.parts.last().ok_or("This is not a file.")?;
    let file = opened::new_folder(&opened::base()).map_err(|e| e.to_string())?.join(local_name(name));
    let progress = Progress::start(&format!("Downloading {name}"), false);
    let write = || -> Result<bool, String> {
        let mut out = File::create_new(&file).map_err(|e| e.to_string())?;
        let mut done = 0;
        loop {
            if progress.cancelled() {
                return Ok(false);
            }
            let data = read(done)?;
            if data.is_empty() {
                return Ok(true);
            }
            out.write_all(&data).map_err(|e| e.to_string())?;
            done += data.len() as u64;
            progress.show(&format!("{:.1} MB so far", done as f64 / 1_048_576.0));
        }
    };
    let result = write();
    if !matches!(result, Ok(true)) {
        let _ = fs::remove_file(&file);
        return result.map(|_| None);
    }
    protect(&file)?;
    Ok(Some(file))
}

fn protect(file: &Path) -> Result<(), String> {
    // Same mark a browser leaves, so Windows warns before running a downloaded program.
    let mark = "[ZoneTransfer]\r\nZoneId=3\r\n";
    fs::write(with_stream(file), mark).map_err(|e| format!("Could not mark the copy: {e}"))
}

fn with_stream(file: &Path) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(":Zone.Identifier");
    name.into()
}

fn choose_program(file: &Path) -> Result<(), String> {
    let path = HSTRING::from(file.as_os_str());
    let info = OPENASINFO {
        pcszFile: PCWSTR(path.as_ptr()),
        pcszClass: PCWSTR::null(),
        oaifInFlags: OAIF_EXEC,
    };
    match unsafe { SHOpenWithDialog(None, &info) } {
        Err(e) if e.code() != ERROR_CANCELLED.to_hresult() => Err(e.message().to_string()), // cancelled
        _ => Ok(()),
    }
}

fn launch(file: &Path) -> Result<(), String> {
    let path = HSTRING::from(file.as_os_str());
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC,
        lpFile: PCWSTR(path.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }.map_err(|e| e.message().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downloads_are_complete_and_marked() {
        let address = url::parse("ssh://h/dir/what?.txt").unwrap();
        let content = b"0123456789";
        let read = |offset: u64| {
            let from = &content[offset as usize..];
            Ok(from[..from.len().min(4)].to_vec())
        };
        let file = download(&address, read).unwrap().unwrap();
        assert_eq!(file.file_name().unwrap(), "what_.txt");
        assert_eq!(fs::read(&file).unwrap(), content);
        assert!(fs::read_to_string(with_stream(&file)).unwrap().contains("ZoneId=3"));
        fs::remove_file(&file).unwrap();
        fs::remove_dir(file.parent().unwrap()).unwrap();
    }

    #[test]
    fn failed_downloads_leave_no_file() {
        let address = url::parse("ssh://h/broken.txt").unwrap();
        let read = |offset| if offset == 0 { Ok(vec![1]) } else { Err("lost".to_owned()) };
        assert_eq!(download(&address, read), Err("lost".to_owned()));
    }
}
