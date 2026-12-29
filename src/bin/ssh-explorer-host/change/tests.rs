//! Runs every change through the SFTP server program that Windows ships; see `connect`.

use super::*;
use std::cell::RefCell;

struct Robot {
    delete: bool,
    choice: Choice,
    /// Cancels once this many bytes are done.
    stop_at: u64,
    asked: RefCell<Vec<String>>,
}

impl Robot {
    fn new(choice: Choice) -> Self {
        Robot { delete: true, choice, stop_at: u64::MAX, asked: RefCell::default() }
    }
}

impl Ui for Robot {
    fn confirm_delete(&self, _: &[String], _: &Conn) -> bool {
        self.delete
    }

    fn replace(&self, names: &[String]) -> Choice {
        self.asked.borrow_mut().extend(names.iter().cloned());
        self.asked.borrow_mut().sort();
        self.choice
    }

    fn step(&self, _: &str, done: u64, _: u64) -> bool {
        done < self.stop_at
    }
}

pub struct Place {
    root: PathBuf,
}

impl Place {
    pub fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("sshx-change-{name}-{}", std::process::id()));
        fs::create_dir_all(root.join("server")).unwrap();
        fs::create_dir_all(root.join("pc")).unwrap();
        Place { root }
    }

    pub fn server(&self, path: &str) -> PathBuf {
        self.root.join("server").join(path)
    }

    pub fn pc(&self, path: &str) -> PathBuf {
        self.root.join("pc").join(path)
    }

    pub fn address(&self, path: &str) -> Address {
        let text = format!("{}/{path}", self.root.join("server").to_str().unwrap().replace('\\', "/"));
        let parts = text.split('/').filter(|p| !p.is_empty()).map(str::to_owned).collect();
        let conn = Conn { user: None, host: crate::connection::TEST_HOST.into(), port: None, home: false };
        Address { conn, parts }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write(path: impl AsRef<Path>, text: impl AsRef<[u8]>) {
    fs::create_dir_all(path.as_ref().parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn read(path: impl AsRef<Path>) -> String {
    fs::read_to_string(path).unwrap()
}

fn list(path: impl AsRef<Path>) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(path)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| n.to_string()).collect()
}

fn path(path: PathBuf) -> String {
    path.to_str().unwrap().to_owned()
}

#[test]
fn new_folders_and_renaming() {
    let p = Place::new("rename");
    let here = p.address("");
    assert_eq!(create(&here, "New folder", true), Ok("New folder".into()));
    assert_eq!(create(&here, "New folder", true), Ok("New folder (2)".into()));
    assert_eq!(create(&here, "n.v.txt", false), Ok("n.v.txt".into()));
    write(p.server("n.v.txt"), "kept");
    assert_eq!(create(&here, "n.v.txt", false), Ok("n.v (2).txt".into()));
    assert_eq!((read(p.server("n.v.txt")), read(p.server("n.v (2).txt"))), ("kept".into(), "".into()));
    assert!(create(&here, "../x", false).is_err());
    fs::remove_file(p.server("n.v.txt")).unwrap();
    fs::remove_file(p.server("n.v (2).txt")).unwrap();
    rename(&here, "New folder", "ü é").unwrap();
    write(p.server("a.txt"), "a");
    write(p.server("b.txt"), "b");
    assert!(rename(&here, "a.txt", "b.txt").is_err(), "must not replace");
    assert!(rename(&here, "a.txt", "../x").is_err());
    assert!(rename(&here, "a.txt", "..").is_err());
    assert!(rename(&here, "missing", "x").is_err());
    rename(&here, "a.txt", "A.txt").unwrap();
    assert_eq!(list(p.server("")), ["A.txt", "New folder (2)", "b.txt", "ü é"]);
    assert_eq!((read(p.server("A.txt")), read(p.server("b.txt"))), ("a".into(), "b".into()));
}

#[test]
fn deleting_stays_inside_the_folder() {
    let p = Place::new("delete");
    let here = p.address("");
    write(p.server("d/sub/deep/1"), "x");
    write(p.server("d/2"), "x");
    write(p.server("keep.txt"), "x");
    write(p.server("outside/precious.txt"), "x");
    // Links to a folder outside: one inside the deleted folder, one deleted by itself.
    for link in ["d/link", "link"] {
        let done = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(p.server(link).to_str().unwrap().replace('/', "\\"))
            .arg(p.server("outside"))
            .output()
            .unwrap();
        assert!(done.status.success());
    }
    let no = Robot { delete: false, ..Robot::new(Choice::Cancel) };
    assert_eq!(delete(&here, &names(&["d"]), &no), Err(Stop::Cancelled));
    assert!(p.server("d/2").exists());

    let yes = Robot::new(Choice::Cancel);
    let result = delete(&here, &names(&["d", "link"]), &yes);
    assert_eq!(read(p.server("outside/precious.txt")), "x", "followed a link: {result:?}");
    assert!(p.server("keep.txt").exists());
    assert!(!p.server("d/2").exists() && !p.server("d/sub").exists(), "{result:?}");
    assert_eq!((result, list(p.server(""))), (Ok(()), names(&["keep.txt", "outside"])));
    assert!(delete(&here, &names(&[".."]), &yes).is_err());
    assert_eq!(delete(&here, &names(&["never-there"]), &yes), Ok(()));
}

#[test]
fn copying_to_the_server() {
    let p = Place::new("put");
    let here = p.address("");
    let big: Vec<u8> = (0..2_500_001u32).map(|i| (i % 251) as u8).collect();
    write(p.pc("d/big.bin"), &big);
    write(p.pc("d/sub/φ.txt"), "new");
    write(p.pc("d/zero"), "");
    fs::create_dir_all(p.pc("d/empty")).unwrap();
    let old = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_588_748_889);
    File::options().write(true).open(p.pc("d/sub/φ.txt")).unwrap().set_modified(old).unwrap();
    let paths = [path(p.pc("d"))];

    let robot = Robot::new(Choice::Cancel);
    put(&here, &paths, &robot).unwrap();
    assert!(robot.asked.borrow().is_empty());
    assert!(fs::read(p.server("d/big.bin")).unwrap() == big);
    assert_eq!(list(p.server("d")), ["big.bin", "empty", "sub", "zero"]);
    assert_eq!(fs::metadata(p.server("d/sub/φ.txt")).unwrap().modified().unwrap(), old);

    // Again, with a file that must survive or be replaced depending on the answer.
    write(p.server("d/sub/φ.txt"), "old");
    write(p.server("d/other"), "other");
    let robot = Robot::new(Choice::Cancel);
    assert_eq!(put(&here, &paths, &robot), Err(Stop::Cancelled));
    assert_eq!(*robot.asked.borrow(), ["d/big.bin", "d/sub/φ.txt", "d/zero"]);
    put(&here, &paths, &Robot::new(Choice::Skip)).unwrap();
    assert_eq!(read(p.server("d/sub/φ.txt")), "old");
    put(&here, &paths, &Robot::new(Choice::Replace)).unwrap();
    assert_eq!(read(p.server("d/sub/φ.txt")), "new");
    assert_eq!(read(p.server("d/other")), "other");
    assert_eq!(list(p.server("d")), ["big.bin", "empty", "other", "sub", "zero"], "leftovers");

    // Cancelling part way keeps the old file and leaves nothing behind.
    write(p.server("d/big.bin"), "precious");
    let robot = Robot { stop_at: 1_500_000, ..Robot::new(Choice::Replace) };
    assert_eq!(put(&p.address("d"), &[path(p.pc("d/big.bin"))], &robot), Err(Stop::Cancelled));
    assert_eq!(read(p.server("d/big.bin")), "precious");
    assert_eq!(list(p.server("d")), ["big.bin", "empty", "other", "sub", "zero"], "leftovers");

    // A file never replaces a folder, nor the other way around.
    fs::create_dir_all(p.server("x/zero")).unwrap();
    assert!(put(&p.address("x"), &[path(p.pc("d/zero"))], &Robot::new(Choice::Replace)).is_err());
    write(p.server("y/d"), "file");
    assert!(put(&p.address("y"), &paths, &Robot::new(Choice::Replace)).is_err());
    assert_eq!(read(p.server("y/d")), "file");
}

#[test]
fn copying_and_moving_on_the_server() {
    let p = Place::new("bring");
    write(p.server("a/f.txt"), "f");
    write(p.server("a/d/g.txt"), "g");
    write(p.server("b/f.txt"), "other");
    let (a, b) = (p.address("a"), p.address("b"));
    let cancel = Robot::new(Choice::Cancel);

    bring(&a, &a, &names(&["f.txt", "d"]), false, &cancel).unwrap();
    bring(&a, &a, &names(&["f.txt"]), false, &cancel).unwrap();
    assert_eq!(list(p.server("a")), ["d", "d - Copy", "f - Copy (2).txt", "f - Copy.txt", "f.txt"]);
    assert_eq!(read(p.server("a/d - Copy/g.txt")), "g");

    assert!(bring(&p.address("a/d"), &a, &names(&["d"]), false, &cancel).is_err());
    assert!(bring(&p.address("a/d"), &a, &names(&["d"]), true, &cancel).is_err());

    assert_eq!(bring(&b, &a, &names(&["f.txt", "d"]), true, &cancel), Err(Stop::Cancelled));
    assert_eq!((read(p.server("b/f.txt")), list(p.server("b"))), ("other".into(), names(&["f.txt"])));
    bring(&b, &a, &names(&["f.txt", "d"]), true, &Robot::new(Choice::Skip)).unwrap();
    assert_eq!((read(p.server("b/f.txt")), read(p.server("a/f.txt"))), ("other".into(), "f".into()));
    assert_eq!(read(p.server("b/d/g.txt")), "g");
    assert!(!p.server("a/d").exists());
    bring(&b, &a, &names(&["f.txt"]), true, &Robot::new(Choice::Replace)).unwrap();
    assert_eq!(read(p.server("b/f.txt")), "f");
    assert!(!p.server("a/f.txt").exists());

    fs::create_dir_all(p.server("a/d")).unwrap();
    assert!(bring(&b, &a, &names(&["d"]), true, &Robot::new(Choice::Replace)).is_err());
    assert_eq!(read(p.server("b/d/g.txt")), "g");
}

// With Unix owners and permissions.

use crate::fake::{Fake, What};

const ALICE: u32 = 1;
const BOB: u32 = 2;
const DEV: u32 = 10;

fn file(text: &str) -> What {
    What::File(text.into())
}

#[test]
fn copies_do_not_gain_powers() {
    let s = Fake::new("setuid", 0, &[0]);
    s.add("/home", What::Folder, 0o755, (ALICE, DEV));
    s.add("/home/tool", file("x"), 0o4755, (ALICE, DEV));
    s.add("/srv", What::Folder, 0o755, (0, 0));
    let robot = Robot::new(Choice::Replace);
    bring(&s.address("srv"), &s.address("home"), &names(&["tool"]), false, &robot).unwrap();
    let copy = s.get("/srv/tool").unwrap();
    assert_eq!((copy.owner, copy.mode), ((0, 0), 0o755));

    // Saving keeps both the owner and those permissions.
    let p = Place::new("setuid");
    write(p.pc("tool"), "new");
    put_file(&s.address("home/tool"), &p.pc("tool"), true).unwrap();
    let saved = s.get("/home/tool").unwrap();
    assert_eq!((saved.owner, saved.mode, s.text("/home/tool").as_str()), ((ALICE, DEV), 0o4755, "new"));
}

#[test]
fn copies_of_folders_stay_private() {
    let s = Fake::new("folders", BOB, &[DEV]);
    s.add("/h", What::Folder, 0o755, (BOB, DEV));
    s.add("/h/private", What::Folder, 0o700, (BOB, DEV));
    s.add("/h/private/a", file("a"), 0o644, (BOB, DEV));
    s.add("/h/private/closed", What::Folder, 0o500, (BOB, DEV));
    s.add("/h/private/closed/b", file("b"), 0o644, (BOB, DEV));
    let here = s.address("h");
    bring(&here, &here, &names(&["private"]), false, &Robot::new(Choice::Cancel)).unwrap();
    assert_eq!(s.get("/h/private - Copy").unwrap().mode, 0o700);
    assert_eq!(s.get("/h/private - Copy/closed").unwrap().mode, 0o500);
    assert_eq!(s.text("/h/private - Copy/closed/b"), "b");
}

#[test]
fn private_files_are_never_open_to_others() {
    let s = Fake::new("private", BOB, &[DEV]);
    s.add("/h", What::Folder, 0o755, (BOB, DEV));
    s.add("/h/key", file("old"), 0o600, (BOB, DEV));
    let p = Place::new("private");
    write(p.pc("key"), "new");
    put_file(&s.address("h/key"), &p.pc("key"), true).unwrap();
    assert_eq!((s.text("/h/key").as_str(), s.get("/h/key").unwrap().mode), ("new", 0o600));
    assert_eq!(s.disk().unfinished, [0o600]);
}

#[test]
fn shared_files_stay_with_their_owner() {
    let s = Fake::new("shared", BOB, &[20, DEV]);
    let p = Place::new("shared");
    write(p.pc("f"), "new");
    s.add("/team", What::Folder, 0o770, (ALICE, DEV));
    s.add("/team/plan", file("older and longer"), 0o660, (ALICE, DEV));
    put_file(&s.address("team/plan"), &p.pc("f"), true).unwrap();
    let plan = s.get("/team/plan").unwrap();
    assert_eq!((plan.owner, plan.mode, s.text("/team/plan").as_str()), ((ALICE, DEV), 0o660, "new"));

    // Alice lets others only read this one.
    s.add("/team/rules", file("old"), 0o640, (ALICE, DEV));
    let refused = put_file(&s.address("team/rules"), &p.pc("f"), true);
    assert_eq!((refused, s.text("/team/rules").as_str()), (Err(DENIED.into()), "old"));

    // His own file with another group.
    s.add("/team/mine", file("old"), 0o640, (BOB, DEV));
    put_file(&s.address("team/mine"), &p.pc("f"), true).unwrap();
    assert_eq!(s.get("/team/mine").unwrap().owner, (BOB, DEV));

    // The file may be changed, but its folder not.
    s.add("/etc", What::Folder, 0o755, (0, 0));
    s.add("/etc/config", file("old"), 0o666, (0, 0));
    put_file(&s.address("etc/config"), &p.pc("f"), true).unwrap();
    assert_eq!((s.text("/etc/config").as_str(), s.get("/etc/config").unwrap().owner), ("new", (0, 0)));
    assert_eq!(put_file(&s.address("etc/new"), &p.pc("f"), false), Err(DENIED.into()));
    assert_eq!(
        s.names(),
        ["", "/etc", "/etc/config", "/team", "/team/mine", "/team/plan", "/team/rules"]
    );
}

#[test]
fn one_bad_item_does_not_stop_the_rest() {
    let s = Fake::new("bad", BOB, &[DEV]);
    s.add("/h", What::Folder, 0o755, (BOB, DEV));
    s.add("/h/d", What::Folder, 0o755, (BOB, DEV));
    s.add("/h/d/a broken", What::Link("/nowhere".into()), 0o777, (BOB, DEV));
    s.add("/h/d/b secret", file("x"), 0o600, (ALICE, DEV));
    s.add("/h/d/caf?", file("x"), 0o644, (BOB, DEV));
    s.add("/h/d/z", file("z"), 0o644, (BOB, DEV));
    let here = s.address("h");
    let result = bring(&here, &here, &names(&["d"]), false, &Robot::new(Choice::Cancel));
    let Err(Stop::Failed(text)) = result else { panic!("{result:?}") };
    for name in ["a broken", "b secret", "caf\u{fffd}"] {
        assert!(text.contains(name), "{name} is not in: {text}");
    }
    assert_eq!(s.text("/h/d - Copy/z"), "z");
    assert_eq!(s.names().iter().filter(|n| n.starts_with("/h/d - Copy/")).count(), 1);
}
