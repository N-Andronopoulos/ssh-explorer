//! Gives the helper's windows the current Windows look instead of the one from the nineties, and
//! both programs their name and version.

include!("version.rs");

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=version.rs");
    let plugin = version_resource("SSH folders for Explorer", "ssh_explorer.dll");
    println!("cargo::rustc-link-arg-cdylib={plugin}");
    let helper = version_resource("SSH folders for Explorer helper", "ssh-explorer-host.exe");
    println!("cargo::rustc-link-arg-bin=ssh-explorer-host={helper}");
    for argument in [
        "/MANIFEST:EMBED",
        "/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' \
         processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'",
    ] {
        println!("cargo::rustc-link-arg-bin=ssh-explorer-host={argument}");
    }
}
