---
title: Docker networking
description: Check what Docker sandboxes can reach and restrict egress with the Sandport host firewall.
---

Sandport creates a separate Docker bridge for each sandbox. By default it is an internal bridge with no external route. It can still reach services listening on the bridge gateway. With `--internet`, Sandport can use a bridge that routes through the Docker host. Without an egress filter, that includes routes to private networks and cloud metadata. A create request with `{"allow_internet_access":false}` still gets an internal bridge.

The table shows what the [network CI job](https://github.com/hasdfa/sandport/actions/workflows/network.yml) observed with test listeners and routes in place. A dash means CI did not exercise that combination. Docker can impose additional restrictions, including isolation between bridges.

| Connection | Default bridge, no filter | `--internet`, no filter | Filter, default bridge | Filter and `--internet` |
| --- | --- | --- | --- | --- |
| Host listener through the bridge gateway | Reachable | Reachable | Blocked | Blocked |
| Host listener through the runner's address, published host ports and host DNAT | — | Reachable | Blocked | Blocked |
| Peer sandbox, simulated metadata and private service on an unlisted port | — | Reachable | Blocked | Blocked |
| Private service on the allowlisted port | — | Reachable | Blocked | Reachable |
| Public HTTPS | Blocked | Reachable | Blocked | Reachable |
| External name resolution through Docker DNS | Blocked | Worked | Blocked | Worked |
| Host IPv6 listener with IPv6 configured on the test bridge | — | Reachable | — | Blocked |
| Private HTTP preview opened by Sandport | Worked | Worked | Worked | Worked |

## Install the egress filter

Use the local Engine API on a rootful Linux Docker host. You need `nft` and host firewall privileges for installation. Run `sandport firewall --help` to check that your Sandport build includes the command.

1. Choose an unused, aligned private IPv4 range between `/16` and `/28`. Check Docker networks, host and VPN routes, and the networks the host can reach. Reserve the `sp-eg-*` bridge name prefix for Sandport. Each sandbox uses one `/29`, including stopped sandboxes. A `/24` provides 32 bridges. Leave one free for the startup probe.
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

   Check the API with `curl -fsS http://127.0.0.1:8787/healthz` from another shell. Add `--internet` to the server command only when sandboxes need routed access. A containerized controller needs `--network host` for the probe and previews. Install the table separately on the Docker host.

### What the startup check verifies

`--require-egress-filter` requires `--docker-subnet`. It starts a disposable container from the preloaded template image on a bridge in that range. The probe must fail to reach a real TCP listener on the host gateway and receive the filter's rejection for a reserved IPv4 destination. Sandport refuses to serve if the check fails. The server uses its normal Docker access for the probe.

Adding or changing the subnet affects new bridges. Before using the startup check, recreate sandboxes whose Docker networks were created before the filter support or outside the selected range. If you are switching off `--internet`, recreate existing sandboxes with internet-enabled bridges. Keep the table installed whenever sandboxes exist. The probe runs at startup.

## Allow a private service

For example, if a package proxy on a separate private host listens at `192.168.253.2:8081`, apply the filter with that exception and run Sandport with `--internet`.

```bash
sudo sandport firewall --docker-subnet "$subnet" --allow 192.168.253.2:8081 --apply
```

Each `--allow IP[/PREFIX]:PORT` permits TCP and UDP to that routed IPv4 address or aligned range and port. Repeat the flag for multiple endpoints. Include every exception you want to keep each time you apply the filter. Exceptions can open private and carrier-grade NAT addresses. Host services, peer sandbox bridges, DNAT destinations, and reserved ranges such as cloud metadata stay blocked. Docker and the rest of the host firewall can still block traffic.

## Load the filter after reboot

Have the host apply the same command, with the same range and allowlist, before starting Sandport or its sandboxes. For a host-managed `sandport.service`, use `sudo systemctl edit sandport.service` to add a drop-in. Use a root-owned installed binary and repeat any allowlist entries in the command.

```ini
[Service]
ExecStartPre=+/usr/local/bin/sandport firewall --docker-subnet 10.247.96.0/24 --apply
```

The `+` runs the pre-start command with host privileges. The server still runs as its configured service user. Use `sudo systemctl enable sandport.service` if it does not already start at boot. If workloads can start independently of the Sandport service, install the table through the host's boot-time firewall configuration before those workloads start. After reboot, verify the table is listed and guarded Sandport startup succeeds.

## Diagnose a blocked connection

1. Use the sandbox ID from the API to check the Docker network. On the host, run `docker network inspect "sandport-$SID"` and check its subnet, the `sp-eg-*` bridge name and whether the network is internal. If the bridge is internal, an allowlist entry cannot add a route.
2. From inside the sandbox, look up the name and test the connection separately. For a sandbox with internet enabled and these tools installed, try the following public destination.

   ```bash
   nslookup -type=A example.com 127.0.0.11
   curl --noproxy '*' --connect-timeout 2 -fsS https://example.com/
   ```

   Docker's embedded resolver is at `127.0.0.11`. If Docker sends upstream DNS requests from the sandbox network namespace, use a reachable public IPv4 resolver or an allowlisted routed private resolver on port 53. In CI, a public hostname resolved to the private test address and the connection still failed. The filter evaluates the actual destination address and port.
3. Run `sudo nft list table inet sandport_egress` on the host before and after the test. Check whether a drop counter increases, and compare the destination IP and port with the allowlist. If the policy permits the flow, check Docker's firewall rules, the host route and whether the service is listening.

## Remove the filter

Stop affected sandboxes and Sandport first. Disable the boot-time command and remove `--require-egress-filter` from the server configuration if you intend to run without the policy. Remove the table on the Docker host.

```bash
sudo sandport firewall --remove --apply
```

Removal leaves Docker's firewall rules in place. Running the removal command again succeeds if the Sandport table is already absent.

## Scope

One host table applies to all supported Sandport bridges in the configured range. The allowlist is numeric IPv4 and port only. There are no hostname rules, per-sandbox allowlists or controls through the Platinum network-policy API. The filter blocks IPv6 from those bridges at the host. Image builds use the builder's own networking.

The filter and probe cover `--backend docker` with the local Engine API. Local namespaces, rootless Docker, `gvisor`, `podman`, `docker-remote`, and the `SANDPORT_DOCKER_CLI=1` transport are outside that coverage. Backends without the dedicated subnet allocator require their own network controls.
