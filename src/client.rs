//! The plugin's side of the host process: starts it on demand and waits for its answers.

use std::collections::{HashMap, VecDeque};
use std::os::windows::process::CommandExt;
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

use crate::item::Entry;
use crate::url::Address;
use crate::wire::{self, Answer, Listing, Op, Reply};
use crate::{ModuleRef, install_dir, log};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Generous, because the host may be waiting for someone to answer a prompt.
const PATIENCE: Duration = Duration::from_secs(600);

struct Host {
    process: u32,
    input: Mutex<ChildStdin>,
    /// `None` once the host has gone.
    waiting: Mutex<Option<HashMap<u32, Sender<Reply>>>>,
}

static HOST: Mutex<Option<Arc<Host>>> = Mutex::new(None);
static NEXT_ID: AtomicU32 = AtomicU32::new(0);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// May block for a long time; must not be called while resolving an address.
pub fn list(address: &Address) -> Result<Listing, String> {
    let Answer::Listing(listing) = ask(Op::List, address)? else { return Err(confused()) };
    if let Listing::Dir(entries) = &listing {
        remember(address, entries);
    }
    Ok(listing)
}

/// Everything below a folder. May block for a long time.
pub fn tree(address: &Address) -> Result<Vec<(String, Entry)>, String> {
    let Answer::Tree(entries) = ask(Op::Tree, address)? else { return Err(confused()) };
    Ok(entries)
}

/// Part of a file; empty at its end.
pub fn read(address: &Address, offset: u64, len: u32) -> Result<Vec<u8>, String> {
    let Answer::Data(data) = ask(Op::Read { offset, len }, address)? else {
        return Err(confused());
    };
    Ok(data)
}

/// Lets the helper's windows come to the front, which only the program in front may allow.
/// Does nothing when no helper is running yet.
pub fn allow_foreground() {
    if let Some(host) = &*lock(&HOST) {
        let _ = unsafe { AllowSetForegroundWindow(host.process) };
    }
}

/// Lets the helper do something, and waits however long that takes. It has told the person
/// about a failure already.
pub fn act(op: Op, address: &Address) -> Reply {
    let _ = host()?;
    allow_foreground();
    wait_for(op, address, None)
}

fn confused() -> String {
    "The SSH helper gave an unexpected answer.".into()
}

fn ask(op: Op, address: &Address) -> Reply {
    wait_for(op, address, Some(PATIENCE))
}

fn wait_for(op: Op, address: &Address, patience: Option<Duration>) -> Reply {
    let gone = || "The SSH helper stopped unexpectedly.".to_owned();
    let host = host()?;
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let (send, receive) = channel();
    lock(&host.waiting).as_mut().ok_or_else(gone)?.insert(id, send);
    let request = wire::encode_request(id, &op, address);
    if wire::write_frame(&mut *lock(&host.input), &request).is_err() {
        return Err(gone());
    }
    let reply = match patience {
        Some(patience) => receive.recv_timeout(patience).ok(),
        None => receive.recv().ok(), // ends when the helper does
    };
    let reply = reply.unwrap_or_else(|| Err(gone()));
    if let Some(waiting) = lock(&host.waiting).as_mut() {
        waiting.remove(&id);
    }
    reply
}

fn host() -> Result<Arc<Host>, String> {
    let mut slot = lock(&HOST);
    if let Some(host) = &*slot
        && lock(&host.waiting).is_some()
    {
        return Ok(Arc::clone(host));
    }
    let program = install_dir()
        .ok_or("The plugin's folder was not found.")?
        .join("ssh-explorer-host.exe");
    let mut child = Command::new(program)
        .arg("serve")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("The SSH helper could not be started: {e}"))?;
    let (Some(input), Some(mut output)) = (child.stdin.take(), child.stdout.take()) else {
        return Err("The SSH helper could not be started.".into());
    };
    let host =
        Arc::new(Host {
            process: child.id(),
            input: Mutex::new(input),
            waiting: Mutex::new(Some(HashMap::new())),
        });
    let shared = Arc::clone(&host);
    // The thread below runs this DLL's code, so the DLL must never be unloaded from here on.
    std::mem::forget(ModuleRef::new());
    std::thread::spawn(move || {
        while let Ok(Some(frame)) = wire::read_frame(&mut output) {
            let Some((id, reply)) = wire::decode_reply(&frame) else { break };
            let waiter = lock(&shared.waiting).as_mut().and_then(|w| w.remove(&id));
            if let Some(waiter) = waiter {
                let _ = waiter.send(reply);
            }
        }
        // Dropping the senders wakes everyone still waiting.
        *lock(&shared.waiting) = None;
        let _ = child.kill();
        let _ = child.wait();
        log("the SSH helper ended");
    });
    *slot = Some(Arc::clone(&host));
    Ok(host)
}

/// Looks a name up in listings that were already loaded. Never waits for a server.
pub fn known(address: &Address, name: &str) -> Option<Entry> {
    let seen = lock(&SEEN);
    let (_, entries) = seen.iter().find(|(a, _)| a == address)?;
    entries.iter().find(|e| e.name == name).cloned()
}

static SEEN: Mutex<VecDeque<(Address, Vec<Entry>)>> = Mutex::new(VecDeque::new());

fn remember(address: &Address, entries: &[Entry]) {
    let mut seen = lock(&SEEN);
    seen.retain(|(a, _)| a != address);
    seen.push_front((address.clone(), entries.to_vec()));
    seen.truncate(64);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_known_only_after_listing() {
        let address = crate::url::parse("ssh://h/known-check").unwrap();
        assert_eq!(known(&address, "docs"), None);
        remember(&address, &[Entry::unknown("docs".into())]);
        assert!(known(&address, "docs").is_some());
        assert_eq!(known(&address, "cmd"), None);
    }
}
