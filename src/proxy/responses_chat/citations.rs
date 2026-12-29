//! Citations: which results of web searches a text links to.

use serde_json::{Value, json};

/// A page that a search found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    url: String,
    title: String,
}

/// The pages of an item, if it is a search.
pub fn sources(item: &Value) -> Vec<Source> {
    let results = Some(item).filter(|item| item["type"] == "web_search_call");
    let results = results.and_then(|item| item["results"].as_array());
    let field = |result: &Value, name: &str| result[name].as_str().unwrap_or_default().to_owned();
    results
        .into_iter()
        .flatten()
        .map(|result| Source {
            url: field(result, "url"),
            title: field(result, "title"),
        })
        .filter(|source| !source.url.is_empty())
        .collect()
}

/// The annotations for a text, in its order. Their places count characters, and cover a whole
/// Markdown link.
pub fn citations(text: &str, sources: &[Source]) -> Vec<Value> {
    let mut found: Vec<(usize, usize, &Source)> = Vec::new();
    for source in sources {
        // Models like to change the slash at the end.
        let url = source.url.trim_end_matches('/');
        if url.is_empty() {
            continue;
        }
        for (start, _) in text.match_indices(url) {
            let mut end = start + url.len();
            if text[end..].starts_with('/') {
                end += 1;
            }
            if !ends_there(&text[end..]) {
                continue;
            }
            let (start, end) = link_around(text, start, end);
            // Several searches can find the same page.
            if !found.iter().any(|(other, _, _)| *other == start) {
                found.push((start, end, source));
            }
        }
    }
    found.sort_by_key(|(start, _, _)| *start);
    let place = |at: usize| text[..at].chars().count();
    found
        .into_iter()
        .map(|(start, end, source)| {
            json!({
                "type": "url_citation", "start_index": place(start), "end_index": place(end),
                "url": source.url, "title": source.title,
            })
        })
        .collect()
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
