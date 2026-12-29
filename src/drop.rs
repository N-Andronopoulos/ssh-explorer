//! Receives files that are pasted or dropped on a remote folder.

use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::{E_POINTER, HGLOBAL, POINTL};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize, DVASPECT_CONTENT, FORMATETC,
    IDataObject, STGMEDIUM, TYMED_HGLOBAL,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::{
    DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_MOVE, DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl,
    ReleaseStgMedium,
};
use windows::Win32::System::SystemServices::{
    MK_CONTROL, MK_RBUTTON, MK_SHIFT, MODIFIERKEYS_FLAGS,
};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows_core::{PCWSTR, Ref, Result, implement, w};

use crate::pidl::Pidl;
use crate::url::{self, Address, Conn};
use crate::view::{self, Shared};
use crate::wire::{self, Op};
use crate::{ModuleRef, client, guard, log};

/// Our own clipboard format: which items of which remote folder.
pub const SELECTION: PCWSTR = w!("ssh-explorer selection");
const CF_HDROP: u16 = 15;

#[derive(Clone, Debug, PartialEq)]
enum Payload {
    /// Files on this PC, by full path.
    Files(Vec<String>),
    /// Items of a remote folder, and whether they were cut rather than copied.
    Selection(Address, Vec<String>, bool),
}

#[implement(IDropTarget)]
pub struct DropTarget {
    folder: Arc<Shared>,
    payload: Mutex<Option<Payload>>,
    _module: ModuleRef,
}

impl DropTarget {
    pub fn new(folder: Arc<Shared>) -> Self {
        DropTarget { folder, payload: Mutex::new(None), _module: ModuleRef::new() }
    }

    fn payload(&self) -> std::sync::MutexGuard<'_, Option<Payload>> {
        self.payload.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn effect(&self, keys: MODIFIERKEYS_FLAGS, allowed: DROPEFFECT) -> DROPEFFECT {
        match &*self.payload() {
            None => DROPEFFECT_NONE,
            // Between this PC and a server it is always a copy, so nothing can get lost.
            Some(Payload::Files(_)) if allowed.0 & (DROPEFFECT_COPY.0 | DROPEFFECT_MOVE.0) != 0 => {
                DROPEFFECT_COPY
            }
            Some(Payload::Files(_)) => DROPEFFECT_NONE,
            Some(Payload::Selection(from, ..)) => {
                choose(keys, allowed, same_server(&from.conn, &self.folder.address.conn))
            }
        }
    }

    /// Cut items are offered to everyone as a copy, but here they can really be moved.
    fn is_move(&self, chosen: DROPEFFECT) -> bool {
        match &*self.payload() {
            Some(Payload::Selection(from, _, cut)) => {
                chosen == DROPEFFECT_MOVE
                    || (*cut && same_server(&from.conn, &self.folder.address.conn))
            }
            _ => false,
        }
    }
}

fn same_server(a: &Conn, b: &Conn) -> bool {
    let server = |c: &Conn| Conn { home: false, ..c.clone() };
    server(a) == server(b)
}

/// Copy or move, by Explorer's own rules: move within a server, copy between two.
fn choose(keys: MODIFIERKEYS_FLAGS, allowed: DROPEFFECT, same_server: bool) -> DROPEFFECT {
    let copy = allowed.0 & DROPEFFECT_COPY.0 != 0;
    let shift = allowed.0 & DROPEFFECT_MOVE.0 != 0;
    let held = |key: MODIFIERKEYS_FLAGS| keys.0 & key.0 != 0;
    match (copy, shift) {
        (false, false) => DROPEFFECT_NONE,
        // Pasting allows just the one that was chosen, Cut or Copy.
        (false, true) if same_server => DROPEFFECT_MOVE,
        (false, true) | (true, false) => DROPEFFECT_COPY,
        // Without a menu to ask, a right-button drag does the harmless thing.
        _ if held(MK_CONTROL) || held(MK_RBUTTON) || !same_server => DROPEFFECT_COPY,
        _ if held(MK_SHIFT) || same_server => DROPEFFECT_MOVE,
        _ => DROPEFFECT_COPY,
    }
}

fn format(id: u16) -> FORMATETC {
    FORMATETC {
        cfFormat: id,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    }
}

pub fn selection_format() -> u16 {
    unsafe { RegisterClipboardFormatW(SELECTION) as u16 }
}

/// Reads a block of memory a program offers.
unsafe fn with_memory<T>(data: &IDataObject, id: u16, read: impl FnOnce(HGLOBAL) -> T) -> Option<T> {
    unsafe {
        let mut medium: STGMEDIUM = data.GetData(&format(id)).ok()?;
        let result = (medium.tymed == TYMED_HGLOBAL.0 as u32).then(|| read(medium.u.hGlobal));
        ReleaseStgMedium(&mut medium);
        result
    }
}

fn payload_of(data: &IDataObject) -> Option<Payload> {
    let selection = unsafe {
        with_memory(data, selection_format(), |memory| {
            let at = GlobalLock(memory) as *const u8;
            if at.is_null() {
                return None;
            }
            let bytes = std::slice::from_raw_parts(at, GlobalSize(memory));
            // Windows may round a block up, so the length comes first.
            let found = bytes.split_at_checked(4).and_then(|(len, rest)| {
                let len = u32::from_le_bytes(len.try_into().ok()?) as usize;
                let (&cut, selection) = rest.get(..len)?.split_first()?;
                let (from, names) = wire::decode_selection(selection)?;
                Some(Payload::Selection(from, names, cut != 0))
            });
            let _ = GlobalUnlock(memory);
            found
        })
    };
    if let Some(selection) = selection.flatten() {
        return Some(selection);
    }
    let files = unsafe {
        with_memory(data, CF_HDROP, |memory| {
            let drop = HDROP(memory.0);
            let count = DragQueryFileW(drop, u32::MAX, None);
            let mut files = Vec::new();
            for i in 0..count {
                let mut name = vec![0u16; DragQueryFileW(drop, i, None) as usize + 1];
                let len = DragQueryFileW(drop, i, Some(&mut name)) as usize;
                // A name Windows itself cannot express properly could mean another file.
                files.push(String::from_utf16(&name[..len]).ok()?);
            }
            Some(files)
        })
    };
    files.flatten().filter(|f| !f.is_empty()).map(Payload::Files)
}

pub fn encode(from: &Address, names: &[String], cut: bool) -> Vec<u8> {
    let selection = wire::encode_selection(from, names);
    let mut out = (selection.len() as u32 + 1).to_le_bytes().to_vec();
    out.push(cut as u8);
    out.extend(selection);
    out
}

fn start(payload: Payload, moving: bool, folder: Arc<Shared>) {
    let module = ModuleRef::new();
    client::allow_foreground();
    std::thread::spawn(move || {
        let _module = module;
        let (op, from) = match payload {
            Payload::Files(files) => (Op::Put(files), None),
            Payload::Selection(from, names, _) => {
                let text = url::format(&from.conn, &from.parts);
                (Op::Bring { from: text, names, moving }, moving.then_some(from))
            }
        };
        if let Err(reason) = client::act(op, &folder.address) {
            log(&format!("paste failed: {reason}"));
        }
        // Even after a failure, part of the work may have been done.
        view::refresh(&folder.pidl);
        if let Some(from) = from {
            unsafe {
                let ready = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                if let Ok(pidl) = Pidl::parse(&url::format(&from.conn, &from.parts)) {
                    view::refresh(&pidl);
                }
                if ready.is_ok() {
                    CoUninitialize();
                }
            }
        }
    });
}

impl IDropTarget_Impl for DropTarget_Impl {
    fn DragEnter(
        &self,
        data: Ref<IDataObject>,
        keys: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        guard("DragEnter", || {
            let effect = unsafe { effect.as_mut() }.ok_or(E_POINTER)?;
            let found = data.as_ref().and_then(payload_of);
            *self.payload() = found;
            *effect = self.effect(keys, *effect);
            Ok(())
        })
    }

    fn DragOver(&self, keys: MODIFIERKEYS_FLAGS, _: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let effect = unsafe { effect.as_mut() }.ok_or(E_POINTER)?;
        *effect = self.effect(keys, *effect);
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        *self.payload() = None;
        Ok(())
    }

    fn Drop(
        &self,
        data: Ref<IDataObject>,
        keys: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        guard("Drop", || {
            let effect = unsafe { effect.as_mut() }.ok_or(E_POINTER)?;
            let found = data.as_ref().and_then(payload_of);
            *self.payload() = found;
            let chosen = self.effect(keys, *effect);
            let moving = self.is_move(chosen);
            let payload = self.payload().take();
            // Reporting a move would invite the source to delete the originals as well.
            *effect = if chosen == DROPEFFECT_COPY && !moving { DROPEFFECT_COPY } else { DROPEFFECT_NONE };
            if let Some(payload) = payload
                && chosen != DROPEFFECT_NONE
            {
                start(payload, moving, Arc::clone(&self.folder));
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_or_move() {
        let none = MODIFIERKEYS_FLAGS(0);
        let both = DROPEFFECT(DROPEFFECT_COPY.0 | DROPEFFECT_MOVE.0);
        assert_eq!(choose(none, both, true), DROPEFFECT_MOVE);
        assert_eq!(choose(MK_CONTROL, both, true), DROPEFFECT_COPY);
        assert_eq!(choose(MK_RBUTTON, both, true), DROPEFFECT_COPY);
        assert_eq!(choose(none, both, false), DROPEFFECT_COPY);
        assert_eq!(choose(MK_SHIFT, both, false), DROPEFFECT_COPY);
        // Ctrl is still held while pressing Ctrl+V.
        assert_eq!(choose(MK_CONTROL, DROPEFFECT_MOVE, true), DROPEFFECT_MOVE);
        assert_eq!(choose(none, DROPEFFECT_COPY, true), DROPEFFECT_COPY);
        assert_eq!(choose(none, DROPEFFECT_MOVE, false), DROPEFFECT_COPY);
        assert_eq!(choose(none, DROPEFFECT_NONE, true), DROPEFFECT_NONE);
    }
}
