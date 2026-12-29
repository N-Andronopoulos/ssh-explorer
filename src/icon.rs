//! Icons and type names for files, chosen by extension as for any local file.

use std::collections::HashMap;
use std::sync::Mutex;

use windows::Win32::Foundation::HWND;
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{
    IExtractIconW, IShellFolder, SHBindToParent, SHFILEINFOW, SHGFI_TYPENAME,
    SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW, SHSimpleIDListFromPath,
};
use windows_core::{HSTRING, Result};

use crate::local::local_name;

fn extension(name: &str) -> Option<String> {
    let name = local_name(name);
    let (stem, extension) = name.rsplit_once('.')?;
    (!stem.is_empty() && !extension.is_empty()).then(|| extension.to_lowercase())
}

/// What the shell would use for a local file with this extension. Never opens a file: the
/// path below does not exist, so programs get the general program icon.
pub fn of_file(name: &str) -> Result<IExtractIconW> {
    let file = match extension(name) {
        Some(extension) => format!("file.{extension}"),
        None => "file".into(),
    };
    let path = HSTRING::from(format!(r"C:\ssh-explorer-no-such-folder\{file}"));
    unsafe {
        let pidl = SHSimpleIDListFromPath(&path);
        if pidl.is_null() {
            return Err(windows_core::Error::from_thread());
        }
        let icon = (|| {
            let mut last = std::ptr::null_mut();
            let folder: IShellFolder = SHBindToParent(pidl, Some(&mut last))?;
            let item = last.cast_const();
            folder.GetUIObjectOf(HWND::default(), &[item], None)
        })();
        CoTaskMemFree(Some(pidl.cast()));
        icon
    }
}

/// For example "MP3 File" or "Text Document".
pub fn type_name(name: &str) -> String {
    static KNOWN: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);
    let Some(extension) = extension(name) else { return "File".into() };
    // Sorting by type asks for the same few answers thousands of times.
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    let known = known.get_or_insert_default();
    if let Some(text) = known.get(&extension) {
        return text.clone();
    }
    let mut info = SHFILEINFOW::default();
    let found = unsafe {
        SHGetFileInfoW(
            &HSTRING::from(format!("file.{extension}")),
            FILE_ATTRIBUTE_NORMAL,
            Some(&mut info),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_TYPENAME | SHGFI_USEFILEATTRIBUTES,
        )
    };
    let len = info.szTypeName.iter().position(|c| *c == 0).unwrap_or(0);
    let text = match (found, len) {
        (0, _) | (_, 0) => format!("{} File", extension.to_uppercase()),
        _ => String::from_utf16_lossy(&info.szTypeName[..len]),
    };
    if known.len() < 10_000 {
        known.insert(extension, text.clone());
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_names() {
        assert_eq!(type_name("notes"), "File");
        assert_eq!(type_name(".bashrc"), "File");
        assert_eq!(type_name("a.no-such-type"), "NO-SUCH-TYPE File");
        assert_eq!(type_name("a.TXT"), type_name("b.txt"));
        assert_ne!(type_name("a.txt"), "File");
    }
}
