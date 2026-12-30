//! The text of files that clients send.

pub mod extract;
mod office;

use std::{
    collections::VecDeque,
    process::Stdio,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use axum::body::Bytes;
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::Semaphore,
    time::timeout,
};

/// How long a file may take.
#[cfg(not(test))]
const TIME: Duration = Duration::from_secs(60);
/// The longest text, in bytes.
const MAX_TEXT: usize = 20 << 20;
/// How many files are read at the same time. Each one may take a CPU core and 1 GiB.
const AT_ONCE: usize = 2;
/// How much text is kept in memory.
const MAX_KEPT: usize = 64 << 20;
const MAX_KEPT_FILES: usize = 1000;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// What is wrong with the file, for the client.
    #[error("{0}")]
    Unreadable(String),
    /// What is wrong here.
    #[error("{0}")]
    Failed(String),
}

fn unreadable<T>(why: impl Into<String>) -> Result<T, Error> {
    Err(Error::Unreadable(why.into()))
}

/// How the text gets out of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Kind {
    Html,
    Office,
    Pdf,
}

/// What a file is, by its first bytes, and by its name if these do not tell.
enum Content {
    Plain(String),
    /// Something that is only read in a process of its own.
    Risky(Kind, Bytes),
}

impl Content {
    fn of(name: &str, data: Bytes) -> Result<Self, Error> {
        // Some programs write something else first.
        let start = &data[..data.len().min(1024)];
        if start.windows(5).any(|bytes| bytes == b"%PDF-") {
            return Ok(Self::Risky(Kind::Pdf, data));
        }
        if data.starts_with(b"PK\x03\x04") {
            return Ok(Self::Risky(Kind::Office, data));
        }
        if data.starts_with(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1") {
            return unreadable(
                "it is protected by a password or in an old format of Microsoft Office; save it as .docx or .pptx without a password",
            );
        }
        if data.starts_with(b"{\\rtf") {
            return unreadable("RTF is not supported; save it as .docx or PDF");
        }
        if picture_type(&data).is_some() {
            return unreadable("it is a picture, which has to be sent as `input_image`");
        }
        let text = decode(&data)?;
        if text.trim().is_empty() {
            return unreadable("it is empty");
        }
        let extension = extension(name);
        let start = text
            .trim_start()
            .get(..14)
            .unwrap_or_else(|| text.trim_start());
        let start = start.to_ascii_lowercase();
        let is_html = matches!(&extension[..], "html" | "htm" | "xhtml")
            || start.starts_with("<!doctype html")
            || start.starts_with("<html");
        Ok(if is_html {
            Self::Risky(Kind::Html, text.into())
        } else {
            Self::Plain(text)
        })
    }
}

fn extension(name: &str) -> String {
    let extension = name.rsplit_once('.').map_or("", |(_, extension)| extension);
    extension.to_ascii_lowercase()
}

/// The content type of a picture that models can look at.
pub fn picture_type(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if data.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("image/gif")
    } else {
        None
    }
}

fn decode(data: &[u8]) -> Result<String, Error> {
    let utf16 = |data: &[u8], unit: fn([u8; 2]) -> u16| {
        let (pairs, rest) = data.as_chunks::<2>();
        let units: Vec<_> = pairs.iter().map(|pair| unit(*pair)).collect();
        String::from_utf16(&units).ok().filter(|_| rest.is_empty())
    };
    let text = match data {
        [0xff, 0xfe, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xfe, 0xff, rest @ ..] => utf16(rest, u16::from_be_bytes),
        [0xef, 0xbb, 0xbf, rest @ ..] | rest => std::str::from_utf8(rest).ok().map(str::to_owned),
    };
    let text = text.filter(|text| !text.contains('\0'));
    text.map_or_else(
        || {
            unreadable(
                "it is not text in UTF-8 or UTF-16, and no PDF, HTML, .docx or .pptx file either",
            )
        },
        |text| {
            if text.len() > MAX_TEXT {
                too_long()
            } else {
                Ok(text)
            }
        },
    )
}

fn too_long<T>() -> Result<T, Error> {
    unreadable(format!("it has more than {} MiB of text", MAX_TEXT >> 20))
}

/// Tells files with the same text apart from others.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    sha256: Vec<u8>,
    /// Decides how a file is read.
    extension: String,
}

impl Key {
    pub fn new(name: &str, sha256: Vec<u8>) -> Self {
        Self {
            sha256,
            extension: extension(name),
        }
    }
}

pub fn sha256(data: &[u8]) -> Vec<u8> {
    Sha256::digest(data).to_vec()
}

/// Reads files, and keeps their text for a while: a conversation has the same file in every turn.
pub struct Reader {
    /// The one that was used last is at the end.
    kept: Mutex<VecDeque<(Key, Arc<str>)>>,
    turns: Semaphore,
}

impl Default for Reader {
    fn default() -> Self {
        Self {
            kept: Mutex::default(),
            turns: Semaphore::new(AT_ONCE),
        }
    }
}

impl Reader {
    pub fn kept(&self, key: &Key) -> Option<Arc<str>> {
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        let at = kept.iter().position(|(other, _)| other == key)?;
        let found = kept.remove(at)?;
        let text = Arc::clone(&found.1);
        kept.push_back(found);
        drop(kept);
        Some(text)
    }

    fn keep(&self, key: Key, text: Arc<str>) {
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        kept.retain(|(other, _)| *other != key);
        kept.push_back((key, text));
        let mut size: usize = kept.iter().map(|(_, text)| text.len()).sum();
        while size > MAX_KEPT || kept.len() > MAX_KEPT_FILES {
            let Some((_, text)) = kept.pop_front() else {
                break;
            };
            size -= text.len();
        }
        drop(kept);
    }

    /// The text of a file.
    ///
    /// # Errors
    ///
    /// If it has none, or if it cannot be read.
    pub async fn read(&self, name: &str, data: Bytes) -> Result<Arc<str>, Error> {
        let key = Key::new(name, sha256(&data));
        if let Some(text) = self.kept(&key) {
            return Ok(text);
        }
        let text = match Content::of(name, data)? {
            Content::Plain(text) => text,
            Content::Risky(kind, data) => {
                let turn = self.turns.acquire().await;
                let text = run(kind, data).await;
                drop(turn);
                text?
            }
        };
        let text: Arc<str> = text.into();
        self.keep(key, Arc::clone(&text));
        Ok(text)
    }
}

/// Starts this program once more, because the libraries for these files are not made for attacks.
#[cfg(not(test))]
async fn run(kind: Kind, data: Bytes) -> Result<String, Error> {
    use clap::ValueEnum;

    // Also works after an update has replaced the file.
    let program = if cfg!(target_os = "linux") {
        "/proc/self/exe".into()
    } else {
        std::env::current_exe().map_err(|error| Error::Failed(error.to_string()))?
    };
    let mut command = Command::new(program);
    command.arg(extract::SUBCOMMAND);
    if let Some(value) = kind.to_possible_value() {
        command.arg(value.get_name());
    }
    isolated(command, data, TIME).await
}

/// Tests are another program, so they do it here. `tests/files.rs` starts the real one.
#[cfg(test)]
async fn run(kind: Kind, data: Bytes) -> Result<String, Error> {
    let text = tokio::task::spawn_blocking(move || extract::text(kind, &data));
    text.await.unwrap().map_err(Error::Unreadable)
}

/// Gives data to a program that gets to know nothing else, and returns what it writes.
async fn isolated(mut command: Command, data: Bytes, time: Duration) -> Result<String, Error> {
    let failed = |error: std::io::Error| Error::Failed(format!("reading a file: {error}"));
    let mut child = command
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(failed)?;
    let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
    let (Some(mut stdin), Some(stdout)) = (stdin, stdout) else {
        return Err(Error::Failed("a program has no pipes".to_owned()));
    };
    let work = async {
        let write = async move {
            // It ends early if it does not need the rest.
            let _ = stdin.write_all(&data).await;
        };
        let read = async {
            let mut text = Vec::new();
            let limit = u64::try_from(MAX_TEXT + 1).unwrap_or(u64::MAX);
            stdout.take(limit).read_to_end(&mut text).await?;
            Ok::<_, std::io::Error>(text)
        };
        let ((), text) = tokio::join!(write, read);
        let text = text?;
        if text.len() > MAX_TEXT {
            return Ok((None, text));
        }
        Ok((Some(child.wait().await?), text))
    };
    let Ok(done) = timeout(time, work).await else {
        return unreadable("reading it takes too long");
    };
    let (status, text) = done.map_err(failed)?;
    let Some(status) = status else {
        return too_long();
    };
    let text = String::from_utf8_lossy(&text).into_owned();
    match status.code() {
        Some(0) => Ok(text),
        Some(code) if code == i32::from(extract::REFUSED) => unreadable(text),
        _ => {
            tracing::warn!("the text of a file could not be read: {status}");
            unreadable("it is damaged or too large to be read")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::files;

    async fn read(name: &str, data: impl Into<Bytes>) -> Result<String, String> {
        let text = Reader::default().read(name, data.into()).await;
        text.map(|text| text.to_string())
            .map_err(|error| error.to_string())
    }

    #[tokio::test]
    async fn text_is_read_in_utf8_and_utf16() {
        let text = "Žltý kôň\n- úpel";
        let utf16 = |bytes: fn(u16) -> [u8; 2]| -> Vec<u8> {
            let units = std::iter::once(0xfeff).chain(text.encode_utf16());
            units.flat_map(bytes).collect()
        };
        for data in [
            text.as_bytes().to_vec(),
            format!("\u{feff}{text}").into_bytes(),
            utf16(u16::to_le_bytes),
            utf16(u16::to_be_bytes),
        ] {
            assert_eq!(read("a.md", data).await.unwrap(), text);
        }
    }

    #[tokio::test]
    async fn the_first_bytes_count_more_than_the_name() {
        let html = "<!DOCTYPE html><p>Dobrý <b>deň</b>";
        for name in ["a.html", "a.txt", "a.pdf", "a"] {
            assert_eq!(read(name, html).await.unwrap(), "Dobrý deň", "{name}");
        }
        // Only the name tells here.
        assert_eq!(read("a.htm", "<p>a &amp; b").await.unwrap(), "a & b");
        assert_eq!(read("a.txt", "<p>a &amp; b").await.unwrap(), "<p>a &amp; b");
        let docx = files::docx("<w:p><w:r><w:t>Čau</w:t></w:r></w:p>");
        assert_eq!(read("a.txt", docx).await.unwrap(), "Čau");
        let pdf = files::pdf(&["Hello there"]);
        assert_eq!(read("a.docx", pdf).await.unwrap(), "Hello there");
    }

    #[tokio::test]
    async fn what_cannot_be_read_is_explained() {
        for (data, why) in [
            (&b""[..], "is empty"),
            (b" \n", "is empty"),
            (b"a\0b", "not text"),
            // Windows-1250.
            (b"k\xf4\xf2", "not text"),
            (b"\xff\xfea", "not text"),
            (b"\x89PNG\r\n\x1a\n...", "input_image"),
            (b"{\\rtf1 a}", "RTF"),
            (b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1...", "password"),
            (b"PK\x03\x04...", "damaged"),
            (b"%PDF-1.7 ...", "damaged"),
        ] {
            let error = read("a.txt", data).await.unwrap_err();
            assert!(error.contains(why), "{data:?}: {error}");
        }
        let error = read("a.txt", vec![b'a'; MAX_TEXT + 1]).await.unwrap_err();
        assert!(error.contains("more than 20 MiB"), "{error}");
    }

    #[tokio::test]
    async fn texts_are_kept_until_there_are_too_many() {
        let reader = Reader::default();
        let key = |n: u8| Key::new("a.txt", sha256(&[n]));
        let text: Arc<str> = "a".repeat(20 << 20).into();
        for n in 0..3 {
            reader.keep(key(n), Arc::clone(&text));
        }
        assert!(reader.kept(&key(0)).is_some());
        // The one that was not used for the longest time goes first.
        reader.keep(key(3), Arc::clone(&text));
        assert!(reader.kept(&key(1)).is_none());
        for n in [0, 2, 3] {
            assert!(reader.kept(&key(n)).is_some(), "{n}");
        }
        let read = reader.read("b.txt", "b".into()).await.unwrap();
        let again = reader.read("c.txt", "b".into()).await.unwrap();
        assert!(Arc::ptr_eq(&read, &again));
        assert!(reader.kept(&Key::new("b.html", sha256(b"b"))).is_none());
    }

    async fn script(script: &str, time: Duration) -> Result<String, Error> {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        isolated(command, "in".into(), time).await
    }

    #[tokio::test]
    async fn a_program_is_alone_and_has_to_end_well() {
        let time = Duration::from_secs(10);
        let env = Command::new("/usr/bin/env");
        assert_eq!(isolated(env, Bytes::new(), time).await.unwrap(), "");
        assert_eq!(script("cat; pwd", time).await.unwrap(), "in/\n");
        assert_eq!(
            script("printf why; exit 3", time).await,
            unreadable::<String>("why")
        );
        for bad in ["printf text; exit 1", "kill -9 $$"] {
            let error = script(bad, time).await.unwrap_err().to_string();
            assert!(error.contains("damaged"), "{error}");
        }
        let error = script("yes", time).await.unwrap_err().to_string();
        assert!(error.contains("more than 20 MiB"), "{error}");
        let nothing = Command::new("/nope");
        let error = isolated(nothing, Bytes::new(), time).await.unwrap_err();
        assert!(matches!(error, Error::Failed(_)));
    }

    #[tokio::test]
    async fn a_program_that_takes_too_long_is_stopped() {
        let error = script("sleep 60", Duration::from_millis(50)).await;
        let error = error.unwrap_err().to_string();
        assert!(error.contains("too long"), "{error}");
    }
}
