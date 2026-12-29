//! How Explorer's own "New" menu makes a folder or an empty file here.

use std::ffi::c_void;
use std::sync::Arc;

use windows::Win32::Foundation::{E_NOTIMPL, E_POINTER, ERROR_CANCELLED, FILETIME};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
use windows::Win32::UI::Shell::{
    IEnumResources, IShellItem, IShellItemResources, IShellItemResources_Impl, ITransferAdviseSink, ITransferDestination, ITransferDestination_Impl,
    SHCreateItemFromIDList, SHELL_ITEM_RESOURCE,
};
use windows_core::{GUID, Interface, PCWSTR, PWSTR, Ref, Result, implement};

use crate::item::{Entry, Item, Kind};
use crate::pidl::Pidl;
use crate::view::Shared;
use crate::wire::{Answer, Op};
use crate::{ModuleRef, client, guard, log};

#[implement(ITransferDestination)]
pub struct Destination {
    folder: Arc<Shared>,
    _module: ModuleRef,
}

impl Destination {
    pub fn new(folder: Arc<Shared>) -> Self {
        Destination { folder, _module: ModuleRef::new() }
    }
}

impl ITransferDestination_Impl for Destination_Impl {
    // Progress is shown by the helper.
    fn Advise(&self, _: Ref<ITransferAdviseSink>) -> Result<u32> {
        Ok(1)
    }

    fn Unadvise(&self, _: u32) -> Result<()> {
        Ok(())
    }

    fn CreateItem(
        &self,
        name: &PCWSTR,
        attributes: u32,
        _: u64,
        _: u32,
        iid: *const GUID,
        out: *mut *mut c_void,
        resources_iid: *const GUID,
        resources: *mut *mut c_void,
    ) -> Result<()> {
        guard("CreateItem", || {
            if iid.is_null() || out.is_null() {
                return Err(E_POINTER.into());
            }
            unsafe { *out = std::ptr::null_mut() };
            if !resources.is_null() {
                unsafe { *resources = std::ptr::null_mut() };
            }
            let name = unsafe { name.to_string() }?;
            let is_folder = attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
            client::allow_foreground();
            let made = client::act(Op::Create { name, is_folder }, &self.folder.address);
            let name = match made {
                Ok(Answer::Name(name)) => name,
                Ok(_) => return Err(E_NOTIMPL.into()),
                Err(reason) => {
                    // The helper has told the person why.
                    log(&format!("creating failed: {reason}"));
                    return Err(ERROR_CANCELLED.to_hresult().into());
                }
            };
            let kind = if is_folder { Kind::Dir } else { Kind::File };
            let entry = Entry { kind, ..Entry::unknown(name) };
            let item = Pidl::build(&[Item::Entry(entry)], None)?;
            let full = unsafe { self.folder.pidl.join(item.as_ptr())? };
            let item: IShellItem = unsafe { SHCreateItemFromIDList(full.as_ptr())? };
            unsafe { item.query(iid, out).ok()? };
            if !resources.is_null() && !resources_iid.is_null() {
                // Explorer takes this for granted, and crashes without it.
                let object: IShellItemResources = Resources { attributes }.into();
                unsafe { object.query(resources_iid, resources).ok()? };
            }
            Ok(())
        })
    }
}

/// The contents of a new item. It is empty and complete, so there is nothing to do.
#[implement(IShellItemResources)]
struct Resources {
    attributes: u32,
}

impl IShellItemResources_Impl for Resources_Impl {
    fn GetAttributes(&self) -> Result<u32> {
        Ok(self.attributes)
    }

    fn GetSize(&self) -> Result<u64> {
        Ok(0)
    }

    fn GetTimes(&self, _: *mut FILETIME, _: *mut FILETIME, _: *mut FILETIME) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn SetTimes(&self, _: *const FILETIME, _: *const FILETIME, _: *const FILETIME) -> Result<()> {
        Ok(())
    }

    fn GetResourceDescription(&self, _: *const SHELL_ITEM_RESOURCE) -> Result<PWSTR> {
        Err(E_NOTIMPL.into())
    }

    fn EnumResources(&self) -> Result<IEnumResources> {
        Err(E_NOTIMPL.into())
    }

    fn SupportsResource(&self, _: *const SHELL_ITEM_RESOURCE) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn OpenResource(&self, _: *const SHELL_ITEM_RESOURCE, _: *const GUID, _: *mut *mut c_void) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn CreateResource(&self, _: *const SHELL_ITEM_RESOURCE, _: *const GUID, _: *mut *mut c_void) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn MarkForDelete(&self) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
}
