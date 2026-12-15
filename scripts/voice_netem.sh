#!/usr/bin/env bash
# Real-time voice test through tc netem between two isolated network
# namespaces (host firewall untouched; needs sudo).
#   scripts/voice_netem.sh "delay 5ms 10ms distribution normal loss 2%"
set -euo pipefail
cd "$(dirname "$0")/.."
PY=${PY:-$PWD/.venv/bin/python}
NETEM=${1:-"delay 1ms"}
cleanup() { sudo ip netns del wvA 2>/dev/null || true; sudo ip netns del wvB 2>/dev/null || true; }
trap cleanup EXIT
cleanup
sudo ip netns add wvA
sudo ip netns add wvB
sudo ip link add wv0 netns wvA type veth peer name wv1 netns wvB
sudo ip -n wvA addr add 10.254.77.1/30 dev wv0
sudo ip -n wvB addr add 10.254.77.2/30 dev wv1
sudo ip -n wvA link set wv0 up
sudo ip -n wvB link set wv1 up
sudo ip netns exec wvB tc qdisc add dev wv1 root netem $NETEM
echo "netem: $NETEM"
sudo ip netns exec wvA "$PY" scripts/voice_realtime.py --recv 47900 &
RX=$!
sleep 1.5
sudo ip netns exec wvB "$PY" scripts/voice_realtime.py --send 10.254.77.1:47900
wait $RX
