//! "Open terminal here": an ordinary SSH session in the person's own terminal program, which
//! starts in the folder.

use ssh_explorer::url::Address;
use windows::Win32::UI::Shell::{SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows_core::{HSTRING, PCWSTR};

use crate::change::Stop;
use crate::{connection, on};

pub fn open(address: &Address) -> Result<(), Stop> {
    // A session starts in the home folder by itself.
    let command = if address.conn.home && address.parts.is_empty() {
        None
    } else {
        let folder = address.clone();
        go_to(&on(&address.conn, true, move |c| c.path_of(&folder)).map_err(Stop::Failed)?)
    };
    let program = HSTRING::from(connection::ssh_program().as_os_str());
    let arguments = HSTRING::from(arguments(address, command));
    // Not our own folder, which could then not be removed while the terminal is open.
    let start = HSTRING::from(std::env::var_os("USERPROFILE").unwrap_or_default());
    // Not `Command`: that would hand our pipes to the terminal, and this gives it a window.
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC,
        lpFile: PCWSTR(program.as_ptr()),
        lpParameters: PCWSTR(arguments.as_ptr()),
        lpDirectory: PCWSTR(start.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }
        .map_err(|e| Stop::Failed(format!("The terminal could not be started.\n\n{}", e.message())))
}

/// What the server runs: go to the folder, then start the person's usual shell. If the folder
/// can't be entered, the shell says so and starts at home. `None` for Windows servers, whose
/// shells don't understand this; the session then starts at home as well.
fn go_to(path: &str) -> Option<String> {
    let b = path.as_bytes();
    let is_windows = b.len() >= 3 && b[1].is_ascii_alphabetic() && b[2] == b':' && matches!(b.get(3), None | Some(b'/'));
    // In single quotes nothing has a special meaning except the quote itself.
    (!is_windows).then(|| format!("cd '{}'; exec $SHELL -l", path.replace('\'', r"'\''")))
}

fn arguments(address: &Address, command: Option<String>) -> String {
    let mut all: Vec<String> = connection::ssh_command(&address.conn)
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    all.extend(["-oRemoteCommand=none", "-t", "--", &address.conn.host].map(String::from));
    all.extend(command);
    all.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ")
}

/// Quotes an argument the way Windows programs take their command line apart.
fn quote(argument: &str) -> String {
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for c in argument.chars() {
        if c == '"' {
            out.push_str(&"\\".repeat(backslashes + 1));
        }
        backslashes = if c == '\\' { backslashes + 1 } else { 0 };
        out.push(c);
    }
    out.push_str(&"\\".repeat(backslashes));
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ssh_explorer::url;
    use windows::Win32::UI::Shell::CommandLineToArgvW;

    fn split(line: &str) -> Vec<String> {
        let line = HSTRING::from(format!("ssh.exe {line}"));
        let mut count = 0;
        unsafe {
            let all = CommandLineToArgvW(&line, &mut count);
            (1..count as usize).map(|i| (*all.add(i)).to_string().unwrap()).collect()
        }
    }

    #[test]
    fn names_cannot_become_commands() {
        assert_eq!(go_to("/srv/a b").unwrap(), "cd '/srv/a b'; exec $SHELL -l");
        assert_eq!(go_to("/x'; rm -rf ~ #").unwrap(), r"cd '/x'\''; rm -rf ~ #'; exec $SHELL -l");
        assert_eq!(go_to("/C:/Users/me"), None);
        assert!(go_to("/").is_some());
    }

    #[test]
    fn ssh_gets_every_argument_whole() {
        let address = url::parse("ssh://me@Server:2222/a").unwrap();
        let command = go_to("/it's \"q\" $(x) `y` %PATH% ü;&|\"").unwrap();
        assert_eq!(
            split(&arguments(&address, Some(command.clone()))),
            ["-p", "2222", "-l", "me", "-oRemoteCommand=none", "-t", "--", "Server", &command]
        );
        for hard in ["", r"a\", r#"a\"b"#, r#"\\""#] {
            assert_eq!(split(&quote(hard)), [hard]);
        }
    }
}
