//! Background helper for the Explorer plugin. Owns the SSH connections, so that nothing slow
//! or fragile runs inside Explorer. It ends when the Explorer that started it goes away,
//! no file opened from a server is being watched for changes, and nothing is left to finish.

#![windows_subsystem = "windows"]

mod change;
mod connection;
mod edit;
#[cfg(test)]
mod fake;
mod open;
mod progress;
mod prompt;
mod properties;
mod player;
mod terminal;
mod web;

use std::collections::HashMap;
use std::io::{Write, stdin, stdout};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};

use ssh_explorer::sftp;
use ssh_explorer::url::{self, Address, Conn};
use ssh_explorer::wire::{self, Answer, Listing, Op, Reply};

use change::{Person, Stop};
use connection::{Connection, Job, LOST};

fn main() {
    // `ssh` starts this same program when it needs to ask something.
    if std::env::var_os(prompt::ASKPASS_FLAG).is_some() {
        std::process::exit(prompt::answer_ssh());
    }
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("serve") => serve(),
        Some("list") => std::process::exit(list_once(args.get(2).map_or("", String::as_str))),
        _ => {}
    }
}

static WORKING: AtomicUsize = AtomicUsize::new(0);

/// Work that must be finished even when Explorer goes away. It counts for as long as this lives.
struct Working;

impl Working {
    fn new() -> Self {
        WORKING.fetch_add(1, Ordering::SeqCst);
        Working
    }
}

impl Drop for Working {
    fn drop(&mut self) {
        WORKING.fetch_sub(1, Ordering::SeqCst);
    }
}

fn is_working() -> bool {
    WORKING.load(Ordering::SeqCst) > 0
}

/// Answers the plugin until it closes our input.
fn serve() {
    std::thread::spawn(|| {
        edit::resume();
        open::clean_up();
    });
    let mut input = stdin().lock();
    while let Ok(Some(frame)) = wire::read_frame(&mut input) {
        let Some((id, op, address)) = wire::decode_request(&frame) else { break };
        let reply = move |reply: Reply| {
            let _ = wire::write_frame(&mut stdout().lock(), &wire::encode_reply(id, &reply));
        };
        match op {
            Op::List | Op::Tree | Op::Read { .. } => {
                let conn = address.conn.clone();
                submit(&conn, Job::Ask { op, address, reply: Box::new(reply) });
            }
            Op::Open | Op::OpenWith => {
                open::start(address, op == Op::OpenWith, Working::new());
                reply(Ok(Answer::Done));
            }
            // These take a while or wait for a person, so each gets its own thread.
            _ => {
                let working = Working::new();
                std::thread::spawn(move || {
                    let _working = working;
                    reply(change(op, &address));
                });
            }
        }
    }
    edit::linger();
}

/// Makes a change and tells the person when it fails.
fn change(op: Op, address: &Address) -> Reply {
    let result = match op {
        Op::Create { name, is_folder } => {
            change::create(address, &name, is_folder).map(Answer::Name)
        }
        Op::Rename { from, to } => change::rename(address, &from, &to).map(|()| Answer::Done),
        Op::Delete(names) => {
            let person = Person::new("Deleting from the server", false);
            change::delete(address, &names, &person).map(|()| Answer::Done)
        }
        Op::Put(paths) => {
            let person = Person::new("Copying to the server", true);
            change::put(address, &paths, &person).map(|()| Answer::Done)
        }
        Op::Bring { from, names, moving } => {
            let title = if moving { "Moving on the server" } else { "Copying on the server" };
            let person = Person::new(title, true);
            url::parse(&from)
                .map_err(|_| Stop::Failed("The items' address was not understood.".into()))
                .and_then(|from| change::bring(address, &from, &names, moving, &person))
                .map(|()| Answer::Done)
        }
        Op::Terminal => terminal::open(address).map(|()| Answer::Done),
        Op::Properties(names) => properties::show(address, &names).map(|()| Answer::Done),
        _ => Err("Unexpected request.".into()),
    };
    result.map_err(|stop| match stop {
        Stop::Cancelled => "Cancelled.".to_owned(),
        Stop::Failed(reason) => {
            prompt::report(&reason);
            reason
        }
    })
}

/// Gives the job to the server's worker, starting one if there is none or it has retired.
fn submit(conn: &Conn, job: Job) {
    submit_to(conn, job, connection::HABITS);
}

static WORKERS: Mutex<Option<HashMap<Conn, Sender<Job>>>> = Mutex::new(None);

/// Called by a worker that has nothing to do. Jobs are only given out under the same lock, so
/// none can come after this.
fn retire(conn: &Conn) {
    if let Some(workers) = WORKERS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        workers.remove(conn);
    }
}

fn submit_to(conn: &Conn, mut job: Job, habits: connection::Habits) {
    let mut workers = WORKERS.lock().unwrap_or_else(|e| e.into_inner());
    let workers = workers.get_or_insert_default();
    // Home and root addresses share one connection.
    let key = Conn { home: false, ..conn.clone() };
    if let Some(worker) = workers.get(&key) {
        match worker.send(job) {
            Ok(()) => return,
            Err(unsent) => job = unsent.0,
        }
    }
    let worker = connection::start_worker(key.clone(), habits);
    let _ = worker.send(job);
    workers.insert(key, worker);
}

/// Runs `work` on the server's connection and waits for it. `again` is for work that changes
/// nothing: it may be repeated when an old connection turns out to be dead.
fn on<T: Send + 'static>(
    conn: &Conn,
    again: bool,
    work: impl FnMut(&mut Connection) -> Result<T, sftp::Error> + Send + 'static,
) -> Result<T, String> {
    let (send, receive) = channel();
    submit(conn, Job::Run(Box::new(move |server| drop(send.send(server.with(again, work))))));
    receive.recv().unwrap_or_else(|_| Err(LOST.into()))
}

/// `ssh-explorer-host list ssh://host/path`: lists once without dialogs, for troubleshooting.
fn list_once(text: &str) -> i32 {
    let address: Address = match url::parse(text) {
        Ok(address) => address,
        Err(e) => {
            let _ = writeln!(stdout(), "not a usable address: {e:?}");
            return 2;
        }
    };
    let mut out = stdout().lock();
    match connection::list_once(&address) {
        Ok(Answer::Listing(Listing::Dir(entries))) => {
            for e in entries {
                let _ = writeln!(out, "{:?}\t{}\t{}\t{}", e.kind, e.size, e.mtime, e.name);
            }
            0
        }
        Ok(_) => {
            let _ = writeln!(out, "this address is a file");
            0
        }
        Err(reason) => {
            let _ = writeln!(out, "failed: {reason}");
            1
        }
    }
}
