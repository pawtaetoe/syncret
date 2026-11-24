#!/usr/bin/env bash
# two containers on one docker network pair and sync with relays off,
# then find each other again after both change address
# usage: docker/test/mdns.sh [binary], KEEP=1 leaves the containers, WAIT and RUST_LOG tune it
set -euo pipefail

BIN=$(realpath "${1:-target/debug/syncret}")
NET=syncret-mdns-test
PC=syncret-test-pc
LAPTOP=syncret-test-laptop

cleanup() {
    docker rm -f "$PC" "$LAPTOP" >/dev/null 2>&1 || true
    docker network rm "$NET" >/dev/null 2>&1 || true
}
[ -n "${KEEP:-}" ] || trap cleanup EXIT
cleanup

docker network create --subnet 172.30.0.0/24 "$NET" >/dev/null
for pair in "$PC 172.30.0.10" "$LAPTOP 172.30.0.11"; do
    set -- $pair
    docker run -d --name "$1" --network "$NET" --ip "$2" \
        -v "$BIN:/usr/local/bin/syncret:ro" ubuntu:24.04 sleep infinity >/dev/null
done

# starts the node in the background, keeping its pid to stop it later
start_node() {
    docker exec -d -e RUST_LOG="${RUST_LOG:-info}" "$1" sh -c 'echo $$ > /root/node.pid; RUST_LOG=${RUST_LOG:-info} exec syncret node --no-relays >>/root/node.log 2>&1'
}

# waits until a file in a container holds the expected text
wait_for() {
    local container=$1 file=$2 want=$3
    for _ in $(seq 1 ${WAIT:-120}); do
        if [ "$(docker exec "$container" cat "$file" 2>/dev/null)" = "$want" ]; then
            return 0
        fi
        sleep 1
    done
    echo "FAIL: $file on $container never became $want" >&2
    docker exec "$PC" tail -20 /root/node.log >&2 || true
    docker exec "$LAPTOP" tail -20 /root/node.log >&2 || true
    exit 1
}

docker exec "$PC" syncret init --name pc >/dev/null
start_node "$PC"
sleep 3
TICKET=$(docker exec "$PC" syncret pair --admin 2>/dev/null)
docker exec "$LAPTOP" syncret join "$TICKET" --name laptop --no-relays
start_node "$LAPTOP"

docker exec "$PC" sh -c 'mkdir -p /root/.config/syncret /root/notes
printf "[[item]]\nname = \"notes\"\nkind = \"file\"\nlinux = \"~/notes\"\n" > /root/.config/syncret/syncret.toml
echo one > /root/notes/a.txt'
wait_for "$LAPTOP" /root/notes/a.txt one
echo "synced over the docker network with relays off"

# both stop and move to new addresses, so only discovery can bring them together
for c in "$PC" "$LAPTOP"; do
    docker exec "$c" sh -c 'kill $(cat /root/node.pid)'
done
docker network disconnect "$NET" "$PC"
docker network disconnect "$NET" "$LAPTOP"
docker network connect --ip 172.30.0.20 "$NET" "$PC"
docker network connect --ip 172.30.0.21 "$NET" "$LAPTOP"
start_node "$PC"
start_node "$LAPTOP"
docker exec "$PC" sh -c 'sleep 2; echo two > /root/notes/a.txt'
wait_for "$LAPTOP" /root/notes/a.txt two
echo "found again through mdns after both changed address"
echo PASS
