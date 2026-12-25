//! Slows down guessing of passwords and keys.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv6Addr, SocketAddr},
    sync::{Mutex, PoisonError},
    time::Duration,
};

use axum::http::HeaderMap;
use ipnet::IpNet;
use tokio::time::Instant;

const MAX_FAILURES: u32 = 5;
const WINDOW: Duration = Duration::from_mins(15);

/// Counts failed attempts per client address.
#[derive(Debug, Default)]
pub struct Limiter(Mutex<HashMap<IpAddr, (u32, Instant)>>);

impl Limiter {
    /// Whether the client may try. The attempt counts as failed until [`succeeded`](Self::succeeded)
    /// is called, so that many attempts at the same time do not get around the limit.
    pub fn try_attempt(&self, client: IpAddr) -> bool {
        let mut attempts = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        attempts.retain(|_, (_, since)| since.elapsed() < WINDOW);
        let (count, _) = attempts
            .entry(network(client))
            .or_insert_with(|| (0, Instant::now()));
        let allowed = *count < MAX_FAILURES;
        if allowed {
            *count += 1;
        }
        drop(attempts);
        allowed
    }

    /// Whether the client has used up its attempts.
    pub fn is_blocked(&self, client: IpAddr) -> bool {
        let attempts = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        attempts
            .get(&network(client))
            .is_some_and(|(count, since)| *count >= MAX_FAILURES && since.elapsed() < WINDOW)
    }

    /// Takes back the attempt. Failures before it still count, or anyone with an account could
    /// guess the password of someone else without a limit.
    pub fn succeeded(&self, client: IpAddr) {
        let mut attempts = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((count, _)) = attempts.get_mut(&network(client)) {
            *count = count.saturating_sub(1);
        }
    }
}

/// One IPv6 user usually has a whole /64 to choose addresses from.
fn network(client: IpAddr) -> IpAddr {
    match client {
        IpAddr::V4(_) => client,
        IpAddr::V6(ip) => {
            let [a, b, c, d, ..] = ip.segments();
            Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0).into()
        }
    }
}

/// The address of the client. `X-Forwarded-For` is read from the right, where trusted proxies
/// append, and only as far as they reach: what is left of that comes from the client.
pub fn client_ip(peer: SocketAddr, headers: &HeaderMap, trusted: &[IpNet]) -> IpAddr {
    let is_trusted = |ip: &IpAddr| trusted.iter().any(|net| net.contains(ip));
    let mut client = peer.ip().to_canonical();
    let forwarded: Vec<_> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .collect();
    for hop in forwarded.iter().rev() {
        if !is_trusted(&client) {
            break;
        }
        match hop.trim().parse::<IpAddr>() {
            Ok(ip) => client = ip.to_canonical(),
            Err(_) => break,
        }
    }
    client
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn blocks_after_five_failures_for_a_while() {
        let limiter = Limiter::default();
        for _ in 0..4 {
            assert!(limiter.try_attempt(ip("1.2.3.4")));
        }
        // A success does not count, but does not forgive the failures either.
        for _ in 0..5 {
            assert!(limiter.try_attempt(ip("1.2.3.4")));
            limiter.succeeded(ip("1.2.3.4"));
        }
        assert!(limiter.try_attempt(ip("1.2.3.4")));
        assert!(!limiter.try_attempt(ip("1.2.3.4")));
        assert!(limiter.try_attempt(ip("1.2.3.5")));
        tokio::time::advance(WINDOW).await;
        assert!(limiter.try_attempt(ip("1.2.3.4")));
    }

    #[test]
    fn an_ipv6_network_counts_as_one_client() {
        let limiter = Limiter::default();
        for i in 0..5 {
            assert!(limiter.try_attempt(ip(&format!("2001:db8:0:1::{i}"))));
        }
        assert!(!limiter.try_attempt(ip("2001:db8:0:1:ffff::1")));
        assert!(limiter.try_attempt(ip("2001:db8:0:2::1")));
    }

    #[test]
    fn believes_only_trusted_proxies() {
        let trusted = [
            "10.0.0.0/8".parse().unwrap(),
            "127.0.0.1/32".parse().unwrap(),
        ];
        for (peer, forwarded, expected) in [
            // Not behind a proxy: the header is a claim of the client.
            ("9.9.9.9:1", "1.1.1.1", "9.9.9.9"),
            ("127.0.0.1:1", "1.1.1.1", "1.1.1.1"),
            // The client sent the first address itself.
            ("127.0.0.1:1", "6.6.6.6, 1.1.1.1", "1.1.1.1"),
            ("127.0.0.1:1", "6.6.6.6, 1.1.1.1, 10.0.0.2", "1.1.1.1"),
            ("127.0.0.1:1", "junk", "127.0.0.1"),
            ("[::ffff:127.0.0.1]:1", "1.1.1.1", "1.1.1.1"),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("x-forwarded-for", forwarded.parse().unwrap());
            let client = client_ip(peer.parse().unwrap(), &headers, &trusted);
            assert_eq!(client, ip(expected), "{peer} {forwarded}");
        }
        let client = client_ip("127.0.0.1:1".parse().unwrap(), &HeaderMap::new(), &trusted);
        assert_eq!(client, ip("127.0.0.1"));
    }
}
