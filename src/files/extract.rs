//! The part that runs in a process of its own: a file comes in, and its text goes out.

use std::{
    fmt::Display,
    io::{Read, Write, stdin, stdout},
    process::ExitCode,
};

use rlimit::Resource;

use super::{Kind, MAX_TEXT, office};

/// The hidden subcommand that starts it.
pub const SUBCOMMAND: &str = "extract";
/// The exit status if the output is not the text but the reason why there is none.
pub const REFUSED: u8 = 3;
/// In bytes, for everything.
const MEMORY: u64 = 1 << 30;
/// Ends it if the process that waits for it is gone.
const CPU_SECS: u64 = 90;

pub fn main(kind: Kind) -> ExitCode {
    let Ok(data) = limit().and_then(|()| read()) else {
        return ExitCode::FAILURE;
    };
    let (output, code) = match text(kind, &data) {
        Ok(text) => (text, 0),
        Err(why) => (why, REFUSED),
    };
    if stdout().write_all(output.as_bytes()).is_err() {
        return ExitCode::FAILURE;
    }
    code.into()
}

fn limit() -> std::io::Result<()> {
    for (resource, limit) in [
        (Resource::AS, MEMORY),
        (Resource::CPU, CPU_SECS),
        (Resource::CORE, 0),
        // It has no files to write.
        (Resource::FSIZE, 0),
    ] {
        // The other systems do not have all of them.
        if resource.is_supported() {
            let (_, hard) = resource.get()?;
            let limit = limit.min(hard);
            let set = resource.set(limit, limit);
            if cfg!(target_os = "linux") {
                set?;
            }
        }
    }
    Ok(())
}

fn read() -> std::io::Result<Vec<u8>> {
    let mut data = Vec::new();
    stdin().read_to_end(&mut data)?;
    Ok(data)
}

/// The text, or why there is none.
pub fn text(kind: Kind, data: &[u8]) -> Result<String, String> {
    let text = match kind {
        Kind::Html => html(data)?,
        Kind::Office => office::text(data)?,
        Kind::Pdf => pdf(data)?,
    };
    let text = text.trim();
    check(text)?;
    if text.is_empty() {
        return Err(match kind {
            Kind::Pdf => {
                "it has no text; scanned pages have to be sent as pictures or with recognized text"
            }
            _ => "it has no text",
        }
        .to_owned());
    }
    Ok(text.to_owned())
}

pub fn check(text: &str) -> Result<(), String> {
    if text.len() > MAX_TEXT {
        return Err(format!("it has more than {} MiB of text", MAX_TEXT >> 20));
    }
    Ok(())
}

pub fn damaged(error: impl Display) -> String {
    format!("it is damaged: {error}")
}

fn html(data: &[u8]) -> Result<String, String> {
    // Lines end where they do in the source, not after some number of letters.
    const WIDTH: usize = 100_000;
    html2text::config::plain_no_decorate()
        .link_footnotes(false)
        .no_table_borders()
        .allow_width_overflow()
        .string_from_read(data, WIDTH)
        .map_err(damaged)
}

fn pdf(data: &[u8]) -> Result<String, String> {
    let document = pdf_oxide::PdfDocument::from_bytes(data.to_vec()).map_err(damaged)?;
    // Many can be opened with an empty password, and only forbid changes.
    if document.is_encrypted() && !document.authenticate(b"").map_err(damaged)? {
        return Err("it is protected by a password".to_owned());
    }
    let mut text = String::new();
    for page in 0..document.page_count().map_err(damaged)? {
        // One broken page does not take the others away.
        let Ok(page) = document.extract_text(page) else {
            continue;
        };
        text.push_str(page.trim_end());
        text.push_str("\n\n");
        check(&text)?;
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::files;

    #[test]
    fn html_becomes_text_without_scripts() {
        let page = "<html><head><title>T</title><style>p {}</style></head><body>
            <script>alert(1)</script><h1>Nadpis</h1><p>Žltý <a href='http://x.test/a'>kôň</a></p>
            <ul><li>prvý<li>druhý</ul><table><tr><td>a<td>b</tr><tr><td>c<td>d</tr></table>";
        let text = text(Kind::Html, page.as_bytes()).unwrap();
        assert!(!text.contains("alert") && !text.contains("p {}"), "{text}");
        assert!(text.contains("# Nadpis\n\nŽltý [kôň]"), "{text}");
        assert!(text.contains("* prvý\n* druhý"), "{text}");
        assert!(
            text.lines()
                .any(|line| line.contains('a') && line.contains('b'))
        );
        assert!(text.lines().all(|line| line.len() < 100), "{text}");
    }

    #[test]
    fn pages_of_a_pdf_follow_each_other() {
        let pdf = files::pdf(&["Page one", "Page two"]);
        assert_eq!(text(Kind::Pdf, &pdf).unwrap(), "Page one\n\nPage two");
        // The end is missing.
        let cut = text(Kind::Pdf, &pdf[..pdf.len() - 60]);
        assert_eq!(cut.unwrap(), "Page one\n\nPage two");
        let error = text(Kind::Pdf, &files::pdf(&["", ""])).unwrap_err();
        assert!(error.contains("scanned"), "{error}");
        let error = text(Kind::Pdf, b"%PDF-1.4 nothing").unwrap_err();
        assert!(error.contains("damaged"), "{error}");
    }

    #[test]
    fn a_pdf_with_a_password_is_refused() {
        let locked = include_bytes!("../../tests/fixtures/locked.pdf");
        let error = text(Kind::Pdf, locked).unwrap_err();
        assert!(error.contains("password"), "{error}");
    }
}
