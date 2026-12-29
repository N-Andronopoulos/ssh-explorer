//! The Properties window.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ssh_explorer::sftp::Attrs;
use ssh_explorer::url::{self, Address, Conn};
use ssh_explorer::{long_time, type_name};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Globalization::{GetLocaleInfoEx, LOCALE_STHOUSAND};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::UI::Controls::{
    BST_CHECKED, BST_UNCHECKED, CheckDlgButton, IsDlgButtonChecked, NMHDR, PROPSHEETHEADERW_V2,
    PROPSHEETHEADERW_V2_0, PROPSHEETHEADERW_V2_2, PROPSHEETPAGEW, PROPSHEETPAGEW_0,
    PSCB_INITIALIZED, PSH_NOCONTEXTHELP, PSH_PROPSHEETPAGE, PSH_USECALLBACK, PSH_USEHICON,
    PSM_CHANGED, PSN_APPLY, PSN_SETACTIVE, PSNRET_INVALID, PSNRET_NOERROR, PSP_DLGINDIRECT,
    PSP_USETITLE, PropertySheetW,
};
use windows::Win32::UI::Shell::{
    ASSOCF_INIT_IGNOREUNKNOWN, ASSOCSTR_FRIENDLYAPPNAME, AssocQueryStringW,
    OAIF_ALLOW_REGISTRATION, OAIF_REGISTER_EXT, OPENASINFO, SHFILEINFOW, SHGFI_ICON,
    SHGFI_LARGEICON, SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW, SHOpenWithDialog, StrFormatByteSizeW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, EN_CHANGE, GWLP_USERDATA, GetDlgItemTextW, GetParent, GetWindowLongPtrW, HICON,
    STM_SETICON, SendDlgItemMessageW, SendMessageW, SetDlgItemTextW, SetForegroundWindow,
    SetWindowLongPtrW, WINDOW_LONG_PTR_INDEX, WM_COMMAND, WM_INITDIALOG, WM_NOTIFY,
};
use windows_core::{HSTRING, PCWSTR, PWSTR, w};

use crate::change::{self, Stop, join, real_path, scan};
use crate::edit::refresh;
use crate::prompt::{self, Dialog};
use crate::on;

const NO_ID: u16 = 0xffff;
const SIZE_ID: u16 = 100;
const CONTAINS_ID: u16 = 101;
const NAME_ID: u16 = 102;
const ICON_ID: u16 = 103;
const PROGRAM_ID: u16 = 104;
const CHANGE_ID: u16 = 105;
const READ_ONLY_ID: u16 = 106;
const BITS_ID: u16 = 200;

struct Item {
    name: String,
    path: String,
    attrs: Attrs,
    /// The server's `ls -l` line, which has the names of the owner and group.
    long: String,
}

/// What the window shows, and what the person changed in it.
struct Sheet {
    folder: Address,
    path: RefCell<String>,
    name: RefCell<String>,
    typed: RefCell<String>,
    can_rename: bool,
    is_folder: bool,
    kind: String,
    /// Only for files.
    extension: Option<String>,
    server: String,
    location: String,
    size: String,
    contains: bool,
    dates: Vec<(&'static str, String)>,
    people: Vec<(&'static str, String)>,
    /// Permission bits, when they can be shown.
    saved_mode: Cell<Option<u32>>,
    mode: Cell<Option<u32>>,
    /// The write permissions that ticking Read-only took away.
    writers: Cell<u32>,
    icon: Cell<HICON>,
    /// Folders whose contents still have to be added up, and the size of the plain files.
    folders: Vec<String>,
    files: u64,
    adding: Cell<bool>,
    stop: Arc<AtomicBool>,
}

pub fn show(folder: &Address, names: &[String]) -> Result<(), Stop> {
    let base = real_path(folder)?;
    let items = find(&folder.conn, &base, names)?;
    let sheet = describe(folder, &base, items, names.is_empty());
    open(&sheet);
    sheet.stop.store(true, Ordering::Relaxed);
    Ok(())
}

fn find(conn: &Conn, base: &str, names: &[String]) -> Result<Vec<Item>, Stop> {
    // The folder itself is found through its parent, like any other item.
    let (parent, wanted) = match (names, base.trim_end_matches('/').rsplit_once('/')) {
        ([], Some((parent, name))) if !name.is_empty() => {
            (if parent.is_empty() { "/" } else { parent }, vec![name.to_owned()])
        }
        ([], _) => (base, Vec::new()),
        _ => (base, names.to_vec()),
    };
    let children = if wanted.is_empty() { Vec::new() } else { scan(conn, parent).unwrap_or_default() };
    let mut items = Vec::new();
    for name in &wanted {
        let path = join(parent, name);
        let (attrs, long) = match children.iter().find(|c| c.name == *name) {
            Some(child) => (child.attrs, child.long.clone()),
            None => (about(conn, &path)?, String::new()),
        };
        items.push(Item { name: name.clone(), path, attrs, long });
    }
    if items.is_empty() {
        let attrs = about(conn, base)?;
        items.push(Item { name: "/".into(), path: base.into(), attrs, long: String::new() });
    }
    Ok(items)
}

fn about(conn: &Conn, path: &str) -> Result<Attrs, Stop> {
    let path = path.to_owned();
    let attrs = on(conn, true, move |c| c.sftp.lstat(&path))?;
    attrs.ok_or(Stop::Failed("This item no longer exists on the server.".into()))
}

/// Owner and group from an `ls -l` line. Servers may send anything there, so it has to look right.
fn owners(long: &str) -> Option<(String, String)> {
    let fields: Vec<&str> = long.split_whitespace().collect();
    let right = fields.len() >= 8
        && fields[0].len() >= 10
        && fields[1].parse::<u32>().is_ok()
        && fields[4].parse::<u64>().is_ok();
    (right && fields[2] != "-").then(|| (fields[2].to_owned(), fields[3].to_owned()))
}

/// For example "1,5 KB (1.536 bytes)", in the person's own number format.
fn size_text(size: u64) -> String {
    let mut short = [0u16; 64];
    unsafe { StrFormatByteSizeW(size as i64, &mut short) };
    let short = from_wide(&short);
    if size < 1024 { short } else { format!("{short} ({} bytes)", grouped(size)) }
}

fn grouped(number: u64) -> String {
    let mut separator = [0u16; 8];
    unsafe { GetLocaleInfoEx(None, LOCALE_STHOUSAND, Some(&mut separator)) };
    let separator = from_wide(&separator);
    let digits = number.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out += &separator;
        }
        out.push(digit);
    }
    out
}

fn from_wide(buffer: &[u16]) -> String {
    let len = buffer.iter().position(|c| *c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..len])
}

fn counts_text(files: u64, folders: u64) -> String {
    let count = |n: u64, one: &str| if n == 1 { format!("1 {one}") } else { format!("{n} {one}s") };
    format!("{}, {}", count(files, "file"), count(folders, "folder"))
}

fn describe(folder: &Address, base: &str, items: Vec<Item>, itself: bool) -> Sheet {
    let is_folder = |i: &Item| i.attrs.is_dir();
    let folders: Vec<String> = items.iter().filter(|i| is_folder(i)).map(|i| i.path.clone()).collect();
    let files = items.iter().filter(|i| !is_folder(i)).map(|i| i.attrs.size).sum();
    let adding_up = !folders.is_empty();
    let size = if adding_up { "Adding up...".into() } else { size_text(files) };
    let server = url::authority(&Conn { home: false, ..folder.conn.clone() });
    let mut dates = Vec::new();
    let mut people = Vec::new();
    let mut mode = None;
    let mut extension = None;
    let (name, kind, location);
    if let [item] = items.as_slice() {
        let above = item.path.rsplit_once('/').map_or("", |(parent, _)| parent);
        name = item.name.clone();
        location = if above.is_empty() { "/".into() } else { above.to_owned() };
        extension = Path::new(&name).extension().and_then(|e| e.to_str()).map(str::to_owned);
        extension = extension.filter(|_| !is_folder(item) && !item.attrs.is_link());
        kind = match &extension {
            _ if item.attrs.is_link() => "Link".into(),
            _ if is_folder(item) => "File folder".into(),
            Some(extension) => format!("{} (.{extension})", type_name(&name)),
            None => type_name(&name),
        };
        for (label, time) in [("Modified:", item.attrs.mtime), ("Accessed:", item.attrs.atime)] {
            if time != 0 {
                dates.push((label, long_time(time)));
            }
        }
        let numbers = item.attrs.owner.map(|(u, g)| (u.to_string(), g.to_string()));
        if let Some((user, group)) = owners(&item.long).or(numbers) {
            people = vec![("Owner:", user), ("Group:", group)];
        }
        // Changing a link's permissions would change what it points to.
        mode = item.attrs.mode.filter(|_| !item.attrs.is_link()).map(|m| m & 0o7777);
    } else {
        name = counts_text((items.len() - folders.len()) as u64, folders.len() as u64);
        location = base.to_owned();
        kind = "Several items".into();
    }
    let single = items.len() == 1;
    Sheet {
        can_rename: single && !itself,
        is_folder: single && adding_up,
        path: RefCell::new(items.first().map(|i| i.path.clone()).unwrap_or_default()),
        name: RefCell::new(name.clone()),
        typed: RefCell::new(name),
        saved_mode: Cell::new(mode),
        mode: Cell::new(mode),
        writers: Cell::new(0),
        folder: folder.clone(),
        icon: Cell::default(),
        stop: Arc::default(),
        adding: Cell::new(false),
        contains: adding_up,
        kind,
        extension,
        server,
        location,
        size,
        dates,
        people,
        folders,
        files,
    }
}

// The window

const WIDTH: u16 = 227;
const HEIGHT: u16 = 232;
const LEFT: u16 = 8;
const VALUE: u16 = 58;
const LINE: u16 = WIDTH - 2 * LEFT;

fn general(sheet: &Sheet) -> Vec<u32> {
    let mut page = Dialog::page(WIDTH, HEIGHT);
    let mut y = 10;
    page.icon([LEFT + 2, y - 2, 20, 20], ICON_ID);
    let place = [VALUE, y + 2, WIDTH - LEFT - VALUE, 13];
    if sheet.can_rename {
        page.input(place, NAME_ID, &sheet.name.borrow());
    } else {
        page.value(place, NAME_ID, &sheet.name.borrow());
    }
    y += 24;
    page.line([LEFT, y, LINE, 1]);
    y += 8;
    let row = |page: &mut Dialog, y: &mut u16, label: &str, id: u16, value: &str| {
        page.label([LEFT, *y, VALUE - LEFT - 2, 10], label);
        page.value([VALUE, *y, WIDTH - LEFT - VALUE, 10], id, value);
        *y += 14;
    };
    let label = if sheet.is_folder || sheet.extension.is_none() { "Type:" } else { "Type of file:" };
    row(&mut page, &mut y, label, NO_ID, &sheet.kind);
    if let Some(extension) = &sheet.extension {
        page.label([LEFT, y + 2, VALUE - LEFT - 2, 10], "Opens with:");
        page.value([VALUE, y + 2, 98, 10], PROGRAM_ID, &program(extension));
        page.button([WIDTH - LEFT - 58, y, 58, 14], CHANGE_ID, "&Change...");
        y += 18;
    }
    page.line([LEFT, y, LINE, 1]);
    y += 8;
    row(&mut page, &mut y, "Server:", NO_ID, &sheet.server);
    row(&mut page, &mut y, "Location:", NO_ID, &sheet.location);
    row(&mut page, &mut y, "Size:", SIZE_ID, &sheet.size);
    if sheet.contains {
        row(&mut page, &mut y, "Contains:", CONTAINS_ID, "");
    }
    if !sheet.dates.is_empty() {
        page.line([LEFT, y, LINE, 1]);
        y += 8;
        for (label, text) in &sheet.dates {
            row(&mut page, &mut y, label, NO_ID, text);
        }
    }
    if sheet.mode.get().is_some() && !sheet.is_folder {
        page.line([LEFT, y, LINE, 1]);
        y += 8;
        page.label([LEFT, y, VALUE - LEFT - 2, 10], "Attributes:");
        page.check([VALUE, y, 70, 10], READ_ONLY_ID, "&Read-only");
    }
    page.finish()
}

fn permissions(sheet: &Sheet) -> Vec<u32> {
    let mut page = Dialog::page(WIDTH, HEIGHT);
    let mut y = 10;
    for (label, name) in &sheet.people {
        page.label([LEFT, y, VALUE - LEFT - 2, 10], label);
        page.value([VALUE, y, WIDTH - LEFT - VALUE, 10], NO_ID, name);
        y += 14;
    }
    if !sheet.people.is_empty() {
        page.line([LEFT, y, LINE, 1]);
        y += 8;
    }
    let last = if sheet.is_folder { "Open" } else { "Run" };
    for (i, title) in ["Read", "Write", last].into_iter().enumerate() {
        page.label([96 + i as u16 * 42, y, 40, 10], title);
    }
    for (row, who) in ["Owner", "Group", "Everyone else"].into_iter().enumerate() {
        y += 15;
        page.label([LEFT, y, 80, 10], who);
        for column in 0..3 {
            page.check([100 + column * 42, y, 12, 10], BITS_ID + row as u16 * 3 + column, "");
        }
    }
    page.finish()
}

/// The program that opens files with this extension.
fn program(extension: &str) -> String {
    let mut buffer = [0u16; 260];
    let mut len = buffer.len() as u32;
    let found = unsafe {
        AssocQueryStringW(
            ASSOCF_INIT_IGNOREUNKNOWN,
            ASSOCSTR_FRIENDLYAPPNAME,
            &HSTRING::from(format!(".{extension}")),
            None,
            Some(PWSTR(buffer.as_mut_ptr())),
            &mut len,
        )
    };
    if found.is_ok() { from_wide(&buffer) } else { "Pick an app".into() }
}

/// Lets the person pick another program for this kind of file.
fn change_program(window: HWND, extension: &str) {
    let file = HSTRING::from(format!("file.{extension}"));
    let info = OPENASINFO {
        pcszFile: PCWSTR(file.as_ptr()),
        pcszClass: PCWSTR::null(),
        oaifInFlags: OAIF_ALLOW_REGISTRATION | OAIF_REGISTER_EXT,
    };
    let _ = unsafe { SHOpenWithDialog(Some(window), &info) };
}

/// Shows the window, and returns once it is closed.
fn open(sheet: &Sheet) {
    let name = sheet.name.borrow().clone();
    let look_up = if sheet.is_folder || sheet.contains { "folder" } else { name.as_str() };
    let kind = if sheet.contains { FILE_ATTRIBUTE_DIRECTORY } else { FILE_ATTRIBUTE_NORMAL };
    let mut info = SHFILEINFOW::default();
    unsafe {
        SHGetFileInfoW(
            &HSTRING::from(look_up),
            kind,
            Some(&mut info),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON | SHGFI_USEFILEATTRIBUTES,
        );
    }
    sheet.icon.set(info.hIcon);
    let templates = [general(sheet), permissions(sheet)];
    let page = |template: &Vec<u32>, title: PCWSTR| PROPSHEETPAGEW {
        dwSize: size_of::<PROPSHEETPAGEW>() as u32,
        dwFlags: PSP_DLGINDIRECT | PSP_USETITLE,
        Anonymous1: PROPSHEETPAGEW_0 { pResource: template.as_ptr().cast_mut().cast() },
        pszTitle: title,
        pfnDlgProc: Some(procedure),
        lParam: LPARAM(std::ptr::from_ref(sheet) as isize),
        ..Default::default()
    };
    let mut pages =
        [page(&templates[0], w!("General")), page(&templates[1], w!("Permissions"))];
    let caption = HSTRING::from(format!("{name} Properties"));
    let mut header = PROPSHEETHEADERW_V2 {
        dwSize: size_of::<PROPSHEETHEADERW_V2>() as u32,
        dwFlags: PSH_PROPSHEETPAGE | PSH_NOCONTEXTHELP | PSH_USEHICON | PSH_USECALLBACK,
        Anonymous1: PROPSHEETHEADERW_V2_0 { hIcon: info.hIcon },
        pszCaption: PCWSTR(caption.as_ptr()),
        nPages: if sheet.mode.get().is_some() { 2 } else { 1 },
        Anonymous3: PROPSHEETHEADERW_V2_2 { ppsp: pages.as_mut_ptr() },
        pfnCallback: Some(created),
        ..Default::default()
    };
    unsafe {
        PropertySheetW(&mut header);
        let _ = DestroyIcon(info.hIcon);
    }
}

unsafe extern "system" fn created(window: HWND, message: u32, _: LPARAM) -> i32 {
    if message == PSCB_INITIALIZED {
        // The helper has no other windows, so without this it could open behind Explorer.
        let _ = unsafe { SetForegroundWindow(window) };
    }
    0
}

/// The name to give, or `None` when the person did not change it. Spaces around it are only
/// dropped from a name that was typed.
fn new_name(old: &str, typed: &str) -> Option<String> {
    let new = typed.trim();
    (typed != old && new != old).then(|| new.to_owned())
}

/// Turning it off again gives back exactly what turning it on took away.
fn set_read_only(mode: u32, on: bool, writers: &Cell<u32>) -> u32 {
    if on {
        writers.set(mode & 0o222);
        mode & !0o222
    } else {
        let before = writers.get();
        mode | if before == 0 { 0o200 } else { before }
    }
}

impl Sheet {
    /// Carries out what was changed. Called for each tab, so it does only what is left to do.
    fn apply(&self) -> Result<(), Stop> {
        let old = self.name.borrow().clone();
        let new = new_name(&old, &self.typed.borrow());
        let mut changed = false;
        if self.can_rename
            && let Some(new) = new
        {
            change::rename(&self.folder, &old, &new)?;
            let parent = self.path.borrow().rsplit_once('/').map_or("", |(p, _)| p).to_owned();
            self.path.replace(join(&parent, &new));
            self.name.replace(new);
            changed = true;
        }
        if let Some(mode) = self.mode.get()
            && self.saved_mode.get() != Some(mode)
        {
            let path = self.path.borrow().clone();
            on(&self.folder.conn, false, move |c| c.sftp.set_mode(&path, mode))?;
            self.saved_mode.set(Some(mode));
            changed = true;
        }
        if changed {
            refresh(&self.folder);
        }
        Ok(())
    }

    fn show_mode(&self, page: HWND) {
        let Some(mode) = self.mode.get() else { return };
        let set = |id: u16, on: bool| unsafe {
            let state = if on { BST_CHECKED } else { BST_UNCHECKED };
            let _ = CheckDlgButton(page, id as i32, state); // fails on the other tab, harmlessly
        };
        set(READ_ONLY_ID, mode & 0o222 == 0);
        for bit in 0..9 {
            set(BITS_ID + bit, mode & (0o400 >> bit) != 0);
        }
    }

    fn command(&self, page: HWND, id: u16, event: u32) {
        let is_on = || unsafe { IsDlgButtonChecked(page, id as i32) } == BST_CHECKED.0;
        match id {
            NAME_ID if event == EN_CHANGE && self.can_rename => {
                let mut buffer = vec![0u16; 1024];
                unsafe { GetDlgItemTextW(page, id as i32, &mut buffer) };
                self.typed.replace(from_wide(&buffer));
                if *self.typed.borrow() == *self.name.borrow() {
                    return;
                }
            }
            CHANGE_ID => {
                if let Some(extension) = &self.extension {
                    change_program(page, extension);
                    let text = HSTRING::from(program(extension));
                    let _ = unsafe { SetDlgItemTextW(page, PROGRAM_ID as i32, &text) };
                }
                return;
            }
            READ_ONLY_ID => {
                let change = |m: u32| set_read_only(m, is_on(), &self.writers);
                self.mode.set(self.mode.get().map(change));
            }
            id if (BITS_ID..BITS_ID + 9).contains(&id) => {
                let bit = 0o400 >> (id - BITS_ID);
                let change = |m: u32| if is_on() { m | bit } else { m & !bit };
                self.mode.set(self.mode.get().map(change));
            }
            _ => return,
        }
        // Enables Apply.
        if let Ok(window) = unsafe { GetParent(page) } {
            unsafe { SendMessageW(window, PSM_CHANGED, Some(WPARAM(page.0 as usize)), None) };
        }
    }
}

unsafe extern "system" fn procedure(page: HWND, message: u32, w: WPARAM, l: LPARAM) -> isize {
    unsafe {
        if message == WM_INITDIALOG {
            let sheet = (*(l.0 as *const PROPSHEETPAGEW)).lParam.0;
            SetWindowLongPtrW(page, GWLP_USERDATA, sheet);
            let sheet = &*(sheet as *const Sheet);
            let icon = WPARAM(sheet.icon.get().0 as usize);
            SendDlgItemMessageW(page, ICON_ID as i32, STM_SETICON, icon, LPARAM(0));
            sheet.show_mode(page);
            if !sheet.folders.is_empty() && !sheet.adding.replace(true) {
                add_up(page, sheet);
            }
            return 1;
        }
        let Some(sheet) = (GetWindowLongPtrW(page, GWLP_USERDATA) as *const Sheet).as_ref() else {
            return 0;
        };
        match message {
            WM_COMMAND => sheet.command(page, w.0 as u16, (w.0 >> 16) as u32 & 0xffff),
            WM_NOTIFY => match (*(l.0 as *const NMHDR)).code {
                // The tabs share the permissions, so show what the other one changed.
                PSN_SETACTIVE => sheet.show_mode(page),
                PSN_APPLY => {
                    let result = match sheet.apply() {
                        Ok(()) => PSNRET_NOERROR,
                        Err(stop) => {
                            if let Stop::Failed(reason) = stop {
                                prompt::report(&reason);
                            }
                            PSNRET_INVALID // keeps the window open
                        }
                    };
                    SetWindowLongPtrW(page, WINDOW_LONG_PTR_INDEX(0), result as isize); // DWLP_MSGRESULT
                    return 1;
                }
                _ => return 0,
            },
            _ => return 0,
        }
        1
    }
}

/// Adds up folder contents in the background, one folder at a time, so that browsing the same
/// server goes on meanwhile. Links are not followed.
fn add_up(dialog: HWND, sheet: &Sheet) {
    let (window, stop, conn) = (dialog.0 as isize, Arc::clone(&sheet.stop), sheet.folder.conn.clone());
    let (mut pending, mut size) = (sheet.folders.clone(), sheet.files);
    std::thread::spawn(move || {
        let (mut files, mut folders, mut closed) = (0u64, 0u64, 0u64);
        let show = |id: u16, text: String| {
            // Once the window is gone this does nothing.
            let dialog = HWND(window as *mut c_void);
            let _ = unsafe { SetDlgItemTextW(dialog, id as i32, &HSTRING::from(text)) };
        };
        let mut shown = std::time::Instant::now();
        while let Some(folder) = pending.pop() {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let Ok(children) = scan(&conn, &folder) else {
                closed += 1;
                continue;
            };
            for child in children {
                if child.attrs.is_dir() {
                    folders += 1;
                    pending.push(join(&folder, &child.name));
                } else {
                    files += 1;
                    size += child.attrs.size;
                }
            }
            if shown.elapsed().as_millis() > 300 {
                shown = std::time::Instant::now();
                show(SIZE_ID, format!("{} so far...", size_text(size)));
                show(CONTAINS_ID, counts_text(files, folders));
            }
        }
        let missing = if closed > 0 { format!(", {closed} not readable") } else { String::new() };
        if !stop.load(Ordering::Relaxed) {
            show(SIZE_ID, size_text(size));
            show(CONTAINS_ID, format!("{}{missing}", counts_text(files, folders)));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owners_are_read_only_from_lines_that_look_right() {
        let line = "-rw-r--r--    1 nik      users         118 Dec 28 22:31 a b";
        assert_eq!(owners(line), Some(("nik".into(), "users".into())));
        assert_eq!(owners("a file named x with many words in it"), None);
        assert_eq!(owners("drwx******    1 -        -               0 Dec 28 23:00 x"), None);
        assert_eq!(owners(""), None);
    }

    #[test]
    fn only_a_typed_name_counts() {
        assert_eq!(new_name("a.txt ", "a.txt "), None);
        assert_eq!(new_name("a.txt", " a.txt "), None);
        assert_eq!(new_name("a.txt ", " b.txt "), Some("b.txt".into()));
    }

    #[test]
    fn read_only_can_be_taken_back() {
        let writers = Cell::new(0);
        assert_eq!(set_read_only(0o664, true, &writers), 0o444);
        assert_eq!(set_read_only(0o444, false, &writers), 0o664);
        assert_eq!(set_read_only(0o444, false, &Cell::new(0)), 0o644);
    }

    #[test]
    fn sizes() {
        assert_eq!(counts_text(1, 2), "1 file, 2 folders");
        assert!(size_text(0).starts_with('0'));
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1_234_567).chars().filter(char::is_ascii_digit).count(), 7);
        assert!(size_text(1536).ends_with(&format!("({} bytes)", grouped(1536))));
    }
}
