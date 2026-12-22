use super::{http, unavailable};
use crate::{Result, Sandbox, err};
use serde_json::json;
use std::{
    io,
    net::Ipv4Addr,
    sync::{
        OnceLock,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};
use tokio::time::{sleep, timeout};

struct Pool {
    base: u32,
    count: u32,
    next: AtomicU32,
}

static POOL: OnceLock<Pool> = OnceLock::new();

pub(super) fn configure(cidr: &str) -> io::Result<()> {
    let pool = Pool::parse(cidr).ok_or_else(|| {
        io::Error::other(
            "--docker-subnet requires a reserved private IPv4 network, aligned at /16 through /28",
        )
    })?;
    POOL.set(pool)
        .map_err(|_| io::Error::other("Docker subnet already configured"))
}

impl Pool {
    fn parse(cidr: &str) -> Option<Self> {
        let (ip, bits) = cidr.split_once('/')?;
        let ip: Ipv4Addr = ip.parse().ok()?;
        let bits: u32 = bits.parse().ok()?;
        if !ip.is_private() || !(16..=28).contains(&bits) {
            return None;
        }
        let base = ip.to_bits();
        let size = 1u32 << (32 - bits);
        base.is_multiple_of(size).then(|| Self {
            base,
            count: size / 8,
            next: AtomicU32::new(0),
        })
    }

    fn candidates(&self, routes: &str) -> Vec<String> {
        let reserved = routes
            .lines()
            .skip(1)
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                let addr = |s: &str| u32::from_str_radix(s, 16).ok().map(u32::from_be);
                let dst = addr(fields.nth(1)?)?;
                let mask = addr(fields.nth(5)?)?;
                // Ignore the default route. A more-specific route also occupies a /29.
                (mask != 0).then_some((dst, mask & !7))
            })
            .collect::<Vec<_>>();
        let start = self.next.fetch_add(1, Ordering::Relaxed) % self.count;
        (start..start + self.count)
            .filter_map(|i| {
                let subnet = self.base + (i % self.count) * 8;
                reserved
                    .iter()
                    .all(|(dst, mask)| subnet & mask != dst & mask)
                    .then(|| format!("{}/29", Ipv4Addr::from_bits(subnet)))
            })
            .take(8)
            .collect()
    }
}

fn exhausted(message: &str) -> bool {
    let text = message.to_ascii_lowercase();
    text.contains("all predefined address pools have been fully subnetted")
        || text.contains("could not find an available, non-overlapping ipv4 address pool")
        || text.contains("pool overlaps with other one on this address space")
}

pub(super) async fn create(b: &Sandbox, internet: bool) -> Result<String> {
    let mut payload = json!({
        "Name": b.container(), "Driver":"bridge", "Internal": !internet,
        "Labels": {"sandport.id": &b.id}
    });
    let candidates = if let Some(pool) = POOL.get() {
        let routes = tokio::fs::read_to_string("/proc/net/route")
            .await
            .map_err(|_| unavailable())?;
        pool.candidates(&routes)
    } else {
        vec![]
    };
    let attempts = if POOL.get().is_some() {
        candidates.len()
    } else {
        3
    };
    timeout(Duration::from_secs(20), async {
        for attempt in 0..attempts {
            if let Some(subnet) = candidates.get(attempt) {
                payload["IPAM"] = json!({"Config":[{"Subnet":subnet}]});
            } else if attempt != 0 {
                // A concurrent deletion may still be releasing the previous sandbox's network.
                sleep(Duration::from_millis(150 * attempt as u64)).await;
            }
            let (status, data) = http::request("POST", "/networks/create", Some(&payload)).await?;
            if status.is_success() {
                return Ok(super::runtime::object_id(&data)?.to_owned());
            }
            if !exhausted(data["message"].as_str().unwrap_or_default()) {
                return Err(err(503, "network_create_failed", "Docker could not create the sandbox network"));
            }
        }
        Err(err(503, "network_capacity", "No Docker bridge subnets available. Release unused sandbox networks or reserve a free private range with --docker-subnet"))
    }).await.map_err(|_| unavailable())?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_aligned_private_networks_can_supply_sandbox_bridges() {
        for invalid in [
            "::/16",
            "192.0.2.0/24",
            "10.1.1.5/24",
            "10.0.0.0/8",
            "172.32.0.0/24",
            "192.168.0.0/30",
            "192.168.1.0/999",
        ] {
            assert!(Pool::parse(invalid).is_none());
        }
        let pool = Pool::parse("10.2.3.0/28").unwrap();
        assert_eq!(pool.candidates(""), ["10.2.3.0/29", "10.2.3.8/29"]);
        assert_eq!(pool.candidates(""), ["10.2.3.8/29", "10.2.3.0/29"]);
        assert_eq!(
            Pool::parse("192.168.0.0/16").unwrap().candidates("").len(),
            8
        );
    }

    #[test]
    fn avoid_existing_networks_and_host_routes_in_reserved_pool() {
        let pool = Pool::parse("10.2.3.0/28").unwrap();
        let route = |ip: &str, mask: &str| {
            format!(
                "header\neth0 00000000 0 0 0 0 0 00000000\nbr0 {:08X} 0 0 0 0 0 {:08X}",
                ip.parse::<Ipv4Addr>().unwrap().to_bits().to_be(),
                mask.parse::<Ipv4Addr>().unwrap().to_bits().to_be()
            )
        };
        assert_eq!(
            pool.candidates(&route("10.2.3.1", "255.255.255.255")),
            ["10.2.3.8/29"]
        );
        assert_eq!(
            pool.candidates(&route("10.2.3.8", "255.255.255.248")),
            ["10.2.3.0/29"]
        );
        assert!(
            pool.candidates(&route("10.2.0.0", "255.255.0.0"))
                .is_empty()
        );
    }

    #[test]
    fn only_capacity_errors_are_retryable() {
        assert!(exhausted(
            "all predefined address pools have been fully subnetted"
        ));
        assert!(exhausted(
            "invalid pool request: Pool overlaps with other one on this address space"
        ));
        assert!(!exhausted("connection timed out"));
        assert!(!exhausted("network with name already exists"));
    }
}
