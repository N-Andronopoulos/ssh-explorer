// Shared by both build scripts: the name, version and publisher that Windows shows in a
// program's Properties. Written as a compiled resource, which the linker takes as it is, so the
// build needs no resource compiler.

/// Writes the resource and returns its path.
fn version_resource(description: &str, file: &str) -> String {
    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let mut numbers = version.split('.').map(|n| n.parse::<u32>().unwrap());
    let mut next = || numbers.next().unwrap_or(0);
    let (high, low) = (next() << 16 | next(), next() << 16);

    let mut fixed = Vec::new();
    // Signature, format 1.0, file version, product version, flags mask and flags, Windows,
    // program, no subtype, no date.
    for n in [0xFEEF04BD, 0x10000, high, low, high, low, 0x3F, 0, 0x40004, 1, 0, 0, 0] {
        fixed.extend(u32::to_le_bytes(n));
    }
    let texts = [
        ("CompanyName", "Nikolas Andronopoulos"),
        ("FileDescription", description),
        ("FileVersion", &version),
        ("InternalName", file),
        ("LegalCopyright", "Copyright (c) 2026 Nikolas Andronopoulos. MIT License."),
        ("OriginalFilename", file),
        ("ProductName", "SSH folders for Explorer"),
        ("ProductVersion", &version),
    ];
    let texts = texts.map(|(name, text)| {
        let value = wide(text);
        block(name, value.len() / 2, true, &value, &[])
    });
    // US English, Unicode.
    let table = block("040904B0", 0, true, &[], &texts);
    let language = block("Translation", 4, false, &[0x09, 0x04, 0xB0, 0x04], &[]);
    let data = block("VS_VERSION_INFO", fixed.len(), false, &fixed, &[
        block("StringFileInfo", 0, true, &[], &[table]),
        block("VarFileInfo", 0, true, &[], &[language]),
    ]);

    // An empty entry marks the file as a resource file. Then type 16 (version), number 1.
    let mut out = entry(0, 0, 0, 0, &[]);
    out.extend(entry(16, 1, 0x30, 0x0409, &data));
    let path = format!("{}/{file}.res", std::env::var("OUT_DIR").unwrap());
    std::fs::write(&path, out).unwrap();
    path
}

fn wide(text: &str) -> Vec<u8> {
    text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()
}

fn pad(out: &mut Vec<u8>) {
    out.resize(out.len().next_multiple_of(4), 0);
}

fn block(name: &str, value_len: usize, is_text: bool, value: &[u8], inside: &[Vec<u8>]) -> Vec<u8> {
    let mut out = vec![0; 2];
    out.extend((value_len as u16).to_le_bytes());
    out.extend((is_text as u16).to_le_bytes());
    out.extend(wide(name));
    pad(&mut out);
    out.extend(value);
    for part in inside {
        pad(&mut out);
        out.extend(part);
    }
    let len = out.len() as u16;
    out[..2].copy_from_slice(&len.to_le_bytes());
    out
}

fn entry(kind: u16, number: u16, flags: u16, language: u16, data: &[u8]) -> Vec<u8> {
    let mut out = (data.len() as u32).to_le_bytes().to_vec();
    out.extend(32u32.to_le_bytes());
    for n in [0xFFFF, kind, 0xFFFF, number, 0, 0, flags, language, 0, 0, 0, 0] {
        out.extend(u16::to_le_bytes(n));
    }
    out.extend(data);
    pad(&mut out);
    out
}
