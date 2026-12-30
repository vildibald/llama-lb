//! The web pages, embedded into the binary.

use axum::{
    Router,
    body::Body,
    extract::{OriginalUri, Path},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use rust_embed::{Embed, EmbeddedFile};

/// Everything a page loads comes from this server.
const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'; object-src 'none'";

#[derive(Embed)]
#[folder = "ui/static/"]
struct Files;

pub fn routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/", get(home))
        // Relative, so that it also works when a proxy adds a path that this server does not know.
        .route("/admin", get(|| async { redirect("admin/") }))
        .route("/usage", get(|| async { redirect("usage/") }))
        .route(
            "/admin/",
            get(|headers: HeaderMap| async move { file("index.html", &headers) }),
        )
        .route(
            "/admin/{*path}",
            get(
                |Path(path): Path<String>, headers: HeaderMap| async move { file(&path, &headers) },
            ),
        )
}

/// To the login. Below a base path, the URL may come without the slash at the end, and the link then
/// has to repeat the last part.
pub async fn home(OriginalUri(uri): OriginalUri) -> Response {
    let to = match uri.path().rsplit('/').next() {
        None | Some("") => "admin/".to_owned(),
        Some(last) => format!("{last}/admin/"),
    };
    (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, to)]).into_response()
}

fn redirect(to: &'static str) -> Response {
    (StatusCode::PERMANENT_REDIRECT, [(header::LOCATION, to)]).into_response()
}

pub fn file(path: &str, headers: &HeaderMap) -> Response {
    let Some(EmbeddedFile { data, metadata }) = Files::get(path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let tag = metadata
        .sha256_hash()
        .iter()
        .fold(String::from("\""), |tag, byte| format!("{tag}{byte:02x}"))
        + "\"";
    let is_known = headers
        .get(header::IF_NONE_MATCH)
        .is_some_and(|known| known.as_bytes() == tag.as_bytes());
    let headers = [
        (header::CONTENT_TYPE, content_type(path)),
        // Browsers ask every time, so that they never mix the files of two versions.
        (header::CACHE_CONTROL, "no-cache"),
        (header::ETAG, &tag),
        (header::CONTENT_SECURITY_POLICY, CONTENT_SECURITY_POLICY),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
    ];
    if is_known {
        (StatusCode::NOT_MODIFIED, headers).into_response()
    } else {
        (headers, Body::from(data)).into_response()
    }
}

fn content_type(path: &str) -> &'static str {
    match path.rsplit_once('.').map(|(_, extension)| extension) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        _ => "text/plain; charset=utf-8",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestServer;

    #[tokio::test]
    async fn serves_the_admin_ui_below_the_base_path_too() {
        let server = TestServer::start(|c| c.server.public_base_path = "/llm".into()).await;
        for base in ["", "/llm"] {
            // Follows the redirect.
            let page = server.get(&format!("{base}/admin")).await;
            assert_eq!(page.status(), 200);
            assert_eq!(page.url().path(), format!("{base}/admin/"));
            assert_eq!(page.headers()["content-type"], "text/html; charset=utf-8");
            assert!(page.headers().contains_key("content-security-policy"));
            assert!(page.text().await.unwrap().contains("app.js"));
            let script = server.get(&format!("{base}/admin/app.js")).await;
            assert_eq!(
                script.headers()["content-type"],
                "text/javascript; charset=utf-8"
            );
        }
        for path in ["/admin/nope.js", "/admin/../Cargo.toml", "/admin/api/nope"] {
            assert_eq!(server.get(path).await.status(), 404, "{path}");
        }
    }

    #[tokio::test]
    async fn the_pages_link_to_the_swagger_ui() {
        let server = TestServer::start(|c| c.server.public_base_path = "/llm".into()).await;
        let helpers = server.get("/admin/dom.js").await.text().await.unwrap();
        assert!(helpers.contains(r#"href: "../docs/""#));
        for page in ["/admin/", "/usage/", "/llm/admin/", "/llm/usage/"] {
            let docs = server.get(&format!("{page}../docs/")).await;
            assert_eq!(docs.status(), 200, "{page}");
            assert!(docs.text().await.unwrap().contains("SwaggerUIBundle"));
        }
        for script in ["app.js", "usage.js"] {
            let script = server.get(&format!("/admin/{script}")).await;
            assert!(script.text().await.unwrap().contains("apiDocs()"));
        }
    }

    #[tokio::test]
    async fn the_root_leads_to_the_login() {
        let server = TestServer::start(|c| c.server.public_base_path = "/a/llm".into()).await;
        for (path, login) in [
            ("/", "/admin/"),
            ("/a/llm", "/a/llm/admin/"),
            ("/a/llm/", "/a/llm/admin/"),
        ] {
            let page = server.get(path).await;
            assert_eq!((page.status().as_u16(), page.url().path()), (200, login));
        }
    }

    #[tokio::test]
    async fn an_unchanged_file_is_not_sent_again() {
        let server = TestServer::start(|_| {}).await;
        let url = server.url("/admin/style.css");
        let first = server.http.get(&url).send().await.unwrap();
        let tag = first.headers()["etag"].clone();
        let request = server.http.get(&url).header("if-none-match", tag);
        assert_eq!(request.send().await.unwrap().status(), 304);
    }

    #[test]
    fn every_file_has_a_known_type_and_pages_use_relative_links() {
        for path in Files::iter() {
            if !path.ends_with("LICENSE") {
                assert_ne!(content_type(&path), content_type(""), "{path}");
            }
            if path.ends_with(".html") {
                let page = Files::get(&path).unwrap().data;
                let page = std::str::from_utf8(&page).unwrap().to_owned();
                // They would break below a base path.
                assert!(!page.contains("=\"/") && !page.contains("style="), "{path}");
            }
        }
    }
}
