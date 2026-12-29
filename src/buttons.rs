//! The buttons in the bar above the files. Windows 11 leaves a plugin's entries out of its short
//! right-click menu, so the most useful ones are here as well.

use std::ffi::c_void;
use std::sync::{Arc, Mutex, MutexGuard};

use windows::Win32::Foundation::{E_NOTIMPL, E_POINTER, S_FALSE, S_OK};
use windows::Win32::System::Com::IBindCtx;
use windows::Win32::UI::Shell::{
    ECF_DEFAULT, ECS_ENABLED, IEnumExplorerCommand, IEnumExplorerCommand_Impl, IExplorerCommand,
    IExplorerCommand_Impl, IExplorerCommandProvider, IExplorerCommandProvider_Impl, IShellItemArray,
    SHStrDupW,
};
use windows_core::{BOOL, GUID, HRESULT, HSTRING, IUnknown, Interface, PWSTR, Ref, Result, implement};

use crate::menu;
use crate::view::{self, Shared};
use crate::wire::Op;
use crate::{ModuleRef, guard};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    NewFolder,
    Terminal,
}

const ALL: [Action; 2] = [Action::NewFolder, Action::Terminal];

impl Action {
    fn title(self) -> &'static str {
        match self {
            Action::NewFolder => "New folder",
            Action::Terminal => "Open terminal here",
        }
    }

    fn tip(self) -> &'static str {
        match self {
            Action::NewFolder => "Make a new folder here.",
            Action::Terminal => "Start an SSH session in this folder.",
        }
    }

    fn id(self) -> GUID {
        match self {
            Action::NewFolder => GUID::from_u128(0x6b0f3c52_8d1e_4a57_9c64_21f7be0a9d13),
            Action::Terminal => GUID::from_u128(0xd2a94e07_53bb_4f0c_b1d8_7e6c3f58a240),
        }
    }
}

#[implement(IExplorerCommandProvider)]
pub struct Buttons {
    folder: Arc<Shared>,
    _module: ModuleRef,
}

impl Buttons {
    pub fn new(folder: Arc<Shared>) -> Self {
        Buttons { folder, _module: ModuleRef::new() }
    }
}

impl IExplorerCommandProvider_Impl for Buttons_Impl {
    fn GetCommands(&self, _: Ref<IUnknown>, iid: *const GUID, out: *mut *mut c_void) -> Result<()> {
        guard("GetCommands", || {
            let all: IEnumExplorerCommand = List::new(Arc::clone(&self.folder), 0).into();
            give(&all, iid, out)
        })
    }

    fn GetCommand(&self, id: *const GUID, iid: *const GUID, out: *mut *mut c_void) -> Result<()> {
        guard("GetCommand", || {
            let id = unsafe { id.as_ref() }.ok_or(E_POINTER)?;
            let action = ALL.into_iter().find(|a| a.id() == *id).ok_or(E_NOTIMPL)?;
            give(&Button::make(action, &self.folder), iid, out)
        })
    }
}

fn give(object: &impl Interface, iid: *const GUID, out: *mut *mut c_void) -> Result<()> {
    if iid.is_null() || out.is_null() {
        return Err(E_POINTER.into());
    }
    unsafe {
        *out = std::ptr::null_mut();
        object.query(iid, out).ok()
    }
}

#[implement(IEnumExplorerCommand)]
struct List {
    folder: Arc<Shared>,
    next: Mutex<usize>,
    _module: ModuleRef,
}

impl List {
    fn new(folder: Arc<Shared>, next: usize) -> Self {
        List { folder, next: Mutex::new(next), _module: ModuleRef::new() }
    }

    fn position(&self) -> MutexGuard<'_, usize> {
        self.next.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl IEnumExplorerCommand_Impl for List_Impl {
    fn Next(&self, count: u32, out: *mut Option<IExplorerCommand>, fetched: *mut u32) -> HRESULT {
        if out.is_null() || (fetched.is_null() && count != 1) {
            return E_POINTER;
        }
        let mut next = self.position();
        let mut done = 0;
        while done < count {
            let Some(&action) = ALL.get(*next) else { break };
            // `write`, because what is there is not a value yet.
            unsafe { out.add(done as usize).write(Some(Button::make(action, &self.folder))) };
            *next += 1;
            done += 1;
        }
        if !fetched.is_null() {
            unsafe { *fetched = done };
        }
        if done == count { S_OK } else { S_FALSE }
    }

    fn Skip(&self, count: u32) -> Result<()> {
        let mut next = self.position();
        *next = next.saturating_add(count as usize).min(ALL.len());
        Ok(())
    }

    fn Reset(&self) -> Result<()> {
        *self.position() = 0;
        Ok(())
    }

    fn Clone(&self) -> Result<IEnumExplorerCommand> {
        Ok(List::new(Arc::clone(&self.folder), *self.position()).into())
    }
}

#[implement(IExplorerCommand)]
struct Button {
    action: Action,
    folder: Arc<Shared>,
    _module: ModuleRef,
}

impl Button {
    fn make(action: Action, folder: &Arc<Shared>) -> IExplorerCommand {
        Button { action, folder: Arc::clone(folder), _module: ModuleRef::new() }.into()
    }
}

impl IExplorerCommand_Impl for Button_Impl {
    fn GetTitle(&self, _: Ref<IShellItemArray>) -> Result<PWSTR> {
        unsafe { SHStrDupW(&HSTRING::from(self.action.title())) }
    }

    fn GetIcon(&self, _: Ref<IShellItemArray>) -> Result<PWSTR> {
        Err(E_NOTIMPL.into())
    }

    fn GetToolTip(&self, _: Ref<IShellItemArray>) -> Result<PWSTR> {
        unsafe { SHStrDupW(&HSTRING::from(self.action.tip())) }
    }

    fn GetCanonicalName(&self) -> Result<GUID> {
        Ok(self.action.id())
    }

    fn GetState(&self, _: Ref<IShellItemArray>, _: BOOL) -> Result<u32> {
        Ok(ECS_ENABLED.0 as u32)
    }

    fn Invoke(&self, _: Ref<IShellItemArray>, _: Ref<IBindCtx>) -> Result<()> {
        guard("button", || {
            match self.action {
                Action::NewFolder => view::new_folder(Arc::clone(&self.folder)),
                Action::Terminal => menu::start(Op::Terminal, self.folder.address.clone(), None),
            }
            Ok(())
        })
    }

    fn GetFlags(&self) -> Result<u32> {
        Ok(ECF_DEFAULT.0 as u32)
    }

    fn EnumSubCommands(&self) -> Result<IEnumExplorerCommand> {
        Err(E_NOTIMPL.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pidl::Pidl;
    use windows::Win32::System::Com::CoTaskMemFree;

    /// Asks for the buttons the way Explorer does.
    #[test]
    fn both_buttons_are_offered() {
        let address = crate::url::parse("ssh://h/buttons").unwrap();
        let pidl = Pidl::build(&[crate::item::Item::Conn(address.conn.clone())], None).unwrap();
        let folder = Arc::new(Shared { address, pidl, status: Default::default() });
        let provider: IExplorerCommandProvider = Buttons::new(folder).into();
        unsafe {
            let all: IEnumExplorerCommand = provider.GetCommands(None).unwrap();
            let mut found = [const { None }; 3];
            let mut count = 0;
            assert_eq!(all.Next(&mut found, Some(&mut count)), S_FALSE);
            assert_eq!(count, 2);
            for (button, action) in found.iter().flatten().zip(ALL) {
                let title = button.GetTitle(None).unwrap();
                assert_eq!(title.to_string().unwrap(), action.title());
                CoTaskMemFree(Some(title.0.cast()));
                let same: IExplorerCommand = provider.GetCommand(&action.id()).unwrap();
                assert_eq!(same.GetCanonicalName().unwrap(), action.id());
                assert_eq!(button.GetState(None, false).unwrap(), 0);
            }
        }
    }
}
