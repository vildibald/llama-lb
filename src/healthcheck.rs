//! `llama-lb healthcheck`: the image has no shell or curl, so the binary probes itself.

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    time::Duration,
};

use anyhow::{Context, Result, ensure};

const TIMEOUT: Duration = Duration::from_secs(3);

/// Succeeds when `GET /healthz` on `addr` answers 200.
pub fn check(addr: SocketAddr) -> Result<()> {
    let mut stream = TcpStream::connect_timeout(&addr, TIMEOUT)
        .with_context(|| format!("connecting to {addr}"))?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    write!(
        stream,
        "GET /healthz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )?;
    let mut status = [0; 12];
    stream
        .read_exact(&mut status)
        .context("reading the response")?;
    ensure!(
        &status == b"HTTP/1.1 200",
        "unexpected response: {}",
        String::from_utf8_lossy(&status)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use tokio::net::TcpListener;

    use super::*;
    use crate::server;

    async fn check_against(app: Router) -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        tokio::spawn(async move { axum::serve(listener, app).await });
        tokio::task::spawn_blocking(move || check(addr)).await?
    }

    #[tokio::test]
    async fn passes_when_the_server_is_up() {
        check_against(server::app()).await.unwrap();
    }

    #[tokio::test]
    async fn fails_on_an_error_status() {
        let error = check_against(Router::new()).await.unwrap_err();
        assert!(error.to_string().contains("404"), "{error}");
    }

    #[tokio::test]
    async fn fails_when_nothing_listens() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        assert!(check(addr).is_err());
    }
}
