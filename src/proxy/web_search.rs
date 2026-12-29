//! Searches the web through `SearXNG`.

use std::time::Duration;

use futures::StreamExt;
use reqwest::StatusCode;
use serde_json::{Value, json};
use url::Url;

use crate::config::WebSearch;

/// Longer answers of the search engine are refused.
const MAX_ANSWER: usize = 4 << 20;
const MAX_TITLE: usize = 200;
const MAX_SNIPPET: usize = 1000;

/// Returns the results as they are in a `web_search_call`, or nothing if the search failed. Only
/// pages of the domains are returned, if there are any domains.
///
/// The query is not logged, because it tells what the user is doing.
pub async fn search(
    http: &reqwest::Client,
    config: &WebSearch,
    query: &str,
    domains: &[String],
) -> Option<Vec<Value>> {
    let query = query.trim();
    if query.is_empty() {
        return None;
    }
    match ask(http, config, &restricted(query, domains)).await {
        Ok(answer) => Some(results(&answer, domains, config.max_results as usize)),
        Err(error) => {
            tracing::warn!("web search failed: {error}");
            None
        }
    }
}

/// The query in the syntax that most search engines have in common.
fn restricted(query: &str, domains: &[String]) -> String {
    let sites: Vec<_> = domains.iter().map(|d| format!("site:{d}")).collect();
    match &sites[..] {
        [] => query.to_owned(),
        [site] => format!("{query} {site}"),
        sites => format!("{query} ({})", sites.join(" OR ")),
    }
}

async fn ask(http: &reqwest::Client, config: &WebSearch, query: &str) -> Result<Value, String> {
    // Without the URL, which has the query.
    let failed = |error: reqwest::Error| format!("{:#}", anyhow::Error::from(error.without_url()));
    let url = config.url.as_deref().ok_or("no search engine is set")?;
    let response = http
        .get(format!("{}/search", url.trim_end_matches('/')))
        .query(&[("q", query), ("format", "json")])
        .timeout(Duration::from_secs(config.timeout_secs))
        .send()
        .await
        .map_err(failed)?;
    match response.status() {
        StatusCode::FORBIDDEN => {
            return Err(
                "SearXNG answered 403; is \"json\" in search.formats of its settings.yml?"
                    .to_owned(),
            );
        }
        status if !status.is_success() => return Err(format!("SearXNG answered {status}")),
        _ => {}
    }
    let mut body = response.bytes_stream();
    let mut answer = Vec::new();
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(failed)?;
        if answer.len() + chunk.len() > MAX_ANSWER {
            return Err("the answer of SearXNG is too large".to_owned());
        }
        answer.extend_from_slice(&chunk);
    }
    let answer: Value =
        serde_json::from_slice(&answer).map_err(|_| "SearXNG did not answer with JSON")?;
    if answer["results"].is_array() {
        Ok(answer)
    } else {
        Err("the answer of SearXNG has no results".to_owned())
    }
}

fn results(answer: &Value, domains: &[String], max: usize) -> Vec<Value> {
    let results = answer["results"].as_array().into_iter().flatten();
    results
        .filter_map(|result| {
            let url = result["url"].as_str()?;
            let field = |name: &str, max| shortened(result[name].as_str().unwrap_or_default(), max);
            is_allowed(url, domains).then(|| {
                json!({
                    "type": "text_result",
                    "url": url,
                    "title": field("title", MAX_TITLE),
                    "snippet": field("content", MAX_SNIPPET),
                })
            })
        })
        .take(max)
        .collect()
}

/// Whether it is a web page of the domains or their subdomains. Engines may ignore `site:`.
fn is_allowed(url: &str, domains: &[String]) -> bool {
    let Ok(url) = Url::parse(url) else {
        return false;
    };
    let Some(host) = url.host_str().filter(|_| url.scheme().starts_with("http")) else {
        return false;
    };
    domains.is_empty()
        || domains.iter().any(|domain| {
            let rest = host.strip_suffix(domain.as_str());
            rest.is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
        })
}

fn shortened(text: &str, max: usize) -> String {
    let text = text.trim();
    text.char_indices().nth(max).map_or_else(
        || text.to_owned(),
        |(end, _)| format!("{}…", text[..end].trim_end()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asks_for_the_domains_only() {
        let domains = |names: &[&str]| names.iter().map(|&n| n.to_owned()).collect::<Vec<_>>();
        assert_eq!(restricted("rust", &[]), "rust");
        assert_eq!(restricted("rust", &domains(&["a.org"])), "rust site:a.org");
        assert_eq!(
            restricted("rust", &domains(&["a.org", "b.org"])),
            "rust (site:a.org OR site:b.org)"
        );
    }

    #[test]
    fn keeps_pages_of_the_domains_only() {
        let domains = ["a.org".to_owned()];
        for (url, expected) in [
            ("https://a.org/x", true),
            ("https://docs.a.org", true),
            ("https://nota.org", false),
            ("https://evil.example/a.org", false),
            ("ftp://a.org", false),
            ("a.org", false),
        ] {
            assert_eq!(is_allowed(url, &domains), expected, "{url}");
        }
        assert!(is_allowed("https://nota.org", &[]));
        assert!(!is_allowed("javascript:alert(1)", &[]));
    }

    #[test]
    fn shortens_and_limits_the_results() {
        let answer = json!({"results": [
            {"url": "https://a.org", "title": " A ", "content": "ž".repeat(MAX_SNIPPET + 1)},
            {"title": "no address"},
            {"url": "https://b.org", "title": "B", "content": null},
            {"url": "https://c.org", "title": "C"},
        ]});
        let results = results(&answer, &[], 2);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["title"], "A");
        assert_eq!(
            results[0]["snippet"],
            format!("{}…", "ž".repeat(MAX_SNIPPET))
        );
        assert_eq!(
            results[1],
            json!({"type": "text_result", "url": "https://b.org", "title": "B", "snippet": ""})
        );
    }
}
