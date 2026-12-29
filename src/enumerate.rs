//! Hands a finished listing to the shell, a few items at a time.

use std::sync::{Arc, Mutex, MutexGuard};

use windows::Win32::Foundation::{E_POINTER, S_FALSE, S_OK};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{IEnumIDList, IEnumIDList_Impl};
use windows_core::{HRESULT, OutRef, implement};

use crate::item::Item;
use crate::pidl::Pidl;
use crate::{ModuleRef, guard};

#[implement(IEnumIDList)]
pub struct Enumerator {
    items: Arc<Vec<Item>>,
    next: Mutex<usize>,
    _module: ModuleRef,
}

impl Enumerator {
    pub fn new(items: Arc<Vec<Item>>, next: usize) -> Self {
        Enumerator { items, next: Mutex::new(next), _module: ModuleRef::new() }
    }

    fn position(&self) -> MutexGuard<'_, usize> {
        self.next.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl IEnumIDList_Impl for Enumerator_Impl {
    fn Next(&self, count: u32, out: *mut *mut ITEMIDLIST, fetched: *mut u32) -> HRESULT {
        if out.is_null() || (fetched.is_null() && count != 1) {
            return E_POINTER;
        }
        let mut done = 0;
        let result = guard("Next", || {
            let mut next = self.position();
            while done < count {
                let Some(item) = self.items.get(*next) else { break };
                let pidl = Pidl::build(std::slice::from_ref(item), None)?;
                unsafe { *out.add(done as usize) = pidl.into_raw() };
                *next += 1;
                done += 1;
            }
            Ok(())
        });
        if !fetched.is_null() {
            unsafe { *fetched = done };
        }
        match result {
            Err(e) if done == 0 => e.code(),
            _ if done == count => S_OK,
            _ => S_FALSE,
        }
    }

    fn Skip(&self, count: u32) -> HRESULT {
        let mut next = self.position();
        let wanted = next.saturating_add(count as usize);
        *next = wanted.min(self.items.len());
        if *next == wanted { S_OK } else { S_FALSE }
    }

    fn Reset(&self) -> HRESULT {
        *self.position() = 0;
        S_OK
    }

    fn Clone(&self, out: OutRef<IEnumIDList>) -> HRESULT {
        let copy = Enumerator::new(Arc::clone(&self.items), *self.position());
        match out.write(Some(copy.into())) {
            Ok(()) => S_OK,
            Err(e) => e.code(),
        }
    }
}
