//! Works with Explorer's own folder view: lists in the background, and moves to the parent
//! folder when an address turns out to name a file. Also gets Explorer to show our buttons.

use std::cell::RefCell;
use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread::ThreadId;

use windows::Win32::Foundation::{E_FAIL, E_NOTIMPL, HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{CoTaskMemFree, IServiceProvider};
use windows::Win32::System::Ole::{IObjectWithSite, IObjectWithSite_Impl};
use windows::Win32::UI::Shell::{
    IFolderView, ILIsEqual, IPersistFolder2, IShellBrowser, IShellFolderViewCB,
    IShellFolderViewCB_Impl, ITravelLogStg, SBSP_ABSOLUTE, SBSP_REDIRECT, SBSP_SAMEBROWSER, SFVM_BACKGROUNDENUM,
    SFVM_GETNOTIFY, SFVM_MESSAGE_ID, SHCNE_CREATE, SHCNE_MKDIR, SHCNE_RENAMEFOLDER, SHCNE_RENAMEITEM,
    SHCNE_UPDATEDIR, SHCNF_IDLIST, SHChangeNotify, SVGIO_ALLVIEW, SVSI_EDIT, SVSI_DESELECTOTHERS, SVSI_ENSUREVISIBLE, SVSI_FOCUSED, SVSI_SELECT,
    TLEF_RELATIVE_BACK, TLEF_RELATIVE_FORE,
};
use windows::Win32::UI::WindowsAndMessaging::{GA_ROOT, GetAncestor, GetClassNameW, KillTimer, SetTimer};
use windows_core::{GUID, IUnknown, Interface, Ref, Result, implement};

use crate::client;
use crate::folder::last_item;
use crate::item::{Entry, Item, Kind};
use crate::pidl::Pidl;
use crate::url::Address;
use crate::wire::{Answer, Op};
use crate::{ModuleRef, guard, log};

pub const PENDING: u8 = 0;
pub const IS_FOLDER: u8 = 1;
pub const IS_FILE: u8 = 2;
pub const FAILED: u8 = 3;

/// How listing an address turned out, one of the constants above.
///
/// Explorer shows a view through one folder object and lists it through another, so every
/// object for the same address shares this.
pub fn status_of(address: &Address) -> Arc<AtomicU8> {
    static ALL: Mutex<Vec<(Address, Weak<AtomicU8>)>> = Mutex::new(Vec::new());
    let mut all = ALL.lock().unwrap_or_else(|e| e.into_inner());
    all.retain(|(_, status)| status.strong_count() > 0);
    if let Some(status) = all.iter().find(|(a, _)| a == address).and_then(|(_, s)| s.upgrade()) {
        return status;
    }
    let status = Arc::new(AtomicU8::new(PENDING));
    all.push((address.clone(), Arc::downgrade(&status)));
    status
}

/// What a folder and its view callback both need to know.
pub struct Shared {
    pub address: Address,
    pub pidl: Pidl,
    pub status: Arc<AtomicU8>,
}

/// Tells every window showing this folder to list it again.
pub fn refresh(folder: &Pidl) {
    let at = Some(folder.as_ptr().cast());
    unsafe { SHChangeNotify(SHCNE_UPDATEDIR, SHCNF_IDLIST, at, None) };
}

/// A new folder on its way, to be selected for naming once it shows up.
struct Naming {
    timer: usize,
    ticks_left: u32,
    folder: Arc<Shared>,
    /// Filled in by another thread; the inner `None` means it failed.
    name: Arc<Mutex<Option<Option<String>>>>,
    _module: ModuleRef,
}

/// Creates a folder and starts renaming it, as Explorer does. Call on the window's thread.
pub fn new_folder(folder: Arc<Shared>) {
    let name = Arc::new(Mutex::new(None));
    let timer = unsafe { SetTimer(None, 0, TICK_MS, Some(naming_tick)) };
    if timer != 0 {
        let naming = Naming {
            timer,
            ticks_left: 40,
            folder: Arc::clone(&folder),
            name: Arc::clone(&name),
            _module: ModuleRef::new(),
        };
        NAMING.with(|n| n.borrow_mut().push(naming));
    }
    let module = ModuleRef::new();
    client::allow_foreground();
    std::thread::spawn(move || {
        let _module = module;
        let op = Op::Create { name: "New folder".into(), is_folder: true };
        let made = match client::act(op, &folder.address) {
            Ok(Answer::Name(name)) => Some(name),
            Ok(_) => None,
            Err(reason) => {
                log(&format!("new folder failed: {reason}"));
                None
            }
        };
        if let Some(name) = &made {
            let entry = Entry { kind: Kind::Dir, ..Entry::unknown(name.clone()) };
            let item = Pidl::build(&[Item::Entry(entry)], None);
            if let Ok(pidl) = item.and_then(|i| unsafe { folder.pidl.join(i.as_ptr()) }) {
                let at = Some(pidl.as_ptr().cast());
                unsafe { SHChangeNotify(SHCNE_MKDIR, SHCNF_IDLIST, at, None) };
            }
        }
        *name.lock().unwrap_or_else(|e| e.into_inner()) = Some(made);
    });
}

unsafe extern "system" fn naming_tick(_: HWND, _: u32, timer: usize, _: u32) {
    let current = NAMING.with(|n| {
        let mut all = n.borrow_mut();
        let naming = all.iter_mut().find(|n| n.timer == timer)?;
        let name = naming.name.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if name.is_some() {
            naming.ticks_left = naming.ticks_left.saturating_sub(1);
        }
        Some((name, naming.ticks_left, Arc::clone(&naming.folder)))
    });
    let done = match current {
        None | Some((Some(None), ..)) => true,
        Some((None, ..)) => false,
        Some((Some(Some(name)), ticks_left, folder)) => {
            let edited = guard("naming", || edit_name(&folder, &name)).unwrap_or(false);
            edited || ticks_left == 0
        }
    };
    if done {
        let _ = unsafe { KillTimer(None, timer) };
        let old = NAMING.with(|n| {
            let mut all = n.borrow_mut();
            let i = all.iter().position(|n| n.timer == timer)?;
            Some(all.swap_remove(i))
        });
        drop(old);
    }
}

/// False while the item is not in the window yet.
fn edit_name(folder: &Shared, name: &str) -> Result<bool> {
    let sites = SITES.with(|s| s.borrow().iter().map(|(_, site)| site.clone()).collect::<Vec<_>>());
    for site in sites {
        let Ok(services) = site.cast::<IServiceProvider>() else { continue };
        let browser: IShellBrowser = match unsafe { services.QueryService(&IShellBrowser::IID) } {
            Ok(browser) => browser,
            Err(_) => continue,
        };
        if !is_showing(&browser, &folder.pidl) {
            continue;
        }
        let item = Pidl::build(&[Item::Entry(Entry::unknown(name.to_owned()))], None)?;
        unsafe {
            let view = browser.QueryActiveShellView()?;
            if !has_item(&view.cast()?, name)? {
                return Ok(false);
            }
            let flags = SVSI_EDIT.0 | SVSI_DESELECTOTHERS.0 | SVSI_ENSUREVISIBLE.0 | SVSI_FOCUSED.0;
            view.SelectItem(item.as_ptr(), flags as u32)?;
        }
        return Ok(true);
    }
    Ok(false)
}

const TICK_MS: u32 = 150;
/// How long to wait for Explorer to show the view once its listing is known.
const TICKS_AFTER_LISTING: u32 = 40;

/// Follows one view until its listing is known and Explorer is showing it. No single message
/// marks that moment, so a timer on the window's own thread looks for it.
struct Watch {
    timer: usize,
    ticks_left: u32,
    site: IUnknown,
    shared: Arc<Shared>,
    _module: ModuleRef,
}

thread_local! {
    static NAMING: RefCell<Vec<Naming>> = const { RefCell::new(Vec::new()) };
    /// Every open view on this thread, by the address of its callback.
    static SITES: RefCell<Vec<(usize, IUnknown)>> = const { RefCell::new(Vec::new()) };
    static WATCHES: RefCell<Vec<Watch>> = const { RefCell::new(Vec::new()) };
    /// Tabs on this thread that have shown one of our folders.
    static TABS: RefCell<HashSet<usize>> = RefCell::default();
    /// File to select once its folder is showing on this thread.
    static SELECT: RefCell<Option<Address>> = const { RefCell::new(None) };
}

fn start_watch(site: IUnknown, shared: Arc<Shared>) -> usize {
    let timer = unsafe { SetTimer(None, 0, TICK_MS, Some(tick)) };
    if timer != 0 {
        let ticks_left = TICKS_AFTER_LISTING;
        let watch = Watch { timer, ticks_left, site, shared, _module: ModuleRef::new() };
        WATCHES.with(|w| w.borrow_mut().push(watch));
    }
    timer
}

fn stop_watch(timer: usize) {
    let stopped = WATCHES.with(|w| {
        let mut watches = w.borrow_mut();
        let i = watches.iter().position(|w| w.timer == timer)?;
        Some(watches.swap_remove(i))
    });
    if stopped.is_some() {
        let _ = unsafe { KillTimer(None, timer) };
    }
}

unsafe extern "system" fn tick(_: HWND, _: u32, timer: usize, _: u32) {
    let current = WATCHES.with(|w| {
        let mut watches = w.borrow_mut();
        let watch = watches.iter_mut().find(|w| w.timer == timer)?;
        let status = watch.shared.status.load(Ordering::SeqCst);
        if matches!(status, IS_FILE | IS_FOLDER) {
            watch.ticks_left = watch.ticks_left.saturating_sub(1);
        }
        Some((status, watch.ticks_left, watch.site.clone(), Arc::clone(&watch.shared)))
    });
    let Some((status, ticks_left, site, shared)) = current else {
        let _ = unsafe { KillTimer(None, timer) };
        return;
    };
    let done = match status {
        IS_FILE | IS_FOLDER => guard("view tick", || settle(&site, &shared, status == IS_FILE))
            .unwrap_or_else(|e| {
                log(&format!("following a view: {e}"));
                true
            }),
        // Not listed yet, or that failed. Refreshing the window may still succeed.
        _ => false,
    };
    if done || ticks_left == 0 {
        stop_watch(timer);
    }
}

/// Finishes the work for a listed view. False means its window is not showing it yet.
fn settle(site: &IUnknown, shared: &Shared, is_file: bool) -> Result<bool> {
    let wanted = SELECT.with(|s| s.borrow().clone());
    let selects_here = !is_file
        && wanted.as_ref().is_some_and(|file| {
            file.conn == shared.address.conn
                && file.parts.split_last().is_some_and(|(_, folder)| folder == shared.address.parts)
        });
    let services: IServiceProvider = site.cast()?;
    // SID_SShellBrowser is defined as the interface's own ID.
    let browser: IShellBrowser = unsafe { services.QueryService(&IShellBrowser::IID)? };
    // The person may have moved on, so act only while this very folder is in front.
    if !is_showing(&browser, &shared.pidl) {
        return Ok(false);
    }
    let is_first = is_first_in_tab(&services, &browser);
    if is_file {
        let parent = shared.pidl.parent()?;
        SELECT.with(|s| *s.borrow_mut() = Some(shared.address.clone()));
        log("address is a file; moving to its folder");
        let flags = SBSP_SAMEBROWSER | SBSP_ABSOLUTE | SBSP_REDIRECT;
        unsafe { browser.BrowseObject(parent.as_ptr(), flags) }
            .inspect_err(|_| SELECT.with(|s| drop(s.borrow_mut().take())))?;
        return Ok(true);
    }
    if is_first {
        log("first folder in this tab; opening it again for its buttons");
        let flags = SBSP_SAMEBROWSER | SBSP_ABSOLUTE | SBSP_REDIRECT;
        unsafe { browser.BrowseObject(shared.pidl.as_ptr(), flags)? };
        return Ok(true);
    }
    if !selects_here {
        return Ok(true);
    }
    SELECT.with(|s| drop(s.borrow_mut().take()));
    if let Some(name) = wanted.and_then(|mut file| file.parts.pop()) {
        let item = Pidl::build(&[Item::Entry(Entry::unknown(name))], None)?;
        let flags = SVSI_SELECT.0 | SVSI_DESELECTOTHERS.0 | SVSI_ENSUREVISIBLE.0 | SVSI_FOCUSED.0;
        unsafe { browser.QueryActiveShellView()?.SelectItem(item.as_ptr(), flags as u32)? };
    }
    Ok(true)
}

/// Explorer leaves out the bar with our buttons until a tab moves for the first time, also for
/// ordinary folders. True once for a tab that has not moved yet.
fn is_first_in_tab(services: &IServiceProvider, browser: &IShellBrowser) -> bool {
    let check = || -> Result<bool> {
        unsafe {
            let tab = browser.GetWindow()?;
            let mut class = [0; 32];
            let len = GetClassNameW(GetAncestor(tab, GA_ROOT), &mut class);
            // Other programs show folders too, in their dialogs.
            if String::from_utf16_lossy(&class[..len as usize]) != "CabinetWClass" {
                return Ok(false);
            }
            // Our own move leaves no history, so it has to be remembered.
            let is_new = TABS.with(|t| t.borrow_mut().insert(tab.0 as usize));
            // The interface's own ID also names the service.
            let history: ITravelLogStg = services.QueryService(&ITravelLogStg::IID)?;
            let moves = history.GetCount(TLEF_RELATIVE_BACK)? + history.GetCount(TLEF_RELATIVE_FORE)?;
            Ok(is_new && moves == 0)
        }
    };
    check().unwrap_or(false)
}

/// Asking for the item's position would be shorter, but not every layout answers that.
fn has_item(view: &IFolderView, name: &str) -> Result<bool> {
    for i in 0..unsafe { view.ItemCount(SVGIO_ALLVIEW)? } {
        let pidl = unsafe { view.Item(i)? };
        let item = unsafe { last_item(pidl) };
        unsafe { CoTaskMemFree(Some(pidl as *const c_void)) };
        if matches!(item, Ok(Item::Entry(entry)) if entry.name == name) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_showing(browser: &IShellBrowser, pidl: &Pidl) -> bool {
    let showing = || -> Result<bool> {
        unsafe {
            let view: IFolderView = browser.QueryActiveShellView()?.cast()?;
            let folder: IPersistFolder2 = view.GetFolder()?;
            let current = folder.GetCurFolder()?;
            let same = !current.is_null() && ILIsEqual(current, pidl.as_ptr()).as_bool();
            CoTaskMemFree(Some(current as *const c_void));
            Ok(same)
        }
    };
    showing().unwrap_or(false)
}

/// The view hosting us, usable only on the thread that supplied it.
struct Site {
    object: IUnknown,
    thread: ThreadId,
    watch: usize,
}

// Views and their callbacks live on one window thread; `GetSite` checks that.
unsafe impl Send for Site {}

#[implement(IShellFolderViewCB, IObjectWithSite)]
pub struct ViewCallback {
    /// `None` for the plugin's own root, which has nothing to list.
    shared: Option<Arc<Shared>>,
    site: Mutex<Option<Site>>,
    _module: ModuleRef,
}

impl ViewCallback {
    pub fn new(shared: Option<Arc<Shared>>) -> Self {
        ViewCallback { shared, site: Mutex::new(None), _module: ModuleRef::new() }
    }

    fn site(&self) -> MutexGuard<'_, Option<Site>> {
        self.site.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl IShellFolderViewCB_Impl for ViewCallback_Impl {
    fn MessageSFVCB(&self, message: &SFVM_MESSAGE_ID, wparam: WPARAM, lparam: LPARAM) -> Result<()> {
        match *message {
            // Which folder to watch for changes, and which changes.
            SFVM_GETNOTIFY => {
                let folder = self.shared.as_ref().ok_or(E_NOTIMPL)?;
                let events = SHCNE_UPDATEDIR.0 | SHCNE_CREATE.0 | SHCNE_MKDIR.0 | SHCNE_RENAMEITEM.0 | SHCNE_RENAMEFOLDER.0;
                unsafe {
                    let (to, about) = (wparam.0 as *mut *const c_void, lparam.0 as *mut i32);
                    if to.is_null() || about.is_null() {
                        return Err(E_NOTIMPL.into());
                    }
                    *to = folder.pidl.as_ptr().cast();
                    *about = events as i32;
                }
                Ok(())
            }
            // Success tells the view to list on a background thread.
            SFVM_BACKGROUNDENUM => Ok(()),
            _ => Err(E_NOTIMPL.into()),
        }
    }
}

impl IObjectWithSite_Impl for ViewCallback_Impl {
    fn SetSite(&self, site: Ref<IUnknown>) -> Result<()> {
        guard("SetSite", || {
            let key = std::ptr::from_ref::<ViewCallback>(self) as usize;
            let old_site = SITES.with(|s| {
                let mut sites = s.borrow_mut();
                let old = sites.iter().position(|(k, _)| *k == key).map(|i| sites.swap_remove(i));
                sites.extend(site.cloned().map(|site| (key, site)));
                old
            });
            drop(old_site);
            let new = site.cloned().map(|object| {
                let watch = match &self.shared {
                    Some(shared) => start_watch(object.clone(), Arc::clone(shared)),
                    None => 0,
                };
                Site { object, thread: std::thread::current().id(), watch }
            });
            // Release the old site only after unlocking: its release may call back in.
            let old = std::mem::replace(&mut *self.site(), new);
            if let Some(old) = old {
                stop_watch(old.watch);
            }
            Ok(())
        })
    }

    fn GetSite(&self, iid: *const GUID, out: *mut *mut c_void) -> Result<()> {
        let object = match &*self.site() {
            Some(site) if site.thread == std::thread::current().id() => site.object.clone(),
            _ => return Err(E_FAIL.into()),
        };
        unsafe { object.query(iid, out).ok() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_is_shared_per_address() {
        let a = crate::url::parse("ssh://h/status-a").unwrap();
        let b = crate::url::parse("ssh://h/status-b").unwrap();
        let first = status_of(&a);
        first.store(IS_FILE, Ordering::SeqCst);
        assert_eq!(status_of(&a).load(Ordering::SeqCst), IS_FILE);
        assert_eq!(status_of(&b).load(Ordering::SeqCst), PENDING);
        drop(first);
        assert_eq!(status_of(&a).load(Ordering::SeqCst), PENDING);
    }
}
