//! Turns remote names into names Windows can store.

use std::collections::HashSet;

/// Replaces what Windows forbids. The result is always one safe path component.
pub fn local_name(remote: &str) -> String {
    let mut name: String = remote
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    if name.ends_with(['.', ' ']) {
        name.pop();
        name.push('_');
    }
    let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let numbered = |prefix: &str| {
        stem.strip_prefix(prefix)
            .is_some_and(|n| matches!(n, "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"))
    };
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$");
    if name.is_empty() || reserved || numbered("COM") || numbered("LPT") {
        name.insert(0, '_');
    }
    name
}

/// Windows treats `A` and `a` as one name, so the second becomes `a (2)`.
pub fn unique_name(remote: &str, used: &mut HashSet<String>) -> String {
    let name = local_name(remote);
    let mut candidate = name.clone();
    let mut n = 2;
    while !used.insert(candidate.to_lowercase()) {
        candidate = match name.rsplit_once('.') {
            Some((stem, ext)) if !stem.is_empty() => format!("{stem} ({n}).{ext}"),
            _ => format!("{name} ({n})"),
        };
        n += 1;
    }
    candidate
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forbidden_names_become_safe() {
        for (remote, local) in [
            ("a.txt", "a.txt"),
            ("12:30?.log", "12_30_.log"),
            ("a\\..\\b", "a_.._b"),
            ("file:stream", "file_stream"),
            ("dot.", "dot_"),
            ("..", "._"),
            ("nul", "_nul"),
            ("Com1.txt", "_Com1.txt"),
            ("common", "common"),
            (".bashrc", ".bashrc"),
        ] {
            assert_eq!(local_name(remote), local);
        }
    }

    #[test]
    fn names_differing_in_case_stay_apart() {
        let mut used = HashSet::new();
        let names: Vec<_> =
            ["Read.me", "read.me", "a:b", "a?b"].iter().map(|n| unique_name(n, &mut used)).collect();
        assert_eq!(names, ["Read.me", "read (2).me", "a_b", "a_b (2)"]);
    }
}
