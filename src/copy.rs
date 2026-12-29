//! Copying out: offers remote files to Explorer as streams it saves wherever they are dropped.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::{ManuallyDrop, offset_of};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use windows::Win32::Foundation::{
    DV_E_FORMATETC, E_FAIL, E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, FILETIME, HGLOBAL,
    OLE_E_ADVISENOTSUPPORTED, S_FALSE, S_OK, STG_E_INVALIDFUNCTION,
};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::System::Com::{
    DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IBindCtx, IDataObject, IDataObject_Impl,
    IEnumFORMATETC, IEnumSTATDATA, ISequentialStream_Impl, IStream, IStream_Impl, LOCKTYPE,
    STATFLAG, STATSTG, STGC, STGMEDIUM, STGMEDIUM_0, STGTY_STREAM, STREAM_SEEK, STREAM_SEEK_CUR,
    STREAM_SEEK_END, STREAM_SEEK_SET, TYMED_HGLOBAL, TYMED_ISTREAM,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_MOVE};
use windows::Win32::UI::Shell::{
    CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, CFSTR_PREFERREDDROPEFFECT, CFSTR_SHELLIDLIST,
    FD_ATTRIBUTES, FD_FILESIZE, FD_PROGRESSUI, FD_UNICODE, FD_WRITESTIME, FILEDESCRIPTORW,
    FILEGROUPDESCRIPTORW, IDataObjectAsyncCapability, IDataObjectAsyncCapability_Impl,
    SHCreateStdEnumFmtEtc,
};
use windows_core::{BOOL, HRESULT, PCWSTR, Ref, Result, implement};

use crate::drop::{self, SELECTION, selection_format};
use crate::item::Entry;
use crate::local::unique_name;
use crate::url::Address;
use crate::{ModuleRef, client, guard, log};

/// One file or folder to create at the destination.
#[derive(Clone, Debug, PartialEq)]
struct Planned {
    address: Address,
    entry: Entry,
    /// Relative Windows path.
    target: String,
}

/// Works out every file and folder to create for a selection.
fn plan(
    folder: &Address,
    selected: &[Entry],
    tree: impl Fn(&Address) -> std::result::Result<Vec<(String, Entry)>, String>,
) -> std::result::Result<Vec<Planned>, String> {
    let mut out = Vec::new();
    let mut used_top = HashSet::new();
    for entry in selected {
        let mut address = folder.clone();
        address.parts.push(entry.name.clone());
        let top = unique_name(&entry.name, &mut used_top);
        out.push(Planned { address: address.clone(), entry: entry.clone(), target: top.clone() });
        if !entry.is_folder() {
            continue;
        }
        // Remote folder path -> its Windows path and the names already taken in it.
        let mut folders = HashMap::from([(String::new(), (top, HashSet::new()))]);
        for (path, entry) in tree(&address)? {
            let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
            let (parent_target, used) =
                folders.get_mut(parent).ok_or("The folder listing was incomplete.")?;
            let target = format!("{parent_target}\\{}", unique_name(&entry.name, used));
            let mut address = address.clone();
            address.parts.extend(path.split('/').map(str::to_owned));
            if entry.is_folder() {
                folders.insert(path, (target.clone(), HashSet::new()));
            }
            out.push(Planned { address, entry, target });
        }
    }
    // The format has room for 259 characters. Fail as a whole rather than skip files quietly.
    match out.iter().find(|p| p.target.encode_utf16().count() > 259) {
        Some(long) => Err(format!("This path is too long to copy: {}", long.target)),
        None => Ok(out),
    }
}

/// Explorer's own object for the same selection. It carries everything that is not file data.
struct Inner(IDataObject);

// Only used for formats Explorer asks for on the thread that owns the selection; the slow
// background part of a copy uses the formats this file provides itself.
unsafe impl Send for Inner {}
unsafe impl Sync for Inner {}

#[implement(IDataObject, IDataObjectAsyncCapability)]
pub struct DataObject {
    inner: Inner,
    folder: Address,
    selected: Vec<Entry>,
    planned: Mutex<Option<Arc<Vec<Planned>>>>,
    /// Known only to our own folders. Other programs are always offered a copy, as nothing
    /// would delete the original after they "moved" it.
    cut: AtomicBool,
    busy: AtomicBool,
    _module: ModuleRef,
}

impl DataObject {
    pub fn new(inner: IDataObject, folder: Address, selected: Vec<Entry>) -> Self {
        DataObject {
            inner: Inner(inner),
            folder,
            selected,
            planned: Mutex::new(None),
            cut: AtomicBool::new(false),
            busy: AtomicBool::new(false),
            _module: ModuleRef::new(),
        }
    }

    /// May list whole folder trees the first time.
    fn planned(&self) -> Result<Arc<Vec<Planned>>> {
        let mut planned: MutexGuard<_> = self.planned.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(planned) = &*planned {
            return Ok(Arc::clone(planned));
        }
        let made = plan(&self.folder, &self.selected, client::tree).map_err(|reason| {
            log(&format!("copy failed: {reason}"));
            windows_core::Error::new(E_FAIL, reason)
        })?;
        let made = Arc::new(made);
        *planned = Some(Arc::clone(&made));
        Ok(made)
    }
}

fn format_id(name: PCWSTR) -> u16 {
    unsafe { RegisterClipboardFormatW(name) as u16 }
}

fn format(name: PCWSTR, tymed: u32) -> FORMATETC {
    FORMATETC {
        cfFormat: format_id(name),
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed,
    }
}

#[derive(PartialEq)]
enum Offer {
    Names,
    Contents,
    Effect,
    /// Which items these are, for pasting on a server.
    Selection,
    /// Something for Explorer's own object.
    Other,
}

fn offer(format: &FORMATETC) -> Offer {
    let id = format.cfFormat;
    let has = |tymed: i32| format.tymed & tymed as u32 != 0;
    if id == format_id(CFSTR_FILEDESCRIPTORW) && has(TYMED_HGLOBAL.0) {
        Offer::Names
    } else if id == format_id(CFSTR_FILECONTENTS) && has(TYMED_ISTREAM.0) {
        Offer::Contents
    } else if id == format_id(CFSTR_PREFERREDDROPEFFECT) && has(TYMED_HGLOBAL.0) {
        Offer::Effect
    } else if id == selection_format() && has(TYMED_HGLOBAL.0) {
        Offer::Selection
    } else {
        Offer::Other
    }
}

fn memory(size: usize, fill: impl FnOnce(*mut u8)) -> Result<STGMEDIUM> {
    unsafe {
        let handle: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, size)?;
        let at = GlobalLock(handle) as *mut u8;
        if at.is_null() {
            return Err(E_OUTOFMEMORY.into());
        }
        at.write_bytes(0, size);
        fill(at);
        let _ = GlobalUnlock(handle);
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: handle },
            pUnkForRelease: ManuallyDrop::new(None),
        })
    }
}

fn file_time(unix: i64) -> FILETIME {
    let ticks = unix.saturating_add(11_644_473_600).max(0).saturating_mul(10_000_000) as u64;
    FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 }
}

fn describe(item: &Planned) -> FILEDESCRIPTORW {
    let entry = &item.entry;
    let mut flags = FD_ATTRIBUTES.0 | FD_PROGRESSUI.0 | FD_UNICODE.0;
    let mut out = FILEDESCRIPTORW::default();
    if entry.is_folder() {
        out.dwFileAttributes = FILE_ATTRIBUTE_DIRECTORY.0;
    } else {
        out.dwFileAttributes = FILE_ATTRIBUTE_NORMAL.0;
        flags |= FD_FILESIZE.0;
        out.nFileSizeHigh = (entry.size >> 32) as u32;
        out.nFileSizeLow = entry.size as u32;
    }
    if entry.mtime != 0 {
        flags |= FD_WRITESTIME.0;
        out.ftLastWriteTime = file_time(entry.mtime);
    }
    out.dwFlags = flags as u32;
    let mut name = [0u16; 260];
    for (to, from) in name.iter_mut().zip(item.target.encode_utf16().take(259)) {
        *to = from;
    }
    out.cFileName = name;
    out
}

fn descriptors(items: &[Planned]) -> Result<STGMEDIUM> {
    let start = offset_of!(FILEGROUPDESCRIPTORW, fgd);
    memory(start + items.len() * size_of::<FILEDESCRIPTORW>(), |at| unsafe {
        at.cast::<u32>().write_unaligned(items.len() as u32);
        let first = at.add(start).cast::<FILEDESCRIPTORW>();
        for (i, item) in items.iter().enumerate() {
            first.add(i).write_unaligned(describe(item));
        }
    })
}

impl IDataObject_Impl for DataObject_Impl {
    fn GetData(&self, wanted: *const FORMATETC) -> Result<STGMEDIUM> {
        guard("GetData", || {
            let format = unsafe { wanted.as_ref() }.ok_or(E_POINTER)?;
            match offer(format) {
                Offer::Names => descriptors(&self.planned()?),
                Offer::Contents => {
                    let planned = self.planned()?;
                    // A lone file may be asked for without saying which.
                    let index = if format.lindex == -1 && planned.len() == 1 { 0 } else { format.lindex };
                    let item = usize::try_from(index)
                        .ok()
                        .and_then(|i| planned.get(i))
                        .filter(|p| !p.entry.is_folder())
                        .ok_or(DV_E_FORMATETC)?;
                    let stream: IStream = RemoteStream::new(item.address.clone(), item.entry.size).into();
                    Ok(STGMEDIUM {
                        tymed: TYMED_ISTREAM.0 as u32,
                        u: STGMEDIUM_0 { pstm: ManuallyDrop::new(Some(stream)) },
                        pUnkForRelease: ManuallyDrop::new(None),
                    })
                }
                Offer::Effect => memory(4, |at| unsafe {
                    at.cast::<u32>().write_unaligned(DROPEFFECT_COPY.0);
                }),
                Offer::Selection => {
                    let names: Vec<_> = self.selected.iter().map(|e| e.name.clone()).collect();
                    let bytes = drop::encode(&self.folder, &names, self.cut.load(Ordering::SeqCst));
                    memory(bytes.len(), |at| unsafe {
                        at.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
                    })
                }
                Offer::Other => unsafe { self.inner.0.GetData(wanted) },
            }
        })
    }

    fn GetDataHere(&self, wanted: *const FORMATETC, medium: *mut STGMEDIUM) -> Result<()> {
        guard("GetDataHere", || unsafe { self.inner.0.GetDataHere(wanted, medium) })
    }

    fn QueryGetData(&self, wanted: *const FORMATETC) -> HRESULT {
        match unsafe { wanted.as_ref() } {
            None => E_POINTER,
            Some(format) if offer(format) != Offer::Other => S_OK,
            Some(_) => unsafe { self.inner.0.QueryGetData(wanted) },
        }
    }

    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        if !out.is_null() {
            unsafe { (*out).ptd = std::ptr::null_mut() };
        }
        E_NOTIMPL
    }

    fn SetData(&self, format: *const FORMATETC, medium: *const STGMEDIUM, release: BOOL) -> Result<()> {
        guard("SetData", || unsafe {
            // This is how Explorer marks a selection as cut.
            if let (Some(format), Some(medium)) = (format.as_ref(), medium.as_ref())
                && offer(format) == Offer::Effect
                && medium.tymed == TYMED_HGLOBAL.0 as u32
                && GlobalSize(medium.u.hGlobal) >= 4
            {
                let at = GlobalLock(medium.u.hGlobal) as *const u32;
                if !at.is_null() {
                    self.cut.store(at.read_unaligned() == DROPEFFECT_MOVE.0, Ordering::SeqCst);
                    let _ = GlobalUnlock(medium.u.hGlobal);
                }
            }
            self.inner.0.SetData(format, medium, release.as_bool())
        })
    }

    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        let memory = TYMED_HGLOBAL.0 as u32;
        let formats = [
            format(CFSTR_SHELLIDLIST, memory),
            format(CFSTR_FILEDESCRIPTORW, memory),
            format(CFSTR_FILECONTENTS, TYMED_ISTREAM.0 as u32),
            format(CFSTR_PREFERREDDROPEFFECT, memory),
            format(SELECTION, memory),
        ];
        unsafe { SHCreateStdEnumFmtEtc(&formats) }
    }

    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<IAdviseSink>) -> Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _: u32) -> Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

/// Tells Explorer to copy in the background, so its windows stay usable meanwhile.
impl IDataObjectAsyncCapability_Impl for DataObject_Impl {
    fn SetAsyncMode(&self, _: BOOL) -> Result<()> {
        Ok(())
    }

    fn GetAsyncMode(&self) -> Result<BOOL> {
        Ok(true.into())
    }

    fn StartOperation(&self, _: Ref<IBindCtx>) -> Result<()> {
        self.busy.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn InOperation(&self) -> Result<BOOL> {
        Ok(self.busy.load(Ordering::SeqCst).into())
    }

    fn EndOperation(&self, _: HRESULT, _: Ref<IBindCtx>, _: u32) -> Result<()> {
        self.busy.store(false, Ordering::SeqCst);
        Ok(())
    }
}

/// Fetch this much at once; the helper splits it into parallel requests.
const BLOCK: u32 = 1 << 20;

struct Position {
    at: u64,
    block_start: u64,
    block: Vec<u8>,
}

/// A remote file, read as Explorer writes it.
#[implement(IStream)]
struct RemoteStream {
    address: Address,
    size: u64,
    position: Mutex<Position>,
    _module: ModuleRef,
}

impl RemoteStream {
    fn new(address: Address, size: u64) -> Self {
        let position = Position { at: 0, block_start: 0, block: Vec::new() };
        RemoteStream { address, size, position: Mutex::new(position), _module: ModuleRef::new() }
    }

    fn position(&self) -> MutexGuard<'_, Position> {
        self.position.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn read(&self, out: &mut [u8]) -> Result<usize> {
        let mut p = self.position();
        let mut done = 0;
        while done < out.len() {
            let skip = p.at.checked_sub(p.block_start).unwrap_or(u64::MAX);
            if skip >= p.block.len() as u64 {
                p.block = client::read(&self.address, p.at, BLOCK).map_err(|reason| {
                    log(&format!("read failed: {reason}"));
                    windows_core::Error::new(E_FAIL, reason)
                })?;
                p.block_start = p.at;
                if p.block.is_empty() {
                    if p.at < self.size {
                        // Never let a shortened file pass as a complete copy.
                        log("the file ended early while copying");
                        return Err(E_FAIL.into());
                    }
                    break;
                }
                continue;
            }
            let from = &p.block[skip as usize..];
            let n = from.len().min(out.len() - done);
            out[done..done + n].copy_from_slice(&from[..n]);
            done += n;
            p.at += n as u64;
        }
        Ok(done)
    }
}

impl ISequentialStream_Impl for RemoteStream_Impl {
    fn Read(&self, out: *mut c_void, len: u32, read: *mut u32) -> HRESULT {
        if out.is_null() {
            return E_POINTER;
        }
        let result = guard("stream read", || {
            // Zeroed first: the caller's buffer may be uninitialised.
            let buffer = unsafe {
                std::ptr::write_bytes(out as *mut u8, 0, len as usize);
                std::slice::from_raw_parts_mut(out as *mut u8, len as usize)
            };
            self.read(buffer)
        });
        if !read.is_null() {
            unsafe { *read = result.as_ref().map_or(0, |n| *n as u32) };
        }
        match result {
            Ok(n) if n == len as usize => S_OK,
            Ok(_) => S_FALSE,
            Err(e) => e.code(),
        }
    }

    fn Write(&self, _: *const c_void, _: u32, _: *mut u32) -> HRESULT {
        STG_E_INVALIDFUNCTION
    }
}

impl IStream_Impl for RemoteStream_Impl {
    fn Seek(&self, offset: i64, origin: STREAM_SEEK, out: *mut u64) -> Result<()> {
        let mut p = self.position();
        let base = match origin {
            STREAM_SEEK_SET => 0,
            STREAM_SEEK_CUR => p.at,
            STREAM_SEEK_END => self.size,
            _ => return Err(E_INVALIDARG.into()),
        };
        p.at = base.checked_add_signed(offset).ok_or(E_INVALIDARG)?;
        if !out.is_null() {
            unsafe { *out = p.at };
        }
        Ok(())
    }

    fn SetSize(&self, _: u64) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn CopyTo(&self, to: Ref<IStream>, len: u64, read: *mut u64, written: *mut u64) -> Result<()> {
        guard("stream copy", || {
            let to = to.ok()?;
            let mut buffer = vec![0; 256 * 1024];
            let mut total = 0u64;
            while total < len {
                let want = (len - total).min(buffer.len() as u64) as usize;
                let n = self.read(&mut buffer[..want])?;
                let mut sent = 0;
                while sent < n {
                    let mut wrote = 0;
                    let rest = &buffer[sent..n];
                    unsafe { to.Write(rest.as_ptr().cast(), rest.len() as u32, Some(&mut wrote)) }.ok()?;
                    if wrote == 0 {
                        return Err(E_FAIL.into());
                    }
                    sent += wrote as usize;
                }
                total += n as u64;
                if n < want {
                    break;
                }
            }
            for out in [read, written] {
                if !out.is_null() {
                    unsafe { *out = total };
                }
            }
            Ok(())
        })
    }

    fn Commit(&self, _: &STGC) -> Result<()> {
        Ok(())
    }

    fn Revert(&self) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn Stat(&self, out: *mut STATSTG, _: &STATFLAG) -> Result<()> {
        if out.is_null() {
            return Err(E_POINTER.into());
        }
        let stat = STATSTG { r#type: STGTY_STREAM.0 as u32, cbSize: self.size, ..Default::default() };
        unsafe { out.write(stat) };
        Ok(())
    }

    fn Clone(&self) -> Result<IStream> {
        let copy = RemoteStream::new(self.address.clone(), self.size);
        copy.position().at = self.position().at;
        Ok(copy.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item::Kind;

    fn entry(name: &str, kind: Kind) -> Entry {
        Entry { name: name.into(), kind, size: 1, mtime: 0 }
    }

    #[test]
    fn folders_come_first_and_names_are_safe() {
        let folder = crate::url::parse("ssh://h/x").unwrap();
        let selected = [entry("d:1", Kind::Dir), entry("f", Kind::File)];
        let planned = plan(&folder, &selected, |address| {
            assert_eq!(address.parts, ["x", "d:1"]);
            Ok(vec![
                ("A".into(), entry("A", Kind::Dir)),
                ("a".into(), entry("a", Kind::Dir)),
                ("a/z?".into(), entry("z?", Kind::File)),
            ])
        })
        .unwrap();
        let targets: Vec<_> = planned.iter().map(|p| p.target.as_str()).collect();
        assert_eq!(targets, ["d_1", "d_1\\A", "d_1\\a (2)", "d_1\\a (2)\\z_", "f"]);
        assert_eq!(planned[3].address.parts, ["x", "d:1", "a", "z?"]);
    }

    #[test]
    fn too_long_paths_fail_as_a_whole() {
        let folder = crate::url::parse("ssh://h/").unwrap();
        let selected = [entry(&"n".repeat(300), Kind::File)];
        assert!(plan(&folder, &selected, |_| Ok(vec![])).is_err());
    }
}
