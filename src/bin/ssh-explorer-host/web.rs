//! A tiny web server for media players on this PC, so they can play a remote file and jump
//! around in it without downloading it first.
//!
//! It listens on this PC only, and each file has an address nobody can guess.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read as _, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};

/// Reads up to `len` bytes at an offset; empty at the end of the file.
pub type Read = Arc<dyn Fn(u64, u32) -> Result<Vec<u8>, String> + Send + Sync>;

#[derive(Clone)]
struct Shared {
    size: u64,
    read: Read,
}

struct Server {
    port: u16,
    files: Arc<Mutex<HashMap<String, Shared>>>,
}

static SERVER: Mutex<Option<Server>> = Mutex::new(None);

/// Small at first, so that playing and jumping start quickly.
const FIRST: u64 = 128 * 1024;
const BLOCK: u64 = 1 << 20;

/// Returns the address a player can open. It works for as long as this process runs.
pub fn share(name: &str, size: u64, read: Read) -> Result<String, String> {
    let mut server = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    if server.is_none() {
        *server = Some(start().map_err(|e| e.to_string())?);
    }
    let server = server.as_ref().ok_or("No server.")?;
    let path = format!("/{}/{}", secret()?, encode(name));
    let url = format!("http://127.0.0.1:{}{path}", server.port);
    server.files.lock().unwrap_or_else(|e| e.into_inner()).insert(path, Shared { size, read });
    Ok(url)
}

fn secret() -> Result<String, String> {
    let mut bytes = [0; 16];
    unsafe { BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG) }
        .ok()
        .map_err(|e| e.message().to_string())?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn encode(name: &str) -> String {
    name.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(),
            b => format!("%{b:02X}"),
        })
        .collect()
}

fn start() -> io::Result<Server> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    let files = Arc::new(Mutex::new(HashMap::new()));
    let shared = Arc::clone(&files);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let files = Arc::clone(&shared);
            std::thread::spawn(move || drop(answer(stream, &files)));
        }
    });
    Ok(Server { port, files })
}

fn answer(mut stream: TcpStream, files: &Mutex<HashMap<String, Shared>>) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    // No limit on writing: a paused player stops taking data for as long as it is paused.
    let mut lines = BufReader::new(stream.try_clone()?.take(16 * 1024)).lines();
    let request = lines.next().ok_or(io::ErrorKind::UnexpectedEof)??;
    let mut range = None;
    for line in lines {
        let line = line?;
        if line.is_empty() {
            break;
        }
        if let Some((key, value)) = line.split_once(':')
            && key.eq_ignore_ascii_case("range")
        {
            range = Some(value.trim().to_owned());
        }
    }
    let mut words = request.split(' ');
    let (method, path) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
    let file = files.lock().unwrap_or_else(|e| e.into_inner()).get(path).cloned();
    let (Some(file), true) = (file, matches!(method, "GET" | "HEAD")) else {
        return stream.write_all(
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
    };
    let size = file.size;
    let (status, start, end) = match range.as_deref().map(|r| parse_range(r, size)) {
        None | Some(Range::Ignore) => ("200 OK", 0, size),
        Some(Range::Part(start, end)) => ("206 Partial Content", start, end),
        Some(Range::Outside) => {
            return write!(
                stream,
                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{size}\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
    };
    let mut head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\n\
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n",
        content_type(path),
        end - start
    );
    if status.starts_with("206") {
        head += &format!("Content-Range: bytes {start}-{}/{size}\r\n", end - 1);
    }
    stream.write_all((head + "\r\n").as_bytes())?;
    if method == "HEAD" {
        return Ok(());
    }
    let (mut at, mut step) = (start, FIRST);
    while at < end {
        // Ending early closes the connection, which the player notices as a broken stream.
        let part = (file.read)(at, step.min(end - at) as u32).map_err(io::Error::other)?;
        if part.is_empty() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        stream.write_all(&part)?;
        at += part.len() as u64;
        step = BLOCK;
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
enum Range {
    /// From, and up to but not including.
    Part(u64, u64),
    Outside,
    /// Not understood; HTTP says to send everything then.
    Ignore,
}

fn parse_range(text: &str, size: u64) -> Range {
    let Some((from, to)) = text.strip_prefix("bytes=").and_then(|r| r.split_once('-')) else {
        return Range::Ignore;
    };
    let (start, end) = match (from.parse::<u64>(), to.parse::<u64>()) {
        (Ok(from), Ok(to)) if from <= to => (from, to.saturating_add(1).min(size)),
        (Ok(from), Err(_)) if to.is_empty() => (from, size),
        (Err(_), Ok(last)) if from.is_empty() => (size - last.min(size), size),
        _ => return Range::Ignore,
    };
    if start < end { Range::Part(start, end) } else { Range::Outside }
}

fn content_type(path: &str) -> &'static str {
    let extension = path.rsplit('.').next().unwrap_or("").to_lowercase();
    match extension.as_str() {
        "mp3" => "audio/mpeg",
        "m4a" | "m4b" => "audio/mp4",
        "aac" => "audio/aac",
        "flac" => "audio/flac",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "wma" => "audio/x-ms-wma",
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "wmv" => "video/x-ms-wmv",
        "mpg" | "mpeg" => "video/mpeg",
        "ts" | "m2ts" | "mts" => "video/mp2t",
        _ => "application/octet-stream",
    }
}

/// Music and video, by name.
pub fn is_media(name: &str) -> bool {
    name.contains('.') && content_type(name) != "application/octet-stream"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-", 10), Range::Part(0, 10));
        assert_eq!(parse_range("bytes=2-3", 10), Range::Part(2, 4));
        assert_eq!(parse_range("bytes=2-99", 10), Range::Part(2, 10));
        assert_eq!(parse_range("bytes=-3", 10), Range::Part(7, 10));
        assert_eq!(parse_range("bytes=10-", 10), Range::Outside);
        assert_eq!(parse_range("bytes=0-1,4-5", 10), Range::Ignore);
        assert_eq!(parse_range("lines=1-2", 10), Range::Ignore);
    }

    #[test]
    fn media_names() {
        assert!(is_media("a.MP3") && is_media("b.x.mkv"));
        assert!(!is_media("mp3") && !is_media("a.txt") && !is_media("a.m3u"));
    }

    fn get(url: &str, method: &str, range: &str) -> (String, Vec<u8>) {
        let (host, path) = url.strip_prefix("http://").unwrap().split_once('/').unwrap();
        let mut stream = TcpStream::connect(host).unwrap();
        write!(stream, "{method} /{path} HTTP/1.1\r\nHost: x\r\n{range}\r\n").unwrap();
        let mut all = Vec::new();
        stream.read_to_end(&mut all).unwrap();
        let split = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let body = all.split_off(split);
        (String::from_utf8(all).unwrap(), body)
    }

    #[test]
    fn players_get_exactly_the_part_they_ask_for() {
        let content: Arc<Vec<u8>> = Arc::new((0..3_000_000u32).map(|i| ((i * 7) >> 3) as u8).collect());
        let (source, asked) = (Arc::clone(&content), Arc::new(Mutex::new(0)));
        let count = Arc::clone(&asked);
        let read: Read = Arc::new(move |offset, len| {
            let from = &source[offset as usize..];
            let part = from[..from.len().min(len as usize).min(100_000)].to_vec();
            *count.lock().unwrap() += part.len();
            Ok(part)
        });
        let url = share("ä b.mp3", content.len() as u64, read).unwrap();
        assert!(url.ends_with("/%C3%A4%20b.mp3"), "{url}");

        let (head, body) = get(&url, "GET", "Range: bytes=2500000-2500099\r\n");
        assert!(head.starts_with("HTTP/1.1 206") && head.contains("bytes 2500000-2500099/3000000"));
        assert_eq!(body, content[2_500_000..2_500_100]);
        assert_eq!(*asked.lock().unwrap(), 100);

        let (head, body) = get(&url, "HEAD", "");
        assert!(head.contains("Content-Length: 3000000") && body.is_empty());
        assert!(get(&url, "GET", "").1 == *content);
        assert!(get(&url, "GET", "Range: bytes=3000000-\r\n").0.starts_with("HTTP/1.1 416"));
        assert!(get(&url.replace("b.mp3", "c.mp3"), "GET", "").0.starts_with("HTTP/1.1 404"));
        assert!(get(&url, "POST", "").0.starts_with("HTTP/1.1 404"));
    }
}
