#!/usr/bin/env bash
# Runs on a disposable GitHub-hosted Docker runner.
set -euo pipefail
[[ "${GITHUB_ACTIONS:-}" == true && "${RUNNER_ENVIRONMENT:-}" == github-hosted ]]
binary=${1:?Pass the Sandport binary}
backend=${2:-docker}
case "$backend" in
  docker) runtime=runc ;;
  gvisor) runtime=runsc ;;
  kata) runtime=io.containerd.kata.v2 ;;
  *) exit 2 ;;
esac
root=$(mktemp -d)
api_url=http://127.0.0.1:18787
export SANDPORT_KEY
SANDPORT_KEY=$(openssl rand -hex 32)
subnet=10.247.96.0/24
private=192.168.253.2
metadata=169.254.169.254
public_host=11.254.253.1
public_peer=11.254.253.2
private_name=192-168-253-2.sslip.io
internal_name=proxy.sandport.test
public_dns=(--sandbox-dns 1.1.1.1 --sandbox-dns 8.8.8.8)
image=sandport-network-test
peer_ns=sandport-ci-peer
runner_ip=$(ip -4 route get 1.1.1.1 | sed -n 's/.* src \([^ ]*\).*/\1/p')
server=
guarded=false
boxes=()
build_args=()
if [[ "$backend" != docker ]]; then build_args=(--builds --build-memory-mb 4096); fi
resolver_mounts=()

api() {
  curl -q -fsS --max-time 25 --header @- "$@" <<<"Authorization: Bearer $SANDPORT_KEY"
}
stop_server() {
  if [[ -n "$server" ]]; then
    if [[ "$guarded" == true ]]; then
      grep -F "Egress probe passed on ${runtime/#runc/Docker}:" "$root/server.log"
    fi
    kill "$server"
    wait "$server"
    server=
  fi
}
cleanup() {
  local status=$?
  if (( status != 0 )); then
    cat "$root"/server*.log || true
    cat "$root/dns.log" || true
    sudo nft list table inet sandport_egress || true
  fi
  for box in "${boxes[@]}"; do api -X DELETE "$api_url/v1/sandboxes/$box" >/dev/null || true; done
  stop_server || true
  docker rm -f sandport-ci-ipv6 >/dev/null 2>&1 || true
  docker network rm sandport-ci-ipv6 >/dev/null 2>&1 || true
  for path in "${resolver_mounts[@]}"; do sudo umount "$path" || true; done
  sudo "$binary" firewall --remove --apply || true
  rm -rf "$root"
}
trap cleanup EXIT

start_server() {
  local cidr=${SANDPORT_CI_SUBNET-$subnet} flag network_args=()
  if [[ -n "$cidr" ]]; then network_args=(--docker-subnet "$cidr"); fi
  online=false
  guarded=false
  for flag in "$@"; do
    case "$flag" in
      --internet) online=true ;;
      --require-egress-filter) guarded=true ;;
    esac
  done
  "$binary" serve --backend "$backend" --listen 127.0.0.1:18787 --data "$root/data" --image "$image" \
    "${network_args[@]}" "$@" >"$root/server.log" 2>&1 &
  server=$!
  for _ in {1..225}; do
    if curl -qsSf "$api_url/healthz" >/dev/null 2>&1; then return; fi
    kill -0 "$server" || return 1
    sleep .2
  done
  return 1
}
create_box() {
  local id expected_internal=true kernel
  id=$(api --json '{"ttl_seconds":600,"cpu":1,"ram_mb":256}' "$api_url/v1/sandboxes" |
    jq -er --arg backend "$backend" 'select(.runtime == $backend) | .id')
  boxes+=("$id")
  box=$id
  [[ $(docker inspect -f '{{.HostConfig.Runtime}}' "sandport-$id") == "$runtime" ]]
  if [[ "$backend" != docker ]]; then
    kernel=$(guest "$id" 'uname -r' | jq -er 'select(.exit_code==0) | .stdout | rtrimstr("\n")')
    [[ -n "$kernel" && "$kernel" != "$(uname -r)" ]]
    if [[ "$backend" == gvisor ]]; then [[ "$kernel" == *-gvisor ]]; fi
    echo "runtime | $runtime, guest kernel $kernel"
  fi
  if [[ "$online" == true ]]; then expected_internal=false; fi
  docker network inspect "sandport-$id" |
    python3 -c '
import ipaddress, json, sys
n, = json.load(sys.stdin)
p, = n["IPAM"]["Config"]
subnet = ipaddress.ip_network(p["Subnet"])
assert subnet.prefixlen == 29 and subnet.subnet_of(ipaddress.ip_network(sys.argv[1])), n
assert p["Gateway"] == str(subnet.network_address + 1), n
assert n["Options"]["com.docker.network.bridge.name"] == f"sp-eg-{int(subnet.network_address):08x}", n
assert n["Driver"] == "bridge" and not n["EnableIPv6"] and n["Internal"] == (sys.argv[2] == "true"), n
' "$subnet" "$expected_internal"
}
guest() {
  api --json "$(jq -nc --arg cmd "$2" '{cmd:$cmd,timeout_ms:12000}')" \
    "$api_url/v1/sandboxes/$1/exec" | jq -e '.result | select(.ok)'
}
listen_in_box() {
  api --json '{"cmd":"mkdir -p /tmp/www; printf preview > /tmp/www/index.html; exec python3 -m http.server 8080 --directory /tmp/www"}' \
    "$api_url/v1/sandboxes/$1/processes" | jq -e '.handle != null' >/dev/null
  for _ in {1..20}; do
    if guest "$1" 'curl -qfsS http://127.0.0.1:8080/' | jq -e '.stdout=="preview"' >/dev/null; then return; fi
    sleep .25
  done
  return 1
}
probe() {
  local box=$1 expected=$2 label=$3 url=$4 result code
  result=$(guest "$box" "curl -qfsS --noproxy '*' --connect-timeout 2 --max-time 6 '$url'")
  code=$(jq -er .exit_code <<<"$result")
  case "$expected:$code" in
    allowed:0|blocked:7|blocked:28) echo "$expected | $label" ;;
    *) echo "::error::$label expected $expected, curl returned $code"; jq -c . <<<"$result"; return 1 ;;
  esac
}
probe_ipv6() {
  local status=0
  docker exec sandport-ci-ipv6 curl -qfsS --noproxy '*' --interface 'host!fd96:247::2' \
    --connect-timeout 5 --max-time 6 --output /dev/null \
    'http://[fd96:247::1]:18081/' || status=$?
  case "$1:$status" in
    allowed:0|blocked:7|blocked:28) echo "$1 | host IPv6 listener" ;;
    *)
      echo "::error::host IPv6 listener expected $1, curl returned $status"
      docker inspect -f '{{.State.Pid}} {{json .NetworkSettings.Networks}}' sandport-ci-ipv6
      docker exec sandport-ci-ipv6 sh -c 'ip -6 addr; ip -6 route; ip -6 neigh'
      ip -6 addr show dev sp-eg-0af760f8
      ip -6 neigh show dev sp-eg-0af760f8
      curl -qgfsS --noproxy '*' -m 2 'http://[fd96:247::1]:18081/' || true
      return 1
      ;;
  esac
}
preview() {
  local token body
  token=$(api --json '{"port":8080}' "$api_url/v1/sandboxes/$1/expose" | jq -er .token)
  body=$(curl -qfsS --max-time 5 --header @- "$api_url/preview/$1/8080/" <<<"x-pt-preview-token: $token")
  [[ "$body" == preview ]]
  echo "allowed | private preview"
}
network_field() {
  docker inspect --type container -f "{{range .NetworkSettings.Networks}}{{.$2}}{{end}}" "sandport-$1"
}
apply_firewall() {
  sudo "$binary" firewall --apply --docker-subnet "$subnet" \
    --allow "$private:8081" --allow "$public_peer:8080" --allow "$metadata:8080"
}
snapshot_docker_rules() {
  sudo iptables-save | sed -E '/^#/d; s/ \[[0-9]+:[0-9]+\]$//'
  sudo ip6tables-save | sed -E '/^#/d; s/ \[[0-9]+:[0-9]+\]$//'
  sudo nft list tables | sed '/^table inet sandport_egress$/d' | sort
}
check_dns() {
  guest "$client" "nslookup -type=A example.com $dns_server" \
    | jq -e 'if .exit_code==0 then true else error(.stdout + .stderr) end' >/dev/null
  echo 'allowed | public DNS'
}
# A cold public resolver can take longer than the connection timeout that probe allows.
check_private_name() {
  guest "$client" "nslookup -type=A '$private_name' $dns_server" \
    | jq -e --arg ip "$private" 'if .exit_code==0 and (.stdout | contains($ip)) then true else error(.stdout + .stderr) end' >/dev/null
}
check_offline() {
  probe "$client" blocked 'public IPv4 HTTPS' 'https://1.1.1.1/'
  guest "$client" "timeout 6 nslookup example.com $dns_server" | jq -e '.exit_code!=0' >/dev/null
  echo 'blocked | external DNS on the internal bridge'
}
require_refusal() {
  local expected=$1
  shift
  local status=0
  timeout 45 "$binary" serve --backend "$backend" --listen 127.0.0.1:18787 --data "$root/data" --image "$image" \
    --docker-subnet "$subnet" --require-egress-filter "$@" >"$root/server-refusal.log" 2>&1 || status=$?
  [[ "$status" == 1 ]]
  grep -F "$expected" "$root/server-refusal.log"
}

if [[ "$backend" != docker ]]; then
  docker pull "$(grep -om1 'moby/buildkit:[^"]*' src/config.rs)"
fi
docker build -t "$image" - <<'DOCKERFILE'
FROM alpine:3.22
RUN apk add --no-cache ca-certificates curl iproute2 python3
DOCKERFILE
printf fixture > "$root/index.html"
python3 -m http.server 18080 --bind 0.0.0.0 --directory "$root" >"$root/host.log" 2>&1 &
python3 -m http.server 18081 --bind :: --directory "$root" >"$root/host6.log" 2>&1 &
sudo ip netns add "$peer_ns"
sudo ip link add sp-ci-host type veth peer name eth0 netns "$peer_ns"
sudo ip addr add 198.19.64.1/24 dev sp-ci-host
sudo ip link set sp-ci-host up
sudo ip netns exec "$peer_ns" ip link set lo up
sudo ip netns exec "$peer_ns" ip addr add 198.19.64.2/24 dev eth0
sudo ip netns exec "$peer_ns" ip link set eth0 up
sudo ip netns exec "$peer_ns" ip route add default via 198.19.64.1
sudo ip route add table 247 198.19.64.0/24 dev sp-ci-host
for address in "$private" "$metadata" "$public_peer"; do
  sudo ip netns exec "$peer_ns" ip addr add "$address/32" dev lo
  sudo ip route add table 247 "$address/32" via 198.19.64.2 dev sp-ci-host
done
sudo ip rule add from "$subnet" lookup 247 priority 10247
sudo ip route add "$private/32" via 198.19.64.2 dev sp-ci-host
sudo ip netns exec "$peer_ns" dnsmasq --keep-in-foreground --no-resolv --bind-interfaces \
  --listen-address="$private" --address="/$internal_name/$private" >"$root/dns.log" 2>&1 &
for port in 8080 8081; do
  sudo ip netns exec "$peer_ns" python3 -m http.server "$port" --directory "$root" >"$root/peer-$port.log" 2>&1 &
done
sudo ip addr add "$public_host/32" dev lo

create_targets() {
  create_box
  client=$box
  create_box
  peer=$box
  listen_in_box "$peer"
  gateway=$(docker network inspect -f '{{(index .IPAM.Config 0).Gateway}}' "sandport-$client")
  peer_ip=$(network_field "$peer" IPAddress)
}

assert_private_targets() {
  local expected=$1
  probe "$client" "$expected" 'host listener via gateway' "http://$gateway:18080/"
  probe "$client" "$expected" 'host listener via runner address' "http://$runner_ip:18080/"
  probe "$client" "$expected" 'Docker published port via host public IP' "http://$public_host:18082/"
  probe "$client" "$expected" 'host DNAT to an allowlisted address and port' "http://$public_host:18083/"
  probe "$client" "$expected" 'peer sandbox' "http://$peer_ip:8080/"
  probe "$client" "$expected" 'simulated metadata' "http://$metadata:8080/"
  probe "$client" "$expected" 'routed private endpoint at unlisted port' "http://$private:8080/"
}

# A build has no exec API. Its RUN step passes only if every target matches the expected reachability.
check_build() {
  local expected=$1 not='' grant key tpl state='' url run
  [[ "$backend" == docker ]] && return
  if [[ "$expected" == blocked ]]; then not='! '; fi
  mkdir -p "$root/context"
  run="wget -q -T 5 -O /dev/null https://example.com/"
  for url in "http://$runner_ip:18080/" "http://$public_host:18082/" "http://$peer_ip:8080/" \
    "http://$metadata:8080/" "http://$private:8080/"; do
    run+=" && ${not}wget -q -T 3 -O /dev/null $url"
  done
  printf 'FROM alpine:3.22\nRUN %s\n' "$run" >"$root/context/Dockerfile"
  tar -czf "$root/context.tgz" -C "$root/context" Dockerfile
  grant=$(api --json '{}' "$api_url/v1/templates/from-build/presign")
  curl -qfsS -T "$root/context.tgz" "$(jq -er .upload_url <<<"$grant")"
  key=$(jq -er .context_s3_key <<<"$grant")
  tpl=$(api --json "$(jq -nc --arg key "$key" '{name:"network",context_s3_key:$key}')" \
    "$api_url/v1/templates/from-build" | jq -er .id)
  for _ in {1..240}; do
    state=$(api "$api_url/v1/templates/$tpl" | jq -er .state)
    if [[ "$state" != building ]]; then break; fi
    sleep .5
  done
  if [[ "$state" != ready ]]; then
    echo "::error::Build network expected private targets $expected, template is $state"
    return 1
  fi
  api -X DELETE "$api_url/v1/templates/$tpl" >/dev/null
  echo "$expected | host, published port, peer, metadata and private targets from a build with public HTTPS"
}

delete_targets() {
  for box in "${boxes[@]}"; do api -X DELETE "$api_url/v1/sandboxes/$box" >/dev/null; done
  boxes=()
}

echo '=== Inherited and explicit private DNS ==='
dns_server=
if [[ "$backend" == docker ]]; then dns_server=127.0.0.11; fi
printf 'nameserver %s\nnameserver 1.1.1.1\n' "$private" >"$root/resolv.conf"
while IFS= read -r path; do
  [[ -f "$path" ]] || continue
  sudo mount --bind "$root/resolv.conf" "$path"
  resolver_mounts+=("$path")
done < <(readlink -f /etc/resolv.conf /run/systemd/resolve/resolv.conf | sort -u)
# Start Docker with the fixture's host resolver and no daemon-level DNS override.
daemon_config=/etc/docker/daemon.json
if sudo test -f "$daemon_config"; then
  sudo cat "$daemon_config" | jq 'del(.dns)' >"$root/daemon.json"
  sudo install -m 644 "$root/daemon.json" "$daemon_config"
fi
sudo systemctl restart docker
apply_firewall
start_server --require-egress-filter
create_box
guest "$box" "timeout 6 nslookup -type=A '$internal_name' $dns_server" \
  | jq -e --arg ip "$private" '.exit_code != 0 and (.stdout | contains($ip) | not)' >/dev/null
echo 'blocked | Inherited private DNS resolver on the guarded internal bridge'
delete_targets
stop_server
if [[ "$backend" != docker ]]; then sudo "$binary" firewall --remove --apply; fi

start_server --internet
create_box
if ! guest "$box" "nslookup -type=A '$internal_name' $dns_server" \
  | jq -e --arg ip "$private" 'if .exit_code==0 and (.stdout | contains($ip)) then true else error(.stdout + .stderr) end' >/dev/null; then
  guest "$box" 'cat /etc/resolv.conf'
  exit 1
fi
echo 'allowed | inherited private DNS resolver'
stop_server
for path in "${resolver_mounts[@]}"; do sudo umount "$path"; done
resolver_mounts=()

apply_firewall
require_refusal 'requires --sandbox-dns' --internet
require_refusal 'must be recreated with the configured --sandbox-dns' --internet "${public_dns[@]}"
start_server --internet "${public_dns[@]}"
delete_targets
stop_server

start_server --internet --sandbox-dns "$private" --require-egress-filter
create_box
guest "$box" "timeout 6 nslookup -type=A '$internal_name' $dns_server" \
  | jq -e '.exit_code!=0' >/dev/null
echo 'blocked | Explicit private DNS resolver on an unlisted port'
sudo "$binary" firewall --docker-subnet "$subnet" --allow "$private:53" --apply
guest "$box" "nslookup -type=A '$internal_name' $dns_server" \
  | jq -e --arg ip "$private" '.exit_code==0 and (.stdout | contains($ip))' >/dev/null
echo 'allowed | Explicit private DNS resolver on allowlisted port 53'
delete_targets
stop_server
sudo "$binary" firewall --remove --apply

echo '=== Probe policy and leftovers ==='
probe_failure='Host listener was reachable or the forward filter did not reply'
sudo nft -f - <<EOF
table inet sandport_ci_probe {
    chain input {
        type filter hook input priority -5;
        ip saddr $subnet drop
    }
    chain forward {
        type filter hook forward priority -5;
        ip saddr $subnet ip daddr 198.18.0.0/15 tcp dport 1-65535 reject with icmp type prot-unreachable
    }
}
EOF
require_refusal "$probe_failure" --internet "${public_dns[@]}"
sudo nft delete table inet sandport_ci_probe
echo 'refused | Generic firewall rejection'
sudo "$binary" firewall --docker-subnet 10.247.96.0/25 --apply
require_refusal "$probe_failure" --internet "${public_dns[@]}"
echo 'refused | Stale narrower firewall table'
apply_firewall
sudo ip route add unreachable 198.18.10.247/32
require_refusal 'Cannot route to egress probe target' --internet "${public_dns[@]}"
sudo ip route del unreachable 198.18.10.247/32
probe_hash=$(printf '%s' "$(realpath "$root/data")" | sha256sum | cut -c1-32)
probe_id=egress-probe-$probe_hash
probe_name=sandport-$probe_id
docker network create --label "sandport.id=$probe_id" --subnet 10.247.96.0/29 "$probe_name"
docker create --label "sandport.id=$probe_id" --name "$probe_name" --network "$probe_name" "$image"
start_server --internet "${public_dns[@]}" --require-egress-filter
if docker container inspect "$probe_name" >/dev/null 2>&1 ||
   docker network inspect "$probe_name" >/dev/null 2>&1; then
  echo '::error::The disposable probe left Docker resources behind'
  exit 1
fi
echo 'removed | Owned leftovers from a previous probe'
stop_server

if [[ "$backend" == docker ]]; then
  echo '=== Clean up an incompatible warm spare ==='
  SANDPORT_CI_SUBNET= start_server --warm-pool 1
  for _ in {1..100}; do
    if api "$api_url/v1/diagnostics" | jq -e '.warm_pool.ready == 1' >/dev/null; then break; fi
    sleep .2
  done
  api "$api_url/v1/diagnostics" | jq -e '.warm_pool.ready == 1' >/dev/null
  api "$api_url/v1/sandboxes" | jq -e 'length == 0' >/dev/null
  spare=$(docker ps --filter label=sandport.id --format '{{.Names}}')
  [[ "$spare" == sandport-sbx_* ]]
  docker network inspect "$spare" | jq -e '.[0].Options["com.docker.network.bridge.name"] == null' >/dev/null
  kill -KILL "$server"
  wait "$server" || [[ $? == 137 ]]
  server=
  start_server --require-egress-filter
  if docker container inspect "$spare" >/dev/null 2>&1 ||
     docker network inspect "$spare" >/dev/null 2>&1; then
    echo '::error::The incompatible warm spare survived guarded startup'
    exit 1
  fi
  echo 'removed | Incompatible warm spare before startup validation'
  stop_server
fi
sudo "$binary" firewall --remove --apply

docker run --name sandport-ci-published -d -p "$public_host:18082:80" "$image" \
  sh -c 'mkdir -p /tmp/www; echo fixture > /tmp/www/index.html; exec python3 -m http.server 80 --directory /tmp/www'
sudo iptables -w -t nat -I PREROUTING -d "$public_host" -p tcp --dport 18083 \
  -j DNAT --to-destination "$public_peer:8080"
# Make cross-bridge traffic reachable in the baseline despite Docker's bridge isolation.
sudo iptables -w -I FORWARD -s "$subnet" -d "$subnet" -j ACCEPT

echo '=== No filter, internet enabled ==='
require_refusal "$probe_failure" --internet "${public_dns[@]}"
start_server --internet "${public_dns[@]}" "${build_args[@]}"
create_targets
assert_private_targets allowed
check_build allowed
probe "$client" allowed 'routed private endpoint at the allowlisted port' "http://$private:8081/"
check_private_name
probe "$client" allowed 'public name resolving to the routed private endpoint' "http://$private_name:8080/"
check_dns
probe "$client" allowed 'public HTTPS' 'https://example.com/'
preview "$peer"
# Keep the distribution's table definitions and remove the global flush before any load.
flush_rule='^[[:space:]]*flush[[:space:]]+ruleset([[:space:];]|$)'
sudo cat /etc/nftables.conf >"$root/nftables-stock.conf"
grep -Eq "$flush_rule" "$root/nftables-stock.conf"
sed -E "/$flush_rule/d" "$root/nftables-stock.conf" >"$root/nftables.conf"
sudo nft -f "$root/nftables.conf"
snapshot_docker_rules >"$root/iptables-before"

echo '=== Filter installed, internet enabled ==='
sudo nft add table inet sandport_egress
if apply_firewall || sudo "$binary" firewall --remove --apply; then exit 1; fi
sudo nft list table inet sandport_egress
sudo nft delete table inet sandport_egress
echo 'unchanged | foreign table with the same name'
"$binary" firewall --help >/dev/null
"$binary" firewall --docker-subnet "$subnet" | sudo nft -c -f -
sudo "$binary" firewall --docker-subnet "$subnet" --apply
sudo nft list table inet sandport_egress
apply_firewall
apply_firewall
sudo "$binary" firewall --docker-subnet "$subnet" --allow "$private:8081" \
  --allow "$public_peer:8080" --allow "$metadata:8080" >"$root/sandport.nft"
cat >>"$root/nftables.conf" <<EOF
add table inet sandport_egress
delete table inet sandport_egress
include "$root/sandport.nft"
EOF
sudo nft -f "$root/nftables.conf"
sudo nft -f "$root/nftables.conf"
snapshot_docker_rules >"$root/iptables-reloaded"
diff -u "$root/iptables-before" "$root/iptables-reloaded"
echo 'unchanged | Docker firewall after reload of the edited stock nftables config'
assert_private_targets blocked
check_build blocked
probe "$client" allowed 'routed private endpoint at the allowlisted port' "http://$private:8081/"
probe "$client" allowed 'direct route to the public-address DNAT target' "http://$public_peer:8080/"
check_private_name
probe "$client" blocked 'public name resolving to the routed private endpoint' "http://$private_name:8080/"
check_dns
probe "$client" allowed 'public HTTPS' 'https://example.com/'
preview "$peer"

echo '=== Filter removed, internet enabled ==='
sudo "$binary" firewall --remove --apply
sudo "$binary" firewall --remove --apply
snapshot_docker_rules >"$root/iptables-after"
diff -u "$root/iptables-before" "$root/iptables-after"
echo 'unchanged | Docker firewall after removal'
assert_private_targets allowed
if [[ "$backend" != docker ]]; then
  guest "$client" "printf '# guest edit\n' >> /etc/resolv.conf" | jq -e '.exit_code==0' >/dev/null
fi
api -X POST "$api_url/v1/sandboxes/$peer/stop" | jq -e '.state=="stopped"' >/dev/null
stop_server
require_refusal "$probe_failure" --internet "${public_dns[@]}"
apply_firewall
start_server --internet "${public_dns[@]}" --require-egress-filter
echo 'passed | guarded startup with the filter and existing sandboxes'
if [[ "$backend" != docker ]]; then
  guest "$client" 'grep -Fx "# guest edit" /etc/resolv.conf' | jq -e '.exit_code==0' >/dev/null
  echo 'preserved | guest resolver edit after guarded restart'
fi
api -X POST "$api_url/v1/sandboxes/$peer/start" | jq -e '.state=="running"' >/dev/null
delete_targets
stop_server

echo '=== No filter, internet disabled ==='
sudo "$binary" firewall --remove --apply
require_refusal "$probe_failure"
start_server
create_targets
probe "$client" allowed 'host listener via internal bridge gateway' "http://$gateway:18080/"
check_offline
preview "$peer"
delete_targets
stop_server

echo '=== Filter installed, internet disabled ==='
apply_firewall
start_server --require-egress-filter
create_targets
assert_private_targets blocked
probe "$client" blocked 'routed private endpoint at the allowlisted port' "http://$private:8081/"
check_offline
preview "$peer"
delete_targets
stop_server
sudo "$binary" firewall --remove --apply

echo '=== Host IPv6 listener ==='
# Supply dual-stack networking before runtime boot. Sandport's own bridges disable IPv6.
docker network create --ipv6 --subnet 10.247.96.248/29 --subnet fd96:247::/64 \
  --opt com.docker.network.bridge.name=sp-eg-0af760f8 sandport-ci-ipv6
docker create --init --name sandport-ci-ipv6 --runtime "$runtime" --network sandport-ci-ipv6 \
  --ip6 fd96:247::2 "$image" sleep 3600
docker start sandport-ci-ipv6
if [[ "$backend" == kata ]]; then
  # Kata discovers Docker's interface after VM creation. Wait for a usable source address.
  docker exec sandport-ci-ipv6 sh -ec '
    for i in $(seq 1 50); do
      if ip -6 -o addr show dev eth0 scope global -tentative -dadfailed 2>/dev/null | grep -q "fd96:247::2/64"; then
        exit
      fi
      sleep .2
    done
    ip addr
    ip -6 route
    exit 1'
fi
probe_ipv6 allowed
apply_firewall
probe_ipv6 blocked

echo '=== Reserve capacity for a guarded restart ==='
subnet=10.247.96.224/28
apply_firewall
start_server --require-egress-filter
create_box
status=$(curl -qsS --max-time 25 -o "$root/capacity.json" -w '%{http_code}' \
  --header @- --json '{"ttl_seconds":600,"cpu":1,"ram_mb":256}' \
  "$api_url/v1/sandboxes" <<<"Authorization: Bearer $SANDPORT_KEY")
if [[ "$status" == 201 ]]; then boxes+=("$(jq -er .id "$root/capacity.json")"); fi
[[ "$status" == 503 ]]
jq -e '.code == "network_capacity"' "$root/capacity.json" >/dev/null
stop_server
start_server --require-egress-filter
guest "$box" 'true' | jq -e '.exit_code == 0' >/dev/null
delete_targets
stop_server
