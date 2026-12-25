#!/usr/bin/env bash
# End-to-end tests on Linux network namespaces: every way retail connects, falls
# back and recovers, on the double-NAT topology of lib-netns.sh.
#
# Usage: sudo scripts/netns-test.sh [BIN_DIR] [SCENARIO|all]
#   KEEP=1              leave namespaces and processes running afterwards
#   DEBUG=1             KEEP=1, and print what each node knows (endpoints,
#                       candidates, path) and its interesting log lines
#   CONNECT_TIMEOUT=5   seconds A gets to reach B (more for slow ways)
#   SOAK_SECONDS=240    length of the rekey scenario's transfer
#
# Scenarios (filters on both routers unless noted):
#   direct        plain home-router NAT                      -> direct path. Also:
#                 the local API refuses changes without its token, B's daemon
#                 stops on SIGTERM and the tunnel comes back after a restart,
#                 and the tunnel outlives the server going down while both
#                 nodes reconnect once it is back
#   udp-blocked   all outbound UDP dropped                   -> relay over TCP 443
#   symmetric     symmetric NAT (MASQUERADE --random-fully)  -> relay
#   tcp443-only   everything but TCP 443 dropped             -> relay over TCP 443
#   udp443-only   UDP dropped except to port 443             -> relay
#   ipv6          IPv4 symmetric NAT, IPv6 routed (no NAT)   -> direct over IPv6
#   recover       udp-blocked, then the block is lifted      -> relay, then direct
#   idle-relay    udp-blocked, then 40 s idle                -> still relay, no loss
#   relay-load    udp-blocked on a 10 Mbit/s link, a download -> relay, pings
#                 through it stay under 250 ms (no seconds of queue);
#                 LOAD_DEBUG=1 also shows the link's own ping and the queues
#   failover      direct, then UDP blocked mid-ping          -> relay, outage < 6 s
#   failover-a/-b as failover, but only router A (B) drops UDP, so one direction
#                 dies, then the cut is lifted               -> relay, then direct
#   control-drop  udp-blocked, TCP 443 silently dropped 30 s -> relay back < 20 s after
#   exit          A uses B as exit node to reach a web server A's router blocks,
#                 and the web server must see B's public address
#   exit-relay    the same with UDP blocked, so exit traffic goes through the relay
#   exit-userspace  exit, with B forwarding through its own network stack as on
#                 Windows Home (RETAIL_USERSPACE_NAT=1): no IP forwarding, no NAT rules;
#                 also UDP (with fragments), ping and a refused port
#   exit-offline  B (the exit) stops: A's internet is blocked (fail closed) while
#                 its control connection stays up, and `--exit-node none` restores it
#   host-nat      B hosts the network behind its router, which runs miniupnpd:
#                 ports open automatically and A joins from outside by invite.
#                 Stopping the server drops A, starting it again brings A back
#                 It also checks B's web admin page: closed to A until B allows A,
#                 then A makes a named invite and downloads a client carrying it
#   host-upnp     host-nat with NAT-PMP off on the router (UPnP IGD only)
#   reality       UDP blocked and every TLS handshake not naming the allowed
#                 website dropped: devices join and relay through REALITY, and a
#                 probe naming that website gets the real website
#   proxy         nothing leaves but through an HTTP proxy with a password on
#                 each router: A has it set with `retail set --proxy`, B finds
#                 it in HTTPS_PROXY                          -> relay via the proxy
#   inspect       the proxy decrypts TLS, refuses self-signed servers and
#                 strips WebSocket upgrades                  -> relay over HTTP polling
#   cdn           only a CDN edge (own certificate, forwards to the server) is
#                 reachable, by name                         -> relay over a tunnel
#                 through the CDN
#   nat64         hosts are IPv6-only behind NAT64/DNS64 and native IPv6 to the
#                 server is cut                              -> connected through NAT64
#   helper        B hosts the network behind a router that opens nothing; a
#                 helper node on the internet makes it reachable, and A joins
#                 through it
#   magicdns      A looks up B by name at 100.100.100.100: the name answers
#                 with B's address, an unknown one with NXDOMAIN, and B's
#                 address back to its name
#   mesh-cidr     the server renumbers an existing network; the same devices
#                 reconnect with DNS and Exit Node on the new range
#   acl           B is tagged `web` and only TCP 5201 to `tag:web` is allowed:
#                 A reaches B's port but cannot ping it, B cannot start
#                 anything towards A, with no rules they no longer see each
#                 other, and turning the rules off restores everything
#   helper-device B hosts behind a router that opens nothing (as behind
#                 CGNAT); C, a member on a public address, becomes its helper
#                 node, and A on another network joins through C
#   peer-relay    UDP between A's and B's routers dropped (both reach the
#                 internet); C, a member on a public address, relays for
#                 others                                     -> relay through C,
#                 then direct once the block is lifted
#   mesh-fallback B hosts behind a router that opens ports (as host-nat); then
#                 every TCP way in is cut (as when an internet tunnel's address
#                 changes) while their WireGuard path stays: A finds the server
#                 again at B's mesh address, through that path
#   subnet        B routes its LAN (192.168.2.0/24) for the others: not before
#                 the server approves it, then A reaches B's router (no retail
#                 on it), which sees B's LAN address; B keeps its own LAN off
#                 the tunnel; access rules that limit A stop it; it still
#                 works with B as A's exit node too; and stopping it removes A's route
#   expire        device keys last 4 "days" of 1 s each: A and B are cut off
#                 when they expire and back when renewed; with removal of
#                 inactive devices on, B goes once stopped; removing A with
#                 its invite keeps it from joining again
#   restore       the server is backed up, dies, and is restored on another
#                 machine at another address (a wrong passphrase is refused):
#                 A and B join it with a new invite and keep their addresses
#   ssh           B runs as its systemd unit, with all that this forbids it:
#                 A may not open a terminal on B before B turns this on and
#                 allows A, once or always; then commands run as the account, exit codes and
#                 1 MB come through, a blocked A is cut off at once, and
#                 killing the daemon leaves nothing running. Needs systemd,
#                 sshd and an account: SSH_ACCOUNT, or who ran sudo
#   server-cli    the server set up with the CLI only, as on a VPS:
#                 `retaild install --server` copies the programs, starts the
#                 daemon and a server that does not join, and prints an
#                 invite; A and B join with it
#   switch        a second server in its own namespace: A and B join it with
#                 an invite, then switch back to the first without one and get
#                 their old addresses back; a forgotten server leaves the list
#   install       a client package from the server's web admin page installs
#                 under a temporary prefix and joins; after the invite gets a
#                 new code the old package is refused and the member stays
#   update        retaild updates itself from a release mirror: it finds the
#                 newer version, checks the files against SHA256SUMS, replaces
#                 the programs and exits for a restart; a tampered file is refused
#   rekey         (not in `all`) a long transfer across WireGuard's rekey points
#                 (new handshake after ~120 s, old keys dropped after ~180 s),
#                 sampling throughput, handshake age and peak memory
#
# Each scenario passes if A reaches B within CONNECT_TIMEOUT, the reported path
# matches the expectation, a short iperf3 runs, idle RSS stays below 20 MiB
# and peak RSS below 20 MiB (the user's budget). Except in host-* and helper,
# the server is a retaild hosting the network in the root namespace (HTTPS
# with its own certificate), and nodes join with an invite code.
set -u

BIN="$(cd "${1:-target/release}" && pwd)"
SCRIPTS="$(cd "$(dirname "$0")" && pwd)"
WHICH="${2:-all}"
WORK=/tmp/retail-netns
[ "${DEBUG:-0}" = 1 ] && KEEP=1
SOAK_SECONDS="${SOAK_SECONDS:-240}"
CONNECT_TIMEOUT="${CONNECT_TIMEOUT:-5}"
IDLE_LIMIT_KB=$((20 * 1024))
PEAK_LIMIT_KB=$((20 * 1024))
. "$SCRIPTS/lib-netns.sh"

cleanup() {
    pkill -x miniupnpd 2>/dev/null || true
    pkill -f "s_server -accept 203.0.113.81:8443" 2>/dev/null || true
    pkill -x tinyproxy 2>/dev/null || true
    pkill -x tayga 2>/dev/null || true
    pkill -f "scripts/netns/" 2>/dev/null || true
    pkill -f "http.server 8080 --bind 203.0.113.80" 2>/dev/null || true
    pkill -f "$WORK/" 2>/dev/null || true
    if [ -e "$SSH_UNIT" ]; then
        systemctl stop retaild-netns 'retail-ssh-*' 2>/dev/null
        rm -rf "$SSH_UNIT" /var/lib/retail-netns
        systemctl daemon-reload
    fi
    server_kill 2>/dev/null || true
    ip link del web0 2>/dev/null || true
    ip link del web1 2>/dev/null || true
    ip link del web2 2>/dev/null || true
    rm -rf /etc/netns/hA /etc/netns/hB
    for ns in hC hD s2; do ip netns del "$ns" 2>/dev/null || true; done
    ip link del vS2 2>/dev/null || true
    iptables -D FORWARD -i vS2 -j ACCEPT 2>/dev/null || true
    iptables -D FORWARD -o vS2 -j ACCEPT 2>/dev/null || true
    ip link del vC 2>/dev/null || true
    ip link del vD 2>/dev/null || true
    iptables -D FORWARD -i vC -j ACCEPT 2>/dev/null || true
    iptables -D FORWARD -i vD -j ACCEPT 2>/dev/null || true
    teardown
}

SSH_UNIT=/run/systemd/system/retaild-netns.service

# B as the packaged unit, in its own namespace. Its programs and state are in
# one folder, since the unit sees neither /home nor /tmp.
start_unit() {
    local dir=/var/lib/retail-netns
    install -D "$BIN/retaild" "$dir/retaild"
    sed -E "s#^ExecStart=.*#ExecStart=$dir/retaild --state-dir $dir/state#; s#^StateDirectory=.*#StateDirectory=retail-netns#" \
        "$SCRIPTS/../packaging/systemd/retaild.service" >"$SSH_UNIT"
    sed -i "/^\\[Service\\]/a NetworkNamespacePath=/run/netns/hB\\nEnvironment=RETAIL_API_TOKEN_FILE=$UNIT_TOKEN RUST_LOG=retaild=debug" "$SSH_UNIT"
    systemctl daemon-reload
    systemctl start retaild-netns
    for _ in $(seq 50); do cli B status >/dev/null 2>&1 && break; sleep 0.1; done
    NODE_PID=$(systemctl show -p MainPID --value retaild-netns)
}

ssh_checks() {
    local ok=1 acct=${SSH_ACCOUNT:-${SUDO_USER:-}} out rc p n
    [ -n "$acct" ] || { echo "  set SSH_ACCOUNT to an account of this computer"; return 1; }
    say() { if [ "$1" = 1 ]; then echo "  $2"; else echo "  WRONG: $2"; ok=0; fi; }
    term() { timeout 40 ip netns exec hA env HOME="$WORK/homeA" RETAIL_API_TOKEN_FILE="$WORK/A.token" "$BIN/retail" ssh b -- "$@" </dev/null; }
    units() { systemctl list-units --no-legend --plain 'retail-ssh-*' | wc -l; }
    mkdir -p "$WORK/homeA"
    term true >"$WORK/ssh1" 2>&1; rc=$?
    say $((rc != 0)) "refused while B receives none: $(tail -1 "$WORK/ssh1")"
    cli B ssh-access on --account "$acct" >"$WORK/ssh2" 2>&1
    say $(($? == 0)) "turned on: $(head -1 "$WORK/ssh2")"
    # A container that shares the network is root too, but has no token
    n=$(nsx hB curl -s -m 5 -o /dev/null -w '%{http_code}' -X POST -H 'X-Retail-Local: 1' \
        -H 'Content-Type: application/json' -d '{"always_own":true}' http://127.0.0.1:41112/ssh/access)
    say $((n == 403)) "without the token, root is refused too: HTTP $n"
    term id -un >"$WORK/ssh3" 2>"$WORK/ssh3e" &
    p=$!
    for _ in $(seq 100); do cli B ssh-access | grep -q '^Asking now: a' && break; sleep 0.1; done
    sleep 1
    [ ! -s "$WORK/ssh3" ]; say $(($? == 0)) "nothing runs before B allows it"
    # A shows it, too, and B lets nobody in without it
    n=$(sed -n 's/.*same code: //p' "$WORK/ssh3e")
    cli B ssh-access allow a </dev/null >/dev/null 2>&1
    say $(($? != 0)) "not allowed without the code"
    cli B ssh-access allow a 0000000 </dev/null >/dev/null 2>&1
    say $(($? != 0)) "nor with another"
    cli B ssh-access allow a "$n" >/dev/null
    say $(($? == 0)) "allowed with the code A shows: $n"
    wait $p; rc=$?
    out=$(cat "$WORK/ssh3")
    say $((rc == 0)) "allowed: exit $rc"
    [ "$out" = "$acct" ]; say $(($? == 0)) "runs as '$out'"
    [ "$rc" = 0 ] || { cat "$WORK/ssh3e"; journalctl -u retaild-netns -n 40 --no-pager; return 1; }
    # That was for one time; the next one is asked about, too
    term true >"$WORK/ssh5" 2>&1 & p=$!
    rc=1
    for _ in $(seq 100); do cli B ssh-access | grep -q '^Asking now: a' && { rc=0; break; }; sleep 0.1; done
    say $((rc == 0)) "the next terminal is asked about again"
    cli B ssh-access allow a --always >/dev/null
    wait $p; rc=$?
    say $((rc == 0)) "always allowed: exit $rc"
    term sh -c "'exit 7'"; rc=$?
    say $((rc == 7)) "exit code $rc"
    n=$(term head -c 1000000 /dev/zero | wc -c)
    say $((n == 1000000)) "$n bytes of 1000000 came through"
    # As root there it can be in a session of its own, outside that unit, and
    # an installer still has to know what it runs in
    if term sudo -n true 2>/dev/null; then
        n=$(term sudo -n -i cat /proc/self/cgroup | tail -1)
        out=$(term sudo -n -i "$BIN/retaild" service terminal)
        case $out in *'goes through retail'*) rc=1 ;; *) rc=0 ;; esac
        say $rc "root in a terminal knows that it is one: $n"
    else
        echo "  ($acct needs a password for sudo: root in a terminal is not tried)"
    fi
    out=$("$BIN/retaild" service terminal)
    [ -z "$out" ]; say $(($? == 0)) "and elsewhere that it is none"
    term sleep 1000 >/dev/null 2>&1 & p=$!
    for _ in $(seq 50); do [ "$(units)" = 1 ] && break; sleep 0.1; done
    say $(($(units) == 1)) "a terminal is a unit of its own"
    cli B ssh-access block a >/dev/null
    for _ in $(seq 50); do [ "$(units)" = 0 ] && break; sleep 0.1; done
    say $(($(units) == 0)) "blocking A ends it"
    wait $p
    term true >"$WORK/ssh4" 2>&1; rc=$?
    say $((rc != 0)) "and A stays out: $(tail -1 "$WORK/ssh4")"
    cli B ssh-access allow a --always >/dev/null
    term sleep 1000 >/dev/null 2>&1 & p=$!
    for _ in $(seq 50); do [ "$(units)" = 1 ] && break; sleep 0.1; done
    systemctl kill -s KILL retaild-netns
    # Counted before A gives up, which would end the terminal as well
    for _ in $(seq 100); do [ "$(units)" = 0 ] && cli B status >/dev/null 2>&1 && break; sleep 0.1; done
    say $(($(units) == 0)) "nothing is left once the daemon was killed and is back"
    wait $p
    n=$(ls /run/retail-ssh 2>/dev/null | wc -l)
    say $((n == 0)) "$n folders left in /run/retail-ssh"
    [ $ok = 1 ]
}

# Outbound filters on both routers (LAN -> WAN), inserted ahead of everything
block() {  # scenario
    for s in A B; do
        case $1 in
            udp-blocked | recover | idle-relay | relay-load | control-drop | exit-relay | reality)
                nsx "r$s" iptables -I FORWARD 1 -i "lan$s" -p udp -j DROP
                nsx "r$s" ip6tables -I FORWARD 1 -i "lan$s" -p udp -j DROP ;;
            tcp443-only)
                for t in iptables ip6tables; do
                    nsx "r$s" $t -I FORWARD 1 -i "lan$s" -j DROP
                    nsx "r$s" $t -I FORWARD 1 -i "lan$s" -p tcp --dport 443 -j ACCEPT
                done ;;
            udp443-only)
                for t in iptables ip6tables; do
                    nsx "r$s" $t -I FORWARD 1 -i "lan$s" -p udp -j DROP
                    nsx "r$s" $t -I FORWARD 1 -i "lan$s" -p udp --dport 443 -j ACCEPT
                done ;;
            proxy | inspect)
                nsx "r$s" iptables -I FORWARD 1 -i "lan$s" -j DROP
                nsx "r$s" ip6tables -I FORWARD 1 -i "lan$s" -j DROP ;;
            cdn)
                # Only the edge's port: its address also belongs to the server here
                nsx "r$s" iptables -I FORWARD 1 -i "lan$s" -j DROP
                nsx "r$s" iptables -I FORWARD 1 -i "lan$s" -d 203.0.113.82 -p tcp --dport 8443 -j ACCEPT
                nsx "r$s" ip6tables -I FORWARD 1 -i "lan$s" -j DROP ;;
            peer-relay)
                local other=198.51.101.2; [ "$s" = B ] && other=198.51.100.2
                nsx "r$s" iptables -I FORWARD 1 -i "lan$s" -d "$other" -p udp -j DROP ;;
            nat64)
                # Native IPv6 to the server is cut; only NAT64 leads out
                nsx "r$s" ip6tables -I FORWARD 1 -i "lan$s" ! -d 2001:db8:64::/96 -j DROP ;;
        esac
    done
}

unblock_udp() {
    for s in A B; do
        nsx "r$s" iptables -D FORWARD -i "lan$s" -p udp -j DROP
        nsx "r$s" ip6tables -D FORWARD -i "lan$s" -p udp -j DROP
    done
}

path_of() {  # site -> "direct <addr>" | "relay <...>" | "none"
    cli "$1" status --json 2>/dev/null | jq -r '
        .peers[0] as $p | if $p == null then "none"
        elif ($p.path // null) != null then $p.path
        elif $p.endpoint != null then "direct \($p.endpoint)"
        else "none" end'
}

reason_of() {  # site -> why its first peer takes that path
    cli "$1" status --json 2>/dev/null | jq -r '.peers[0].path_reason // "none"'
}

usage_of() {  # site -> its total traffic, sent/received bytes
    cli "$1" status --json 2>/dev/null | jq -r '.usage_total | "\(.tx_bytes)/\(.rx_bytes)"'
}

wait_ping() {  # target timeout_s -> seconds taken, or fails
    local t0 deadline
    t0=$(date +%s.%N)
    deadline=$(( $(date +%s) + $2 ))
    while [ "$(date +%s)" -lt "$deadline" ]; do
        if nsx hA ping -c1 -W0.3 "$1" >/dev/null 2>&1; then
            awk -v a="$t0" -v b="$(date +%s.%N)" 'BEGIN { printf "%.2f", b - a }'
            return 0
        fi
        sleep 0.1
    done
    return 1
}

# A web server on the "internet" (root namespace) that A's router blocks, so A
# can only reach it through the exit node. It logs client addresses
start_web() {
    ip link add web0 type dummy
    ip addr add 203.0.113.80/32 dev web0
    ip link set web0 up
    nsx rA iptables -I FORWARD 1 -d 203.0.113.80 -j DROP
    python3 -m http.server 8080 --bind 203.0.113.80 --directory "$WORK" >"$WORK/web.log" 2>&1 &
    for _ in $(seq 50); do curl -s -o /dev/null "http://203.0.113.80:8080/" && break; sleep 0.1; done
}

# B forwards through its own stack: the kernel neither forwards nor NATs
# A's link to the internet at 10 Mbit/s both ways, as a slow mobile network;
# B sends to A through the relay as fast as it can while A pings B
relay_load_checks() {  # ip_b
    local ip_b=$1 ok=1
    tc qdisc add dev inetA root tbf rate 10mbit burst 32kbit latency 50ms
    nsx rA tc qdisc add dev wanA root tbf rate 10mbit burst 32kbit latency 50ms
    nsx hB iperf3 -s -D -B "$ip_b" >/dev/null; sleep 0.3
    nsx hA timeout 30 iperf3 -c "$ip_b" -R -t 12 -J >"$WORK/load.json" 2>/dev/null &
    local load=$!
    sleep 3
    if [ "${LOAD_DEBUG:-0}" = 1 ]; then
        local gw
        gw=$(ip -4 -o addr show inetA | awk '{print $4}' | cut -d/ -f1)
        nsx hA ping -c 40 -i 0.2 -W 5 "$gw" >"$WORK/link-ping" 2>&1 &
        ( sleep 4
          { tc -s qdisc show dev inetA; nsx rA tc -s qdisc show dev wanA
            for n in "" $(ip netns list | awk '{print $1}'); do
                echo "## ns ${n:-root}"; ${n:+ip netns exec "$n"} ss -tinH state established
            done; } >"$WORK/load-debug" 2>&1 ) &
    fi
    nsx hA ping -c 40 -i 0.2 -W 5 "$ip_b" >"$WORK/load-ping" 2>&1
    [ "${LOAD_DEBUG:-0}" = 1 ] && sleep 1 && tail -n 1 "$WORK/link-ping" | sed 's/^/  link only: /' && sed 's/^/    /' "$WORK/load-debug"
    wait "$load"
    pkill -x iperf3 || true
    tc qdisc del dev inetA root 2>/dev/null
    nsx rA tc qdisc del dev wanA root 2>/dev/null
    local bw stats max avg
    bw=$(jq -r '.end.sum_received.bits_per_second / 1e6 | floor' "$WORK/load.json" 2>/dev/null)
    stats=$(awk -F'[/ ]' '/^rtt/ {print $8, $9}' "$WORK/load-ping")
    read -r avg max <<<"$stats"
    echo "  B->A through the relay at 10 Mbit/s: ${bw:-failed} Mbit/s; pings meanwhile avg ${avg:-?} ms, max ${max:-?} ms, $(grep -o '[0-9]*% packet loss' "$WORK/load-ping")"
    [ "${bw:-0}" -ge 4 ] || { echo "  the download was too slow"; ok=0; }
    awk -v m="${max:-99999}" 'BEGIN{exit !(m < 250)}' || { echo "  pings waited behind the download"; ok=0; }
    [ "$ok" = 1 ]
}

userspace_checks() {
    local ok=1
    grep -q "through this device's own network stack" "$WORK/nodeB.log" || { echo "  B did not forward through its own stack"; ok=0; }
    [ "$(nsx hB sysctl -n net.ipv4.ip_forward)" = 0 ] || { echo "  B turned IP forwarding on"; ok=0; }
    nsx hB iptables -t nat -L RETAIL-NAT >/dev/null 2>&1 && { echo "  B has NAT rules"; ok=0; }
    # A closed port answers at once, as it would without B in between
    local rc=0
    nsx hA curl -s -m 5 -o /dev/null "http://203.0.113.80:9/" || rc=$?
    [ "$rc" = 7 ] && echo "  closed port refused through the exit" || { echo "  closed port: curl exit $rc, expected 7 (refused)"; ok=0; }
    # UDP both ways, a reply bigger than the tunnel's MTU too
    python3 - >"$WORK/udp-echo.log" 2>&1 <<'PY' &
import socket
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.bind(("203.0.113.80", 5353))
while True:
    data, addr = s.recvfrom(65535)
    s.sendto(data * (3000 // len(data) + 1) if data.startswith(b"big") else data, addr)
PY
    local echo_pid=$!
    sleep 0.3
    local udp
    udp=$(nsx hA python3 - <<'PY'
import socket
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.settimeout(3)
out = []
for msg in (b"small", b"big!"):
    try:
        s.sendto(msg, ("203.0.113.80", 5353))
        out.append(str(len(s.recvfrom(65535)[0])))
    except OSError as e:
        out.append("none")
print(" ".join(out))
PY
)
    kill "$echo_pid" 2>/dev/null
    echo "  UDP through the exit: reply sizes $udp"
    set -- $udp
    [ "$1" = 5 ] && [ "${2:-none}" != none ] && [ "${2:-0}" -gt 1280 ] || { echo "  UDP through the exit failed"; ok=0; }
    if nsx hA ping -c1 -W3 203.0.113.80 >/dev/null; then echo "  ping through the exit answered"; else echo "  ping through the exit unanswered"; ok=0; fi
    # Each open connection costs B its splice buffers
    python3 - >"$WORK/hold.log" 2>&1 <<'PY' &
import socket, threading
s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("203.0.113.80", 7070))
s.listen(512)
held = []
while True:
    c, _ = s.accept()
    c.sendall(b"x")
    held.append(c)
PY
    local hold_pid=$!
    sleep 0.3
    nsx hA python3 - >"$WORK/held" <<'PY' &
import socket, time
cs = []
for _ in range(200):
    try:
        c = socket.create_connection(("203.0.113.80", 7070), timeout=5)
        if c.recv(1) == b"x":
            cs.append(c)
    except OSError:
        pass
print(len(cs), flush=True)
time.sleep(4)
PY
    local client=$!
    sleep 2.5
    local held rss
    held=$(cat "$WORK/held")
    rss=$(awk '/^VmRSS/ {print $2}' "/proc/${pid[B]}/status")
    wait "$client"
    kill "$hold_pid" 2>/dev/null
    printf "  %s connections open through the exit, B RSS %.1f MiB
" "${held:-0}" "$(awk -v k="${rss:-0}" 'BEGIN{print k/1024}')"
    [ "${held:-0}" = 200 ] || { echo "  not every connection opened"; ok=0; }
    [ "${rss:-0}" -le "$PEAK_LIMIT_KB" ] || { echo "  B above 20 MiB with them open"; ok=0; }
    [ "$ok" = 1 ]
}

exit_checks() {  # scenario ip_b
    local sc=$1 ip_b=$2 ok=1
    start_web
    nsx hA curl -s -m 2 -o /dev/null "http://203.0.113.80:8080/" && { echo "  web server reachable without an exit node (harness error)"; return 1; }
    cli B set --advertise-exit-node >/dev/null || { echo "  advertising B as exit node failed"; return 1; }
    for _ in $(seq 50); do
        [ "$(cli A status --json | jq -r '.peers[0].exit_node')" = true ] && break; sleep 0.1
    done
    if ! cli A set --exit-node b >"$WORK/set.txt" 2>&1; then
        echo "  selecting the exit node failed: $(tail -1 "$WORK/set.txt")"; return 1
    fi
    sleep 1
    if nsx hA curl -s -m 5 -o /dev/null "http://203.0.113.80:8080/"; then
        local seen
        seen=$(grep -aoE '^[0-9]+(\.[0-9]+){3} - -' "$WORK/web.log" | tail -1 | cut -d' ' -f1)
        echo "  web server reached through the exit node; it saw $seen"
        [ "$seen" = 198.51.101.2 ] || { echo "  expected B's public address 198.51.101.2"; ok=0; }
    else
        echo "  web server NOT reachable through the exit node"; ok=0
    fi
    # The daemon's own connections bypass the exit routes (no loop)
    sleep 2
    [ "$(cli A status --json | jq -r .control_connected)" = true ] || { echo "  A lost its control connection"; ok=0; }
    echo "  A's path to B: $(path_of A)"
    iperf3 -s -D -B 203.0.113.80 >/dev/null; sleep 0.3
    local bw
    bw=$(nsx hA iperf3 -c 203.0.113.80 -t 4 -J 2>/dev/null | jq -r '.end.sum_received.bits_per_second / 1e6 | floor' 2>/dev/null)
    echo "  iperf3 A->internet via exit: ${bw:-failed} Mbit/s"
    local down
    down=$(nsx hA iperf3 -c 203.0.113.80 -R -t 4 -J 2>/dev/null | jq -r '.end.sum_received.bits_per_second / 1e6 | floor' 2>/dev/null)
    echo "  iperf3 internet->A via exit: ${down:-failed} Mbit/s"
    pkill -x iperf3 || true
    [ -n "$bw" ] && [ "$bw" != null ] || ok=0

    if [ "$sc" = exit-userspace ]; then
        userspace_checks || ok=0
    fi
    if [ "$sc" = exit-offline ]; then
        # 198.51.101.1 is reachable from A now, and with the exit gone it must not be
        nsx hA ping -c1 -W1 198.51.101.1 >/dev/null || { echo "  harness: 198.51.101.1 unreachable via exit"; }
        pkill -f "$BIN/retaild --state-dir $WORK/B"
        sleep 3
        if nsx hA ping -c2 -W1 -q 198.51.101.1 >/dev/null 2>&1; then
            echo "  internet still reachable with the exit node offline (leak)"; ok=0
        else
            echo "  exit node offline: internet blocked (fail closed)"
        fi
        sleep 12
        [ "$(cli A status --json | jq -r .control_connected)" = true ] || { echo "  A lost its control connection while the exit was offline"; ok=0; }
        cli A set --exit-node none >/dev/null || { echo "  clearing the exit node failed"; ok=0; }
        if nsx hA ping -c2 -W1 -q 198.51.101.1 >/dev/null 2>&1; then
            echo "  exit node cleared: direct internet access restored"
        else
            echo "  internet NOT restored after clearing the exit node"; ok=0
        fi
        if nsx hA ip rule | grep -Eq '^(5210|5230|5330):'; then
            echo "  exit rules left behind"; ok=0
        fi
    fi
    [ "$ok" = 1 ]
}

# A UPnP/NAT-PMP router: miniupnpd on site's router, with its iptables chains
# ahead of the home-router firewall
start_upnp_router() {  # site
    local s=$1
    # miniupnpd edits legacy iptables (libiptc). The rest of the harness uses
    # the nft backend, which lets forwarded (DNAT) traffic through
    local ipt=iptables-legacy
    nsx "r$s" $ipt -t nat -N MINIUPNPD
    nsx "r$s" $ipt -t nat -I PREROUTING 1 -i "wan$s" -j MINIUPNPD
    nsx "r$s" $ipt -t nat -N MINIUPNPD-POSTROUTING
    nsx "r$s" $ipt -t nat -I POSTROUTING 1 -o "wan$s" -j MINIUPNPD-POSTROUTING
    nsx "r$s" $ipt -N MINIUPNPD
    nsx "r$s" $ipt -I FORWARD 1 -i "wan$s" ! -o "wan$s" -j MINIUPNPD
    nsx "r$s" iptables -I FORWARD 1 -i "wan$s" -m conntrack --ctstate DNAT -j ACCEPT
    cat >"$WORK/miniupnpd.conf" <<EOF
ext_ifname=wan$s
listening_ip=lan$s
port=5000
enable_natpmp=${NATPMP:-yes}
enable_upnp=yes
secure_mode=yes
system_uptime=yes
allow 1024-65535 0.0.0.0/0 1024-65535
allow 443 0.0.0.0/0 443
deny 0-65535 0.0.0.0/0 0-65535
EOF
    ip netns exec "r$s" miniupnpd -f "$WORK/miniupnpd.conf" -d >"$WORK/upnp.log" 2>&1 &
    sleep 0.5
}

# The allowed website, on the "internet", and a DPI box on each router that
# drops TLS handshakes naming anything else
start_camouflage() {
    ip link add web1 type dummy
    ip addr add 203.0.113.81/32 dev web1
    ip link set web1 up
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 \
        -subj /CN=www.camouflage.test -keyout "$WORK/site.key" -out "$WORK/site.pem" 2>/dev/null
    openssl s_server -accept 203.0.113.81:8443 -cert "$WORK/site.pem" -key "$WORK/site.key" -www -quiet >/dev/null 2>&1 &
    for s in A B; do
        nsx "r$s" iptables -t mangle -A FORWARD -i "lan$s" -p tcp --dport 443 \
            -m string --algo bm --string www.camouflage.test -j CONNMARK --set-mark 7
        nsx "r$s" iptables -I FORWARD 1 -i "lan$s" -p tcp --dport 443 -m connmark ! --mark 7 \
            -m string --algo bm --hex-string "|160301|" -j DROP
    done
    sleep 0.3
}

# An HTTP proxy with a password on each router's LAN address
start_proxies() {
    for s in A B; do
        local lan=192.168.1; [ "$s" = B ] && lan=192.168.2
        touch "$WORK/tinyproxy-$s.log" && chmod 666 "$WORK/tinyproxy-$s.log"
        cat >"$WORK/tinyproxy-$s.conf" <<EOF
Port 3128
Listen $lan.1
Timeout 600
Allow $lan.0/24
BasicAuth u p4ss
LogFile "$WORK/tinyproxy-$s.log"
LogLevel Info
MaxClients 100
EOF
        ip netns exec "r$s" tinyproxy -d -c "$WORK/tinyproxy-$s.conf" >/dev/null 2>&1 &
    done
    sleep 0.5
}

# A TLS-inspecting proxy on each router's LAN address
start_inspecting_proxies() {
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 \
        -subj /CN=inspector -keyout "$WORK/mitm.key" -out "$WORK/mitm.pem" 2>/dev/null
    for s in A B; do
        local lan=192.168.1; [ "$s" = B ] && lan=192.168.2
        ip netns exec "r$s" python3 "$SCRIPTS/netns/mitm_proxy.py" "$lan.1" 3128 "$WORK/mitm.pem" "$WORK/mitm.key" >"$WORK/mitm-$s.log" 2>&1 &
    done
    sleep 0.5
}

# A CDN edge for cdn.test on the "internet", forwarding to the server
start_cdn() {
    ip link add web2 type dummy
    ip addr add 203.0.113.82/32 dev web2
    ip link set web2 up
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 \
        -subj /CN=cdn.test -keyout "$WORK/cdn.key" -out "$WORK/cdn.pem" 2>/dev/null
    python3 "$SCRIPTS/netns/cdn.py" 203.0.113.82 8443 "$WORK/cdn.pem" "$WORK/cdn.key" 127.0.0.1 443 >"$WORK/cdn.log" 2>&1 &
    for h in hA hB; do
        mkdir -p "/etc/netns/$h"
        printf '127.0.0.1 localhost\n203.0.113.82 cdn.test\n' >"/etc/netns/$h/hosts"
    done
    sleep 0.3
}

# NAT64 (tayga) and DNS64 on each router; hosts get IPv6 only
start_nat64() {
    for s in A B; do
        local lan6=2001:db8:a; [ "$s" = B ] && lan6=2001:db8:b
        mkdir -p "$WORK/tayga-$s"
        cat >"$WORK/tayga-$s.conf" <<EOF
tun-device nat64
ipv4-addr 192.168.255.1
ipv6-addr fd00:64::1
prefix 2001:db8:64::/96
dynamic-pool 192.168.255.0/24
data-dir $WORK/tayga-$s
EOF
        nsx "r$s" tayga -c "$WORK/tayga-$s.conf" --mktun >/dev/null
        nsx "r$s" ip link set nat64 up
        nsx "r$s" ip addr add 192.168.254.1 dev nat64
        nsx "r$s" ip route add 192.168.255.0/24 dev nat64
        nsx "r$s" ip route add 2001:db8:64::/96 dev nat64
        ip netns exec "r$s" tayga -c "$WORK/tayga-$s.conf" -d >"$WORK/tayga-$s.log" 2>&1 &
        ip netns exec "r$s" python3 "$SCRIPTS/netns/dns64.py" "$lan6::1" 2001:db8:64:: >"$WORK/dns64-$s.log" 2>&1 &
        mkdir -p "/etc/netns/h$s"
        echo "nameserver $lan6::1" >"/etc/netns/h$s/resolv.conf"
    done
    sleep 0.5
}

# A helper node on the "internet" (as on a VPS), administered through its own
# local API; prints its code
start_helper() {
    RETAIL_API_TOKEN_FILE="$WORK/helper.token" RETAIL_NO_PORTMAP=1 RUST_LOG=retail_control=info,retaild=info \
        "$BIN/retaild" --state-dir "$WORK/helperd" --api 127.0.0.1:41191 --port 41691 --helper --helper-public 198.51.100.1 \
        >"$WORK/helper.log" 2>&1 &
    local code=
    for _ in $(seq 50); do
        code=$(RETAIL_API_TOKEN_FILE="$WORK/helper.token" "$BIN/retail" --api 127.0.0.1:41191 helper status 2>/dev/null | awk '/^code:/ {print $2}')
        [ -n "$code" ] && break
        sleep 0.1
    done
    echo "$code"
}

# The key in the web admin's answer to a sign-in, which every request from this
# computer needs next to the cookie
web_key() {
    sed -n 's/.*setItem("key","\([^"]*\)".*/\1/p'
}

# B's web admin page: closed to A until B allows it, then A creates a named
# invite and downloads a Linux client package carrying it
web_checks() {  # ip_b
    local ip_b=$1 W=http://127.0.0.1:41180 jar="$WORK/jar" code
    code=$(nsx hA curl -s -m 3 -o /dev/null -w '%{http_code}' "http://$ip_b:41180/api/status")
    [ "$code" != 200 ] || { echo "  web admin open to A before being allowed"; return 1; }
    local link key
    link=$(cli B server web --print 2>/dev/null)
    key=$(nsx hB curl -s -m 3 -c "$jar" "$link" | web_key)
    nsx hB curl -s -m 3 -b "$jar" -H "X-Retail-Web: $key" -o /dev/null -w '%{http_code}' "$W/api/status" | grep -q 200 || { echo "  local sign-in failed"; return 1; }
    [ "$(nsx hB curl -s -m 3 -b "$jar" -o /dev/null -w '%{http_code}' "$W/api/status")" = 401 ] || { echo "  web admin open with the cookie alone"; return 1; }
    [ "$(nsx hB curl -s -m 3 -o /dev/null -w '%{http_code}' "$W/api/status")" = 401 ] || { echo "  web admin open without signing in"; return 1; }
    local id_a
    id_a=$(nsx hB curl -s -m 3 -b "$jar" -H "X-Retail-Web: $key" "$W/api/status" | jq -r '.server.nodes[] | select(.hostname=="a") | .id')
    nsx hB curl -s -m 3 -b "$jar" -H "X-Retail-Web: $key" -H 'Content-Type: application/json' -d '{"allowed":true}' "$W/api/nodes/$id_a/admin" >/dev/null
    local up=0
    for i in $(seq 40); do
        [ "$(nsx hA curl -s -m 2 -o /dev/null -w '%{http_code}' "http://$ip_b:41180/api/status")" = 200 ] && { up=$i; break; }
        sleep 0.25
    done
    [ "$up" -gt 0 ] || { echo "  A was allowed but cannot open B's web admin"; return 1; }
    echo "  web admin: closed to A, open $(awk -v t="$up" 'BEGIN{printf "%.1f", t/4}')s after B allowed it"
    local M="http://$ip_b:41180" inv pkg="$WORK/client"
    inv=$(nsx hA curl -s -m 5 -H 'X-Retail-Web: 1' -H 'Content-Type: application/json' -d '{"name":"family","groups":[1]}' "$M/api/invites" | jq -r .code)
    [[ $inv == retail1.* ]] || { echo "  named invite failed"; return 1; }
    local id
    id=$(nsx hA curl -s -m 3 "$M/api/status" | jq -r '.server.invites[] | select(.name=="family") | .id')
    nsx hA curl -s -m 30 -o "$pkg" -w '%{http_code}' "$M/download/$id/linux-x86_64" | grep -q 200 || { echo "  client download failed"; return 1; }
    chmod +x "$pkg"
    local size got
    size=$(stat -c %s "$pkg")
    got=$("$pkg" --package-info | jq -r .invite)
    [ "$got" = "$inv" ] || { echo "  the package does not carry the named invite"; return 1; }
    echo "  named invite and a $(( size / 1048576 )) MiB Linux client carrying it, downloaded by A"
    return 0
}

# A DNS query to MagicDNS from host A: the answer's address, or rcode=N
dns_query() {  # name [type] [server]
    nsx hA python3 -c '
import socket, struct, sys
name, qtype = sys.argv[1], int(sys.argv[2])
q = struct.pack(">HHHHHH", 0x1234, 0x0100, 1, 0, 0, 0)
q += b"".join(bytes([len(l)]) + l.encode() for l in name.split(".")) + b"\0" + struct.pack(">HH", qtype, 1)
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.settimeout(2)
s.sendto(q, (sys.argv[3], 53))
r = s.recv(512)
if r[3] & 15 or r[7] == 0:
    print("rcode=%d answers=%d" % (r[3] & 15, r[7]))
elif qtype == 12:
    out, i = [], len(r) - 1
    labels, j = [], r.index(b"\xc0\x0c", 12) + 12
    while r[j]:
        labels.append(r[j + 1:j + 1 + r[j]].decode()); j += 1 + r[j]
    print(".".join(labels))
else:
    print(".".join(map(str, r[-4:])))' "$1" "${2:-1}" "${3:-100.100.100.100}" 2>&1
}

mesh_cidr_checks() {  # old ip_b
    local old=$1 cidr=10.87.0.0/24 got ip_b identity link key
    local web=http://127.0.0.1:41180 jar="$WORK/mesh-cidr.cookie"
    identity=$(srv server status --json | jq -c '[.nodes[] | [.id, .dns_name]]')
    link=$(srv server web --print 2>/dev/null) || return 1
    key=$(curl -fsS -m 5 -c "$jar" "$link" | web_key)
    [ -n "$key" ] || return 1
    curl -fsS -m 5 -b "$jar" -H 'Content-Type: application/json' -H "X-Retail-Web: $key" \
        -d "{\"mesh_cidr\":\"$cidr\"}" -o /dev/null "$web/api/mesh-cidr" || return 1
    curl -fsS -m 5 -b "$jar" -H "X-Retail-Web: $key" "$web/api/status" \
        | jq -e --arg range "$cidr" '.server.mesh_cidr == $range' >/dev/null || return 1
    for _ in $(seq 100); do
        ip_b=$(cli B ip 2>/dev/null)
        [[ $ip_b == 10.87.0.* ]] && break
        sleep 0.1
    done
    [[ $ip_b == 10.87.0.* ]] && wait_ping "$ip_b" 12 >/dev/null || { echo "  mesh did not reconnect in $cidr"; return 1; }
    [ "$identity" = "$(srv server status --json | jq -c '[.nodes[] | [.id, .dns_name]]')" ] || return 1
    ! nsx hA ping -c1 -W0.3 "$old" >/dev/null || { echo "  previous address still answers"; return 1; }
    nsx hA ip link add othervpn type dummy || return 1
    nsx hA ip addr add 100.65.0.7/10 dev othervpn || return 1
    nsx hA ip link set othervpn up || return 1
    nsx hA ip route get 100.100.100.100 | grep -q ' dev othervpn ' || return 1
    got=$(dns_query b.retail.internal 1 10.87.0.254)
    [ "$got" = "$ip_b" ] || { echo "  custom DNS replied '$got'"; return 1; }
    local rev
    rev=$(echo "$ip_b" | awk -F. '{print $4"."$3"."$2"."$1".in-addr.arpa"}')
    [ "$(dns_query "$rev" 12 10.87.0.254)" = b.retail.internal ] || return 1
    echo "  existing members reconnected in $cidr, with DNS and a separate CGNAT route"
    exit_checks exit "$ip_b"
}

magicdns_checks() {  # ip_b
    local ip_b=$1 got ok=1
    got=$(dns_query b.retail.internal)
    echo "  b.retail.internal -> $got"
    [ "$got" = "$ip_b" ] || ok=0
    got=$(dns_query B.Retail.Internal)
    [ "$got" = "$ip_b" ] || { echo "  names are not case-insensitive ($got)"; ok=0; }
    got=$(dns_query nobody.retail.internal)
    echo "  nobody.retail.internal -> $got"
    [[ $got == rcode=3* ]] || ok=0
    local rev
    rev=$(echo "$ip_b" | awk -F. '{print $4"."$3"."$2"."$1".in-addr.arpa"}')
    got=$(dns_query "$rev" 12)
    echo "  $ip_b -> $got"
    [ "$got" = b.retail.internal ] || ok=0
    [ "$(cli A status --json | jq -r '.peers[0].dns_name')" = b.retail.internal ] || { echo "  status lacks the name"; ok=0; }
    [ "$ok" = 1 ]
}

acl_checks() {  # ip_b
    local ip_b=$1 ip_a ok=1
    ip_a=$(cli A ip)
    srv server tag b web >/dev/null || { echo "  tagging failed"; return 1; }
    srv server acl allow --from '*' --to tag:web --ports tcp:5201 >/dev/null || { echo "  adding the rule failed"; return 1; }
    sleep 1
    nsx hB iperf3 -s -D -B "$ip_b" >/dev/null; sleep 0.3
    if nsx hA timeout 10 iperf3 -c "$ip_b" -t 1 >/dev/null 2>&1; then echo "  A reaches B on tcp:5201"; else echo "  A cannot reach B on tcp:5201"; ok=0; fi
    pkill -x iperf3 || true
    if nsx hA ping -c2 -W1 -q "$ip_b" >/dev/null 2>&1; then echo "  A pinged B, which no rule allows"; ok=0; else echo "  A cannot ping B"; fi
    if nsx hB ping -c2 -W1 -q "$ip_a" >/dev/null 2>&1; then echo "  B pinged A, which no rule allows"; ok=0; else echo "  B cannot ping A"; fi
    [ "$(cli A status --json | jq -r '.peers[0].restricted')" = true ] || { echo "  A does not show B as limited"; ok=0; }
    srv server acl remove 1 >/dev/null
    local peers=
    for _ in $(seq 50); do
        peers=$(cli A status --json | jq '.peers | length')
        [ "$peers" = 0 ] && break
        sleep 0.1
    done
    [ "$peers" = 0 ] && echo "  with no rules A no longer sees B" || { echo "  A still sees $peers peers"; ok=0; }
    srv server acl off >/dev/null
    wait_ping "$ip_b" 15 >/dev/null && echo "  access rules off: A pings B again" || { echo "  no ping after turning it off"; ok=0; }
    [ "$ok" = 1 ]
}

# Is a web server on B's router reachable from A: what it saw as the client
whoami() { nsx hA curl -s -m 2 http://192.168.2.1:8080/ 2>/dev/null; }

wait_whoami() {  # expected timeout_s
    local i got=
    for i in $(seq $(( $2 * 10 ))); do
        got=$(whoami)
        [ "$got" = "$1" ] && return 0
        sleep 0.1
    done
    echo "$got"
    return 1
}

subnet_checks() {  # ip_b
    local ok=1 got
    nsx rB python3 "$SCRIPTS/netns/whoami.py" 192.168.2.1 8080 &
    sleep 0.5
    [ -z "$(whoami)" ] || { echo "  B's LAN reachable before any route (harness error)"; return 1; }
    cli B set --advertise-routes 192.168.2.0/24 >/dev/null || { echo "  B could not offer its LAN"; return 1; }
    local offered=
    for _ in $(seq 50); do
        offered=$(srv server status --json | jq -r '.nodes[] | select(.hostname == "b") | .advertised_routes | join(",")')
        [ "$offered" = 192.168.2.0/24 ] && break
        sleep 0.1
    done
    [ "$offered" = 192.168.2.0/24 ] && echo "  B offers 192.168.2.0/24" || { echo "  the server did not see B's offer ($offered)"; return 1; }
    sleep 1
    [ -z "$(whoami)" ] && echo "  not reachable before approval" || { echo "  B's LAN reachable before approval"; ok=0; }
    srv server routes b >/dev/null || { echo "  approving failed"; return 1; }
    # What the server says is not enough: A has to agree
    for _ in $(seq 50); do cli A trust | grep -q 192.168.2.0/24 && break; sleep 0.1; done
    if nsx hA ip route get 192.168.2.10 2>/dev/null | grep -q retail; then
        echo "  A took the route without its user"; ok=0
    fi
    cli A trust route b 192.168.2.0/24 >/dev/null || { echo "  A could not allow the route"; return 1; }
    if got=$(wait_whoami 192.168.2.10 10); then
        echo "  approved: A reaches B's router, which sees B's address 192.168.2.10"
    else
        echo "  A cannot reach B's LAN after approval (got '$got')"; ok=0
    fi
    nsx hA ip route show 192.168.2.0/24 | grep -q "dev tun\|dev retail" || { echo "  A has no route: $(nsx hA ip route show 192.168.2.0/24)"; ok=0; }
    [[ $(nsx hB ip route show 192.168.2.0/24) == *"dev eth0"* ]] && ! nsx hB ip route show 192.168.2.0/24 | grep -q "dev tun\|dev retail" \
        && echo "  B keeps its own LAN off the tunnel" || { echo "  B routes its own LAN wrongly: $(nsx hB ip route show 192.168.2.0/24)"; ok=0; }
    [ "$(cli A status --json | jq -r '.peers[0].routes | join(",")')" = 192.168.2.0/24 ] || { echo "  A's status lacks B's routes"; ok=0; }
    # Routed networks need full access to the router
    srv server acl allow --from a --to b --ports tcp:5201 >/dev/null
    sleep 1
    [ -z "$(whoami)" ] && echo "  limited by an access rule, A cannot reach B's LAN" || { echo "  A reaches B's LAN despite the rule"; ok=0; }
    srv server acl off >/dev/null
    wait_whoami 192.168.2.10 10 >/dev/null || { echo "  not back after the access rules went off"; ok=0; }
    # Exit node and router at once: one set of forwarding rules for both
    cli B set --advertise-exit-node >/dev/null
    sleep 1
    cli A set --exit-node b >/dev/null || { echo "  A could not use B as exit node"; ok=0; }
    wait_whoami 192.168.2.10 10 >/dev/null && echo "  with B as A's exit node too, B's LAN still answers" || { echo "  B's LAN gone with the exit node in use"; ok=0; }
    cli A set --exit-node none >/dev/null
    cli B set --advertise-exit-node=false >/dev/null
    srv server routes b --off >/dev/null
    for _ in $(seq 50); do [ -z "$(nsx hA ip route show 192.168.2.0/24)" ] && break; sleep 0.1; done
    [ -z "$(nsx hA ip route show 192.168.2.0/24)" ] && [ -z "$(whoami)" ] && echo "  stopped: A's route is gone" || { echo "  A still routes B's LAN after it stopped"; ok=0; }
    [ "$ok" = 1 ]
}

expire_checks() {  # ip_b invite
    local ip_b=$1 invite=$2 ok=1 state=
    srv server expiry --keys 4 >/dev/null || { echo "  setting the key lifetime failed"; return 1; }
    for _ in $(seq 150); do
        state=$(cli A status --json | jq -r .key_expired)
        [ "$state" = true ] && break
        sleep 0.1
    done
    [ "$state" = true ] && echo "  A's key expired" || { echo "  A's key did not expire"; return 1; }
    nsx hA ping -c2 -W1 -q "$ip_b" >/dev/null 2>&1 && { echo "  A still reaches B"; ok=0; }
    [ "$(cli A status --json | jq '.peers | length')" = 0 ] || { echo "  A still sees peers"; ok=0; }
    srv server renew a --never >/dev/null && srv server renew b --never >/dev/null || { echo "  renewing failed"; return 1; }
    local took
    took=$(wait_ping "$ip_b" 15) && echo "  renewed: A reaches B after ${took}s" || { echo "  no ping after renewing"; ok=0; }
    # Devices not seen for 2 "days" go; the exempt ones too once offline
    srv server renew b >/dev/null
    srv server expiry --keys never --inactive 2 >/dev/null
    kill "${pid[B]}"
    local n=
    for _ in $(seq 150); do
        n=$(srv server status --json | jq '.nodes | length')
        [ "$n" = 1 ] && break
        sleep 0.1
    done
    [ "$n" = 1 ] && echo "  B, stopped, was removed as inactive; A, online, stays" || { echo "  inactive removal: $n devices left"; ok=0; }
    # A lost laptop: removed, and its invite with it
    srv server remove a --revoke-invite >/dev/null || { echo "  removing A failed"; ok=0; }
    [ "$(srv server status --json | jq '.nodes | length')" = 0 ] || { echo "  A is still listed"; ok=0; }
    if cli A up --invite "$invite" >/dev/null 2>&1; then echo "  A joined again with the revoked invite"; ok=0; else echo "  A removed; its invite no longer works"; fi
    [ "$ok" = 1 ]
}

restore_checks() {  # ip_b
    local ip_b=$1 ip_a ok=1
    ip_a=$(cli A ip)
    RETAIL_BACKUP_PASSPHRASE=correct-horse srv server backup "$WORK/server.retail-backup" >/dev/null 2>&1 || { echo "  backup failed"; return 1; }
    grep -q '"format": "retail-server-backup"' "$WORK/server.retail-backup" || { echo "  not a backup file"; return 1; }
    grep -q "BEGIN" "$WORK/server.retail-backup" && { echo "  the backup is not encrypted"; return 1; }
    server_kill
    echo "  backed up; the server is gone"
    # The new machine: its own namespace, another address
    ip netns add s2; nsx s2 ip link set lo up
    ip link add vS2 type veth peer name eth0 netns s2
    ip addr add 10.88.0.1/24 dev vS2; ip link set vS2 up
    nsx s2 ip addr add 10.88.0.2/24 dev eth0; nsx s2 ip link set eth0 up
    nsx s2 ip route add default via 10.88.0.1
    iptables -I FORWARD 1 -i vS2 -j ACCEPT
    iptables -I FORWARD 1 -o vS2 -j ACCEPT
    s2() { nsx s2 env RETAIL_API_TOKEN_FILE="$WORK/s2.token" "$BIN/retail" "$@"; }
    nsx s2 env RETAIL_API_TOKEN_FILE="$WORK/s2.token" RETAIL_NO_PORTMAP=1 RUST_LOG=retail_control=info,retaild=info \
        "$BIN/retaild" --state-dir "$WORK/server2" --port 41690 >"$WORK/control2.log" 2>&1 &
    for _ in $(seq 50); do s2 server status >/dev/null 2>&1 && break; sleep 0.1; done
    if RETAIL_BACKUP_PASSPHRASE=wrong-horse s2 server restore "$WORK/server.retail-backup" >/dev/null 2>&1; then
        echo "  a wrong passphrase was accepted"; return 1
    fi
    RETAIL_BACKUP_PASSPHRASE=correct-horse s2 server restore "$WORK/server.retail-backup" >/dev/null 2>&1 || { echo "  restoring failed"; return 1; }
    # Without --port: the restored settings' port
    s2 server start --no-join >/dev/null || { echo "  the restored server did not start"; tail -5 "$WORK/control2.log"; return 1; }
    [ "$(s2 server status --json | jq -r .port)" = 443 ] || { echo "  the restored server is not on its old port"; ok=0; }
    [ "$(s2 server status --json | jq '.nodes | length')" = 2 ] || { echo "  the restored server lacks the devices"; return 1; }
    local invite2
    invite2=$(s2 server invite --reusable --group mine --yes 2>/dev/null)
    echo "  restored at 10.88.0.2; new invite leads with $(invite_first_addr "$invite2")"
    for s in A B; do
        cli "$s" up --invite "$invite2" >/dev/null || { echo "  $s could not join the restored server"; return 1; }
    done
    [ "$(cli A ip)" = "$ip_a" ] && [ "$(cli B ip)" = "$ip_b" ] && echo "  A and B kept their addresses" || { echo "  addresses changed: A $(cli A ip), B $(cli B ip)"; ok=0; }
    [ "$(s2 server status --json | jq '.nodes | length')" = 2 ] || { echo "  they joined as new devices"; ok=0; }
    [ "$(cli A servers | wc -l)" = 1 ] || { echo "  A lists the old address as another server"; ok=0; }
    local i
    for i in $(seq 100); do
        [ "$(cli A status --json | jq -r .control_connected)" = true ] && [ "$(cli B status --json | jq -r .control_connected)" = true ] && break
        sleep 0.1
    done
    [ "$i" -lt 100 ] && echo "  both connected to the restored server" || { echo "  not connected to the restored server"; ok=0; }
    wait_ping "$ip_b" 15 >/dev/null || { echo "  no ping after the move"; ok=0; }
    [ "$ok" = 1 ]
}

invite_first_addr() {
    python3 -c 'import sys,json,base64; c=sys.argv[1].split(".",1)[1]; print(json.loads(base64.urlsafe_b64decode(c+"="*(-len(c)%4)))["a"][0])' "$1"
}

# B's daemon restarts; the server goes away and comes back
cc() { RETAIL_API_TOKEN_FILE="$WORK/C.token" "$BIN/retail" --api 127.0.0.1:41193 "$@"; }

via_of() {  # site peer -> the device relaying that peer, or -
    cli "$1" status --json 2>/dev/null | jq -r --arg h "$2" '.peers[] | select(.hostname == $h) | .relay_via // "-"'
}

peer_relay_checks() {  # ip_b
    local ip_b=$1 ok=1 i via_a via_b
    for i in $(seq 150); do
        via_a=$(via_of A b); via_b=$(via_of B a)
        [ "$via_a" = c ] && [ "$via_b" = c ] && break
        sleep 0.1
    done
    if [ "$via_a" = c ] && [ "$via_b" = c ]; then
        echo "  A and B relay through C after $((i / 10)).$((i % 10))s"
    else
        echo "  not through C: A sees $via_a, B sees $via_b"; return 1
    fi
    local avg
    avg=$(nsx hA ping -c 10 -i 0.2 -W 2 "$ip_b" | awk -F'/' '/^rtt/ {print $5}')
    echo "  ping through C: avg ${avg:-lost} ms"
    [ -n "$avg" ] || ok=0
    nsx hB iperf3 -s -D -B "$ip_b" >/dev/null; sleep 0.3
    local bw
    bw=$(nsx hA timeout 20 iperf3 -c "$ip_b" -t 3 -J 2>/dev/null | jq -r '.end.sum_received.bits_per_second / 1e6 | floor' 2>/dev/null)
    pkill -x iperf3 || true
    echo "  iperf3 A->B through C: ${bw:-failed} Mbit/s"
    [ -n "$bw" ] && [ "$bw" != null ] || ok=0
    [ "$(via_of A b)" = c ] || { echo "  the transfer left C (now $(via_of A b))"; ok=0; }
    # Without the option C passes nothing on: the server's relay takes over
    cc set --relay-for-others=false >/dev/null
    for i in $(seq 150); do
        [ "$(via_of A b)" = - ] && nsx hA ping -c1 -W1 "$ip_b" >/dev/null 2>&1 && break
        sleep 0.1
    done
    [ "$(via_of A b)" = - ] && echo "  C off: back on the server's relay ($(path_of A))" || { echo "  still through $(via_of A b) after C stopped"; ok=0; }
    cc set --relay-for-others >/dev/null
    for s in A B; do
        local other=198.51.101.2; [ "$s" = B ] && other=198.51.100.2
        nsx "r$s" iptables -D FORWARD -i "lan$s" -d "$other" -p udp -j DROP
    done
    for i in $(seq 300); do
        [[ $(path_of A) == direct* ]] && break
        sleep 0.1
    done
    [[ $(path_of A) == direct* ]] && echo "  block lifted: direct after $((i / 10))s" || { echo "  no direct path once unblocked ($(path_of A))"; ok=0; }
    [ $ok = 1 ]
}

# A offers B files through the tunnel; B's tray would ask, here its API answers
send_file() {  # ip_b name file -> B's answer
    nsx hA python3 - "$@" <<'PY'
import json, os, socket, sys
ip, name, path = sys.argv[1:4]
s = socket.create_connection((ip, 41618), timeout=10)
s.sendall(json.dumps({"name": name, "size": os.path.getsize(path)}).encode() + b"\n")
s.settimeout(30)
answer = s.makefile().readline().strip()
print(answer)
if answer == "ok":
    with open(path, "rb") as f:
        s.sendall(f.read())
    s.shutdown(socket.SHUT_WR)
    s.recv(1)
PY
}

files_checks() {  # ip_b
    local ip_b=$1 ok=1 id offer p tok api=http://127.0.0.1:41112
    tok=$(cat "$WORK/B.token")
    head -c 3000000 /dev/urandom >"$WORK/sent.bin"
    wait_offer() {
        for _ in $(seq 50); do
            offer=$(cli B status --json | jq -c '.file_offers[0] // empty')
            [ -n "$offer" ] && return 0
            sleep 0.1
        done
        return 1
    }
    send_file "$ip_b" "../../evil.bin" "$WORK/sent.bin" >"$WORK/answer1" &
    p=$!
    wait_offer || { echo "  no file offer reached B"; kill $p 2>/dev/null; return 1; }
    [ "$(jq -r '.from + " " + .name' <<<"$offer")" = "a evil.bin" ] && echo "  B is asked about evil.bin from a" \
        || { echo "  offer looks wrong: $offer"; ok=0; }
    id=$(jq -r .id <<<"$offer")
    nsx hB curl -s -m 5 -o /dev/null -X POST -H 'X-Retail-Local: 1' -H "X-Retail-Token: $tok" "$api/files/$id/decline"
    wait $p
    [ "$(cat "$WORK/answer1")" = no ] && echo "  declined: A hears no" || { echo "  declined, A heard '$(cat "$WORK/answer1")'"; ok=0; }
    send_file "$ip_b" "photo.bin" "$WORK/sent.bin" >"$WORK/answer2" &
    p=$!
    wait_offer || { echo "  no second offer"; kill $p 2>/dev/null; return 1; }
    id=$(jq -r .id <<<"$offer")
    nsx hB curl -s -m 30 -o "$WORK/got.bin" -X POST -H 'X-Retail-Local: 1' -H "X-Retail-Token: $tok" "$api/files/$id/accept"
    wait $p
    if [ "$(cat "$WORK/answer2")" = ok ] && cmp -s "$WORK/sent.bin" "$WORK/got.bin"; then
        echo "  accepted: B's tray gets the same 3 MB"
    else
        echo "  accepted, but answer '$(cat "$WORK/answer2")', $(stat -c %s "$WORK/got.bin" 2>/dev/null || echo 0) bytes"; ok=0
    fi
    [ "$(cli B status --json | jq '.file_offers | length')" = 0 ] || { echo "  offers left behind"; ok=0; }
    [ $ok = 1 ]
}

lifecycle_checks() {  # ip_b
    local ip_b=$1 took
    kill -TERM "${pid[B]}"
    for _ in $(seq 50); do kill -0 "${pid[B]}" 2>/dev/null || break; sleep 0.1; done
    if kill -0 "${pid[B]}" 2>/dev/null; then echo "  retaild ignored SIGTERM"; return 1; fi
    start_node B
    pid[B]=$NODE_PID
    took=$(wait_ping "$ip_b" 60) || { echo "  tunnel did not come back after B restarted"; return 1; }
    echo "  B stopped on SIGTERM; tunnel back ${took}s after it started again"

    server_kill
    sleep 1
    nsx hA ping -c10 -i0.1 -q "$ip_b" | grep -q " 0% packet loss" \
        || { echo "  tunnel broke while the server was down"; return 1; }
    server_run
    local t0 i
    t0=$(date +%s.%N)
    for i in $(seq 400); do
        [ "$(cli A status --json | jq -r .control_connected)" = true ] \
            && [ "$(cli B status --json | jq -r .control_connected)" = true ] && break
        sleep 0.1
    done
    [ "$i" -lt 400 ] || { echo "  nodes did not reconnect to the server"; return 1; }
    echo "  tunnel kept up without the server; both reconnected $(awk -v a="$t0" -v b="$(date +%s.%N)" 'BEGIN{printf "%.1f", b-a}')s after it came back"
}

# A second network, then back to the first without an invite
switch_checks() {  # ip_b
    local ip_a ip_b=$1 first second invite2 n
    ip_a=$(cli A ip)
    first=$(cli A status --json | jq -r .server)
    # The second server: a server-only retaild in namespace s2, on the "internet"
    ip netns add s2; nsx s2 ip link set lo up
    ip link add vS2 type veth peer name eth0 netns s2
    ip addr add 10.88.0.1/24 dev vS2; ip link set vS2 up
    nsx s2 ip addr add 10.88.0.2/24 dev eth0; nsx s2 ip link set eth0 up
    nsx s2 ip route add default via 10.88.0.1
    iptables -I FORWARD 1 -i vS2 -j ACCEPT
    iptables -I FORWARD 1 -o vS2 -j ACCEPT
    s2() { nsx s2 env RETAIL_API_TOKEN_FILE="$WORK/s2.token" "$BIN/retail" "$@"; }
    nsx s2 env RETAIL_API_TOKEN_FILE="$WORK/s2.token" RETAIL_NO_PORTMAP=1 RUST_LOG=retail_control=info \
        "$BIN/retaild" --state-dir "$WORK/server2" --port 41690 >"$WORK/control2.log" 2>&1 &
    for _ in $(seq 50); do s2 server status >/dev/null 2>&1 && break; sleep 0.1; done
    s2 server start --no-join --port 443 >/dev/null || { echo "  second server did not start"; return 1; }
    invite2=$(s2 server invite --reusable --group mine --yes 2>/dev/null)

    for s in A B; do
        cli "$s" up --invite "$invite2" >/dev/null || { echo "  $s could not join the second server"; return 1; }
    done
    second=$(cli A status --json | jq -r .server)
    n=$(cli A servers | wc -l)
    echo "  joined $second; A lists $n servers"
    [ "$n" = 2 ] && [ "$second" != "$first" ] || return 1
    local ip_b2
    ip_b2=$(cli B ip)
    wait_ping "$ip_b2" 15 >/dev/null || { echo "  no ping to B in the second network"; return 1; }
    [ "$(s2 server status --json | jq '.nodes | length')" = 2 ] || { echo "  the second server does not have both"; return 1; }

    for s in A B; do
        cli "$s" switch "$first" >/dev/null || { echo "  $s could not switch back"; return 1; }
    done
    [ "$(cli A ip)" = "$ip_a" ] && [ "$(cli B ip)" = "$ip_b" ] || { echo "  addresses changed: A $(cli A ip), B $(cli B ip)"; return 1; }
    local took
    took=$(wait_ping "$ip_b" 15) || { echo "  no ping after switching back"; return 1; }
    echo "  switched back without an invite, same addresses, B answers after ${took}s"

    cli A forget "$second" >/dev/null || { echo "  forget failed"; return 1; }
    [ "$(cli A servers | wc -l)" = 1 ] || { echo "  the forgotten server is still listed"; return 1; }
    echo "  the second server is forgotten"
}

# A long transfer across WireGuard's rekey points
soak() {  # ip_b
    local ip_b=$1
    hs() { cli "$1" status --json | jq -r '.peers[0].last_handshake_secs // "none"'; }
    hwm() { awk '/^VmHWM/ { printf "%.1f", $2/1024 }' "/proc/$1/status"; }
    nsx hB iperf3 -s -D -B "$ip_b" >/dev/null; sleep 0.3
    nsx hA iperf3 -c "$ip_b" -t "$SOAK_SECONDS" -i 10 -f m --forceflush >"$WORK/soak.txt" 2>&1 &
    local iperf=$!
    echo "    t(s)  handshake age A/B (s)  peak RSS A/B (MiB)"
    for t in $(seq 10 10 "$SOAK_SECONDS"); do
        sleep 10
        printf "  %6s  %8s / %-8s     %s / %s\n" "$t" "$(hs A)" "$(hs B)" "$(hwm "${pid[A]}")" "$(hwm "${pid[B]}")"
    done
    wait "$iperf"
    grep -E "^\[ *[0-9]+\] +[0-9.]+-[0-9.]+ +sec" "$WORK/soak.txt" | grep -vE "sender|receiver" \
        | awk '{ printf "    %s s: %s %s, %s retransmits\n", $3, $7, $8, $9 }'
    grep -E "sender|receiver" "$WORK/soak.txt" | sed 's/^/  /'
    pkill -x iperf3 || true
    # Every 10 s interval must have moved data
    ! grep -E "^\[ *[0-9]+\] +[0-9.]+-[0-9.]+ +sec +0\.00 Bytes" "$WORK/soak.txt" | grep -q . \
        || { echo "  the transfer stalled"; return 1; }
}

# The client package handed out by the web admin page. Its own topology: two
# hosts straight on the "internet", hC installs and joins, hD gets refused
install_test() {
    host() {  # name veth subnet
        ip netns add "$1"; nsx "$1" ip link set lo up
        ip link add "$2" type veth peer name eth0 netns "$1"
        ip addr add "$3.1/24" dev "$2"; ip link set "$2" up
        nsx "$1" ip addr add "$3.10/24" dev eth0; nsx "$1" ip link set eth0 up
        nsx "$1" ip route add default via "$3.1"
        iptables -I FORWARD 1 -i "$2" -j ACCEPT
    }
    host hC vC 10.77.1
    host hD vD 10.77.2
    sysctl -qw net.ipv4.ip_forward=1

    local ok=1 link port W jar key id rc st state nodes
    server_start 443
    # The server's own web admin page, signed in from this machine
    link=$(srv server web --print 2>/dev/null)
    port=$(echo "$link" | sed -E 's#http://127.0.0.1:([0-9]+)/.*#\1#')
    W="http://127.0.0.1:$port"
    jar="$WORK/jar"
    key=$(curl -s -m 3 -c "$jar" "$link" | web_key)
    post() { curl -s -m 10 -b "$jar" -H "X-Retail-Web: $key" -H 'Content-Type: application/json' -d "$2" "$W$1"; }
    web_status() { curl -s -m 3 -b "$jar" -H "X-Retail-Web: $key" "$W/api/status"; }
    # Each download needs a ticket of its own
    web_package() {  # invite file
        local t
        t=$(post /api/ticket '{}' | jq -r .ticket)
        curl -s -m 60 -b "$jar" -o "$2" "$W/download/$1/linux-x86_64?t=$t"
    }
    post /api/invites '{"name":"office","groups":[1]}' >/dev/null
    id=$(web_status | jq -r '.server.invites[] | select(.name=="office") | .id')
    echo "  clients offered: $(web_status | jq -r '[.clients[] | "\(.id) missing=\(.missing|join(","))"] | join("; ")')"
    web_package "$id" "$WORK/pkg-old"
    chmod +x "$WORK/pkg-old"
    echo "  package: $(( $(stat -c %s "$WORK/pkg-old") / 1048576 )) MiB"

    # hC runs the package: install under a prefix, start retaild, join
    local t0
    t0=$(date +%s.%N)
    nsx hC env RETAIL_INSTALL_YES=1 RETAIL_API_TOKEN_FILE="$WORK/hC.token" \
        "$WORK/pkg-old" --prefix "$WORK/hC" --no-service --no-autostart >"$WORK/install-hC.log" 2>&1
    rc=$?
    st=$(nsx hC env RETAIL_API_TOKEN_FILE="$WORK/hC.token" "$WORK/hC/bin/retail" status --json 2>/dev/null)
    state=$(echo "$st" | jq -r .state)
    echo "  hC: installer exit $rc, state $state after $(awk -v a="$t0" -v b="$(date +%s.%N)" 'BEGIN{printf "%.1f", b-a}')s; installed: $(ls "$WORK/hC/bin" | tr '\n' ' ')"
    [ "$rc" = 0 ] && [ "$state" = running ] || { ok=0; cat "$WORK/install-hC.log"; }
    cmp -s "$WORK/hC/bin/retail-tray" "$BIN/retail-tray" || { echo "  installed tray differs from the original"; ok=0; }

    # A new code for the invite, which keeps its groups: the old package cannot
    # join anymore
    post /api/invites '{"name":"office"}' >/dev/null
    nsx hD env RETAIL_INSTALL_YES=1 RETAIL_API_TOKEN_FILE="$WORK/hD.token" \
        "$WORK/pkg-old" --prefix "$WORK/hD" --no-service --no-autostart >"$WORK/install-hD.log" 2>&1
    rc=$?
    if [ "$rc" != 0 ] && grep -qE "invalid, used or expired|wrong, already used, or expired" "$WORK/install-hD.log"; then
        echo "  the old package no longer joins after a new code"
    else
        echo "  the old package still joined (exit $rc)"; cat "$WORK/install-hD.log"; ok=0
    fi
    nodes=$(web_status | jq '[.server.nodes[]] | length')
    [ "$nodes" = 1 ] && echo "  hC is still a member" || { echo "  members: $nodes"; ok=0; }

    # The tray's way to the same installer: the daemon's local API, with its token.
    # The new code gave the invite a new id
    id=$(web_status | jq -r '.server.invites[] | select(.name=="office") | .id')
    local api_pkg web_pkg
    api_pkg=$(curl -s -m 60 -o "$WORK/pkg-api" -w '%{http_code} %header{content-disposition}' -X POST \
        -H 'X-Retail-Local: 1' -H "X-Retail-Token: $(cat "$WORK/server.token")" \
        "http://$SERVER_API/server/invites/$id/package/linux-x86_64")
    web_package "$id" "$WORK/pkg-web"
    web_pkg=$(stat -c %s "$WORK/pkg-web")
    if [[ $api_pkg == 200*retail-office-linux* ]] && [ "$(stat -c %s "$WORK/pkg-api")" = "$web_pkg" ]; then
        echo "  the local API hands out the same installer ($api_pkg)"
    else
        echo "  local API installer: $api_pkg, $(stat -c %s "$WORK/pkg-api") bytes against $web_pkg"; ok=0
    fi
    local refused
    # From a user who is neither root nor in the retail group (on Linux the
    # daemon lets those two in by the socket's owner, token or not)
    refused=$(runuser -u nobody -- curl -s -m 5 -o /dev/null -w '%{http_code}' -X POST -H 'X-Retail-Local: 1' \
        "http://$SERVER_API/server/invites/$id/package/linux-x86_64")
    [ "$refused" = 403 ] && echo "  and refuses it to other users without the token" || { echo "  without the token: HTTP $refused"; ok=0; }
    [ "$ok" = 1 ]
}

# Self-update from a release mirror over HTTPS (own certificate, trusted
# through RETAIL_CA_FILE): retaild runs from a copy of the programs, finds
# 9.9.9, fetches its installer, checks it, puts the programs from it in place
# and exits for a restart
update_test() {
    local bin="$WORK/bin" rel="$WORK/rel" new="$WORK/new" api=127.0.0.1:41195 ok=1
    mkdir -p "$bin" "$new" "$rel/latest" "$rel/v9.9.9"
    for f in retaild retail retail-tray; do
        cp "$BIN/$f" "$bin/$f"
        cp "$BIN/$f" "$new/$f"
    done
    # So the replaced files can be told from the old ones
    printf 'new' >>"$new/retail"
    # The release's one installer for this system, made as the release workflow makes it
    python3 "$SCRIPTS/bundle.py" "$new/installer" "$new/retail-tray" retaild="$new/retaild" retail="$new/retail"
    python3 "$SCRIPTS/bundle.py" --deb "$rel/v9.9.9/retail-linux-x86_64.deb" "$new/installer" amd64 9.9.9
    echo 9.9.9 >"$rel/latest/VERSION"
    (cd "$rel/v9.9.9" && sha256sum -- * >SHA256SUMS)
    # A private CA (trusted through RETAIL_CA_FILE) and the mirror's certificate from it
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 -subj /CN=retail-test-ca \
        -keyout "$WORK/ca.key" -out "$WORK/ca.crt" 2>/dev/null
    openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj /CN=127.0.0.1 \
        -keyout "$WORK/rel.key" -out "$WORK/rel.csr" 2>/dev/null
    printf 'subjectAltName=IP:127.0.0.1\nbasicConstraints=CA:FALSE\n' >"$WORK/rel.ext"
    openssl x509 -req -in "$WORK/rel.csr" -CA "$WORK/ca.crt" -CAkey "$WORK/ca.key" -CAcreateserial -days 2 \
        -extfile "$WORK/rel.ext" -out "$WORK/rel.crt" 2>/dev/null
    python3 -c '
import functools, http.server, ssl, sys
h = functools.partial(http.server.SimpleHTTPRequestHandler, directory=sys.argv[1])
s = http.server.ThreadingHTTPServer(("127.0.0.1", 9443), h)
c = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
c.load_cert_chain(sys.argv[2], sys.argv[3])
s.socket = c.wrap_socket(s.socket, server_side=True)
s.serve_forever()' "$rel" "$WORK/rel.crt" "$WORK/rel.key" >"$WORK/mirror.log" 2>&1 &
    local mirror=$!
    sleep 0.5
    up() { RETAIL_API_TOKEN_FILE="$WORK/u.token" "$bin/retail" --api "$api" "$@"; }
    RETAIL_RELEASES=https://127.0.0.1:9443 RETAIL_CA_FILE="$WORK/ca.crt" RETAIL_API_TOKEN_FILE="$WORK/u.token" RETAIL_NO_PORTMAP=1 \
        "$bin/retaild" --state-dir "$WORK/ustate" --api "$api" --port 41695 --web-port 0 >"$WORK/update.log" 2>&1 &
    local daemon=$!
    for _ in $(seq 50); do up status >/dev/null 2>&1 && break; sleep 0.1; done

    local said
    said=$(up update --check 2>&1)
    echo "  check: $said"
    [[ $said == *"9.9.9 is available"* ]] || ok=0
    up update >/dev/null 2>&1 || { echo "  install refused"; ok=0; }
    local code=none
    for _ in $(seq 100); do
        if ! kill -0 "$daemon" 2>/dev/null; then wait "$daemon"; code=$?; break; fi
        sleep 0.1
    done
    echo "  retaild exited with $code to be restarted"
    [ "$code" = 75 ] || { ok=0; tail -5 "$WORK/update.log"; }
    cmp -s "$bin/retail" "$new/retail" && echo "  the programs were replaced from the installer" || { echo "  retail was not replaced"; ok=0; }
    ls "$bin" | grep -qE '\.(new|old)$' && { echo "  leftovers: $(ls "$bin")"; ok=0; }

    # A release whose installer does not match its checksum is refused
    printf 'tampered' >>"$rel/v9.9.9/retail-linux-x86_64.deb"
    cp "$BIN/retaild" "$bin/retaild.copy" && mv "$bin/retaild.copy" "$bin/retaild"
    RETAIL_RELEASES=https://127.0.0.1:9443 RETAIL_CA_FILE="$WORK/ca.crt" RETAIL_API_TOKEN_FILE="$WORK/u.token" RETAIL_NO_PORTMAP=1 \
        "$bin/retaild" --state-dir "$WORK/ustate" --api "$api" --port 41695 --web-port 0 >>"$WORK/update.log" 2>&1 &
    daemon=$!
    for _ in $(seq 50); do up status >/dev/null 2>&1 && break; sleep 0.1; done
    up update >/dev/null 2>&1
    local err=
    for _ in $(seq 100); do
        err=$(up status --json 2>/dev/null | jq -r '.update.error // empty')
        [ -n "$err" ] && break
        sleep 0.1
    done
    if [[ $err == *checksum* ]] && kill -0 "$daemon" 2>/dev/null && cmp -s "$bin/retaild" "$BIN/retaild"; then
        echo "  a tampered release is refused: $err"
    else
        echo "  tampered release: error '$err'"; ok=0
    fi
    kill "$daemon" "$mirror" 2>/dev/null
    [ "$ok" = 1 ]
}

# What each node knows, for DEBUG=1
debug_dump() {
    for s in A B; do
        echo "--- node $s"
        cli "$s" status --json 2>/dev/null \
            | jq -c '{self: .self_node.endpoints, peer_candidates: .peers[0].candidates, endpoint: .peers[0].endpoint, path: .peers[0].path, hs: .peers[0].last_handshake_secs}'
        grep -hE "STUN|dual_stack|endpoint|WARN|ERROR|relay|path" "$WORK/node$s.log" 2>/dev/null | sed 's/^.\{28\}//' | cut -c1-170 | head -12
    done
}

run_scenario() {
    local sc=$1 masq="" expect="direct"
    case $sc in
        symmetric | ipv6) masq="--random-fully" ;;
    esac
    case $sc in
        udp-blocked | symmetric | tcp443-only | udp443-only | recover | idle-relay | relay-load | control-drop | exit-relay | reality) expect="relay" ;;
        peer-relay) expect="relay" ;;
        proxy | inspect | cdn) expect="relay" ;;
        ipv6) expect="direct6" ;;
        nat64 | helper | helper-device) expect="any" ;;
    esac
    cleanup
    rm -rf "$WORK" && mkdir -p "$WORK"
    [ "$sc" = install ] && { install_test; return; }
    [ "$sc" = update ] && { update_test; return; }
    HOST_V6=0; [ "$sc" = ipv6 ] || [ "$sc" = nat64 ] && HOST_V6=1
    NAT64=0; [ "$sc" = nat64 ] && NAT64=1
    topology_up "$masq"
    block "$sc"

    local invite
    declare -A pid
    # Extra environment per node: B finds proxies in HTTPS_PROXY
    declare -A envs=([A]="" [B]="")
    case $sc in
        proxy) start_proxies; envs[B]="HTTPS_PROXY=http://u:p4ss@192.168.2.1:3128" ;;
        inspect)
            start_inspecting_proxies
            envs[A]="HTTPS_PROXY=http://192.168.1.1:3128"
            envs[B]="HTTPS_PROXY=http://192.168.2.1:3128" ;;
        nat64) start_nat64 ;;
        # A new namespace may inherit forwarding: B must not need it
        exit-userspace) envs[B]="RETAIL_USERSPACE_NAT=1"; nsx hB sysctl -qw net.ipv4.ip_forward=0 ;;
    esac
    if [ "$sc" = helper ]; then
        local code
        code=$(start_helper)
        [ -n "$code" ] || { echo "  helper node did not start"; tail -5 "$WORK/helper.log"; return 1; }
        for s in A B; do
            RUST_LOG="${RUST_LOG:-retaild=debug,retail_control=info}" start_node "$s"
            pid[$s]=$NODE_PID
        done
        sleep 0.5
        cli B server start --helper "$code" >/dev/null || { echo "  hosting on B failed"; return 1; }
        local linked=
        for _ in $(seq 100); do
            linked=$(cli B server status --json | jq -r '.helper_linked')
            [ "$linked" = true ] && break
            sleep 0.1
        done
        echo "  B linked to the helper: $linked"
        [ "$linked" = true ] || return 1
        invite=$(cli B server invite --group mine --yes 2>/dev/null)
        echo "  invite leads with $(invite_first_addr "$invite")"
        cli A up --invite "$invite" --hostname a >/dev/null || { echo "  A could not join through the helper"; return 1; }
    elif [ "$sc" = server-cli ]; then
        # Without a service manager here (--no-service); the rest as on a VPS
        local out
        out=$(RETAIL_API_TOKEN_FILE="$WORK/server.token" RETAIL_NO_PORTMAP=1 RETAIL_API=$SERVER_API \
            "$BIN/retaild" --state-dir "$WORK/server" install --server --dir "$WORK/sbin" --no-service 2>&1)
        echo "$out" | sed 's/^/  | /' | grep -vE "^  \| +retail1\." | head -8
        invite=$(echo "$out" | grep -oE 'retail1\.[A-Za-z0-9_-]+' | head -1)
        [ -n "$invite" ] || { echo "  no invite printed"; return 1; }
        [ -x "$WORK/sbin/retaild" ] && [ -x "$WORK/sbin/retail" ] || { echo "  programs not installed"; return 1; }
        [ "$(srv server status --json | jq -r .running)" = true ] || { echo "  server not running"; return 1; }
        [ "$(srv status --json | jq -r .state)" = needs_login ] || { echo "  the server joined its own network"; return 1; }
        local second
        second=$(srv server invite --group mine --yes 2>/dev/null)
        for s in A B; do
            RUST_LOG="${RUST_LOG:-retaild=debug}" start_node "$s"
            pid[$s]=$NODE_PID
        done
        cli A up --invite "$invite" --hostname a >/dev/null || { echo "  A could not join"; return 1; }
        cli B up --invite "$second" --hostname b >/dev/null || { echo "  B could not join"; return 1; }
    elif [ "$sc" = helper-device ]; then
        for s in A B; do
            RUST_LOG="${RUST_LOG:-retaild=debug,retail_control=info}" start_node "$s"
            pid[$s]=$NODE_PID
        done
        sleep 0.5
        cli B server start >/dev/null || { echo "  hosting on B failed"; return 1; }
        # C joined earlier (here: through a port forward that is taken away again)
        for t in "-t nat -I PREROUTING 1 -i wanB -p tcp --dport 443 -j DNAT --to-destination 192.168.2.10:443" \
                 "-I FORWARD 1 -i wanB -p tcp -d 192.168.2.10 --dport 443 -j ACCEPT"; do
            # shellcheck disable=SC2086
            nsx rB iptables $t
        done
        local code_b
        code_b=$(cli B server invite --reusable --group mine --yes 2>/dev/null)
        code_b=$(python3 -c 'import sys,json,base64; p,c=sys.argv[1].split(".",1); d=json.loads(base64.urlsafe_b64decode(c+"="*(-len(c)%4))); d["a"]=["198.51.101.2:443"]; print(p+"."+base64.urlsafe_b64encode(json.dumps(d,separators=(",",":")).encode()).decode().rstrip("="))' "$code_b")
        RETAIL_API_TOKEN_FILE="$WORK/C.token" RETAIL_NO_PORTMAP=1 RUST_LOG="${RUST_LOG:-retaild=debug,retail_control=info}" \
            "$BIN/retaild" --state-dir "$WORK/C" --api 127.0.0.1:41193 --port 41693 --web-port 0 >"$WORK/nodeC.log" 2>&1 &
        pid[C]=$!
        cc() { RETAIL_API_TOKEN_FILE="$WORK/C.token" "$BIN/retail" --api 127.0.0.1:41193 "$@"; }
        for _ in $(seq 50); do cc status >/dev/null 2>&1 && break; sleep 0.1; done
        cc up --invite "$code_b" --hostname c >/dev/null || { echo "  C could not join"; tail -5 "$WORK/nodeC.log"; return 1; }
        nsx rB iptables -t nat -D PREROUTING -i wanB -p tcp --dport 443 -j DNAT --to-destination 192.168.2.10:443
        nsx rB iptables -D FORWARD -i wanB -p tcp -d 192.168.2.10 --dport 443 -j ACCEPT
        echo "  C joined; B's server is unreachable from outside again"
        cli B server helper-device c >/dev/null || { echo "  making C the helper failed"; return 1; }
        cc trust helper >/dev/null || { echo "  C could not agree to it"; return 1; }
        local linked=
        for _ in $(seq 150); do
            linked=$(cli B server status --json | jq -r '.helper_device_linked')
            [ "$linked" = true ] && break
            sleep 0.1
        done
        echo "  B linked to its helper device C: $linked"
        [ "$linked" = true ] || { grep -i helper "$WORK/nodeC.log" | tail -5; return 1; }
        invite=$(cli B server invite --group mine --yes 2>/dev/null)
        echo "  invite leads with $(invite_first_addr "$invite")"
        cli A up --invite "$invite" --hostname a >/dev/null || { echo "  A could not join through C"; return 1; }
    elif [[ $sc == host-* || $sc == mesh-fallback ]]; then
        NATPMP=yes; [ "$sc" = host-upnp ] && NATPMP=no
        start_upnp_router B
        for s in A B; do
            RUST_LOG="${RUST_LOG:-retaild=debug,retail_control=info}" start_node "$s"
            pid[$s]=$NODE_PID
        done
        sleep 0.5
        cli B server start >/dev/null || { echo "  hosting on B failed"; return 1; }
        local public=
        for _ in $(seq 100); do
            public=$(cli B server status --json | jq -r '.public // empty')
            [ -n "$public" ] && break
            sleep 0.1
        done
        echo "  router: $(cli B server status --json | jq -r '.port_mapping // "nothing"'), public address ${public:-none}"
        [ "$public" = 198.51.101.2:443 ] || { echo "  expected the router's public address 198.51.101.2:443"; return 1; }
        invite=$(cli B server invite --group mine --yes 2>/dev/null)
        echo "  invite leads with $(invite_first_addr "$invite")"
        cli A up --invite "$invite" --hostname a >/dev/null || { echo "  A could not join from outside"; return 1; }
    else
        if [ "$sc" = reality ]; then
            start_camouflage
            server_start 443 --reality "www.camouflage.test=203.0.113.81:8443"
        elif [ "$sc" = cdn ]; then
            # The edge listens on 8443: the server holds 443 on every address here
            server_start 443 --front https://cdn.test:8443
            start_cdn
        elif [ "$sc" = expire ]; then
            # Days of a second, so keys expire within the test
            RETAIL_DAY_SECONDS=1 server_start 443
        else
            server_start 443
        fi
        invite=$(server_invite)
        [ -n "$invite" ] || { echo "  server did not start"; tail -5 "$WORK/control.log"; return 1; }
        for s in A B; do
            # shellcheck disable=SC2086
            if [ "$sc$s" = sshB ]; then start_unit; else start_node "$s" ${envs[$s]}; fi
            pid[$s]=$NODE_PID
        done
        sleep 0.5
        [ "$sc" = proxy ] && cli A set --proxy http://u:p4ss@192.168.1.1:3128 >/dev/null
        cli A up --invite "$invite" --hostname a >/dev/null || { echo "  up A failed"; return 1; }
        cli B up --invite "$invite" --hostname b >/dev/null || { echo "  up B failed"; return 1; }
        if [ "$sc" = peer-relay ]; then
            RETAIL_API_TOKEN_FILE="$WORK/C.token" RETAIL_NO_PORTMAP=1 RUST_LOG="${RUST_LOG:-retaild=debug}" \
                "$BIN/retaild" --state-dir "$WORK/C" --api 127.0.0.1:41193 --port 41693 --web-port 0 >"$WORK/nodeC.log" 2>&1 &
            pid[C]=$!
            for _ in $(seq 50); do cc status >/dev/null 2>&1 && break; sleep 0.1; done
            cc set --relay-for-others >/dev/null || { echo "  C: relay option refused"; return 1; }
            cc up --invite "$invite" --hostname c >/dev/null || { echo "  C could not join"; return 1; }
        fi
    fi
    local ip_b took path ok=1
    ip_b=$(cli B ip)
    # Through REALITY, joining waits out the blocked plain-HTTPS attempt first
    local limit=$CONNECT_TIMEOUT
    [ "$sc" = reality ] && limit=40
    # HTTP polling starts after the faster ways have failed
    [ "$sc" = inspect ] && limit=20
    [ "$sc" = nat64 ] || [[ $sc == helper* ]] && limit=15
    if took=$(wait_ping "$ip_b" "$limit"); then
        path=$(path_of A)
        printf "  connected after %ss, path: %s (%s), total %s bytes\n" "$took" "$path" "$(reason_of A)" "$(usage_of A)"
        sleep 2
        local idle_a idle_b
        idle_a=$(awk '/^VmRSS/ {print $2}' "/proc/${pid[A]}/status" 2>/dev/null)
        idle_b=$(awk '/^VmRSS/ {print $2}' "/proc/${pid[B]}/status" 2>/dev/null)
        printf "  idle RSS: A %.1f MiB, B %.1f MiB\n" "$(awk -v k="${idle_a:-0}" 'BEGIN{print k/1024}')" "$(awk -v k="${idle_b:-0}" 'BEGIN{print k/1024}')"
        [ "${idle_a:-0}" -le "$IDLE_LIMIT_KB" ] || { echo "  idle RSS of A above 20 MiB"; ok=0; }
        # A device hosting the network also runs the server
        local limit_b=$IDLE_LIMIT_KB
        [[ $sc == host-* || $sc == helper || $sc == mesh-fallback ]] && limit_b=$((20 * 1024))
        [ "${idle_b:-0}" -le "$limit_b" ] || { echo "  idle RSS of B above $((limit_b / 1024)) MiB"; ok=0; }
    else
        path=$(path_of A)
        printf "  NO CONNECTION within %ss (path: %s)\n" "$CONNECT_TIMEOUT" "$path"
        ok=0
    fi
    if [ "$ok" = 1 ]; then
        case $expect in
            direct) [[ $path == direct\ [0-9]* ]] || { echo "  expected a direct IPv4 path"; ok=0; } ;;
            direct6) [[ $path == direct\ \[* ]] || { echo "  expected a direct IPv6 path"; ok=0; } ;;
            relay) [[ $path == relay* ]] || { echo "  expected a relay path"; ok=0; } ;;
        esac
        local via_a via_b
        via_a=$(cli A status --json | jq -r '.control_via // "-"')
        via_b=$(cli B status --json | jq -r '.control_via // "-"')
        echo "  control: A $via_a, B $via_b"
        case $sc in
            proxy) [[ $via_a == *"via proxy http://192.168.1.1:3128"* && $via_b == *"via proxy http://192.168.2.1:3128"* ]] || { echo "  expected both through their proxy"; ok=0; } ;;
            inspect) [[ $via_a == "HTTP polling"*"via proxy"* ]] || { echo "  expected HTTP polling through the proxy"; ok=0; } ;;
            cdn) [[ $via_a == *"https://cdn.test:8443"* ]] || { echo "  expected a tunnel through the CDN"; ok=0; } ;;
            nat64) grep -q "NAT64" "$WORK/nodeA.log" && echo "  A found the NAT64 prefix" || { echo "  A did not find NAT64"; ok=0; } ;;
        esac
        nsx hB iperf3 -s -D -B "$ip_b" >/dev/null; sleep 0.3
        local bw
        bw=$(nsx hA timeout 20 iperf3 -c "$ip_b" -t 4 -J 2>/dev/null | jq -r '.end.sum_received.bits_per_second / 1e6 | floor' 2>/dev/null)
        echo "  iperf3 A->B: ${bw:-failed} Mbit/s"
        pkill -x iperf3 || true
        [ "$sc" = relay-load ] && { relay_load_checks "$ip_b" || ok=0; }
    fi
    if [ "$sc" = direct ] && [ "$ok" = 1 ]; then
        # Changes from users other than root and the retail group, without
        # the API token, are refused
        local code
        code=$(ip netns exec hA runuser -u nobody -- curl -s -m 5 -o /dev/null -w '%{http_code}' -X POST -H 'X-Retail-Local: 1' \
            http://127.0.0.1:41112/down)
        if [ "$code" = 403 ]; then
            echo "  local API refuses other users' changes without the token"
        else
            echo "  local API answered another user's change with HTTP $code"; ok=0
        fi
        ip netns exec hA env RETAIL_API_TOKEN_FILE=/nonexistent "$BIN/retail" status >/dev/null || { echo "  status needs no token"; ok=0; }
        files_checks "$ip_b" || ok=0
        lifecycle_checks "$ip_b" || ok=0
    fi
    if [ "$sc" = peer-relay ] && [ "$ok" = 1 ]; then
        peer_relay_checks "$ip_b" || ok=0
    fi
    if [ "$sc" = magicdns ] && [ "$ok" = 1 ]; then
        magicdns_checks "$ip_b" || ok=0
    fi
    if [ "$sc" = mesh-cidr ] && [ "$ok" = 1 ]; then
        mesh_cidr_checks "$ip_b" || ok=0
    fi
    if [ "$sc" = acl ] && [ "$ok" = 1 ]; then
        acl_checks "$ip_b" || ok=0
    fi
    if [ "$sc" = ssh ] && [ "$ok" = 1 ]; then
        ssh_checks || ok=0
        pid[B]=$(systemctl show -p MainPID --value retaild-netns)
    fi
    if [ "$sc" = switch ] && [ "$ok" = 1 ]; then
        switch_checks "$ip_b" || ok=0
    fi
    if [ "$sc" = subnet ] && [ "$ok" = 1 ]; then
        subnet_checks "$ip_b" || ok=0
    fi
    if [ "$sc" = expire ] && [ "$ok" = 1 ]; then
        expire_checks "$ip_b" "$invite" || ok=0
    fi
    if [ "$sc" = restore ] && [ "$ok" = 1 ]; then
        restore_checks "$ip_b" || ok=0
    fi
    if [ "$sc" = rekey ] && [ "$ok" = 1 ]; then
        soak "$ip_b" || ok=0
    fi
    if [[ $sc == exit* ]] && [ "$ok" = 1 ]; then
        exit_checks "$sc" "$ip_b" || ok=0
    fi
    if [ "$sc" = reality ] && [ "$ok" = 1 ]; then
        grep -q "REALITY" "$WORK/nodeA.log" && echo "  A reached the server through REALITY" || { echo "  A did not use REALITY"; ok=0; }
        # An active probe (not a REALITY client) naming the website gets the website
        local page
        page=$(nsx hA curl -sk -m 5 --resolve www.camouflage.test:443:198.51.100.1 https://www.camouflage.test/ | head -c 2000)
        if echo "$page" | grep -q "s_server"; then
            echo "  a probe of the server got the real website"
        else
            echo "  a probe of the server did NOT get the website"; ok=0
        fi
        # Plain HTTPS to the server really is blocked here
        nsx hA curl -sk -m 3 -o /dev/null https://198.51.100.1/health && { echo "  plain HTTPS was not blocked (harness error)"; ok=0; }
    fi
    if [ "$sc" = host-nat ] && [ "$ok" = 1 ]; then
        web_checks "$ip_b" || ok=0
    fi
    if [[ $sc == host-* ]] && [ "$ok" = 1 ]; then
        cli B server stop >/dev/null
        local down=0
        for i in $(seq 80); do
            [ "$(cli A status --json | jq -r .control_connected)" = false ] && { down=$i; break; }
            sleep 0.1
        done
        if [ "$down" -gt 0 ]; then echo "  server stopped: A disconnected after $(awk -v t="$down" 'BEGIN{printf "%.1f", t/10}')s"; else echo "  A still connected 8s after the server stopped"; ok=0; fi
        local left
        left=$(nsx rB iptables-legacy -t nat -S MINIUPNPD | grep -c -- '-A MINIUPNPD')
        [ "$left" = 0 ] && echo "  router mappings removed" || { echo "  $left router mappings left behind"; ok=0; }
        # What the tray app tells the user: nothing listens there now (the
        # router's address stays silent until its 10 s timeout; the mesh
        # address answers at once)
        local why="" t=0
        for i in $(seq 150); do
            why=$(cli A status --json | jq -r '.problem.reason // empty')
            [ "$why" = refused ] && { t=$i; break; }
            sleep 0.1
        done
        [ "$why" = refused ] && echo "  A says why after $(awk -v t="$t" 'BEGIN{printf "%.1f", t/10}')s: $why" || { echo "  A gave '$why' as the reason, not refused"; ok=0; }
        cli B server start >/dev/null
        local up=0
        for i in $(seq 300); do
            [ "$(cli A status --json | jq -r .control_connected)" = true ] && { up=$i; break; }
            sleep 0.1
        done
        if [ "$up" -gt 0 ]; then echo "  server started again: A reconnected after $(awk -v t="$up" 'BEGIN{printf "%.1f", t/10}')s"; else echo "  A did not reconnect within 30s"; ok=0; fi
        nsx hA ping -c3 -i0.2 -q "$ip_b" | grep -q " 0% packet loss" || { echo "  no ping after the restart"; ok=0; }
    fi
    if [ "$sc" = mesh-fallback ] && [ "$ok" = 1 ]; then
        # B tells the devices its mesh address (last) once it has one
        sleep 8
        # Both ways, as when cloudflared goes: silence, no reset
        nsx rB iptables -I FORWARD 1 -i wanB -p tcp -j DROP
        nsx rB iptables -I FORWARD 1 -o wanB -p tcp -j DROP
        local down=0 up=0
        for i in $(seq 450); do
            [ "$(cli A status --json | jq -r .control_connected)" = false ] && { down=$i; break; }
            sleep 0.1
        done
        echo "  TCP to B cut: A lost the server after $(awk -v t="$down" 'BEGIN{printf "%.1f", t/10}')s"
        sleep 2
        echo "  A says why: $(cli A status --json | jq -r '.problem.reason // "nothing"')"
        for i in $(seq 600); do
            [ "$(cli A status --json | jq -r .control_connected)" = true ] && { up=$i; break; }
            sleep 0.1
        done
        local via
        via=$(grep "control connection established" "$WORK/nodeA.log" | tail -1 | grep -oE 'addr=[^ ]+')
        if [ "$up" -gt 0 ] && [[ $via == "addr=$ip_b:"* ]]; then
            echo "  A found the server through the mesh after $(awk -v t="$up" 'BEGIN{printf "%.1f", t/10}')s: $via"
        else
            echo "  A did not reach the server through the mesh (connected: $up, via: $via)"; ok=0
            grep -E "control connection" "$WORK/nodeA.log" | tail -3
        fi
        nsx hA ping -c3 -i0.2 -q "$ip_b" | grep -q " 0% packet loss" || { echo "  no ping after finding the server again"; ok=0; }
    fi
    if [ "$sc" = idle-relay ] && [ "$ok" = 1 ]; then
        sleep 40
        local pa pb
        pa=$(path_of A); pb=$(path_of B)
        echo "  after 40 s idle: A sees '$pa', B sees '$pb'"
        [[ $pa == relay* && $pb == relay* ]] || { echo "  relay path not kept while idle"; ok=0; }
        nsx hA ping -c5 -i0.2 -q "$ip_b" | grep -q " 0% packet loss" || { echo "  packet loss when resuming"; ok=0; }
    fi
    if [[ $sc == failover* ]] && [ "$ok" = 1 ]; then
        # 0.1 s pings for 20 s, with UDP cut 3 s in
        nsx hA ping -i0.1 -c200 -W1 -q "$ip_b" >"$WORK/ping.txt" 2>&1 &
        local pp=$!
        sleep 3
        case $sc in
            failover) block udp-blocked ;;
            failover-a | failover-b)
                local site=${sc#failover-}; site=${site^^}
                nsx "r$site" iptables -I FORWARD 1 -i "lan$site" -p udp -j DROP
                nsx "r$site" ip6tables -I FORWARD 1 -i "lan$site" -p udp -j DROP ;;
        esac
        wait $pp
        local rcvd lost
        rcvd=$(grep -oE '[0-9]+ received' "$WORK/ping.txt" | cut -d' ' -f1)
        lost=$((200 - ${rcvd:-0}))
        echo "  outage after UDP was cut: ~$(awk -v l="$lost" 'BEGIN { printf "%.1f", l / 10 }')s, now $(path_of A) ($(reason_of A))"
        [ "$lost" -le 60 ] || { echo "  failover too slow"; ok=0; }
        [[ $(path_of A) == relay* ]] || { echo "  not on the relay after failover"; ok=0; }
        if [ "$sc" != failover ]; then
            # Lift the one-sided cut, after which both sides must go direct again
            local site=${sc#failover-}; site=${site^^}
            nsx "r$site" iptables -D FORWARD -i "lan$site" -p udp -j DROP
            nsx "r$site" ip6tables -D FORWARD -i "lan$site" -p udp -j DROP
            nsx hA ping -i0.2 -c75 -q "$ip_b" >/dev/null 2>&1 &
            local up=0
            for i in $(seq 15); do
                sleep 1
                if [[ $(path_of A) == direct* ]] && [[ $(path_of B) == direct* ]]; then up=$i; break; fi
            done
            pkill -f "ping -i0.2 -c75" || true
            if [ "$up" -gt 0 ]; then echo "  back to direct ${up}s after the cut was lifted"; else echo "  did NOT return to direct within 15s"; ok=0; fi
        fi
    fi
    if [ "$sc" = control-drop ] && [ "$ok" = 1 ]; then
        # The control connection's packets vanish (no RST), as when a NAT
        # forgets the flow, and then the path comes back
        for t in iptables ip6tables; do
            nsx rA $t -I FORWARD 1 -p tcp --dport 443 -j DROP
            nsx rA $t -I FORWARD 1 -p tcp --sport 443 -j DROP
        done
        sleep 30
        for t in iptables ip6tables; do
            nsx rA $t -D FORWARD -p tcp --dport 443 -j DROP
            nsx rA $t -D FORWARD -p tcp --sport 443 -j DROP
        done
        local back
        if back=$(wait_ping "$ip_b" 40); then
            echo "  relay back ${back}s after the control path returned"
            awk -v b="$back" 'BEGIN { exit !(b <= 20) }' || { echo "  recovery too slow"; ok=0; }
        else
            echo "  relay did NOT come back within 40s"; ok=0
        fi
    fi
    if [ "$sc" = recover ] && [ "$ok" = 1 ]; then
        unblock_udp
        local up=0
        for i in $(seq 60); do
            sleep 1
            if [[ $(path_of A) == direct* ]] && [[ $(path_of B) == direct* ]]; then up=$i; break; fi
        done
        if [ "$up" -gt 0 ]; then echo "  upgraded to direct ${up}s after the block was lifted"; else echo "  did NOT return to a direct path within 60s"; ok=0; fi
        nsx hA ping -c5 -i0.2 -q "$ip_b" | grep -q " 0% packet loss" || { echo "  packet loss after upgrade"; ok=0; }
    fi
    for s in A B; do
        local hwm
        hwm=$(awk '/^VmHWM/ {print $2}' "/proc/${pid[$s]}/status" 2>/dev/null || echo 0)
        if [ "${hwm:-0}" -gt "$PEAK_LIMIT_KB" ]; then echo "  node $s peak RSS ${hwm} kB exceeds 20 MiB"; ok=0; fi
        printf "  node %s peak RSS %.1f MiB\n" "$s" "$(echo "${hwm:-0}" | awk '{print $1/1024}')"
    done
    [ "$ok" = 1 ]
}

[ "${KEEP:-0}" = 1 ] || trap cleanup EXIT
if [ "$WHICH" = all ]; then
    set -- direct udp-blocked relay-load symmetric tcp443-only udp443-only ipv6 recover idle-relay failover failover-a failover-b control-drop exit exit-userspace exit-relay exit-offline host-nat host-upnp reality proxy inspect cdn nat64 helper helper-device peer-relay mesh-fallback magicdns mesh-cidr acl ssh subnet expire restore server-cli switch install update
else
    set -- "$WHICH"
fi
results=()
for sc in "$@"; do
    echo "== $sc"
    if run_scenario "$sc"; then results+=("PASS $sc"); else results+=("FAIL $sc"); fi
done
[ "${DEBUG:-0}" = 1 ] && debug_dump
echo "== summary"
printf '  %s\n' "${results[@]}"
printf '%s\n' "${results[@]}" | grep -q FAIL && exit 1 || exit 0
