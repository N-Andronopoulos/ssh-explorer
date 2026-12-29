//! One program that installs, updates and removes the plugin. No administrator rights needed.
//!
//! `/uninstall` removes it, `/quiet` shows nothing, and `/log` records opened addresses in
//! `debug.log` in the install folder.

#![windows_subsystem = "windows"]

mod install;

use windows::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
use windows::Win32::UI::WindowsAndMessaging::{
    IDOK, MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MB_OKCANCEL, MESSAGEBOX_RESULT,
    MESSAGEBOX_STYLE, MessageBoxW,
};
use windows_core::{HSTRING, w};

use install::Place;

const RESTART: &str = "\n\nExplorer is still using the previous version. To finish, sign out and \
                       back in, or restart Explorer from Task Manager.";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).map(|a| a.to_lowercase()).collect();
    let has = |name: &str| args.iter().any(|a| a == name);
    if let Some(unknown) = args.iter().find(|a| !["/uninstall", "/quiet", "/log"].contains(&a.as_str())) {
        show(&format!("Unknown option: {unknown}"), MB_OK | MB_ICONERROR);
        std::process::exit(2);
    }
    let (remove, quiet) = (has("/uninstall"), has("/quiet"));
    let question = if remove {
        "Remove SSH folders from Explorer?\n\nYour SSH keys and settings are not touched."
    } else {
        "Install SSH folders for Explorer?\n\nYou can then type addresses such as \
         ssh://user@server/path in any Explorer window. This is installed for you only."
    };
    if !quiet && show(question, MB_OKCANCEL | MB_ICONINFORMATION) != IDOK {
        return;
    }
    let result = Place::real().and_then(|place| {
        if remove {
            install::uninstall(&place)
        } else {
            let setup = std::env::current_exe().map_err(|e| e.to_string())?;
            install::install(&place, &setup, has("/log"))
        }
    });
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    match result {
        Ok(in_use) if !quiet => {
            let done = if remove {
                "SSH folders have been removed."
            } else {
                "Installed. Open an Explorer window and type an address such as:\n\nssh://user@server/path"
            };
            let more = if in_use { RESTART } else { "" };
            show(&format!("{done}{more}"), MB_OK | MB_ICONINFORMATION);
        }
        Ok(_) => {}
        Err(reason) => {
            if !quiet {
                show(&reason, MB_OK | MB_ICONERROR);
            }
            std::process::exit(1);
        }
    }
}

fn show(text: &str, style: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    unsafe { MessageBoxW(None, &HSTRING::from(text), w!("SSH folders for Explorer"), style) }
}
