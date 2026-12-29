//! The few dialogs people see: a password, a new server, and a failure with Retry.

use std::io::Write;

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    DLGTEMPLATE, DialogBoxIndirectParamW, EndDialog, GetDlgItemTextW, IDCANCEL, IDNO, IDOK, IDRETRY,
    IDYES, MB_DEFBUTTON2, MB_ICONWARNING, MB_OK, MB_OKCANCEL, MB_RETRYCANCEL, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO, MB_YESNOCANCEL,
    MESSAGEBOX_RESULT, MESSAGEBOX_STYLE, MessageBoxW, SetForegroundWindow, WM_COMMAND,
    WM_INITDIALOG,
};
use windows_core::HSTRING;

use ssh_explorer::url::{self, Conn};

use crate::change::Choice;

/// Set for `ssh`, and so for the copy of this program that `ssh` starts to ask a question.
pub const ASKPASS_FLAG: &str = "SSH_EXPLORER_ASKPASS";

const EDIT_ID: u16 = 100;

/// Asks what `ssh` wants to know and prints the answer. Returns the exit code.
pub fn answer_ssh() -> i32 {
    let question = std::env::args().nth(1).unwrap_or_default();
    let answer = if question.contains("(yes/no") {
        // ssh accepts the fingerprint as an answer too; a button is enough here.
        let text = question.split("Are you sure").next().unwrap_or(&question).trim();
        let text = format!("{text}\n\nOnly continue if you expected to connect to this server.\n\nConnect?");
        let buttons = MB_YESNO | MB_DEFBUTTON2;
        Some(if message(&text, buttons) == IDYES { "yes" } else { "no" }.to_owned())
    } else {
        ask_secret(&question)
    };
    match answer {
        Some(answer) => {
            let mut out = std::io::stdout();
            let written = writeln!(out, "{answer}").and_then(|()| out.flush());
            i32::from(written.is_err())
        }
        None => 1,
    }
}

/// Shows why a folder did not open. True means try again.
pub fn offer_retry(address: &str, reason: &str) -> bool {
    message(&format!("Could not open {address}\n\n{reason}"), MB_RETRYCANCEL) == IDRETRY
}

pub fn report(text: &str) {
    message(text, MB_OK);
}

/// Some folders cannot be read, or some items not copied. True means copy the rest anyway.
pub fn confirm_missing(folders: &[String], skipped: &[String]) -> bool {
    let mut text = String::new();
    if !folders.is_empty() {
        text += "The server does not let you read these folders, so they will be empty:\n\n";
        text += &format!("{}\n\n", some_of(folders));
    }
    if !skipped.is_empty() {
        text += "These items can't be copied because of their names:\n\n";
        text += &format!("{}\n\n", some_of(skipped));
    }
    text += "Copy everything else?";
    message(&text, MB_OKCANCEL) == IDOK
}

/// Servers have no Recycle Bin, so this is always asked, and Enter means no.
pub fn confirm_delete(names: &[String], conn: &Conn) -> bool {
    let what = match names {
        [name] => format!("Permanently delete {name}"),
        _ => format!("Permanently delete these {} items", names.len()),
    };
    let list = if names.len() > 1 { format!("\n\n{}", some_of(names)) } else { String::new() };
    let text = format!(
        "{what} from {}?{list}\n\nFolders are deleted with everything in them. This can't be undone.",
        url::authority(conn)
    );
    message(&text, MB_YESNO | MB_DEFBUTTON2) == IDYES
}

/// True replaces the file on the server.
pub fn save_conflict(name: &str, missing: bool) -> bool {
    let what = if missing {
        format!("{name} is no longer on the server.\n\nSave it there again?")
    } else {
        format!("{name} was changed on the server after you opened it.\n\nReplace it with your version?")
    };
    message(&what, MB_YESNO | MB_DEFBUTTON2) == IDYES
}

/// True replaces the file on the server.
pub fn save_read_only(name: &str) -> bool {
    let text = format!("{name} is marked read-only on the server.\n\nReplace it anyway?");
    message(&text, MB_YESNO | MB_DEFBUTTON2) == IDYES
}

/// True tries again.
pub fn save_failed(name: &str, reason: &str, copy: &str) -> bool {
    let text = format!(
        "Could not save {name} to the server\n\n{reason}\n\nYour changes are safe in this copy:\n{copy}"
    );
    message(&text, MB_RETRYCANCEL) == IDRETRY
}

/// About changes left over from last time.
pub fn save_now(name: &str, copy: &str) -> bool {
    let text = format!(
        "{name} has changes that were not saved to the server yet.\n\nSave them now?\n\nThey are in this copy:\n{copy}"
    );
    message(&text, MB_YESNO) == IDYES
}

pub fn replace(names: &[String]) -> Choice {
    let what = match names {
        [name] => format!("{name} already exists on the server."),
        _ => format!("{} files already exist on the server:\n\n{}", names.len(), some_of(names)),
    };
    let text = format!(
        "{what}\n\nReplace?\n\nYes: replace with the new version\nNo: keep what is there, and copy only the rest\nCancel: copy nothing"
    );
    match message(&text, MB_YESNOCANCEL | MB_DEFBUTTON2) {
        IDYES => Choice::Replace,
        IDNO => Choice::Skip,
        _ => Choice::Cancel,
    }
}

fn some_of(names: &[String]) -> String {
    const SHOWN: usize = 8;
    let mut text = names[..names.len().min(SHOWN)].join("\n");
    if names.len() > SHOWN {
        text += &format!("\nand {} more", names.len() - SHOWN);
    }
    text
}

fn message(text: &str, buttons: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    let style = buttons | MB_ICONWARNING | MB_TOPMOST | MB_SETFOREGROUND;
    unsafe { MessageBoxW(None, &HSTRING::from(text), &HSTRING::from("SSH folder"), style) }
}

fn ask_secret(question: &str) -> Option<String> {
    let template = secret_dialog(question);
    let mut answer: Option<String> = None;
    let ok = unsafe {
        DialogBoxIndirectParamW(
            None,
            template.as_ptr().cast::<DLGTEMPLATE>(),
            None,
            Some(secret_proc),
            LPARAM(&raw mut answer as isize),
        )
    };
    if ok == 1 { answer } else { None }
}

unsafe extern "system" fn secret_proc(dialog: HWND, message: u32, w: WPARAM, l: LPARAM) -> isize {
    use windows::Win32::UI::WindowsAndMessaging::{
        GWLP_USERDATA, GetWindowLongPtrW, SetWindowLongPtrW,
    };
    match message {
        WM_INITDIALOG => unsafe {
            SetWindowLongPtrW(dialog, GWLP_USERDATA, l.0);
            let _ = SetForegroundWindow(dialog);
            1 // let Windows focus the first input
        },
        WM_COMMAND => {
            let button = (w.0 & 0xffff) as i32;
            if button == IDOK.0 {
                let mut buffer = [0u16; 1024];
                unsafe {
                    let len = GetDlgItemTextW(dialog, EDIT_ID as i32, &mut buffer) as usize;
                    let answer = GetWindowLongPtrW(dialog, GWLP_USERDATA) as *mut Option<String>;
                    if !answer.is_null() {
                        *answer = Some(String::from_utf16_lossy(&buffer[..len]));
                    }
                    let _ = EndDialog(dialog, 1);
                }
                1
            } else if button == IDCANCEL.0 {
                let _ = unsafe { EndDialog(dialog, 0) };
                1
            } else {
                0
            }
        }
        _ => 0,
    }
}

/// Builds the dialog in memory, in the layout Windows documents for DLGTEMPLATE.
fn secret_dialog(question: &str) -> Vec<u32> {
    let mut dialog = Dialog::new("SSH folder", 240, 92);
    // SS_NOPREFIX shows `&` as typed.
    dialog.control(0x80, [10, 10, 220, 28], 0xffff, Dialog::STATIC, question.trim());
    // WS_TABSTOP | WS_BORDER | ES_PASSWORD | ES_AUTOHSCROLL
    dialog.control(0x0081_00A0, [10, 42, 220, 14], EDIT_ID, Dialog::EDIT, "");
    dialog.buttons(240, 92);
    dialog.finish()
}

pub struct Dialog {
    template: Template,
    count: u16,
}

impl Dialog {
    const BUTTON: u16 = 0x80;
    const EDIT: u16 = 0x81;
    const STATIC: u16 = 0x82;

    pub fn new(title: &str, width: u16, height: u16) -> Self {
        // WS_POPUP | WS_CAPTION | WS_SYSMENU | DS_SETFONT | DS_MODALFRAME | DS_CENTER
        const STYLE: u32 = 0x8000_0000 | 0x00C0_0000 | 0x0008_0000 | 0x40 | 0x80 | 0x800;
        const TOPMOST: u32 = 0x8;
        Self::start(STYLE, TOPMOST, title, width, height)
    }

    /// One tab of a property window.
    pub fn page(width: u16, height: u16) -> Self {
        const STYLE: u32 = 0x4000_0000 | 0x40; // WS_CHILD | DS_SETFONT
        Self::start(STYLE, 0, "", width, height)
    }

    fn start(style: u32, extended: u32, title: &str, width: u16, height: u16) -> Self {
        let mut t = Template(Vec::new());
        t.long(style);
        t.long(extended);
        t.words(&[0, 0, 0, width, height, 0, 0]); // controls (see `finish`), place, no menu or class
        t.text(title);
        t.words(&[9]);
        t.text("Segoe UI");
        Dialog { template: t, count: 0 }
    }

    fn control(&mut self, style: u32, place: [u16; 4], id: u16, class: u16, text: &str) {
        const CHILD: u32 = 0x5000_0000; // WS_CHILD | WS_VISIBLE
        self.template.control(CHILD | style, place, id, class, text);
        self.count += 1;
    }

    pub fn label(&mut self, place: [u16; 4], text: &str) {
        self.control(0x80, place, 0xffff, Self::STATIC, text);
    }

    /// Text that can be selected and copied.
    pub fn value(&mut self, place: [u16; 4], id: u16, text: &str) {
        self.control(0x0880, place, id, Self::EDIT, text); // ES_READONLY | ES_AUTOHSCROLL
    }

    pub fn input(&mut self, place: [u16; 4], id: u16, text: &str) {
        // WS_TABSTOP | WS_BORDER | ES_AUTOHSCROLL
        self.control(0x0081_0080, place, id, Self::EDIT, text);
    }

    pub fn icon(&mut self, place: [u16; 4], id: u16) {
        self.control(0x3, place, id, Self::STATIC, "");
    }

    pub fn line(&mut self, place: [u16; 4]) {
        self.control(0x10, place, 0xffff, Self::STATIC, ""); // SS_ETCHEDHORZ
    }

    pub fn button(&mut self, place: [u16; 4], id: u16, text: &str) {
        self.control(0x0001_0000, place, id, Self::BUTTON, text);
    }

    pub fn check(&mut self, place: [u16; 4], id: u16, text: &str) {
        self.control(0x0001_0003, place, id, Self::BUTTON, text); // WS_TABSTOP | BS_AUTOCHECKBOX
    }

    pub fn buttons(&mut self, width: u16, height: u16) {
        let y = height - 24;
        // WS_TABSTOP, and BS_DEFPUSHBUTTON for OK
        self.control(0x0001_0001, [width - 114, y, 50, 15], IDOK.0 as u16, Self::BUTTON, "OK");
        self.control(0x0001_0000, [width - 60, y, 50, 15], IDCANCEL.0 as u16, Self::BUTTON, "Cancel");
    }

    pub fn finish(mut self) -> Vec<u32> {
        self.template.0[4] = self.count;
        self.template.align();
        // Dialog templates must be 4-byte aligned, hence the u32 storage.
        self.template.0.chunks(2).map(|w| w[0] as u32 | (w[1] as u32) << 16).collect()
    }
}

struct Template(Vec<u16>);

impl Template {
    fn words(&mut self, words: &[u16]) {
        self.0.extend(words);
    }

    fn long(&mut self, value: u32) {
        self.words(&[value as u16, (value >> 16) as u16]);
    }

    fn text(&mut self, text: &str) {
        self.0.extend(text.encode_utf16().filter(|&c| c != 0));
        self.0.push(0);
    }

    fn align(&mut self) {
        if self.0.len() % 2 == 1 {
            self.0.push(0);
        }
    }

    fn control(&mut self, style: u32, place: [u16; 4], id: u16, class: u16, text: &str) {
        self.align();
        self.long(style);
        self.long(0);
        self.words(&place);
        self.words(&[id, 0xffff, class]);
        self.text(text);
        self.words(&[0]);
    }
}
