//! One worker per server. It runs Windows' own `ssh.exe` and speaks SFTP over its pipes.

use std::collections::HashMap;
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ssh_explorer::sftp::{Error, Sftp, Tree};
use ssh_explorer::url::{self, Address, Conn};
use ssh_explorer::wire::{Answer, Op, Reply};

use crate::prompt;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Long enough for someone to find and type a password.
const SIGN_IN: Duration = Duration::from_secs(300);
const IDLE: Duration = Duration::from_secs(30 * 60);
/// Explorer asks for the same folder several times in a row. This answers the repeats, and
/// keeps one failure from asking the same question again.
const FRESH: Duration = Duration::from_secs(3);

pub const LOST: &str = "The connection to the server was lost.";

type Answerer = Box<dyn FnOnce(Reply) + Send>;

pub enum Job {
    /// A request for a listing or for data.
    Ask { op: Op, address: Address, reply: Answerer },
    Run(Box<dyn FnOnce(&mut Server) + Send>),
    /// The person has seen why a folder did not open.
    Decided { address: Address, reason: String, again: bool },
}

/// How a worker behaves; tests use other settings.
#[derive(Clone, Copy)]
pub struct Habits {
    /// How long it waits for more work before it ends.
    pub idle: Duration,
    /// Shows why a folder did not open. True means try again.
    pub offer_retry: fn(&str, &str) -> bool,
    /// Takes the worker off the list, so that it gets no more jobs.
    pub retire: fn(&Conn),
}

pub const HABITS: Habits = Habits { idle: IDLE, offer_retry: prompt::offer_retry, retire: crate::retire };

pub fn start_worker(conn: Conn, habits: Habits) -> Sender<Job> {
    let (send, jobs) = channel::<Job>();
    let worker = Worker {
        server: Server { conn, connection: None, interactive: true },
        habits,
        recent: HashMap::new(),
        asking: HashMap::new(),
        me: send.clone(),
    };
    std::thread::spawn(move || worker.work(&jobs));
    send
}

struct Worker {
    server: Server,
    habits: Habits,
    recent: HashMap<String, (Instant, Reply)>,
    /// Requests for folders the person is being asked about.
    asking: HashMap<String, Vec<Answerer>>,
    me: Sender<Job>,
}

impl Worker {
    fn work(mut self, jobs: &Receiver<Job>) {
        let mut retired = false;
        loop {
            let job = if !self.asking.is_empty() {
                jobs.recv().ok()
            } else if retired {
                jobs.try_recv().ok()
            } else {
                match jobs.recv_timeout(self.habits.idle) {
                    Ok(job) => Some(job),
                    Err(_) => {
                        // Jobs that came in before this still get done.
                        (self.habits.retire)(&self.server.conn);
                        retired = true;
                        continue;
                    }
                }
            };
            match job {
                Some(job) => self.handle(job),
                None => return,
            }
        }
    }

    fn handle(&mut self, job: Job) {
        match job {
            Job::Run(work) => {
                work(&mut self.server);
                self.recent.clear(); // it may have changed something
            }
            Job::Ask { op: Op::List, address, reply } => {
                let name = url::format(&address.conn, &address.parts);
                self.recent.retain(|_, (at, _)| at.elapsed() < FRESH);
                if let Some(waiting) = self.asking.get_mut(&name) {
                    waiting.push(reply);
                } else if let Some((_, answer)) = self.recent.get(&name) {
                    reply(answer.clone());
                } else {
                    self.list(name, address, vec![reply]);
                }
            }
            Job::Ask { op: Op::Tree, address, reply } => match self.server.tree(&address) {
                Ok(tree) if tree.unreadable.is_empty() && tree.skipped.is_empty() => {
                    reply(Ok(Answer::Tree(tree.entries)));
                }
                Ok(tree) => drop(std::thread::spawn(move || {
                    let go_on = prompt::confirm_missing(&tree.unreadable, &tree.skipped);
                    reply(if go_on { Ok(Answer::Tree(tree.entries)) } else { Err("Cancelled.".into()) });
                })),
                Err(reason) => reply(Err(reason)),
            },
            // Explorer reports these failures itself, as part of the copy.
            Job::Ask { op, address, reply } => reply(self.server.run(op, &address)),
            Job::Decided { address, reason, again } => {
                let name = url::format(&address.conn, &address.parts);
                let waiting = self.asking.remove(&name).unwrap_or_default();
                if again {
                    self.list(name, address, waiting);
                } else {
                    self.answer(name, Err(reason), waiting);
                }
            }
        }
    }

    fn list(&mut self, name: String, address: Address, waiting: Vec<Answerer>) {
        match self.server.run(Op::List, &address) {
            Err(reason) => {
                // On a thread of its own, so that other work on this server goes on meanwhile.
                self.asking.insert(name.clone(), waiting);
                let (me, offer_retry) = (self.me.clone(), self.habits.offer_retry);
                std::thread::spawn(move || {
                    let again = offer_retry(&name, &reason);
                    let _ = me.send(Job::Decided { address, reason, again });
                });
            }
            answer => self.answer(name, answer, waiting),
        }
    }

    fn answer(&mut self, name: String, answer: Reply, waiting: Vec<Answerer>) {
        self.recent.insert(name, (Instant::now(), answer.clone()));
        for reply in waiting {
            reply(answer.clone());
        }
    }
}

pub fn list_once(address: &Address) -> Reply {
    Server { conn: address.conn.clone(), connection: None, interactive: false }
        .run(Op::List, address)
}

pub struct Server {
    conn: Conn,
    connection: Option<Connection>,
    interactive: bool,
}

pub struct Connection {
    /// `None` only in tests.
    child: Option<Child>,
    /// Different for every connection, because a file handle means nothing to another one.
    pub id: u64,
    pub sftp: Sftp,
    home: Option<String>,
    /// Files being read, most recent last.
    files: Vec<(String, Vec<u8>)>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Server {
    fn run(&mut self, op: Op, address: &Address) -> Reply {
        self.with(true, |connection| {
            let path = connection.path_of(address)?;
            match op {
                Op::List => connection.sftp.list(&path).map(Answer::Listing),
                Op::Read { offset, len } => connection.read(path, offset, len).map(Answer::Data),
                _ => Err(Error::Refused("Unexpected request.".into())),
            }
        })
    }

    fn tree(&mut self, address: &Address) -> Result<Tree, String> {
        self.with(true, |connection| {
            let path = connection.path_of(address)?;
            connection.sftp.tree(&path)
        })
    }

    /// Runs `work`, connecting first if needed. With `again`, work that fails because an old
    /// connection had died is run once more; that is only safe for work that changes nothing.
    pub fn with<T>(
        &mut self,
        again: bool,
        mut work: impl FnMut(&mut Connection) -> Result<T, Error>,
    ) -> Result<T, String> {
        let mut again = again && self.connection.is_some();
        loop {
            if self.connection.is_none() {
                self.connection = Some(connect(&self.conn, self.interactive)?);
            }
            let connection = self.connection.as_mut().ok_or(LOST)?;
            match work(connection) {
                Ok(value) => return Ok(value),
                Err(Error::Refused(reason)) => return Err(reason),
                Err(Error::Lost) => {
                    self.connection = None;
                    if !std::mem::take(&mut again) {
                        return Err(LOST.into());
                    }
                }
            }
        }
    }
}

impl Connection {
    pub fn read(&mut self, path: String, offset: u64, len: u32) -> Result<Vec<u8>, Error> {
        const MAX_OPEN: usize = 8;
        // Asking for the start again means a new read, which should see the current file.
        if let Some(i) = self.files.iter().position(|(p, _)| *p == path)
            && offset == 0
        {
            let (_, handle) = self.files.remove(i);
            self.sftp.close(&handle)?;
        }
        if !self.files.iter().any(|(p, _)| *p == path) {
            if self.files.len() >= MAX_OPEN {
                let (_, handle) = self.files.remove(0);
                self.sftp.close(&handle)?;
            }
            let handle = self.sftp.open(&path)?;
            self.files.push((path.clone(), handle));
        }
        let i = self.files.iter().position(|(p, _)| *p == path).ok_or(Error::Lost)?;
        let data = self.sftp.read(&self.files[i].1, offset, len)?;
        if data.is_empty() {
            let (_, handle) = self.files.remove(i);
            self.sftp.close(&handle)?;
        }
        Ok(data)
    }

    pub fn path_of(&mut self, address: &Address) -> Result<String, Error> {
        let mut path = String::new();
        if address.conn.home {
            if self.home.is_none() {
                self.home = Some(self.sftp.real_path(".")?);
            }
            path = self.home.clone().unwrap_or_default();
            path.truncate(path.trim_end_matches('/').len());
        }
        for part in &address.parts {
            path.push('/');
            path.push_str(part);
        }
        Ok(if path.is_empty() { "/".into() } else { path })
    }
}

pub fn ssh_program() -> PathBuf {
    let windows = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    PathBuf::from(windows).join(r"System32\OpenSSH\ssh.exe")
}

pub fn ssh_command(conn: &Conn) -> Command {
    let mut command = Command::new(ssh_program());
    command.creation_flags(CREATE_NO_WINDOW);
    // Only used by tests, to keep a throwaway server out of the real configuration.
    if let Some(file) = std::env::var_os("SSH_EXPLORER_SSH_CONFIG") {
        command.arg("-F").arg(file);
    }
    if let Some(port) = conn.port {
        command.arg("-p").arg(port.to_string());
    }
    if let Some(user) = &conn.user {
        command.arg("-l").arg(user);
    }
    command
}

/// True when the person's own configuration already refuses every unknown server.
fn is_strict(conn: &Conn) -> bool {
    let output = ssh_command(conn)
        .args(["-G", "--", &conn.host])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    output.is_ok_and(|o| {
        String::from_utf8_lossy(&o.stdout).lines().any(|line| {
            matches!(line.trim(), "stricthostkeychecking true" | "stricthostkeychecking yes")
        })
    })
}

/// Tests talk to Windows' own SFTP server program directly, without a network or signing in.
#[cfg(test)]
pub const TEST_HOST: &str = "test.invalid";

fn connect(conn: &Conn, interactive: bool) -> Result<Connection, String> {
    #[cfg(test)]
    if let Some((input, output)) = crate::fake::connect(&conn.host) {
        let sftp = Sftp::start(input, output, SIGN_IN).map_err(|e| format!("{e:?}"))?;
        return Ok(Connection { child: None, id: next_id(), sftp, home: None, files: Vec::new() });
    }
    #[cfg(test)]
    if conn.host == TEST_HOST {
        let mut child = Command::new(r"C:\Windows\System32\OpenSSH\sftp-server.exe")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?;
        let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            return Err("no pipes".into());
        };
        let sftp = Sftp::start(input, output, SIGN_IN).map_err(|e| format!("{e:?}"))?;
        return Ok(Connection { child: Some(child), id: next_id(), sftp, home: None, files: Vec::new() });
    }
    let mut command = ssh_command(conn);
    // Web pages can link to ssh:// addresses, so an unknown server always needs a yes.
    let checking = if is_strict(conn) { "yes" } else { "ask" };
    command.arg(format!("-oStrictHostKeyChecking={checking}"));
    command.args([
        "-oConnectTimeout=15",
        "-oServerAliveInterval=15",
        "-oServerAliveCountMax=2",
        // Settings meant for terminal sessions that would break or surprise here.
        "-oRequestTTY=no",
        "-oRemoteCommand=none",
        "-oPermitLocalCommand=no",
        "-oClearAllForwardings=yes",
        "-oForwardAgent=no",
        "-oForwardX11=no",
    ]);
    if interactive {
        let program = std::env::current_exe().map_err(|e| e.to_string())?;
        command.env("SSH_ASKPASS", program);
        command.env("SSH_ASKPASS_REQUIRE", "force");
        command.env("DISPLAY", "ssh-explorer");
        command.env(prompt::ASKPASS_FLAG, "1");
    } else {
        command.arg("-oBatchMode=yes");
    }
    command.args(["-s", "--", &conn.host, "sftp"]);
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Windows' SSH client could not be started: {e}"))?;

    let messages = Arc::new(Mutex::new(Vec::new()));
    let (Some(input), Some(output), Some(mut errors)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err("Windows' SSH client could not be started.".into());
    };
    let collected = Arc::clone(&messages);
    let collector = std::thread::spawn(move || {
        let mut buffer = [0; 1024];
        while let Ok(n @ 1..) = errors.read(&mut buffer) {
            if let Ok(mut text) = collected.lock()
                && text.len() < 8192
            {
                text.extend(&buffer[..n]);
            }
        }
    });
    match Sftp::start(input, output, SIGN_IN) {
        Ok(sftp) => Ok(Connection { child: Some(child), id: next_id(), sftp, home: None, files: Vec::new() }),
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = collector.join();
            let text = messages.lock().map(|m| String::from_utf8_lossy(&m).into_owned());
            Err(explain(&text.unwrap_or_default()))
        }
    }
}

fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn explain(messages: &str) -> String {
    let text = messages.replace('\r', "");
    match text.trim() {
        "" => "The server did not start a file session.".into(),
        text => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{Fake, What};
    use crate::submit_to;

    fn list(address: &Address, habits: Habits) -> Receiver<Reply> {
        let (send, receive) = channel();
        let reply = Box::new(move |reply| drop(send.send(reply)));
        submit_to(&address.conn, Job::Ask { op: Op::List, address: address.clone(), reply }, habits);
        receive
    }

    #[test]
    fn a_message_does_not_hold_up_other_work() {
        let s = Fake::new("asking", 2, &[10]);
        s.add("/closed", What::Folder, 0o700, (1, 11));
        let habits = Habits {
            offer_retry: |_, _| {
                std::thread::sleep(Duration::from_secs(2));
                false
            },
            ..HABITS
        };
        let closed = s.address("closed");
        let (first, second) = (list(&closed, habits), list(&closed, habits));
        let started = Instant::now();
        assert!(list(&s.address(""), habits).recv().unwrap().is_ok());
        assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
        for answer in [first, second] {
            assert!(answer.recv_timeout(Duration::from_secs(10)).unwrap().is_err());
        }
    }

    #[test]
    fn nothing_gets_lost_when_a_worker_ends() {
        let s = Fake::new("ending", 2, &[10]);
        let habits = Habits { idle: Duration::from_micros(200), ..HABITS };
        for n in 0..300 {
            let answer = list(&s.address(""), habits);
            assert!(answer.recv_timeout(Duration::from_secs(10)).expect("no answer").is_ok());
            std::thread::sleep(Duration::from_micros(n % 40 * 20));
        }
    }
}
