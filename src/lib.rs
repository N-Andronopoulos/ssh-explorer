//! Explorer plugin that shows `ssh://` addresses as native folders.

mod buttons;
mod copy;
mod drop;
mod enumerate;
mod folder;
mod icon;
pub mod item;
pub mod local;
pub mod opened;
mod menu;
mod pidl;
mod client;
pub mod sftp;
pub mod url;
mod transfer;
mod view;
pub mod wire;

pub use folder::long_time;
pub use icon::type_name;

use std::ffi::c_void;
use std::io::Write;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicIsize, AtomicUsize, Ordering};

use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_POINTER, E_UNEXPECTED, HINSTANCE, HMODULE,
    S_FALSE, S_OK,
};
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::SystemServices::DLL_PROCESS_ATTACH;
use windows::Win32::UI::Shell::IShellFolder2;
use windows_core::{BOOL, GUID, HRESULT, IUnknown, Interface, Ref, Result, implement};

/// Must match $clsid in scripts/install.ps1 and scripts/uninstall.ps1.
pub const CLSID_SSH_FOLDER: GUID = GUID::from_u128(0xfc9012a9_aaf8_4a58_bd85_e5e9e4662b98);

static MODULE: AtomicIsize = AtomicIsize::new(0);
static OBJECTS: AtomicUsize = AtomicUsize::new(0);

/// Keeps the DLL loaded for as long as an object from it exists.
pub struct ModuleRef;

impl ModuleRef {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        OBJECTS.fetch_add(1, Ordering::SeqCst);
        ModuleRef
    }
}

impl Drop for ModuleRef {
    fn drop(&mut self) {
        OBJECTS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Runs one COM entry point. A panic becomes an error instead of ending Explorer.
pub fn guard<T>(name: &str, f: impl FnOnce() -> Result<T>) -> Result<T> {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| {
        log(&format!("panic in {name}"));
        Err(E_UNEXPECTED.into())
    })
}

/// The folder this DLL was loaded from. Each installed version has its own.
pub fn install_dir() -> Option<std::path::PathBuf> {
    let mut path = [0u16; 1024];
    let module = HMODULE(MODULE.load(Ordering::SeqCst) as *mut c_void);
    let len = unsafe { GetModuleFileNameW(Some(module), &mut path) } as usize;
    if len == 0 || len >= path.len() {
        return None;
    }
    let dll = std::path::PathBuf::from(String::from_utf16_lossy(&path[..len]));
    dll.parent().map(Into::into)
}

/// Appends to `debug.log` in the folder above, only if that file already exists.
pub fn log(message: &str) {
    let Some(file) = install_dir().and_then(|d| Some(d.parent()?.join("debug.log"))) else {
        return;
    };
    if let Ok(mut file) = std::fs::OpenOptions::new().append(true).open(file) {
        let _ = file.write_all(format!("[{}] {message}\n", std::process::id()).as_bytes());
    }
}

#[implement(IClassFactory)]
struct Factory(ModuleRef);

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<IUnknown>,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> Result<()> {
        guard("CreateInstance", || {
            if out.is_null() || iid.is_null() {
                return Err(E_POINTER.into());
            }
            unsafe { *out = std::ptr::null_mut() };
            if outer.is_some() {
                return Err(CLASS_E_NOAGGREGATION.into());
            }
            let folder: IShellFolder2 = folder::Folder::root().into();
            unsafe { folder.query(iid, out).ok() }
        })
    }

    fn LockServer(&self, lock: BOOL) -> Result<()> {
        if lock.as_bool() {
            OBJECTS.fetch_add(1, Ordering::SeqCst);
        } else {
            OBJECTS.fetch_sub(1, Ordering::SeqCst);
        }
        Ok(())
    }
}

#[unsafe(no_mangle)]
extern "system" fn DllMain(module: HINSTANCE, reason: u32, _: *mut c_void) -> BOOL {
    if reason == DLL_PROCESS_ATTACH {
        MODULE.store(module.0 as isize, Ordering::SeqCst);
    }
    true.into()
}

#[unsafe(no_mangle)]
unsafe extern "system" fn DllGetClassObject(
    clsid: *const GUID,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let result = guard("DllGetClassObject", || {
        if clsid.is_null() || iid.is_null() || out.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *out = std::ptr::null_mut();
            if *clsid != CLSID_SSH_FOLDER {
                return Err(CLASS_E_CLASSNOTAVAILABLE.into());
            }
            let factory: IClassFactory = Factory(ModuleRef::new()).into();
            factory.query(iid, out).ok()
        }
    });
    match result {
        Ok(()) => S_OK,
        Err(e) => e.code(),
    }
}

#[unsafe(no_mangle)]
extern "system" fn DllCanUnloadNow() -> HRESULT {
    if OBJECTS.load(Ordering::SeqCst) == 0 { S_OK } else { S_FALSE }
}
