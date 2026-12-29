//! Item ID lists: the shell's binary paths.

use windows::Win32::Foundation::{E_INVALIDARG, E_OUTOFMEMORY};
use windows::Win32::System::Com::{CoTaskMemAlloc, IBindCtx, IMalloc};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{ILClone, ILCombine, ILFree, ILRemoveLastID, SHParseDisplayName};
use windows_core::{HSTRING, Result};

use crate::item::Item;

/// An owned, never-null item ID list.
pub struct Pidl(*mut ITEMIDLIST);

// The list is plain task memory and is never changed once shared.
unsafe impl Send for Pidl {}
unsafe impl Sync for Pidl {}

impl Pidl {
    /// Takes ownership. Null, which the shell uses for "out of memory", is an error.
    pub unsafe fn from_raw(raw: *mut ITEMIDLIST) -> Result<Self> {
        if raw.is_null() { Err(E_OUTOFMEMORY.into()) } else { Ok(Pidl(raw)) }
    }

    pub unsafe fn copy_of(raw: *const ITEMIDLIST) -> Result<Self> {
        if raw.is_null() {
            return Err(E_INVALIDARG.into());
        }
        unsafe { Self::from_raw(ILClone(raw)) }
    }

    pub unsafe fn join(&self, child: *const ITEMIDLIST) -> Result<Self> {
        unsafe { Self::from_raw(ILCombine(Some(self.0), Some(child))) }
    }

    /// From an address such as `ssh://host/path`. Does not contact the server.
    pub fn parse(address: &str) -> Result<Self> {
        let mut raw = std::ptr::null_mut();
        unsafe {
            SHParseDisplayName(&HSTRING::from(address), None::<&IBindCtx>, &mut raw, 0, None)?;
            Self::from_raw(raw)
        }
    }

    pub fn parent(&self) -> Result<Self> {
        let copy = unsafe { Self::copy_of(self.0)? };
        if unsafe { ILRemoveLastID(Some(copy.0)) }.as_bool() {
            Ok(copy)
        } else {
            Err(E_INVALIDARG.into())
        }
    }

    pub fn as_ptr(&self) -> *const ITEMIDLIST {
        self.0
    }

    pub fn into_raw(self) -> *mut ITEMIDLIST {
        let raw = self.0;
        std::mem::forget(self);
        raw
    }

    /// Builds a list from `items`.
    ///
    /// When the shell's URL folder hosts us it supplies `delegate`, and the first item must come
    /// from that allocator, which wraps our data in the outer folder's own item.
    pub fn build(items: &[Item], delegate: Option<&IMalloc>) -> Result<Self> {
        let mut list: Option<Pidl> = None;
        for (i, item) in items.iter().enumerate() {
            let data = item.encode();
            let single = match delegate {
                Some(malloc) if i == 0 => unsafe { delegated(&data, malloc)? },
                _ => plain(&data)?,
            };
            list = Some(match list {
                Some(list) => unsafe { list.join(single.as_ptr())? },
                None => single,
            });
        }
        list.ok_or_else(|| E_INVALIDARG.into())
    }
}

impl Drop for Pidl {
    fn drop(&mut self) {
        unsafe { ILFree(Some(self.0)) };
    }
}

fn plain(data: &[u8]) -> Result<Pidl> {
    let cb = (2 + data.len()).next_multiple_of(4);
    let size = u16::try_from(cb).map_err(|_| E_INVALIDARG)?;
    unsafe {
        let raw = CoTaskMemAlloc(cb + 2) as *mut u8;
        if raw.is_null() {
            return Err(E_OUTOFMEMORY.into());
        }
        raw.write_bytes(0, cb + 2); // includes the terminator
        raw.cast::<u16>().write_unaligned(size);
        raw.add(2).copy_from_nonoverlapping(data.as_ptr(), data.len());
        Pidl::from_raw(raw.cast())
    }
}

/// DELEGATEITEMID: u16 total size, u16 outer size, u16 inner size, inner data, outer data.
const DELEGATE_HEADER: usize = 6;

unsafe fn delegated(data: &[u8], malloc: &IMalloc) -> Result<Pidl> {
    unsafe {
        let raw = malloc.Alloc(data.len()) as *mut u8;
        if raw.is_null() {
            return Err(E_OUTOFMEMORY.into());
        }
        raw.add(DELEGATE_HEADER).copy_from_nonoverlapping(data.as_ptr(), data.len());
        // Copy so that every list we hand out is ordinary shell memory.
        let copy = Pidl::copy_of(raw.cast());
        malloc.Free(Some(raw.cast()));
        copy
    }
}

/// Reads a list relative to one of our folders. `None` if any item is not ours.
pub unsafe fn read(raw: *const ITEMIDLIST) -> Option<Vec<Item>> {
    if raw.is_null() {
        return None;
    }
    let mut items = Vec::new();
    let mut at = raw as *const u8;
    loop {
        let cb = unsafe { at.cast::<u16>().read_unaligned() } as usize;
        if cb == 0 {
            return Some(items);
        }
        if cb < 2 {
            return None;
        }
        items.push(decode(unsafe { std::slice::from_raw_parts(at, cb) })?);
        at = unsafe { at.add(cb) };
    }
}

/// `bytes` is one whole item, size field included.
fn decode(bytes: &[u8]) -> Option<Item> {
    if let Some(item) = Item::decode(&bytes[2..]) {
        return Some(item);
    }
    let inner = u16::from_le_bytes(bytes.get(4..6)?.try_into().ok()?) as usize;
    Item::decode(bytes.get(DELEGATE_HEADER..DELEGATE_HEADER + inner)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item::Entry;

    #[test]
    fn plain_lists_round_trip() {
        let items = vec![
            Item::Entry(Entry::unknown("mnt".into())),
            Item::Entry(Entry::unknown("data".into())),
        ];
        let list = Pidl::build(&items, None).unwrap();
        assert_eq!(unsafe { read(list.as_ptr()) }, Some(items));
    }

    #[test]
    fn wrapped_and_foreign_items() {
        let item = Item::Entry(Entry::unknown("mnt".into()));
        let data = item.encode();
        let mut bytes = vec![0; DELEGATE_HEADER];
        bytes[4..6].copy_from_slice(&(data.len() as u16).to_le_bytes());
        bytes.extend(&data);
        bytes.extend(b"outer");
        assert_eq!(decode(&bytes), Some(item));
        assert_eq!(decode(&[4, 0, 1, 2]), None);
        assert_eq!(decode(&[2, 0]), None);
    }
}
