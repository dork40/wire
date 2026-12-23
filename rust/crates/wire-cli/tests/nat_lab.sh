#!/bin/sh
# Two home networks behind routers, on a small internet of their own. Run inside `unshare -rnm`:
# nothing here can touch, or be reached from, the computer's real network.
#
#   nat_lab.sh open|relay-only|lan <command...>
#
#   netns a 192.168.11.2 -- nata 203.0.113.11 --+
#                                               +-- 203.0.113.1 (this shell: servers)
#   netns b 192.168.12.2 -- natb 203.0.113.12 --+
#
# With relay-only the routers forward to and from 203.0.113.1 and nowhere else.
# With lan there are no routers: a is 203.0.113.11 and b is 203.0.113.12.
set -e
paths=$1
shift
mount -t tmpfs tmpfs /run
mkdir /run/netns
hosts=/run/hosts
echo "127.0.0.1 localhost
203.0.113.1 stun.l.google.com stun1.l.google.com" > $hosts
mount --bind $hosts /etc/hosts
ip link set lo up
ip link add br0 type bridge
ip addr add 203.0.113.1/24 dev br0
ip link set br0 up
# Everything else goes nowhere, silently, as on the internet. Without a route coturn drops the session
# of whoever asks it to reach a private address, which every client does.
ip link add nowhere type dummy
ip link set nowhere up
ip route add default dev nowhere
number=11
if [ "$paths" = lan ]; then
    for side in a b; do
        ip netns add $side
        ip link add wan$side type veth peer name eth0 netns $side
        ip link set wan$side master br0 up
        ip -n $side addr add 203.0.113.$number/24 dev eth0
        ip -n $side link set lo up
        ip -n $side link set eth0 up
        number=$((number + 1))
    done
fi
for side in $([ "$paths" = lan ] || echo a b); do
    ip netns add $side
    ip netns add nat$side
    ip link add wan$side type veth peer name wan netns nat$side
    ip link set wan$side master br0 up
    ip -n nat$side link add lan type veth peer name eth0 netns $side
    ip -n nat$side addr add 203.0.113.$number/24 dev wan
    ip -n nat$side addr add 192.168.$number.1/24 dev lan
    ip -n $side addr add 192.168.$number.2/24 dev eth0
    for link in "nat$side lo" "nat$side wan" "nat$side lan" "$side lo" "$side eth0"; do
        ip -n ${link% *} link set ${link#* } up
    done
    ip -n $side route add default via 192.168.$number.1
    ip netns exec nat$side sh -c 'echo 1 > /proc/sys/net/ipv4/ip_forward'
    ip netns exec nat$side nft -f - <<RULES
table ip home {
    chain input { type filter hook input priority 0; iifname "wan" drop; }
    chain forward {
        type filter hook forward priority 0; policy drop;
        $([ "$paths" = relay-only ] && echo 'ip saddr != 203.0.113.1 ip daddr != 203.0.113.1 drop')
        iifname "lan" accept
        ct state established,related accept
    }
    chain out { type nat hook postrouting priority 100; oifname "wan" masquerade; }
}
RULES
    number=$((number + 1))
done
# A bridge needs a moment before it forwards.
ip netns exec a ping -q -c 1 -w 10 203.0.113.1 > /dev/null
ip netns exec b ping -q -c 1 -w 10 203.0.113.1 > /dev/null
exec "$@"
