//! The right-click menu, of items and of the empty space in a folder.
//!
//! Windows builds the menu itself and adds Cut, Copy, Paste, Delete, Rename and Properties from
//! what our items say they can do. This adds the rest and carries out what is chosen.

use std::sync::Arc;
use std::time::Duration;

use windows::Win32::Foundation::{E_FAIL, E_NOTIMPL, HWND, LPARAM, S_FALSE, WPARAM};
use windows::Win32::System::Com::IDataObject;
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::UI::Shell::{
    DFM_CMD_DELETE, DFM_CMD_PROPERTIES, DFM_GETVERBW, DFM_INVOKECOMMAND, DFM_INVOKECOMMANDEX,
    DFM_MAPCOMMANDNAME, DFM_MERGECONTEXTMENU, IContextMenuCB, IContextMenuCB_Impl, IShellFolder,
    QCMINFO,
};
use windows::Win32::UI::WindowsAndMessaging::{
    InsertMenuW, MF_BYPOSITION, MF_SEPARATOR, MF_STRING, SetMenuDefaultItem,
};
use windows_core::{HSTRING, PCWSTR, Ref, Result, implement};

use crate::item::Entry;
use crate::url::{self, Address};
use crate::view::{self, Shared};
use crate::wire::Op;
use crate::{ModuleRef, client, guard, log};

/// Opening a large selection by accident should not start dozens of programs.
const MAX_OPEN: usize = 15;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Command {
    Open,
    OpenWith,
    CopyAddress,
    NewFolder,
    Properties,
    Terminal,
}

/// A command's place here is its number in the menu.
const COMMANDS: [Command; 6] = [
    Command::Open,
    Command::OpenWith,
    Command::CopyAddress,
    Command::NewFolder,
    Command::Properties,
    Command::Terminal,
];

impl Command {
    fn text(self) -> &'static str {
        match self {
            Command::Open => "&Open",
            Command::OpenWith => "Open wit&h...",
            Command::CopyAddress => "Copy &address",
            Command::NewFolder => "Ne&w folder",
            Command::Properties => "P&roperties",
            Command::Terminal => "Open &terminal here",
        }
    }

    /// The name other programs and Explorer's own shortcuts use for it.
    fn verb(self) -> &'static str {
        match self {
            Command::Open => "open",
            Command::OpenWith => "openas",
            Command::CopyAddress => "copyaspath",
            Command::NewFolder => "NewFolder",
            Command::Properties => "properties",
            Command::Terminal => "OpenTerminal",
        }
    }
}

#[implement(IContextMenuCB)]
pub struct Menu {
    folder: Arc<Shared>,
    /// Empty for the menu of the folder's empty space.
    items: Vec<Entry>,
    _module: ModuleRef,
}

impl Menu {
    pub fn new(folder: Arc<Shared>, items: Vec<Entry>) -> Self {
        Menu { folder, items, _module: ModuleRef::new() }
    }

    fn commands(&self) -> &'static [Command] {
        let files = self.items.iter().filter(|i| !i.is_folder()).count();
        match (self.items.len(), files) {
            (0, _) => {
                &[Command::NewFolder, Command::Terminal, Command::CopyAddress, Command::Properties]
            }
            (1, 1) => &[Command::Open, Command::OpenWith, Command::CopyAddress],
            // Folders get Explorer's own Open.
            (1, 0) => &[Command::Terminal, Command::CopyAddress],
            (all, files) if all == files => &[Command::Open, Command::CopyAddress],
            _ => &[Command::CopyAddress],
        }
    }

    fn names(&self) -> Vec<String> {
        self.items.iter().map(|i| i.name.clone()).collect()
    }

    fn addresses(&self) -> Vec<Address> {
        if self.items.is_empty() {
            return vec![self.folder.address.clone()];
        }
        let inside = |item: &Entry| {
            let mut address = self.folder.address.clone();
            address.parts.push(item.name.clone());
            address
        };
        self.items.iter().map(inside).collect()
    }

    fn run(&self, command: Command) -> Result<()> {
        match command {
            Command::Open | Command::OpenWith => {
                let op = if command == Command::Open { Op::Open } else { Op::OpenWith };
                for address in self.addresses().into_iter().take(MAX_OPEN) {
                    start(op.clone(), address, None);
                }
            }
            Command::CopyAddress => {
                let lines: Vec<_> =
                    self.addresses().iter().map(|a| url::format(&a.conn, &a.parts)).collect();
                put_on_clipboard(&lines.join("\r\n"))?;
            }
            Command::NewFolder => view::new_folder(Arc::clone(&self.folder)),
            Command::Properties => self.show_properties(),
            Command::Terminal => {
                if let Some(folder) = self.addresses().pop() {
                    start(Op::Terminal, folder, None);
                }
            }
        }
        Ok(())
    }

    fn show_properties(&self) {
        start(Op::Properties(self.names()), self.folder.address.clone(), None);
    }

    fn delete(&self) {
        let op = Op::Delete(self.names());
        start(op, self.folder.address.clone(), Some(Arc::clone(&self.folder)));
    }
}

/// Lets the helper do something, away from Explorer's window thread. `refresh` is a folder
/// whose windows should show the result.
pub fn start(op: Op, address: Address, refresh: Option<Arc<Shared>>) {
    let module = ModuleRef::new();
    client::allow_foreground();
    std::thread::spawn(move || {
        let _module = module;
        if let Err(reason) = client::act(op, &address) {
            log(&format!("menu command failed: {reason}"));
        }
        // Even after a failure, part of the work may have been done.
        if let Some(folder) = refresh {
            view::refresh(&folder.pidl);
        }
    });
}

fn put_on_clipboard(text: &str) -> Result<()> {
    const CF_UNICODETEXT: u32 = 13;
    let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2)?;
        let at = GlobalLock(memory) as *mut u16;
        if at.is_null() {
            return Err(E_FAIL.into());
        }
        at.copy_from_nonoverlapping(wide.as_ptr(), wide.len());
        let _ = GlobalUnlock(memory);
        // Another program may be using it for a moment.
        let mut tries = 10;
        while let Err(e) = OpenClipboard(None) {
            tries -= 1;
            if tries == 0 {
                return Err(e);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let result = EmptyClipboard()
            .and_then(|()| SetClipboardData(CF_UNICODETEXT, Some(windows::Win32::Foundation::HANDLE(memory.0))));
        let _ = CloseClipboard();
        result.map(drop)
    }
}

impl IContextMenuCB_Impl for Menu_Impl {
    fn CallBack(
        &self,
        _: Ref<IShellFolder>,
        _: HWND,
        _: Ref<IDataObject>,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Result<()> {
        guard("menu", || match message as i32 {
            m if m == DFM_MERGECONTEXTMENU.0 => unsafe {
                let Some(info) = (lparam.0 as *mut QCMINFO).as_mut() else { return Ok(()) };
                let first = info.idCmdFirst;
                let commands = self.commands();
                for (i, &command) in commands.iter().enumerate() {
                    let id = first + COMMANDS.iter().position(|c| *c == command).unwrap_or(0) as u32;
                    let text = HSTRING::from(command.text());
                    let flags = MF_BYPOSITION | MF_STRING;
                    InsertMenuW(info.hmenu, info.indexMenu + i as u32, flags, id as usize, &text)?;
                    if command == Command::Open {
                        SetMenuDefaultItem(info.hmenu, id, 0)?;
                    }
                }
                let end = info.indexMenu + commands.len() as u32;
                InsertMenuW(info.hmenu, end, MF_BYPOSITION | MF_SEPARATOR, 0, PCWSTR::null())?;
                info.idCmdFirst += COMMANDS.len() as u32;
                Ok(())
            },
            m if m == DFM_INVOKECOMMAND.0 || m == DFM_INVOKECOMMANDEX.0 => {
                let id = wparam.0 as i32;
                if id == DFM_CMD_DELETE.0 {
                    self.delete();
                    Ok(())
                } else if id == DFM_CMD_PROPERTIES.0 {
                    self.show_properties();
                    Ok(())
                } else if let Some(&command) = usize::try_from(id).ok().and_then(|i| COMMANDS.get(i)) {
                    self.run(command)
                } else {
                    // "Not mine": Windows then runs its own Copy and so on.
                    Err(windows_core::Error::from_hresult(S_FALSE))
                }
            }
            m if m == DFM_MAPCOMMANDNAME.0 => unsafe {
                let wanted = PCWSTR(lparam.0 as *const u16);
                let out = wparam.0 as *mut i32;
                if wanted.is_null() || out.is_null() {
                    return Err(E_NOTIMPL.into());
                }
                let wanted = String::from_utf16_lossy(wanted.as_wide());
                let found = COMMANDS.iter().position(|c| {
                    self.commands().contains(c) && c.verb().eq_ignore_ascii_case(&wanted)
                });
                *out = found.ok_or(E_NOTIMPL)? as i32;
                Ok(())
            },
            m if m == DFM_GETVERBW.0 => unsafe {
                // The low word is the command, the high word the room in the buffer.
                let command = COMMANDS.get(wparam.0 & 0xffff).ok_or(E_NOTIMPL)?;
                let (room, out) = (wparam.0 >> 16 & 0xffff, lparam.0 as *mut u16);
                let verb: Vec<u16> = command.verb().encode_utf16().chain([0]).collect();
                if out.is_null() || verb.len() > room {
                    return Err(E_NOTIMPL.into());
                }
                out.copy_from_nonoverlapping(verb.as_ptr(), verb.len());
                Ok(())
            },
            _ => Err(E_NOTIMPL.into()),
        })
    }
}
