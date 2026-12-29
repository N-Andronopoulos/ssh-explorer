//! Finds a media player that can play from a web address.

use std::path::{Path, PathBuf};
use std::process::Command;

use windows::Win32::UI::Shell::{ASSOCF_NONE, ASSOCSTR_EXECUTABLE, AssocQueryStringW};
use windows_core::{HSTRING, PWSTR, w};

/// Desktop players that accept a web address in place of a file. Windows' Media Player app was
/// tried and does not contact it.
const CAPABLE: [&str; 7] = [
    "vlc.exe", "mpv.exe", "mpvnet.exe", "mpc-hc64.exe", "mpc-hc.exe", "mpc-be64.exe", "potplayermini64.exe",
];

pub struct Player(PathBuf);

/// The usual player for this kind of file if it is capable, otherwise VLC if installed.
pub fn find(name: &str) -> Option<Player> {
    let extension = name.rsplit_once('.')?.1;
    let usual = usual(extension).filter(|p| is_capable(p));
    if is_often_text(extension) { usual } else { usual.or_else(vlc) }.map(Player)
}

/// TypeScript files have the same endings as some video files. Only the usual program tells
/// which of the two they are on this PC.
fn is_often_text(extension: &str) -> bool {
    ["ts", "mts"].iter().any(|e| extension.eq_ignore_ascii_case(e))
}

fn is_capable(program: &Path) -> bool {
    let name = program.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    CAPABLE.contains(&name.as_str())
}

fn usual(extension: &str) -> Option<PathBuf> {
    let extension = HSTRING::from(format!(".{extension}"));
    let mut buffer = [0u16; 1024];
    let mut len = buffer.len() as u32;
    unsafe {
        AssocQueryStringW(
            ASSOCF_NONE,
            ASSOCSTR_EXECUTABLE,
            &extension,
            w!("open"),
            Some(PWSTR(buffer.as_mut_ptr())),
            &mut len,
        )
    }
    .ok()
    .ok()?;
    let text = buffer.get(..len.checked_sub(1)? as usize)?;
    Some(PathBuf::from(String::from_utf16(text).ok()?))
}

fn vlc() -> Option<PathBuf> {
    ["ProgramFiles", "ProgramFiles(x86)"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(|folder| PathBuf::from(folder).join(r"VideoLAN\VLC\vlc.exe"))
        .find(|program| program.exists())
}

impl Player {
    /// The address is one of ours, so it holds nothing that could be taken for an option.
    pub fn play(&self, url: &str) -> std::io::Result<()> {
        Command::new(&self.0).arg(url).spawn().map(drop)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn typescript_is_not_video() {
        assert!(super::is_often_text("ts") && super::is_often_text("MTS"));
        assert!(!super::is_often_text("m2ts") && !super::is_often_text("mp4"));
    }
}
