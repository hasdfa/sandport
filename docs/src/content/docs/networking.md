---
title: Docker networking
description: Restrict egress for Docker, gVisor and Kata sandboxes with the Sandport host firewall.
---

Sandport creates a separate Docker bridge for each Docker, gVisor or Kata sandbox. By default it is an internal bridge with no external route. It can still reach services listening on the bridge gateway. With `--internet`, Sandport can use a bridge that routes through the Docker host. Without an egress filter, that includes routes to private networks and cloud metadata. A create request with `{"allow_internet_access":false}` still gets an internal bridge.

The filter covers network traffic only. For untrusted code, combine it with Kata or gVisor as described in the [isolation guide](/sandport/isolation/).

The [Network workflow](https://github.com/hasdfa/sandport/actions/workflows/network.yml) runs a reachability matrix for Docker, gVisor and Kata with test listeners and routes in place. A dash means CI does not exercise that combination. The default internal bridge prevents routed access. A refusal on that bridge alone does not verify the filter. Docker can impose additional restrictions, including isolation between bridges.

| Connection | Default bridge, no filter | `--internet`, no filter | Filter, default bridge | Filter and `--internet` |
| --- | --- | --- | --- | --- |
| Host listener through the bridge gateway | Reachable | Reachable | Blocked | Blocked |
| Host listener through the runner's address, published host ports and host DNAT | — | Reachable | Blocked | Blocked |
| Peer sandbox, simulated metadata and private service on an unlisted port | — | Reachable | Blocked | Blocked |
| Private service on the allowlisted port | — | Reachable | Blocked | Reachable |
| Public HTTPS | Blocked | Reachable | Blocked | Reachable |
| Public DNS resolution | Blocked | Worked | Blocked | Worked |
| Host IPv6 listener with IPv6 configured on the test bridge | — | Reachable | — | Blocked |
| Private HTTP preview opened by Sandport | Worked | Worked | Worked | Worked |

The IPv6 case uses a dedicated dual-stack fixture because Sandport's regular sandbox bridges disable IPv6. Kata discovers its Docker interface after VM startup. CI waits for the VM's IPv6 address to become usable and binds to it explicitly because an early connection in Kata used `::1` as its source on the bridge.

## Install the egress filter

Use a rootful Linux Docker host with a local Engine socket. Choose `--backend kata` for a separate Linux guest kernel with KVM, or `--backend gvisor` for a userspace kernel without KVM. Follow the [runtime setup guide](/sandport/backends/) for either backend. The filter also supports the default `--backend docker`. You need `nft` and host firewall privileges for installation.

1. Choose an unused, aligned private IPv4 range between `/16` and `/28`. Check Docker networks, host and VPN routes, and the networks the host can reach. Keep the SSH client address you use to administer the host outside the range. The filter also matches those source addresses, so an overlap can cut off SSH. Reserve the `sp-eg-*` bridge name prefix for Sandport. Each sandbox uses one `/29`, including stopped sandboxes. With `--require-egress-filter`, Sandport reserves one `/29` for the startup probe. A `/24` then provides 31 bridges for workloads. Before enabling the guard or upgrading a guarded server, leave at least one bridge subnet free for the first probe.
2. Before the first install, print the rules and check them with `nft`. Substitute your range for the example.

   ```bash
   subnet=10.247.96.0/24
   sandport firewall --docker-subnet "$subnet" | sudo nft -c -f -
   ```

3. Install the table on the Docker host. The same command replaces the Sandport table atomically when you change the range or allowlist.

   ```bash
   sudo sandport firewall --docker-subnet "$subnet" --apply
   sudo nft list table inet sandport_egress
   ```

4. With `SANDPORT_KEY` set, the sandbox image preloaded and the data directory owned by the service user, start Sandport with the same range and enable the startup check.

   ```bash
   sandport serve --backend docker --data /var/lib/sandport \
     --docker-subnet "$subnet" --require-egress-filter
   ```

   Check the API with `curl -fsS http://127.0.0.1:8787/healthz` from another shell. For routed access, add `--internet --sandbox-dns 1.1.1.1` or choose another reachable upstream. A containerized controller needs `--network host` for the probe and previews. Install the table separately on the Docker host.

### What the startup check verifies

`--require-egress-filter` requires `--docker-subnet` and Docker Engine 26 or newer (API 1.45). Earlier engines can forward DNS from internal bridges through the host, outside this filter. Sandport refuses guarded startup if the Engine reports an older API version or the version cannot be read. [Docker advisory for CVE-2024-29018](https://github.com/moby/moby/security/advisories/GHSA-mq39-4gv4-mvpx)

The check starts a disposable container under the selected runtime from the preloaded template image on a bridge in that range. The probe must fail to reach a real TCP listener on the host gateway, receive the expected ICMP rejection on the TCP port assigned to the exact CIDR, and time out on its neighbor. The host needs a route to the reserved probe address so the packet reaches the forward filter. Sandport refuses to serve if the check fails. The check assumes the upstream network does not forge replies.

Adding or changing the subnet affects new bridges. Before using the startup check, recreate sandboxes whose Docker networks were created before the filter support or outside the selected range. If you are switching off `--internet`, recreate existing sandboxes with internet-enabled bridges. With `--internet` and the guard, existing online sandboxes must have been provisioned with the server's explicit `--sandbox-dns` entries. Recreate any that inherited their resolvers or used a different list. For gVisor and Kata, Sandport checks the original resolver configuration recorded at creation and the private `/etc/resolv.conf` bind mount. Guests can edit that file and their DNS traffic still goes through the host filter.

The guard runs only at startup. Removing the table exposes running sandboxes immediately to whatever the remaining Docker and host rules permit. Monitor the `input` and `forward` chains in `sudo nft list table inet sandport_egress` and alert if they disappear after a firewall change.

## Allow a private service

For example, if a package proxy on a separate private host listens at `192.168.253.2:8081`, apply the filter with that exception and run Sandport with `--internet`.

```bash
sudo sandport firewall --docker-subnet "$subnet" --allow 192.168.253.2:8081 --apply
```

Each `--allow IP[/PREFIX]:PORT` permits TCP and UDP to that routed IPv4 address or aligned range and port. Prefixes run from `/1` to `/32`. A broad range also opens the matching private and carrier-grade NAT addresses on that port. Repeat the flag for multiple endpoints and include every exception you want to keep each time you apply the filter. Host services, peer sandbox bridges, DNAT destinations, and reserved ranges such as cloud metadata stay blocked. Docker and the rest of the host firewall can still block traffic.

## Keep the filter through firewall reloads and reboots

After installing the filter, save the printed ruleset in a root-owned file using the same subnet and allowlist. The example uses `/etc/nftables.d/sandport.nft`. Create the directory first if your host does not have it.

```bash
sandport firewall --docker-subnet "$subnet" --allow 192.168.253.2:8081 \
  | sudo tee /etc/nftables.d/sandport.nft >/dev/null
```

Confirm `inet sandport_egress` is reserved for Sandport and any existing table has the Sandport ownership comment. Add the following to the file your nftables service loads, usually `/etc/nftables.conf`. Use a single include for this file. The three commands replace just that table in one transaction on every reload.

```text
add table inet sandport_egress
delete table inet sandport_egress
include "/etc/nftables.d/sandport.nft"
```

**Before reloading**, check `/etc/nftables.conf` for `flush ruleset`, which is present in the stock Debian and Ubuntu configuration. Remove that line or replace it with a flush scoped to a table you manage. A global flush deletes Docker's nftables rules, including those installed through `iptables-nft`. That can break NAT, published ports and bridge isolation.

Check the edited configuration with `sudo nft -c -f /etc/nftables.conf`, then run `sudo systemctl reload nftables` and list the Sandport table. Some units flush all rules on stop. To use `systemctl restart nftables` on those hosts, clear that stop action with `ExecStop=` in a `[Service]` drop-in before restarting.

Enable the nftables service at boot and order it before Docker or any service that starts the sandboxes. Update the saved file whenever you change the subnet or allowlist. After reboot, verify the table is listed and guarded Sandport startup succeeds.

## Diagnose a blocked connection

1. Use the sandbox ID from the API to check the Docker network. On the host, run `docker network inspect "sandport-$SID"` and check its subnet, the `sp-eg-*` bridge name and whether the network is internal. If the bridge is internal, an allowlist entry cannot add a route.
2. From inside the sandbox, look up the name and test the connection separately. For a sandbox with internet enabled and these tools installed, try the following public destination.

   ```bash
   nslookup -type=A example.com
   curl --noproxy '*' --connect-timeout 2 -fsS https://example.com/
   ```

   The Docker backend uses the embedded resolver at `127.0.0.11`. Docker can send queries to inherited upstream resolvers from the host network namespace, outside this filter. gVisor and Kata query their upstream resolvers directly. Guarded online sandboxes require explicit `--sandbox-dns IP` entries so queries pass through the filter from the sandbox. Repeat the flag for multiple IPv4 resolvers. Use a reachable public server or allowlist your routed private resolver on port 53. Even after a successful lookup, the filter checks the actual destination address and port.
3. Run `sudo nft list table inet sandport_egress` on the host before and after the test. Check whether a drop counter increases, and compare the destination IP and port with the allowlist. If the policy permits the flow, check Docker's firewall rules, the host route and whether the service is listening.

## Remove the filter

Stop affected sandboxes and Sandport first. Remove the persistent table commands and include from your nftables configuration. Remove `--require-egress-filter` from the server configuration if you intend to run without the policy. Remove the table on the Docker host.

```bash
sudo sandport firewall --remove --apply
```

Removal leaves Docker's firewall rules in place. Running the removal command again succeeds if the Sandport table is already absent.

## Scope

One host table applies to all supported Sandport bridges in the configured range. The allowlist is numeric IPv4 and port only. There are no hostname rules, per-sandbox allowlists or controls through the Platinum network-policy API. The filter blocks IPv6 from those bridges at the host. Kata and gVisor [image builds](/sandport/isolation/#build-untrusted-dockerfiles) use these bridges and follow the same rules. Docker backend builds use Docker's own builder network, which the filter does not cover.

The filter and probe cover `--backend docker` with the local Engine API and `gvisor` and `kata` with the local Engine socket and Docker CLI. Local namespaces, rootless Docker, `podman`, `docker-remote` and the Docker backend with `SANDPORT_DOCKER_CLI=1` require their own network controls.
