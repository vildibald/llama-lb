//! Citations: which results of searches a text links to or names.

use serde_json::{Value, json};

use super::file_search;

/// Something that a search found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Page {
        url: String,
        title: String,
    },
    File {
        id: String,
        name: String,
    },
    /// Something that code in a container has written, with its path in `/mnt/data`.
    Made {
        container: String,
        id: String,
        path: String,
    },
}

/// Where models link to files in containers.
const SANDBOX: &str = "sandbox:/mnt/data/";

/// What an item has found, if it is a search.
pub fn sources(item: &Value) -> Vec<Source> {
    let results = item["results"].as_array().into_iter().flatten();
    let field = |result: &Value, name: &str| result[name].as_str().unwrap_or_default().to_owned();
    if item["type"] == "web_search_call" {
        let pages = results.map(|result| (field(result, "url"), field(result, "title")));
        let pages = pages.filter(|(url, _)| !url.is_empty());
        pages
            .map(|(url, title)| Source::Page { url, title })
            .collect()
    } else if file_search::is_item(item) {
        let files = results.map(|result| (field(result, "file_id"), field(result, "filename")));
        let files = files.filter(|(_, name)| !name.is_empty());
        files.map(|(id, name)| Source::File { id, name }).collect()
    } else {
        Vec::new()
    }
}

/// The annotations for a text, in its order. Their places count characters. Those of pages cover a
/// whole Markdown link, those of files are where the name in brackets begins, and those of files in
/// containers cover the address. What the text has to give but does not mention comes at its end.
pub fn citations(text: &str, sources: &[Source], given: &[Source]) -> Vec<Value> {
    let mut found: Vec<(usize, usize, &Source)> = Vec::new();
    for source in sources {
        let places = match source {
            Source::Page { url, .. } => links(text, url),
            Source::File { name, .. } => {
                let name = format!("[{name}]");
                let places = text.match_indices(&name);
                places.map(|(at, name)| (at, at + name.len())).collect()
            }
            Source::Made { path, .. } => written(text, path),
        };
        for (start, end) in places {
            // Several searches can find the same page.
            if !found.iter().any(|(other, _, _)| *other == start) {
                found.push((start, end, source));
            }
        }
    }
    for source in given {
        if !found.iter().any(|(_, _, other)| *other == source) {
            found.push((text.len(), text.len(), source));
        }
    }
    found.sort_by_key(|(start, _, _)| *start);
    let place = |at: usize| text[..at].chars().count();
    let annotation = |(start, end, source): (usize, usize, &Source)| match source {
        Source::Page { url, title } => json!({
            "type": "url_citation", "start_index": place(start), "end_index": place(end),
            "url": url, "title": title,
        }),
        Source::File { id, name } => json!({
            "type": "file_citation", "index": place(start), "file_id": id, "filename": name,
        }),
        Source::Made {
            container,
            id,
            path,
        } => json!({
            "type": "container_file_citation", "start_index": place(start),
            "end_index": place(end), "container_id": container, "file_id": id,
            "filename": path.rsplit('/').next(),
        }),
    };
    found.into_iter().map(annotation).collect()
}

/// The places of links to an address.
fn links(text: &str, url: &str) -> Vec<(usize, usize)> {
    // Models like to change the slash at the end.
    let url = url.trim_end_matches('/');
    if url.is_empty() {
        return Vec::new();
    }
    let places = text.match_indices(url).filter_map(|(start, _)| {
        let mut end = start + url.len();
        if text[end..].starts_with('/') {
            end += 1;
        }
        ends_there(&text[end..]).then(|| link_around(text, start, end))
    });
    places.collect()
}

/// The places of the address of a file in a container. Some models encode it.
fn written(text: &str, path: &str) -> Vec<(usize, usize)> {
    let mut places = Vec::new();
    for path in [path.to_owned(), path.replace(' ', "%20")] {
        let address = format!("{SANDBOX}{path}");
        for (start, address) in text.match_indices(&address) {
            let end = start + address.len();
            if ends_there(&text[end..]) && !places.contains(&(start, end)) {
                places.push((start, end));
            }
        }
    }
    places
}

/// Whether an address in front of this text is complete, and not the beginning of another one.
fn ends_there(rest: &str) -> bool {
    let mut rest = rest.chars();
    match rest.next() {
        None => true,
        Some('.' | ',' | ';' | ':' | '!' | '?') => !rest.next().is_some_and(char::is_alphanumeric),
        Some(c) => c.is_whitespace() || "()[]<>\"'`*|".contains(c),
    }
}

/// Extends the place of an address to the Markdown link that it is in.
fn link_around(text: &str, start: usize, end: usize) -> (usize, usize) {
    let label = text[..start].strip_suffix("](");
    let line = label.map(|label| label.rfind('\n').map_or(0, |newline| newline + 1));
    match (label, line) {
        (Some(label), Some(line)) if text[end..].starts_with(')') => label[line..]
            .rfind('[')
            .map_or((start, end), |bracket| (line + bracket, end + 1)),
        _ => (start, end),
    }
}
