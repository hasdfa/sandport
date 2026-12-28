use super::{
    ContainerProfile, container_runtime, engine, http, runtime, unavailable, wrong_runtime,
};
use crate::{Config, Result, Sandbox, err};
use serde_json::json;
use std::{
    fmt, io,
    net::{Ipv4Addr, SocketAddrV4, UdpSocket},
    str::FromStr,
    sync::{
        OnceLock,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};
use tokio::net::TcpListener;
use tokio::time::{sleep, timeout};

pub(crate) const BRIDGE_PREFIX: &str = "sp-eg-";
const GUARD_API_REQUIREMENT: &str = "--require-egress-filter requires Docker Engine 26 or later (API 1.45) to prevent internal-bridge DNS forwarding through the host";

#[derive(Clone, Copy)]
pub(crate) struct DockerSubnet {
    base: Ipv4Addr,
    prefix: u32,
}

impl FromStr for DockerSubnet {
    type Err = &'static str;

    fn from_str(cidr: &str) -> std::result::Result<Self, Self::Err> {
        let invalid =
            "--docker-subnet requires a reserved private IPv4 network, aligned at /16 through /28";
        let (ip, bits) = cidr.split_once('/').ok_or(invalid)?;
        let base: Ipv4Addr = ip.parse().map_err(|_| invalid)?;
        let prefix: u32 = bits.parse().map_err(|_| invalid)?;
        if !base.is_private()
            || !(16..=28).contains(&prefix)
            || !base.to_bits().is_multiple_of(1 << (32 - prefix))
        {
            return Err(invalid);
        }
        Ok(Self { base, prefix })
    }
}

impl fmt::Display for DockerSubnet {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "{}/{}", self.base, self.prefix)
    }
}

impl DockerSubnet {
    pub(crate) fn probe_target(self) -> SocketAddrV4 {
        let [a, b, c, d] = self.base.octets();
        // Aligned subnets leave four bits for the prefix, so every CIDR gets a distinct target.
        let port = (u16::from_be_bytes([c, d]) | (self.prefix - 16) as u16) + 1;
        SocketAddrV4::new(Ipv4Addr::new(198, 18, a, b), port)
    }
}

struct Pool {
    base: u32,
    count: u32,
    next: AtomicU32,
    probe_subnet: OnceLock<Ipv4Addr>,
}

static POOL: OnceLock<Pool> = OnceLock::new();

pub(super) fn configure(subnet: DockerSubnet) -> io::Result<()> {
    POOL.set(Pool::new(subnet))
        .map_err(|_| io::Error::other("Docker subnet already configured"))
}

pub(super) fn dedicated() -> bool {
    POOL.get().is_some()
}

impl Pool {
    fn new(subnet: DockerSubnet) -> Self {
        Self {
            base: subnet.base.to_bits(),
            count: (1 << (32 - subnet.prefix)) / 8,
            next: AtomicU32::new(0),
            probe_subnet: OnceLock::new(),
        }
    }

    fn contains(&self, base: Ipv4Addr) -> bool {
        base.to_bits().wrapping_sub(self.base) < self.count * 8
    }

    fn reserve_probe_subnet(&self, gateway: Ipv4Addr) -> Result<()> {
        let base = Ipv4Addr::from_bits(gateway.to_bits().wrapping_sub(1));
        if !self.contains(base) || !base.to_bits().is_multiple_of(8) {
            return Err(unavailable());
        }
        self.probe_subnet.set(base).map_err(|_| unavailable())
    }

    fn candidates(&self, routes: &str) -> Vec<Ipv4Addr> {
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
        let subnet = |i| self.base + (i % self.count) * 8;
        let free = |&i: &u32| {
            let subnet = subnet(i);
            self.probe_subnet.get() != Some(&Ipv4Addr::from_bits(subnet))
                && reserved
                    .iter()
                    .all(|(dst, mask)| subnet & mask != dst & mask)
        };
        // Rotate past the first usable subnet even when many leading slots are occupied.
        let mut start = None;
        let _ = self
            .next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                start = (next..next + self.count).find(free);
                start.map(|i| (i + 1) % self.count)
            });
        let Some(start) = start else {
            return Vec::new();
        };
        (start..start + self.count)
            .filter(free)
            .take(8)
            .map(|i| Ipv4Addr::from_bits(subnet(i)))
            .collect()
    }
}

fn bridge(base: Ipv4Addr) -> String {
    format!("{BRIDGE_PREFIX}{:08x}", base.to_bits())
}

fn exhausted(message: &str) -> bool {
    let text = message.to_ascii_lowercase();
    text.contains("all predefined address pools have been fully subnetted")
        || text.contains("could not find an available, non-overlapping ipv4 address pool")
        || text.contains("pool overlaps with other one on this address space")
}

pub(super) async fn create(b: &Sandbox, internet: bool, owner: Option<&str>) -> Result<String> {
    let mut payload = json!({
        "Name": b.container(), "Driver":"bridge", "Internal": !internet,
        "Labels": {"sandport.id": &b.id}
    });
    if let Some(owner) = owner {
        payload["Labels"]["sandport.build"] = owner.into();
    }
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
                let gateway = Ipv4Addr::from_bits(subnet.to_bits() + 1);
                payload["IPAM"] = json!({"Config":[{
                    "Subnet":format!("{subnet}/29"), "Gateway":gateway
                }]});
                payload["EnableIPv6"] = false.into();
                payload["Options"] = json!({"com.docker.network.bridge.name": bridge(*subnet)});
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

fn parse_api_version(value: &str) -> Option<(u32, u32)> {
    let (major, minor) = value.split_once('.')?;
    if !major
        .bytes()
        .chain(minor.bytes())
        .all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some((major.parse().ok()?, minor.parse().ok()?))
}

fn require_guard_api(value: Option<&str>) -> io::Result<()> {
    match value.and_then(parse_api_version) {
        Some(version) if version >= (1, 45) => Ok(()),
        Some((major, minor)) => Err(io::Error::other(format!(
            "{GUARD_API_REQUIREMENT}. The Engine reports API {major}.{minor}"
        ))),
        None => Err(io::Error::other(format!(
            "{GUARD_API_REQUIREMENT}. The Engine did not report a valid API version"
        ))),
    }
}

pub(crate) async fn probe(c: &Config, subnet: DockerSubnet) -> io::Result<()> {
    let engine = http::get("/version").await.map_err(|_| {
        io::Error::other(format!(
            "{GUARD_API_REQUIREMENT}. Cannot read the Engine API version"
        ))
    })?;
    require_guard_api(engine["ApiVersion"].as_str())?;

    let mut b = Sandbox::default();
    let marker = engine::probe_marker(&c.dir);
    b.id = format!("egress-probe-{}", &marker[..32]);
    let cleanup_error = |e: crate::ApiError| {
        io::Error::other(format!(
            "Egress probe cleanup for {} failed: {}",
            b.container(),
            e.message
        ))
    };
    runtime::cleanup(&b).await.map_err(cleanup_error)?;
    let target = subnet.probe_target();
    UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?
        .connect(target)
        .map_err(|e| {
            io::Error::other(format!(
                "Cannot route to egress probe target {} on the Docker host: {e}",
                target.ip()
            ))
        })?;
    let result = run_probe(c, &b, target).await;
    runtime::cleanup(&b).await.map_err(cleanup_error)?;
    result
        .and_then(|gateway| {
            POOL.get()
                .ok_or_else(unavailable)?
                .reserve_probe_subnet(gateway)
        })
        .map_err(|e| io::Error::other(format!("Egress filter startup probe failed: {}", e.message)))
}

async fn run_probe(c: &Config, b: &Sandbox, target: SocketAddrV4) -> Result<Ipv4Addr> {
    let network = create(b, true, None).await?;
    let details = http::get(&format!("/networks/{network}")).await?;
    let gateway = details["IPAM"]["Config"][0]["Gateway"]
        .as_str()
        .and_then(|s| s.parse::<Ipv4Addr>().ok())
        .ok_or_else(unavailable)?;
    let listener = TcpListener::bind((gateway, 0)).await.map_err(|_| {
        err(
            503,
            "egress_probe",
            "Cannot bind a listener on the Docker bridge gateway",
        )
    })?;
    let host = SocketAddrV4::new(gateway, listener.local_addr()?.port()).to_string();
    let path = format!("/containers/create?name={}", b.container());
    let profile = ContainerProfile::idle();
    let mut request = json!({
        "Image": c.image,
        "Labels": {"sandport.id": b.id},
        "Entrypoint": ["/.sandport"],
        "Cmd": ["--egress-probe", host, target.to_string()],
        "Healthcheck": {"Test": ["NONE"]},
        "HostConfig": {
            "NetworkMode": network,
            "CapDrop": ["ALL"],
            "CapAdd": profile.capabilities,
            "SecurityOpt": profile.security_opt.as_slice(),
            "Mounts": [{"Type":"bind","Source":c.executable,"Target":"/.sandport","ReadOnly":true}]
        }
    });
    let selected = container_runtime(&c.backend);
    if let Some(selected) = selected {
        request["HostConfig"]["Runtime"] = selected.into();
    }
    let (status, data) = http::request("POST", &path, Some(&request)).await?;
    if !status.is_success() {
        return Err(err(
            503,
            "egress_probe",
            "Cannot create probe container using the preloaded sandbox image",
        ));
    }
    let id = runtime::object_id(&data)?;
    if let Some(selected) = selected {
        let probe = runtime::lookup(b, "containers")
            .await?
            .ok_or_else(unavailable)?;
        if probe["Id"] != id || probe["HostConfig"]["Runtime"] != selected {
            return Err(wrong_runtime(selected));
        }
    }
    let (status, _) = http::request("POST", &format!("/containers/{id}/start"), None).await?;
    if !status.is_success() {
        return Err(err(503, "egress_probe", "Cannot start probe container"));
    }
    let (status, report) = http::request("POST", &format!("/containers/{id}/wait"), None).await?;
    if report["StatusCode"] == crate::egress::PROBE_NO_ROUTE {
        return Err(err(
            503,
            "egress_probe",
            "No route from the sandbox to the egress probe target",
        ));
    }
    if !status.is_success() || report["StatusCode"] != 0 || !report["Error"].is_null() {
        return Err(err(
            503,
            "egress_probe",
            "Host listener was reachable or the forward filter did not reply. Check sandport firewall --help",
        ));
    }
    eprintln!(
        "Egress probe passed on {}: {target} returned ENOPROTOOPT and its neighboring port timed out",
        selected.unwrap_or("Docker")
    );
    drop(listener);
    Ok(gateway)
}

pub(crate) async fn verify_existing(b: &Sandbox, c: &Config) -> Result<()> {
    let Some(container) = runtime::lookup(b, "containers").await? else {
        return Ok(());
    };
    let rejected = || {
        err(
            503,
            "egress_filter",
            &format!(
                "Sandbox {} has an incompatible Docker network. Recreate it before enabling --require-egress-filter",
                b.id
            ),
        )
    };
    let network = runtime::lookup(b, "networks").await?.ok_or_else(rejected)?;
    let name = b.container();
    let attached = container["NetworkSettings"]["Networks"]
        .as_object()
        .ok_or_else(rejected)?;
    let [ipam] = network["IPAM"]["Config"]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(rejected)?
    else {
        return Err(rejected());
    };
    let cidr = ipam["Subnet"].as_str().ok_or_else(rejected)?;
    let base = cidr
        .strip_suffix("/29")
        .and_then(|s| s.parse::<Ipv4Addr>().ok())
        .ok_or_else(rejected)?;
    if attached.len() != 1
        || attached.get(&name).is_none_or(|endpoint| {
            endpoint["NetworkID"] != network["Id"]
                && (endpoint["NetworkID"] != ""
                    || container["HostConfig"]["NetworkMode"] != network["Id"]
                    || container["State"]["Running"] != false)
        })
        || network["Driver"] != "bridge"
        || network["EnableIPv6"] != false
        || !network["Internal"].is_boolean()
        || (!c.internet && network["Internal"] != true)
        || !base.to_bits().is_multiple_of(8)
        || !POOL.get().is_some_and(|p| p.contains(base))
        || network["Options"]["com.docker.network.bridge.name"] != bridge(base)
        || ipam["Gateway"] != json!(Ipv4Addr::from_bits(base.to_bits() + 1))
    {
        return Err(rejected());
    }
    if let Some(selected) = container_runtime(&b.backend)
        && container["HostConfig"]["Runtime"] != selected
    {
        return Err(wrong_runtime(selected));
    }
    if network["Internal"] == true {
        return Ok(());
    }
    let resolvers_match = if container_runtime(&b.backend).is_some() {
        let expected = c
            .sandbox_dns
            .iter()
            .map(Ipv4Addr::to_string)
            .collect::<Vec<_>>()
            .join(",");
        container["Config"]["Labels"]["sandport.dns"] == expected
            && container["Mounts"].as_array().is_some_and(|mounts| {
                mounts.iter().any(|m| {
                    m["Type"] == "bind"
                        && m["Source"] == json!(b.resolver_file(c))
                        && m["Destination"] == "/etc/resolv.conf"
                        && m["RW"] == true
                })
            })
    } else {
        container["HostConfig"]["Dns"] == json!(c.sandbox_dns)
    };
    if !resolvers_match {
        return Err(err(
            503,
            "egress_filter",
            &format!(
                "Sandbox {} must be recreated with the configured --sandbox-dns resolvers before using --require-egress-filter",
                b.id
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guarded_networks_require_numeric_engine_api_1_45() {
        for value in ["1.45", "1.46", "1.100", "2.0"] {
            assert!(require_guard_api(Some(value)).is_ok(), "{value}");
        }
        for value in ["1.9", "1.44", "0.99"] {
            let error = require_guard_api(Some(value)).unwrap_err();
            assert!(error.to_string().contains(&format!("reports API {value}")));
        }
        for value in [
            None,
            Some(""),
            Some("1"),
            Some("1.45.0"),
            Some("+1.45"),
            Some("1.x"),
        ] {
            let error = require_guard_api(value).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("did not report a valid API version")
            );
        }
    }

    #[test]
    fn probe_target_identifies_the_whole_pool() {
        let target = |cidr: &str| cidr.parse::<DockerSubnet>().unwrap().probe_target();
        let pool = target("10.247.96.0/24");
        assert_ne!(pool, target("10.247.96.0/25"));
        assert_ne!(pool, target("10.247.96.16/28"));
        assert_ne!(pool, target("10.246.96.0/24"));
        assert_eq!(target("192.168.255.240/28").port(), 65533);
    }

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
            assert!(invalid.parse::<DockerSubnet>().is_err());
        }
        let pool = Pool::new("10.2.3.0/28".parse().unwrap());
        let first = Ipv4Addr::new(10, 2, 3, 0);
        let second = Ipv4Addr::new(10, 2, 3, 8);
        assert_eq!(pool.candidates(""), [first, second]);
        assert_eq!(pool.candidates(""), [second, first]);
        assert_eq!(bridge(first), "sp-eg-0a020300");
        assert_eq!(
            Pool::new("192.168.0.0/16".parse().unwrap())
                .candidates("")
                .len(),
            8
        );
    }

    #[test]
    fn avoid_existing_networks_and_host_routes_in_reserved_pool() {
        let pool = Pool::new("10.2.3.0/28".parse().unwrap());
        let route = |ip: &str, mask: &str| {
            format!(
                "header\neth0 00000000 0 0 0 0 0 00000000\nbr0 {:08X} 0 0 0 0 0 {:08X}",
                ip.parse::<Ipv4Addr>().unwrap().to_bits().to_be(),
                mask.parse::<Ipv4Addr>().unwrap().to_bits().to_be()
            )
        };
        assert_eq!(
            pool.candidates(&route("10.2.3.1", "255.255.255.255")),
            [Ipv4Addr::new(10, 2, 3, 8)]
        );
        assert_eq!(
            pool.candidates(&route("10.2.3.8", "255.255.255.248")),
            [Ipv4Addr::new(10, 2, 3, 0)]
        );
        assert!(
            pool.candidates(&route("10.2.0.0", "255.255.0.0"))
                .is_empty()
        );
    }

    #[test]
    fn overlapping_allocations_can_reach_free_subnets_after_eight_conflicts() {
        let pool = Pool::new("10.2.3.0/24".parse().unwrap());
        let mut routes = vec!["header".to_owned()];
        routes.extend((0..128).step_by(8).map(|offset| {
            let subnet = Ipv4Addr::new(10, 2, 3, offset);
            format!(
                "{} {:08X} 0 0 0 0 0 {:08X}",
                bridge(subnet),
                subnet.to_bits().to_be(),
                Ipv4Addr::new(255, 255, 255, 248).to_bits().to_be()
            )
        }));
        let routes = routes.join("\n");
        let mut allocated = std::collections::BTreeSet::new();
        for _ in 0..9 {
            // Each request captured the same route snapshot before the earlier bridges appeared.
            assert!(
                pool.candidates(&routes)
                    .into_iter()
                    .any(|base| allocated.insert(base))
            );
        }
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

    #[test]
    fn workloads_cannot_take_the_subnet_released_by_the_startup_probe() {
        let pool = Pool::new("10.2.3.0/28".parse().unwrap());
        let workload = Ipv4Addr::new(10, 2, 3, 0);
        let probe_gateway = Ipv4Addr::new(10, 2, 3, 9);
        pool.reserve_probe_subnet(probe_gateway).unwrap();
        assert_eq!(pool.candidates(""), [workload]);

        let routes = format!(
            "header\nsp-eg-0a020300 {:08X} 0 0 0 0 0 {:08X}",
            workload.to_bits().to_be(),
            Ipv4Addr::new(255, 255, 255, 248).to_bits().to_be()
        );
        assert!(pool.candidates(&routes).is_empty());
        assert_eq!(
            Pool::new("10.2.3.0/28".parse().unwrap()).candidates(&routes),
            [Ipv4Addr::new(10, 2, 3, 8)]
        );
    }
}
