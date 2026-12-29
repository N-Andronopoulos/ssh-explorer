# SSH folders for Explorer

[![xkcd 1284, Improved Keyboard: someone installs a keyboard a friend recommends, and can no longer type a reply](https://imgs.xkcd.com/comics/improved_keyboard.png)](https://xkcd.com/1284/)

*[Improved Keyboard](https://xkcd.com/1284/) by Randall Munroe, xkcd,
[CC BY-NC 2.5](https://creativecommons.org/licenses/by-nc/2.5/)*

Type `ssh://user@server/path` in a Windows 11 Explorer window and browse the server like any
other folder. It uses Windows' own OpenSSH, so your keys, `~/.ssh/config` and known servers apply.

- `ssh://server/` is the top folder, `ssh://server/~` your home folder. Without the slash you also
  get the top folder, because Windows adds it.
- Names from `~/.ssh/config` work too. Type them with the same capital letters.
- Copy files and folders out with Ctrl+C or by dragging.
- Music and video play straight from the server, without downloading first, in VLC, mpv, MPC or
  PotPlayer. If your usual player is another one, VLC is used when installed.
- The right-click menu has New folder, Rename, Delete, Cut, Copy, Paste, Open with, Copy address
  and Properties. Files can also be pasted or dropped in from this PC.
- **Open terminal here**, in the right-click menu of a folder or its empty space, starts an SSH
  session in that folder. On Windows servers it starts in your home folder.
- **New folder** and **Open terminal here** are also buttons in the bar above the files. The other
  right-click entries are under **Show more options**, or press Shift while right-clicking.
- Explorer's own **New** menu makes folders and empty files. Its Shortcut and Compressed Folder
  entries are not supported; Windows builds those only on real drives.
- **Delete is permanent.** Servers have no Recycle Bin, so it always asks first. Undo does not
  work on servers either.
- Cut and Paste moves within one server. Between this PC and a server, or two servers, it copies
  and leaves the original in place.
- Double-click opens a file, and saving it (Ctrl+S) saves it on the server a moment later. If the
  file changed there meanwhile, or is marked read-only, you are asked first. Saving works for a day
  after opening or the last save; then open the file again.
- "Save as" into an SSH folder does not work: programs only accept real drives there.

## Install and remove

Needs Windows 11 on a 64-bit Intel or AMD PC.

Download `ssh-explorer-setup.exe` from the
[latest release](https://github.com/N-Andronopoulos/ssh-explorer/releases/latest) and run it. The
file is not signed, so Windows may warn about it. Or, once winget has accepted the package:

    winget install NAndronopoulos.SSHExplorer

It installs for the current user, without administrator rights. Remove it in Settings > Apps >
Installed apps, or with `winget uninstall NAndronopoulos.SSHExplorer`.

After an update, sign out and in (or restart Explorer) to switch to the new version.

Options: `/quiet`, `/uninstall`, and `/log`, which records opened addresses in
`%LOCALAPPDATA%\Programs\ssh-explorer\debug.log`. Installing again without `/log` turns that off.

## Build

Needs Rust and the Visual Studio C++ build tools.

    powershell -ExecutionPolicy Bypass -File scripts\build.ps1
    cargo test --workspace

The first command leaves the installer at `dist\ssh-explorer-setup.exe`. The installer's tests
write test keys to your registry and remove them again.

`ssh-explorer-host.exe list ssh://server/path`, in the install folder, lists a folder without
Explorer, which helps to tell connection problems from Explorer problems.

## Releases

Set the same version in `Cargo.toml` and `setup/Cargo.toml`, then push a tag such as `v0.1.0`.
GitHub Actions tests it and prepares a draft release with the installer and the winget files.
Nothing is public until the draft is published by hand.

### winget

After publishing the release, start **Actions > Winget > Run workflow** with its tag. It opens a
pull request on [microsoft/winget-pkgs](https://github.com/microsoft/winget-pkgs) from your GitHub
account. Microsoft checks it; once merged, `winget install NAndronopoulos.SSHExplorer` works. For
the first one, a bot asks you to accept Microsoft's contributor agreement.

This needs a one-time secret in Settings > Secrets and variables > Actions, named `WINGET_TOKEN`:
a GitHub personal access token of the kind "classic" with only the `public_repo` scope.

## License

MIT, see `LICENSE`, except for the comic above. The libraries it includes are listed in `THIRD-PARTY-LICENSES.txt`.
