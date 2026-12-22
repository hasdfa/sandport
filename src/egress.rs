use crate::backend::network::{BRIDGE_PREFIX, DockerSubnet};
use clap::Args;
use std::{
    fmt::Write as _,
    io::{self, Write},
    net::{Ipv4Addr, SocketAddrV4, TcpStream, UdpSocket},
    process::{Command, Stdio},
    str::FromStr,
    time::{Duration, Instant},
};

const TABLE: &str = "sandport_egress";
const OWNER: &str = "Managed by Sandport firewall";
pub(crate) const PROBE_NO_ROUTE: i32 = 2;
const RESERVED: &str = "0.0.0.0/8, 100.100.100.200, 127.0.0.0/8, 168.63.129.16, 169.254.0.0/16, \
    192.0.0.0/24, 192.0.2.0/24, 192.31.196.0/24, 192.52.193.0/24, 192.88.99.0/24, 192.175.48.0/24, \
    198.18.0.0/15, 198.51.100.0/24, 203.0.113.0/24, 224.0.0.0/4, 240.0.0.0/4";
const PRIVATE: &str = "10.0.0.0/8, 100.64.0.0/10, 172.16.0.0/12, 192.168.0.0/16";

#[derive(Args)]
pub struct Firewall {
    /// Dedicated IPv4 CIDR matching the server's --docker-subnet.
    #[arg(long, required_unless_present = "remove", conflicts_with = "remove")]
    docker_subnet: Option<DockerSubnet>,
    /// Permit TCP and UDP to a routed IPv4 address or CIDR and port. Can override private and CGNAT blocks. Repeatable.
    #[arg(long, value_name = "IP[/PREFIX]:PORT", conflicts_with = "remove")]
    allow: Vec<Endpoint>,
    /// Install or replace the Sandport table on this Linux host. Requires nft and firewall privileges.
    #[arg(long)]
    apply: bool,
    /// Remove the Sandport table.
    #[arg(long, requires = "apply")]
    remove: bool,
}

#[derive(Clone)]
struct Endpoint {
    address: Ipv4Addr,
    prefix: u32,
    port: u16,
}

impl FromStr for Endpoint {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let invalid = "expected an IPv4 address or aligned /1 through /32 CIDR and nonzero port";
        let (network, port) = value.split_once(':').ok_or(invalid)?;
        let (address, prefix) = network.split_once('/').unwrap_or((network, "32"));
        let address: Ipv4Addr = address.parse().map_err(|_| invalid)?;
        let prefix: u32 = prefix.parse().map_err(|_| invalid)?;
        let port = port.parse().map_err(|_| invalid)?;
        if !(1..=32).contains(&prefix)
            || !u64::from(address.to_bits()).is_multiple_of(1 << (32 - prefix))
            || port == 0
        {
            return Err(invalid);
        }
        Ok(Self {
            address,
            prefix,
            port,
        })
    }
}

impl Firewall {
    fn rules(&self, replace: Option<u64>) -> String {
        let mut rules = String::new();
        if let Some(handle) = replace {
            writeln!(rules, "delete table inet handle {handle}").unwrap();
        }
        let Some(subnet) = self.docker_subnet else {
            return rules;
        };
        let target = subnet.probe_target();
        // Use a separate create because some nft versions ignore its nested chains.
        write!(
            rules,
            r#"create table inet {TABLE} {{
    comment "{OWNER}";
}}
table inet {TABLE} {{
    chain input {{
        type filter hook input priority -5; policy accept;
        iifname "{BRIDGE_PREFIX}*" goto sandbox_input
        ip saddr {subnet} goto sandbox_input
    }}
    chain forward {{
        type filter hook forward priority -5; policy accept;
        iifname "{BRIDGE_PREFIX}*" goto sandbox_forward
        ip saddr {subnet} goto sandbox_forward
    }}
    chain sandbox_input {{
        ip saddr {subnet} fib saddr . iif oif exists ct state established ct direction reply accept
        counter drop
    }}
    chain sandbox_forward {{
        meta nfproto ipv6 counter drop
        ip saddr != {subnet} counter drop
        fib saddr . iif oif missing counter drop
        ct state {{ invalid, untracked }} counter drop
        ct status dnat counter drop
        oifname "{BRIDGE_PREFIX}*" counter drop
        ip daddr {subnet} counter drop
        ip daddr {} tcp dport {} counter reject with icmp type prot-unreachable
        ip daddr {{ {RESERVED} }} counter drop
"#,
            target.ip(),
            target.port(),
        )
        .unwrap();
        for endpoint in &self.allow {
            writeln!(
                rules,
                "        ip daddr {}/{} meta l4proto {{ tcp, udp }} th dport {} accept",
                endpoint.address, endpoint.prefix, endpoint.port
            )
            .unwrap();
        }
        writeln!(
            rules,
            "        ip daddr {{ {PRIVATE} }} counter drop\n    }}\n}}"
        )
        .unwrap();
        rules
    }

    pub fn run(self) -> io::Result<()> {
        if !self.apply {
            return io::stdout().write_all(self.rules(None).as_bytes());
        }
        let rules = self.rules(owned_table()?);
        if rules.is_empty() {
            return Ok(());
        }
        let mut child = Command::new("nft")
            .args(["-f", "-"])
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| io::Error::other(format!("Cannot execute nft: {e}")))?;
        let written = child.stdin.take().unwrap().write_all(rules.as_bytes());
        if !child.wait()?.success() {
            return Err(io::Error::other(
                "nft could not apply the Sandport transaction",
            ));
        }
        written
    }
}

fn owned_table() -> io::Result<Option<u64>> {
    let output = Command::new("nft")
        .args(["-a", "list", "table", "inet", TABLE])
        .output()
        .map_err(|e| io::Error::other(format!("Cannot execute nft: {e}")))?;
    if output.status.success() {
        return ownership_handle(&String::from_utf8_lossy(&output.stdout)).map(Some);
    }

    let listing = Command::new("nft")
        .args(["-j", "list", "tables", "inet"])
        .output()?;
    if !listing.status.success() {
        return Err(io::Error::other(format!(
            "Cannot inspect nftables: {}",
            String::from_utf8_lossy(&listing.stderr).trim()
        )));
    }
    let listing: serde_json::Value = serde_json::from_slice(&listing.stdout)?;
    let tables = listing["nftables"]
        .as_array()
        .ok_or_else(|| io::Error::other("Invalid nftables table listing"))?;
    if tables.iter().any(|entry| entry["table"]["name"] == TABLE) {
        return Err(io::Error::other(
            "The Sandport firewall table changed or could not be inspected",
        ));
    }
    Ok(None)
}

fn ownership_handle(table: &str) -> io::Result<u64> {
    let mut lines = table.lines();
    let handle = lines.next().and_then(|line| {
        line.strip_prefix(&format!("table inet {TABLE} {{ # handle "))?
            .parse()
            .ok()
    });
    handle
        .filter(|_| {
            lines
                .take_while(|line| !line.starts_with("\tchain "))
                .any(|line| line == format!("\tcomment \"{OWNER}\""))
        })
        .ok_or_else(|| {
            io::Error::other("Refusing to edit a table without the Sandport ownership marker")
        })
}

pub fn guest_probe(host: SocketAddrV4, target: SocketAddrV4) -> io::Result<()> {
    // Kata can discover Docker's network interface asynchronously after guest start.
    let route = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while let Err(error) = route.connect(target) {
        if Instant::now() >= deadline
            || !matches!(
                error.kind(),
                io::ErrorKind::NetworkUnreachable | io::ErrorKind::HostUnreachable
            )
        {
            return Err(error);
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let connect =
        |addr: SocketAddrV4| TcpStream::connect_timeout(&addr.into(), Duration::from_secs(2));
    if connect(host).is_ok() {
        return Err(io::Error::other("Sandbox can reach the host listener"));
    }
    let neighboring_port = target
        .port()
        .checked_add(1)
        .ok_or_else(|| io::Error::other("Invalid egress probe port"))?;
    let control = SocketAddrV4::new(*target.ip(), neighboring_port);
    // Test the dropped port first so ICMP rate limiting cannot hide a generic rejection.
    let error = connect(control)
        .err()
        .ok_or_else(|| io::Error::other("Egress probe control port was reachable"))?;
    if error.kind() != io::ErrorKind::TimedOut {
        return Err(error);
    }
    match connect(target) {
        Err(e) if e.raw_os_error() == Some(libc::ENOPROTOOPT) => Ok(()),
        Err(e) => Err(e),
        Ok(_) => Err(io::Error::other("Egress probe port was reachable")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{admin::Action, config::Args};
    use clap::Parser;

    #[test]
    fn firewall_transaction_and_rule_order() {
        let Some(Action::Firewall(firewall)) = Args::parse_from([
            "sandport",
            "firewall",
            "--docker-subnet",
            "10.40.0.0/24",
            "--allow",
            "192.168.10.0/24:8443",
            "--allow",
            "10.2.3.4:53",
        ])
        .action
        else {
            panic!("expected firewall action")
        };
        assert!(!firewall.apply);
        let rules = firewall.rules(None);
        assert!(rules.starts_with(&format!(
            "create table inet {TABLE} {{\n    comment \"{OWNER}\";\n}}\ntable inet {TABLE} {{"
        )));
        assert_eq!(
            firewall.rules(Some(42)),
            format!("delete table inet handle 42\n{rules}")
        );
        for line in [
            "hook input priority -5",
            "hook forward priority -5",
            "iifname \"sp-eg-*\" goto sandbox_input",
            "ip saddr 10.40.0.0/24 goto sandbox_forward",
            "ip saddr 10.40.0.0/24 fib saddr . iif oif exists ct state established ct direction reply accept",
            "meta nfproto ipv6 counter drop",
            "ct status dnat counter drop",
            "oifname \"sp-eg-*\" counter drop",
            "ip daddr 10.40.0.0/24 counter drop",
            "ip daddr 198.18.10.40 tcp dport 9 counter reject with icmp type prot-unreachable",
            "ip daddr 192.168.10.0/24 meta l4proto { tcp, udp } th dport 8443 accept",
            "ip daddr 10.2.3.4/32 meta l4proto { tcp, udp } th dport 53 accept",
            "ip daddr { 0.0.0.0/8,",
        ] {
            assert!(rules.contains(line), "missing {line}");
        }
        let index = |rule| rules.find(rule).unwrap();
        assert!(index("ct status dnat") < index("th dport 8443"));
        assert!(index("100.100.100.200") < index("th dport 8443"));
        assert!(index("169.254.0.0/16") < index("th dport 8443"));
        assert!(index("th dport 8443") < index("100.64.0.0/10"));
        assert!(!rules.contains("flush"));

        let Some(Action::Firewall(remove)) =
            Args::parse_from(["sandport", "firewall", "--remove", "--apply"]).action
        else {
            panic!("expected firewall action")
        };
        assert!(remove.apply);
        assert_eq!(remove.rules(None), "");
        assert_eq!(remove.rules(Some(42)), "delete table inet handle 42\n");
    }

    #[test]
    fn firewall_arguments_require_a_valid_pool_and_allowlist() {
        for value in [
            "example.org:53",
            "[::1]:53",
            "10.0.0.1:0",
            "10.0.0.1:65536",
            "10.0.0.1/24:53",
            "10.0.0.1/33:53",
            "10.0.0.1:53;drop",
        ] {
            assert!(value.parse::<Endpoint>().is_err(), "{value}");
        }
        assert!("0.0.0.0/0:65535".parse::<Endpoint>().is_err());
        for flags in [
            &["firewall"][..],
            &["firewall", "--remove"],
            &["firewall", "--docker-subnet", "10.0.0.1/24"],
            &["firewall", "--remove", "--docker-subnet", "10.0.0.0/24"],
            &["firewall", "--remove", "--allow", "10.0.0.1:53"],
            &["--require-egress-filter"],
        ] {
            assert!(
                Args::try_parse_from(std::iter::once("sandport").chain(flags.iter().copied()))
                    .is_err()
            );
        }
    }

    #[test]
    fn only_a_marked_table_can_be_replaced_or_removed() {
        let header = "table inet sandport_egress { # handle 42\n";
        assert!(ownership_handle(&format!("{header}}}")).is_err());
        assert!(
            ownership_handle(&format!(
                "{header}\tchain input {{\n\t\tcomment \"{OWNER}\"\n\t}}\n}}"
            ))
            .is_err()
        );
        assert_eq!(
            ownership_handle(&format!("{header}\tcomment \"{OWNER}\"\n}}")).unwrap(),
            42
        );
    }
}
