//! The address guard of public servers: with `block_private` on, every
//! connection refuses non-public addresses. The check runs on the resolved
//! addresses (inside ureq's resolver), so a hostname that resolves (or
//! rebinds) to an internal address is refused as well.

use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};

use ureq::config::Config;
use ureq::http::Uri;
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::NextTimeout;

use crate::error::PrivateAddressError;

static BLOCK_PRIVATE: AtomicBool = AtomicBool::new(false);

/// Turns the guard on or off (also set by [`super::configure`]).
pub fn set_block_private(on: bool) {
    BLOCK_PRIVATE.store(on, Ordering::Relaxed);
}

pub(crate) fn block_private() -> bool {
    BLOCK_PRIVATE.load(Ordering::Relaxed)
}

/// True for a routable public unicast address: not loopback, private,
/// unspecified, link-local, multicast or CGNAT (100.64.0.0/10).
pub fn is_public_addr(ip: IpAddr) -> bool {
    let ip = match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    };
    match ip {
        IpAddr::V4(a) => {
            let o = a.octets();
            !(a.is_loopback()
                || a.is_private()
                || a.is_unspecified()
                || a.is_link_local()
                || a.is_multicast()
                || a.is_broadcast()
                || (o[0] == 100 && (o[1] & 0xC0) == 64))
        }
        IpAddr::V6(a) => {
            let s = a.segments();
            !(a.is_loopback()
                || a.is_unspecified()
                || a.is_multicast()
                || (s[0] & 0xFE00) == 0xFC00 // unique local fc00::/7
                || (s[0] & 0xFFC0) == 0xFE80) // link-local fe80::/10
        }
    }
}

/// ureq's resolver, filtered by [`is_public_addr`] when the guard is on.
#[derive(Debug, Default)]
pub(crate) struct GuardResolver(DefaultResolver);

impl Resolver for GuardResolver {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let addrs = self.0.resolve(uri, config, timeout)?;
        if !block_private() {
            return Ok(addrs);
        }
        let mut out = self.empty();
        for a in addrs.iter().filter(|a| is_public_addr(a.ip())) {
            out.push(*a);
        }
        if out.is_empty() {
            return Err(ureq::Error::Other(Box::new(PrivateAddressError)));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_addresses() {
        for (s, public) in [
            ("8.8.8.8", true),
            ("2606:4700::1111", true),
            ("127.0.0.1", false),
            ("10.1.2.3", false),
            ("172.16.0.1", false),
            ("192.168.1.1", false),
            ("169.254.1.1", false),
            ("100.64.0.1", false),
            ("100.128.0.1", true),
            ("0.0.0.0", false),
            ("224.0.0.1", false),
            ("::1", false),
            ("fd00::1", false),
            ("fe80::1", false),
            ("::ffff:127.0.0.1", false),
            ("::ffff:8.8.8.8", true),
        ] {
            assert_eq!(is_public_addr(s.parse().unwrap()), public, "{s}");
        }
    }
}
