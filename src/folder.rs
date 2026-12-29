//! The shell folder object. One instance is the plugin's root, a server, or a remote folder.

use std::cmp::Ordering as Order;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex, MutexGuard};

use windows::Win32::Foundation::{
    E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_POINTER, ERROR_CANCELLED, ERROR_FILE_NOT_FOUND, FILETIME,
    HWND, LPARAM, PROPERTYKEY, S_OK,
};
use windows::Win32::Storage::EnhancedStorage::{
    PKEY_DateModified, PKEY_ItemNameDisplay, PKEY_ItemTypeText, PKEY_Size,
};
use windows::Win32::System::Com::{
    IBindCtx, IDataObject, IMalloc, IPersist_Impl,
};
use windows::Win32::System::Ole::IDropTarget;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CLASSES_ROOT, KEY_READ, RegCloseKey, RegOpenKeyExW,
};
use windows::Win32::System::SystemServices::{
    SFGAO_CANCOPY, SFGAO_CANDELETE, SFGAO_CANMOVE, SFGAO_CANRENAME, SFGAO_DROPTARGET, SFGAO_FOLDER,
    SFGAO_HASPROPSHEET, SFGAO_STORAGE, SFGAO_GHOSTED, SFGAO_HIDDEN};
use windows::Win32::System::Variant::{VARIANT, VT_DATE};
use windows::Win32::UI::Controls::{LVCFMT_LEFT, LVCFMT_RIGHT};
use windows::Win32::UI::Shell::Common::{
    ITEMIDLIST, SHCOLSTATE, SHCOLSTATE_ONBYDEFAULT, SHCOLSTATE_TYPE_DATE, SHCOLSTATE_TYPE_INT,
    SHCOLSTATE_TYPE_STR, SHELLDETAILS, STRRET, STRRET_WSTR,
};
use windows::Win32::UI::Shell::{
    ASSOCCLASS_FOLDER, ASSOCIATIONELEMENT, AssocCreateForClasses, DEFCONTEXTMENU, ITransferDestination, IContextMenu, IContextMenuCB,
    IDefaultExtractIconInit, IDelegateFolder, IDelegateFolder_Impl, IEnumExtraSearch, IEnumIDList,
    IExplorerCommandProvider, IExtractIconW, IPersistFolder_Impl, IPersistFolder2, IPersistFolder2_Impl,
    IQueryAssociations, IShellFolder, IShellFolder_Impl, IShellFolder2, IShellFolder2_Impl,
    IShellView, SFV_CREATE, SHCONTF_FOLDERS, SHCONTF_INCLUDEHIDDEN, SHCONTF_NONFOLDERS,
    SHCreateDataObject, SHCreateDefaultContextMenu, SHCreateDefaultExtractIcon,
    SHCNE_RENAMEFOLDER, SHCNE_RENAMEITEM, SHCNF_IDLIST, SHChangeNotify, SHCreateShellFolderView, SHFormatDateTimeW, FDTF_LONGDATE, FDTF_LONGTIME, SHGDN_FORADDRESSBAR, SHGDN_FORPARSING,
    SHGDN_INFOLDER, SHGDNF, SHStrDupW, StrFormatKBSizeW,
};
use windows_core::{
    GUID, HRESULT, HSTRING, IUnknownImpl, Interface, OutRef, PCWSTR, Ref, Result,
    implement, w,
};

use crate::buttons::Buttons;
use crate::enumerate::Enumerator;
use crate::item::{Entry, Item, Kind};
use crate::pidl::{self, Pidl};
use crate::client;
use crate::copy::DataObject;
use crate::drop::DropTarget;
use crate::transfer::Destination;
use crate::icon;
use crate::menu::Menu;
use crate::wire::{Listing, Op};
use crate::url::{self, Address};
use crate::view::{self, Shared, ViewCallback};
use crate::{CLSID_SSH_FOLDER, ModuleRef, guard, log};

/// The shell's item allocator.
struct Delegate(IMalloc);

// The shell calls folders from any thread and expects its allocator to follow; `IMalloc` is
// required to be thread-safe.
unsafe impl Send for Delegate {}
unsafe impl Sync for Delegate {}

struct State {
    /// Where the shell placed us; set by `Initialize`.
    pidl: Option<Arc<Pidl>>,
    delegate: Option<Arc<Delegate>>,
}

#[implement(IShellFolder2, IPersistFolder2, IDelegateFolder)]
pub struct Folder {
    /// `None` for the plugin's root, above all servers.
    shared: Option<Arc<Shared>>,
    state: Mutex<State>,
    _module: ModuleRef,
}

impl Folder {
    pub fn root() -> Self {
        Self::new(None)
    }

    fn new(shared: Option<Arc<Shared>>) -> Self {
        Folder {
            shared,
            state: Mutex::new(State { pidl: None, delegate: None }),
            _module: ModuleRef::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn address(&self) -> Option<&Address> {
        self.shared.as_ref().map(|s| &s.address)
    }

    /// Calls `f` with this folder's absolute location, without holding the lock.
    fn with_pidl<T>(&self, f: impl FnOnce(&Pidl) -> Result<T>) -> Result<T> {
        if let Some(shared) = &self.shared {
            return f(&shared.pidl);
        }
        let pidl = self.state().pidl.clone().ok_or(E_FAIL)?;
        f(&pidl)
    }

    /// The address reached by following `items` from here.
    fn resolve(&self, items: &[Item]) -> Result<Address> {
        let mut address = self.address().cloned();
        for item in items {
            match (item, &mut address) {
                (Item::Conn(conn), None) => {
                    address = Some(Address { conn: conn.clone(), parts: Vec::new() });
                }
                (Item::Entry(entry), Some(address)) => address.parts.push(entry.name.clone()),
                _ => return Err(E_INVALIDARG.into()),
            }
        }
        address.ok_or_else(|| E_INVALIDARG.into())
    }

    /// Turns typed text into items without contacting a server.
    fn parse_name(&self, text: &str) -> Result<Vec<Item>> {
        let unknown = |name: String| Item::Entry(Entry::unknown(name));
        let Some(here) = self.address() else {
            let address = url::parse(text).map_err(|e| {
                log(&format!("not a usable address: {e:?}"));
                E_INVALIDARG
            })?;
            let mut items = vec![Item::Conn(address.conn)];
            items.extend(address.parts.into_iter().map(unknown));
            return Ok(items);
        };
        // Explorer also tries plain words such as `cmd` against the current folder. Only claim
        // names already seen here, or every typed word would become a remote folder.
        let mut names = url::parse_path(text).map_err(|_| E_INVALIDARG)?.into_iter();
        let first = names.next().ok_or(E_INVALIDARG)?;
        let first = client::known(here, &first).ok_or_else(|| ERROR_FILE_NOT_FOUND.to_hresult())?;
        let mut items = vec![Item::Entry(first)];
        items.extend(names.map(unknown));
        Ok(items)
    }

    /// Everything about a folder reached from here.
    fn child(&self, pidl: *const ITEMIDLIST) -> Result<Shared> {
        let address = self.resolve(&unsafe { items_of(pidl)? })?;
        Ok(Shared {
            status: view::status_of(&address),
            address,
            pidl: self.with_pidl(|p| unsafe { p.join(pidl) })?,
        })
    }

    fn list(&self, flags: u32) -> Vec<Item> {
        let Some(shared) = &self.shared else { return Vec::new() };
        let has = |flag: i32| flags & flag as u32 != 0;
        match client::list(&shared.address) {
            Ok(Listing::Dir(entries)) => {
                shared.status.store(view::IS_FOLDER, Ordering::SeqCst);
                entries
                    .into_iter()
                    .filter(|e| {
                        has(if e.is_folder() { SHCONTF_FOLDERS.0 } else { SHCONTF_NONFOLDERS.0 })
                            && (has(SHCONTF_INCLUDEHIDDEN.0) || !e.is_hidden())
                    })
                    .map(Item::Entry)
                    .collect()
            }
            Ok(Listing::File) => {
                shared.status.store(view::IS_FILE, Ordering::SeqCst);
                Vec::new()
            }
            // The host has already shown this to the person.
            Err(reason) => {
                shared.status.store(view::FAILED, Ordering::SeqCst);
                log(&format!("listing failed: {reason}"));
                Vec::new()
            }
        }
    }
}

unsafe fn items_of(raw: *const ITEMIDLIST) -> Result<Vec<Item>> {
    unsafe { pidl::read(raw) }.ok_or_else(|| E_INVALIDARG.into())
}

pub unsafe fn last_item(raw: *const ITEMIDLIST) -> Result<Item> {
    unsafe { items_of(raw)? }.pop().ok_or_else(|| E_INVALIDARG.into())
}

fn attributes(item: &Item) -> u32 {
    let mut flags = 0;
    if item.is_folder() {
        flags |= SFGAO_FOLDER.0;
    }
    if let Item::Entry(entry) = item {
        flags |= SFGAO_CANCOPY.0
            | SFGAO_CANMOVE.0
            | SFGAO_CANRENAME.0
            | SFGAO_CANDELETE.0
            | SFGAO_HASPROPSHEET.0;
        if entry.is_folder() {
            // STORAGE is what turns on Explorer's "New" menu.
            flags |= SFGAO_DROPTARGET.0 | SFGAO_STORAGE.0;
        }
        if entry.is_hidden() {
            flags |= SFGAO_HIDDEN.0 | SFGAO_GHOSTED.0;
        }
    }
    flags
}

// Columns

#[derive(Clone, Copy, PartialEq)]
enum Column {
    Name,
    Modified,
    Type,
    Size,
}

const COLUMNS: [Column; 4] = [Column::Name, Column::Modified, Column::Type, Column::Size];

impl Column {
    fn get(index: u32) -> Result<Self> {
        COLUMNS.get(index as usize).copied().ok_or_else(|| E_FAIL.into())
    }

    fn key(self) -> PROPERTYKEY {
        match self {
            Column::Name => PKEY_ItemNameDisplay,
            Column::Modified => PKEY_DateModified,
            Column::Type => PKEY_ItemTypeText,
            Column::Size => PKEY_Size,
        }
    }

    fn title(self) -> &'static str {
        match self {
            Column::Name => "Name",
            Column::Modified => "Date modified",
            Column::Type => "Type",
            Column::Size => "Size",
        }
    }

    fn width(self) -> i32 {
        match self {
            Column::Name => 40,
            Column::Modified | Column::Type => 20,
            Column::Size => 12,
        }
    }

    fn text(self, item: &Item) -> String {
        match (self, item) {
            (Column::Name, _) => name_of(item),
            (Column::Type, _) => type_of(item),
            (Column::Modified, Item::Entry(e)) if e.mtime != 0 => format_time(e.mtime),
            (Column::Size, Item::Entry(e)) if !e.is_folder() => format_size(e.size),
            _ => String::new(),
        }
    }

    fn compare(self, a: &Item, b: &Item) -> Order {
        match (self, a, b) {
            (Column::Modified, Item::Entry(a), Item::Entry(b)) => a.mtime.cmp(&b.mtime),
            (Column::Size, Item::Entry(a), Item::Entry(b)) => a.size.cmp(&b.size),
            (Column::Type, _, _) => type_of(a).cmp(&type_of(b)),
            _ => Order::Equal,
        }
    }
}

fn name_of(item: &Item) -> String {
    match item {
        Item::Conn(conn) => url::authority(conn),
        Item::Entry(entry) => entry.name.clone(),
    }
}

fn type_of(item: &Item) -> String {
    match item {
        Item::Conn(_) => "SSH server".into(),
        Item::Entry(entry) if entry.is_folder() => "File folder".into(),
        Item::Entry(entry) => icon::type_name(&entry.name),
    }
}

fn format_size(size: u64) -> String {
    let mut buffer = [0u16; 64];
    unsafe { StrFormatKBSizeW(size.min(i64::MAX as u64) as i64, &mut buffer) };
    from_wide(&buffer)
}

pub fn format_time(unix: i64) -> String {
    time_text(unix, None)
}

/// With the day of the week and seconds, as in Properties.
pub fn long_time(unix: i64) -> String {
    time_text(unix, Some(FDTF_LONGDATE | FDTF_LONGTIME))
}

fn time_text(unix: i64, flags: Option<u32>) -> String {
    const EPOCH_GAP: i64 = 11_644_473_600; // seconds from 1601 to 1970
    let ticks = unix.saturating_add(EPOCH_GAP).max(0).saturating_mul(10_000_000) as u64;
    let time = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let mut buffer = [0u16; 128];
    let mut flags = flags;
    unsafe { SHFormatDateTimeW(&time, flags.as_mut().map(|f| &raw mut *f), &mut buffer) };
    from_wide(&buffer)
}

fn from_wide(buffer: &[u16]) -> String {
    let len = buffer.iter().position(|c| *c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..len])
}

fn date_variant(unix: i64) -> VARIANT {
    // Days since 1899-12-30.
    let mut value = VARIANT::from(25_569.0 + unix as f64 / 86_400.0);
    unsafe { (*value.Anonymous.Anonymous).vt = VT_DATE };
    value
}

unsafe fn put_text(out: *mut STRRET, text: &str) -> Result<()> {
    let copy = unsafe { SHStrDupW(&HSTRING::from(text))? };
    unsafe {
        (*out).uType = STRRET_WSTR.0 as u32;
        (*out).Anonymous.pOleStr = copy;
    }
    Ok(())
}

/// SHCIDS_ALLFIELDS: the shell wants to know whether anything about an item has changed.
const ALL_FIELDS: u32 = 0x8000_0000;

/// Tells two states of the same item apart. Items that came from an address have no details.
fn compare_details(a: &[Item], b: &[Item]) -> Order {
    match (a.last(), b.last()) {
        (Some(Item::Entry(a)), Some(Item::Entry(b)))
            if a.kind != Kind::Unknown && b.kind != Kind::Unknown =>
        {
            let details = |e: &Entry| (e.kind == Kind::Dir, e.size, e.mtime);
            details(a).cmp(&details(b))
        }
        _ => Order::Equal,
    }
}

/// Compares two paths item by item. `column` applies to the first item only.
fn compare(a: &[Item], b: &[Item], column: Column) -> Order {
    for (i, (x, y)) in a.iter().zip(b).enumerate() {
        let identity = match (x, y) {
            (Item::Conn(x), Item::Conn(y)) => {
                let key = |c: &url::Conn| (c.host.clone(), c.user.clone(), c.port, c.home);
                key(x).cmp(&key(y))
            }
            (Item::Entry(x), Item::Entry(y)) if x.name == y.name => Order::Equal,
            (Item::Entry(x), Item::Entry(y)) => y
                .is_folder()
                .cmp(&x.is_folder())
                .then_with(|| if i == 0 { column.compare(&a[0], &b[0]) } else { Order::Equal })
                .then_with(|| x.name.to_lowercase().cmp(&y.name.to_lowercase()))
                .then_with(|| x.name.cmp(&y.name)),
            (Item::Conn(_), Item::Entry(_)) => Order::Less,
            (Item::Entry(_), Item::Conn(_)) => Order::Greater,
        };
        if identity != Order::Equal {
            return identity;
        }
    }
    a.len().cmp(&b.len())
}

impl Folder_Impl {
    /// Windows' own menu with our additions. No `items` means the folder's empty space.
    fn menu(
        &self,
        hwnd: HWND,
        items: &[*const ITEMIDLIST],
        entries: Vec<Entry>,
    ) -> Result<IContextMenu> {
        let callback: Option<IContextMenuCB> =
            self.shared.as_ref().map(|shared| Menu::new(Arc::clone(shared), entries).into());
        let this: IShellFolder2 = self.to_interface();
        let folder = this.cast::<IShellFolder>()?;
        // The installer lists extra entries for a folder's empty space here.
        let mut extra = HKEY::default();
        let has_extra = items.is_empty() && {
            let path = HSTRING::from(format!(r"CLSID\{{{CLSID_SSH_FOLDER:?}}}\Background"));
            unsafe { RegOpenKeyExW(HKEY_CLASSES_ROOT, &path, None, KEY_READ, &mut extra) }.is_ok()
        };
        let menu = self.with_pidl(|here| {
            let mut request = DEFCONTEXTMENU {
                hwnd,
                pcmcb: ManuallyDrop::new(callback),
                pidlFolder: here.as_ptr().cast_mut(),
                psf: ManuallyDrop::new(Some(folder)),
                cidl: items.len() as u32,
                apidl: if items.is_empty() { std::ptr::null_mut() } else { items.as_ptr().cast_mut().cast() },
                cKeys: has_extra as u32,
                aKeys: if has_extra { &raw const extra } else { std::ptr::null() },
                ..Default::default()
            };
            let menu = unsafe { SHCreateDefaultContextMenu::<IContextMenu>(&request) };
            unsafe {
                ManuallyDrop::drop(&mut request.psf);
                ManuallyDrop::drop(&mut request.pcmcb);
            }
            menu
        });
        if has_extra {
            let _ = unsafe { RegCloseKey(extra) };
        }
        menu
    }
}

impl IPersist_Impl for Folder_Impl {
    fn GetClassID(&self) -> Result<GUID> {
        Ok(CLSID_SSH_FOLDER)
    }
}

impl IPersistFolder_Impl for Folder_Impl {
    fn Initialize(&self, pidl: *const ITEMIDLIST) -> Result<()> {
        guard("Initialize", || {
            let copy = unsafe { Pidl::copy_of(pidl)? };
            self.state().pidl = Some(Arc::new(copy));
            Ok(())
        })
    }
}

impl IPersistFolder2_Impl for Folder_Impl {
    fn GetCurFolder(&self) -> Result<*mut ITEMIDLIST> {
        guard("GetCurFolder", || {
            self.with_pidl(|p| unsafe { Ok(Pidl::copy_of(p.as_ptr())?.into_raw()) })
        })
    }
}

impl IDelegateFolder_Impl for Folder_Impl {
    fn SetItemAlloc(&self, malloc: Ref<IMalloc>) -> Result<()> {
        let old = std::mem::replace(&mut self.state().delegate, malloc.cloned().map(|m| Arc::new(Delegate(m))));
        drop(old);
        Ok(())
    }
}

impl IShellFolder_Impl for Folder_Impl {
    fn ParseDisplayName(
        &self,
        _: HWND,
        _: Ref<IBindCtx>,
        name: &PCWSTR,
        eaten: *const u32,
        out: *mut *mut ITEMIDLIST,
        attrs: *mut u32,
    ) -> Result<()> {
        guard("ParseDisplayName", || {
            if out.is_null() || name.is_null() {
                return Err(E_POINTER.into());
            }
            unsafe { *out = std::ptr::null_mut() };
            let text = unsafe { name.to_string() }.map_err(|_| E_INVALIDARG)?;
            log(&format!("parse: {text}"));
            let items = self.parse_name(&text)?;
            let delegate = self.state().delegate.clone();
            let pidl = Pidl::build(&items, delegate.as_deref().map(|d| &d.0))?;
            unsafe {
                if !eaten.is_null() {
                    // The bindings call this const, but it is an output.
                    *eaten.cast_mut() = text.encode_utf16().count() as u32;
                }
                if !attrs.is_null()
                    && let Some(last) = items.last()
                {
                    *attrs &= attributes(last);
                }
                *out = pidl.into_raw();
            }
            Ok(())
        })
    }

    fn EnumObjects(&self, _: HWND, flags: u32, out: OutRef<IEnumIDList>) -> HRESULT {
        let result = guard("EnumObjects", || {
            let items = Arc::new(self.list(flags));
            out.write(Some(Enumerator::new(items, 0).into()))
        });
        match result {
            Ok(()) => S_OK,
            Err(e) => e.code(),
        }
    }

    fn BindToObject(
        &self,
        pidl: *const ITEMIDLIST,
        _: Ref<IBindCtx>,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> Result<()> {
        guard("BindToObject", || {
            if out.is_null() || iid.is_null() {
                return Err(E_POINTER.into());
            }
            unsafe { *out = std::ptr::null_mut() };
            let items = unsafe { items_of(pidl)? };
            if !items.last().ok_or(E_INVALIDARG)?.is_folder() {
                return Err(E_NOTIMPL.into());
            }
            let folder: IShellFolder2 = Folder::new(Some(Arc::new(self.child(pidl)?))).into();
            unsafe { folder.query(iid, out).ok() }
        })
    }

    fn BindToStorage(
        &self,
        _: *const ITEMIDLIST,
        _: Ref<IBindCtx>,
        _: *const GUID,
        out: *mut *mut c_void,
    ) -> Result<()> {
        if !out.is_null() {
            unsafe { *out = std::ptr::null_mut() };
        }
        Err(E_NOTIMPL.into())
    }

    fn CompareIDs(&self, lparam: LPARAM, a: *const ITEMIDLIST, b: *const ITEMIDLIST) -> HRESULT {
        let result = guard("CompareIDs", || {
            let (a, b) = unsafe { (items_of(a)?, items_of(b)?) };
            // The low word is the column; the high word holds flags.
            let flags = lparam.0 as u32;
            let column = Column::get(flags & 0xffff).unwrap_or(Column::Name);
            let order = compare(&a, &b, column);
            let details = flags & ALL_FIELDS != 0 && order == Order::Equal;
            Ok(if details { compare_details(&a, &b) } else { order })
        });
        match result {
            // The order travels as a signed 16-bit value in a success code.
            Ok(order) => HRESULT((order as i16 as u16) as i32),
            Err(e) => e.code(),
        }
    }

    fn CreateViewObject(&self, _: HWND, iid: *const GUID, out: *mut *mut c_void) -> Result<()> {
        guard("CreateViewObject", || {
            if out.is_null() || iid.is_null() {
                return Err(E_POINTER.into());
            }
            unsafe { *out = std::ptr::null_mut() };
            if let Some(shared) = &self.shared {
                if unsafe { *iid } == IContextMenu::IID {
                    let menu = self.to_object().menu(HWND::default(), &[], Vec::new())?;
                    return unsafe { menu.query(iid, out).ok() };
                }
                if unsafe { *iid } == ITransferDestination::IID {
                    let target: ITransferDestination = Destination::new(Arc::clone(shared)).into();
                    return unsafe { target.query(iid, out).ok() };
                }
                if unsafe { *iid } == IExplorerCommandProvider::IID {
                    let buttons: IExplorerCommandProvider = Buttons::new(Arc::clone(shared)).into();
                    return unsafe { buttons.query(iid, out).ok() };
                }
                if unsafe { *iid } == IDropTarget::IID {
                    let target: IDropTarget = DropTarget::new(Arc::clone(shared)).into();
                    return unsafe { target.query(iid, out).ok() };
                }
            }
            if unsafe { *iid } != IShellView::IID {
                return Err(E_NOINTERFACE.into());
            }
            let this: IShellFolder2 = self.to_object().to_interface();
            let mut create = SFV_CREATE {
                cbSize: size_of::<SFV_CREATE>() as u32,
                pshf: ManuallyDrop::new(Some(this.cast::<IShellFolder>()?)),
                psvOuter: ManuallyDrop::new(None),
                psfvcb: ManuallyDrop::new(Some(ViewCallback::new(self.shared.clone()).into())),
            };
            let view = unsafe { SHCreateShellFolderView(&create) };
            unsafe {
                ManuallyDrop::drop(&mut create.pshf);
                ManuallyDrop::drop(&mut create.psfvcb);
                view?.query(iid, out).ok()
            }
        })
    }

    fn GetAttributesOf(
        &self,
        count: u32,
        pidls: *const *const ITEMIDLIST,
        inout: *mut u32,
    ) -> Result<()> {
        guard("GetAttributesOf", || {
            if inout.is_null() || (count > 0 && pidls.is_null()) {
                return Err(E_POINTER.into());
            }
            let mut common = if count == 0 { SFGAO_FOLDER.0 } else { u32::MAX };
            for i in 0..count as usize {
                common &= attributes(&unsafe { last_item(*pidls.add(i))? });
            }
            unsafe { *inout &= common };
            Ok(())
        })
    }

    fn GetUIObjectOf(
        &self,
        hwnd: HWND,
        count: u32,
        pidls: *const *const ITEMIDLIST,
        iid: *const GUID,
        _: *const u32,
        out: *mut *mut c_void,
    ) -> Result<()> {
        guard("GetUIObjectOf", || {
            if out.is_null() || iid.is_null() || pidls.is_null() {
                return Err(E_POINTER.into());
            }
            unsafe { *out = std::ptr::null_mut() };
            if count == 0 {
                return Err(E_INVALIDARG.into());
            }
            let list = unsafe { std::slice::from_raw_parts(pidls, count as usize) };
            let mut entries = Vec::new();
            for &pidl in list {
                if let Item::Entry(entry) = unsafe { last_item(pidl)? } {
                    entries.push(entry);
                }
            }
            let first = unsafe { last_item(list[0])? };
            match unsafe { *iid } {
                IContextMenu::IID => {
                    let menu = self.to_object().menu(hwnd, list, entries)?;
                    unsafe { menu.query(iid, out).ok() }
                }
                IDropTarget::IID if first.is_folder() => {
                    let shared = self.child(list[0])?;
                    let target: IDropTarget = DropTarget::new(Arc::new(shared)).into();
                    unsafe { target.query(iid, out).ok() }
                }
                IQueryAssociations::IID if first.is_folder() => {
                    let classes =
                        [ASSOCIATIONELEMENT { ac: ASSOCCLASS_FOLDER, ..Default::default() }];
                    let found: IQueryAssociations = unsafe { AssocCreateForClasses(&classes)? };
                    unsafe { found.query(iid, out).ok() }
                }
                IExtractIconW::IID => {
                    if let Item::Entry(entry) = &first
                        && !entry.is_folder()
                        && let Ok(icon) = icon::of_file(&entry.name)
                    {
                        return unsafe { icon.query(iid, out).ok() };
                    }
                    let icon: IDefaultExtractIconInit = unsafe { SHCreateDefaultExtractIcon()? };
                    let index = match &first {
                        Item::Conn(_) => 9,                    // network drive
                        Item::Entry(e) if e.is_folder() => 3, // folder
                        Item::Entry(_) => 0,                   // blank document
                    };
                    unsafe {
                        icon.SetNormalIcon(w!("shell32.dll"), index)?;
                        icon.query(iid, out).ok()
                    }
                }
                IDataObject::IID => {
                    let data: IDataObject = self.with_pidl(|here| unsafe {
                        SHCreateDataObject(Some(here.as_ptr()), Some(list), None::<&IDataObject>)
                    })?;
                    let Some(address) = self.address() else {
                        return unsafe { data.query(iid, out).ok() };
                    };
                    let data: IDataObject = DataObject::new(data, address.clone(), entries).into();
                    unsafe { data.query(iid, out).ok() }
                }
                _ => Err(E_NOINTERFACE.into()),
            }
        })
    }

    fn GetDisplayNameOf(
        &self,
        pidl: *const ITEMIDLIST,
        flags: SHGDNF,
        out: *mut STRRET,
    ) -> Result<()> {
        guard("GetDisplayNameOf", || {
            if out.is_null() {
                return Err(E_POINTER.into());
            }
            let items = unsafe { items_of(pidl)? };
            let last = items.last().ok_or(E_INVALIDARG)?;
            let has = |flag: SHGDNF| flags.0 & flag.0 != 0;
            let whole = (has(SHGDN_FORPARSING) || has(SHGDN_FORADDRESSBAR)) && !has(SHGDN_INFOLDER);
            // A server's in-folder parsing name must be accepted by the root, so it is an address.
            let server = has(SHGDN_FORPARSING) && matches!(last, Item::Conn(_));
            let text = if whole || server {
                let address = self.resolve(&items)?;
                url::format(&address.conn, &address.parts)
            } else {
                name_of(last)
            };
            unsafe { put_text(out, &text) }
        })
    }

    fn SetNameOf(
        &self,
        _: HWND,
        pidl: *const ITEMIDLIST,
        name: &PCWSTR,
        _: SHGDNF,
        out: *mut *mut ITEMIDLIST,
    ) -> Result<()> {
        guard("SetNameOf", || {
            if !out.is_null() {
                unsafe { *out = std::ptr::null_mut() };
            }
            let shared = self.shared.clone().ok_or(E_NOTIMPL)?;
            let Item::Entry(entry) = (unsafe { last_item(pidl)? }) else { return Err(E_NOTIMPL.into()) };
            let to = unsafe { name.to_string() }.map_err(|_| E_INVALIDARG)?;
            if to == entry.name {
                return Ok(());
            }
            let old = unsafe { shared.pidl.join(pidl)? };
            let item = Pidl::build(&[Item::Entry(Entry { name: to.clone(), ..entry.clone() })], None)?;
            let new = unsafe { shared.pidl.join(item.as_ptr())? };
            let (send, receive) = channel();
            let module = ModuleRef::new();
            client::allow_foreground();
            std::thread::spawn(move || {
                let _module = module;
                let is_folder = entry.is_folder();
                let done = client::act(Op::Rename { from: entry.name, to }, &shared.address);
                if let Err(reason) = &done {
                    log(&format!("rename failed: {reason}"));
                }
                let done = done.is_ok();
                if done {
                    let event = if is_folder { SHCNE_RENAMEFOLDER } else { SHCNE_RENAMEITEM };
                    let (old, new) = (old.as_ptr().cast(), new.as_ptr().cast());
                    unsafe { SHChangeNotify(event, SHCNF_IDLIST, Some(old), Some(new)) };
                }
                let _ = send.send(done);
            });
            // Normally instant. A slow server must not freeze the window, though: the old name
            // then stays until the notification above changes it.
            match receive.recv_timeout(Duration::from_secs(2)) {
                Ok(true) => {
                    if !out.is_null() {
                        unsafe { *out = item.into_raw() };
                    }
                    Ok(())
                }
                // The helper has told the person why, so Explorer should not add its own message.
                _ => Err(ERROR_CANCELLED.to_hresult().into()),
            }
        })
    }
}

impl IShellFolder2_Impl for Folder_Impl {
    fn GetDefaultSearchGUID(&self) -> Result<GUID> {
        Err(E_NOTIMPL.into())
    }

    fn EnumSearches(&self) -> Result<IEnumExtraSearch> {
        Err(E_NOTIMPL.into())
    }

    fn GetDefaultColumn(&self, _: u32, sort: *mut u32, display: *mut u32) -> Result<()> {
        unsafe {
            if !sort.is_null() {
                *sort = 0;
            }
            if !display.is_null() {
                *display = 0;
            }
        }
        Ok(())
    }

    fn GetDefaultColumnState(&self, index: u32) -> Result<SHCOLSTATE> {
        let kind = match Column::get(index)? {
            Column::Name | Column::Type => SHCOLSTATE_TYPE_STR,
            Column::Modified => SHCOLSTATE_TYPE_DATE,
            Column::Size => SHCOLSTATE_TYPE_INT,
        };
        Ok(SHCOLSTATE(kind.0 | SHCOLSTATE_ONBYDEFAULT.0))
    }

    fn GetDetailsEx(&self, pidl: *const ITEMIDLIST, key: *const PROPERTYKEY) -> Result<VARIANT> {
        guard("GetDetailsEx", || {
            if key.is_null() {
                return Err(E_POINTER.into());
            }
            let item = unsafe { last_item(pidl)? };
            let column = COLUMNS.into_iter().find(|c| c.key() == unsafe { *key }).ok_or(E_FAIL)?;
            Ok(match (column, &item) {
                (Column::Name | Column::Type, _) => VARIANT::from(column.text(&item).as_str()),
                (Column::Modified, Item::Entry(e)) if e.mtime != 0 => date_variant(e.mtime),
                (Column::Size, Item::Entry(e)) if !e.is_folder() => VARIANT::from(e.size),
                _ => VARIANT::default(),
            })
        })
    }

    fn GetDetailsOf(
        &self,
        pidl: *const ITEMIDLIST,
        index: u32,
        out: *mut SHELLDETAILS,
    ) -> Result<()> {
        guard("GetDetailsOf", || {
            if out.is_null() {
                return Err(E_POINTER.into());
            }
            let column = Column::get(index)?;
            let text = if pidl.is_null() {
                column.title().to_owned()
            } else {
                column.text(&unsafe { last_item(pidl)? })
            };
            let align = if column == Column::Size { LVCFMT_RIGHT } else { LVCFMT_LEFT };
            unsafe {
                (*out).fmt = align.0;
                (*out).cxChar = column.width();
                put_text(&raw mut (*out).str, &text)
            }
        })
    }

    fn MapColumnToSCID(&self, index: u32, out: *mut PROPERTYKEY) -> Result<()> {
        if out.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { *out = Column::get(index)?.key() };
        Ok(())
    }
}

#[cfg(test)]
mod detail_tests {
    use super::*;

    #[test]
    fn a_changed_file_differs_only_in_details() {
        let item = |kind, size| [Item::Entry(Entry { name: "a".into(), kind, size, mtime: 1 })];
        let (old, new) = (item(Kind::File, 1), item(Kind::File, 2));
        assert_eq!(compare(&old, &new, Column::Name), Order::Equal);
        assert_ne!(compare_details(&old, &new), Order::Equal);
        assert_eq!(compare_details(&old, &old), Order::Equal);
        assert_eq!(compare_details(&old, &item(Kind::Unknown, 0)), Order::Equal);
    }
}
