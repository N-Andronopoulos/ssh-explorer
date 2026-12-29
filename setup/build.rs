//! Makes sure the files this program embeds exist, and rebuilds when they change. Also gives the
//! program its name and version.

include!("../version.rs");

fn main() {
    println!("cargo::rerun-if-changed=../version.rs");
    let setup = version_resource("SSH folders for Explorer setup", "ssh-explorer-setup.exe");
    println!("cargo::rustc-link-arg-bins={setup}");
    for file in ["ssh_explorer.dll", "ssh-explorer-host.exe"] {
        let path = format!("{}/../target/release/{file}", env!("CARGO_MANIFEST_DIR"));
        assert!(std::path::Path::new(&path).exists(), "{file} is missing: run scripts/build.ps1");
        println!("cargo::rerun-if-changed={path}");
    }
}
