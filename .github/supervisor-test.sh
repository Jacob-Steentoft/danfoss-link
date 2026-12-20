#!/usr/bin/env bash
# Installs the add-on under a real Supervisor, in Home Assistant's own app devcontainer, with its TCP
# token switched off and the Mosquitto broker app beside it, and checks it against the fake relay and
# controller (`fake_grid`):
#
# 1. without a pairing code it says how to pair and keeps running;
# 2. with the fake's code it pairs, gets the broker from the Supervisor over its socket, and its
#    thermostats appear in Home Assistant;
# 3. it stops within the Supervisor's timeout, and the Supervisor saw no call over TCP.
#
# The add-on is installed as a user gets it, from an image (pulled from a registry inside the
# devcontainer). The test's copy of `config.yaml` names that image, switches the TCP token off and
# points the add-on at the fake relay with `DANFOSS_RELAY` in `environment`.
#
# Needs Docker that can run privileged containers, the add-on's image (`ADDON_IMAGE`, default
# `danfoss-link-bridge-addon:ci`) and a static `fake_grid` (`FAKE_GRID`).
set -euo pipefail

devcontainer=ghcr.io/home-assistant/devcontainer:6-apps@sha256:9c08de75a4d91938dab76d44846a2d297d4ce92bf80024ff15a4f6dff766855e
container=danfoss-link-supervisor-test
addon_dir=danfoss_link_bridge
local_image=${ADDON_IMAGE:-danfoss-link-bridge-addon:ci}
fake_grid=${FAKE_GRID:-target/x86_64-unknown-linux-musl/release/examples/fake_grid}
slug=local_$(sed -n 's/^slug: *//p' "$addon_dir/config.yaml")
version=$(sed -n 's/^version: *"\(.*\)"$/\1/p' "$addon_dir/config.yaml")
registry=localhost:5000
image=$registry/test/danfoss-link-bridge-addon
# The gateway of the Supervisor's network `hassio`, where the add-on reaches the devcontainer.
gateway=172.30.32.1
relay_port=14443
# The code `fake_grid` shows by default.
code=0012-3456-7890
stop_timeout=$(sed -n 's/^timeout: *//p' "$addon_dir/config.yaml")
stop_timeout=${stop_timeout:-10}
ha_url=
client_id=
ha_token=

inside() { docker exec "$container" "$@"; }
ha() { inside docker exec hassio_cli ha "$@"; }
log() { ha apps logs "$slug" | sed 's/\x1b\[[0-9;]*m//g'; }
supervisor_api() {
  local token
  token=$(inside docker exec hassio_cli printenv SUPERVISOR_TOKEN)
  inside curl -fsS -X POST -H "Authorization: Bearer $token" -H "Content-Type: application/json" \
    --data "$2" "http://172.30.32.2$1"
}
ha_api() {
  local method=$1 path=$2
  shift 2
  inside curl -fsS -X "$method" -H "Authorization: Bearer $ha_token" \
    -H "Content-Type: application/json" "$@" "$ha_url$path"
}

wait_for() {
  local what=$1 seconds=$2
  shift 2
  local deadline=$((SECONDS + seconds))
  until "$@" >/dev/null 2>&1; do
    if ((SECONDS > deadline)); then
      echo "::error::$what: not ready within ${seconds}s"
      echo "::group::The last try"; "$@" || true; echo "::endgroup::"
      return 1
    fi
    sleep 5
  done
  echo "$what: ready after ${SECONDS}s"
}

expect() {
  local text=$1 lines=$2
  if ! grep -qF -- "$text" <<<"$lines"; then
    echo "::error::the add-on's log lacks: $text"
    return 1
  fi
  echo "found: $text"
}

refuse() {
  local text=$1 lines=$2
  if grep -qF -- "$text" <<<"$lines"; then
    echo "::error::the add-on's log has: $text"
    return 1
  fi
}

fail() {
  echo "::error::$1"
  return 1
}

report() {
  echo "::group::The add-on's log"; log || true; echo "::endgroup::"
  echo "::group::The fake relay's log"; inside cat /var/log/fake_grid.log || true; echo "::endgroup::"
  echo "::group::The Supervisor's log"; ha supervisor logs --lines 200 || true; echo "::endgroup::"
  echo "::group::Home Assistant's log"; ha core logs --lines 200 || true; echo "::endgroup::"
  echo "::group::The containers in the devcontainer"
  inside docker ps -a --format '{{.Names}} {{.Image}} {{.Status}} {{.Networks}}' || true
  inside sh -c 'ss -ltnp 2>/dev/null || netstat -ltnp 2>/dev/null' || true
  echo "::endgroup::"
}

core_runs() { ha core info --raw-json | jq -e '.data.version | startswith("20")' && ha core stats; }
started() { ha apps info "$1" --raw-json | jq -e '.data.state == "started"'; }
installed() { ha apps info "$1" --raw-json | jq -e '.data.version != null'; }
log_has() { log | grep -qF -- "$1"; }
last_run() { log | awk '/starting as a Home Assistant add-on/ { run = "" } { run = run $0 "\n" } END { printf "%s", run }'; }
# Home Assistant's address: port 8123 may redirect to the one it serves on.
onboarding_open() {
  local answer
  answer=$(inside curl -sSL -m 10 -w '\n%{url_effective}' http://127.0.0.1:8123/api/onboarding)
  echo "$answer"
  head -n -1 <<<"$answer" | jq -e 'any(.[]; .step == "user")' || return 1
  ha_url=$(tail -n 1 <<<"$answer")
  ha_url=${ha_url%/api/onboarding}
}
grid_up() { inside grep -qF "fake grid is up" /var/log/fake_grid.log; }
registry_up() { inside curl -fsS "http://$registry/v2/"; }
mqtt_entry() { ha_api GET "/api/config/config_entries/entry?domain=mqtt" | jq -e 'length == 1'; }
# The MQTT integration, set up the way a user does with the Mosquitto app running: the "addon" step
# of its flow, which takes the broker from the Supervisor's discovery.
set_up_mqtt() {
  mqtt_entry && return 0
  local flow
  flow=$(ha_api POST /api/config/config_entries/flow --data '{"handler": "mqtt"}')
  if jq -e '.type == "menu"' <<<"$flow"; then
    ha_api POST "/api/config/config_entries/flow/$(jq -r .flow_id <<<"$flow")" \
      --data '{"next_step_id": "addon"}'
  fi
  mqtt_entry
}
bridge_climates() {
  ha_api GET /api/states |
    jq '[.[] | select((.entity_id | startswith("climate.")) and
                      (.attributes.friendly_name // "" | startswith("Danfoss Link")))]'
}
# Three rooms in the fake, and the living room's temperature (20.6) read through the bridge.
thermostats() {
  bridge_climates | jq -e 'length == 3 and any(.[]; .attributes.current_temperature == 20.6)'
}

work=$(mktemp -d)
tar -cf - repository.yaml "$addon_dir" | tar -xf - -C "$work"
sed -i "s#^image:.*#image: $image#" "$work/$addon_dir/config.yaml"
cat >>"$work/$addon_dir/config.yaml" <<EOF
supervisor_api_tcp: false
environment:
  DANFOSS_RELAY: "$gateway:$relay_port"
EOF

docker run -d --name "$container" --privileged \
  -e SUPERVISOR_CHANNEL=stable \
  -v "$work:/mnt/supervisor/apps/local/app-under-test" \
  -v danfoss-link-test-docker:/var/lib/docker \
  -v danfoss-link-test-containerd:/var/lib/containerd \
  -v danfoss-link-test-supervisor:/mnt/supervisor \
  --tmpfs /tmp \
  "$devcontainer" >/dev/null
trap 'report' ERR

wait_for "Docker in the devcontainer" 300 inside docker info
inside bash -c 'nohup supervisor_run >/var/log/supervisor_run.log 2>&1 &'
wait_for "the Supervisor" 900 ha supervisor info
wait_for "Home Assistant" 1800 core_runs
ha core info --raw-json | jq -r '"Home Assistant " + .data.version'
ha supervisor info --raw-json | jq -r '"Supervisor " + .data.version'

wait_for "Home Assistant's onboarding" 300 onboarding_open
client_id=$ha_url/
echo "Home Assistant answers at $ha_url"
password=$(openssl rand -hex 16)
auth_code=$(inside curl -fsS -X POST -H "Content-Type: application/json" \
  --data "{\"client_id\": \"$client_id\", \"name\": \"Test\", \"username\": \"test\", \"password\": \"$password\", \"language\": \"en\"}" \
  "$ha_url/api/onboarding/users" | jq -r .auth_code)
ha_token=$(inside curl -fsS -X POST --data-urlencode grant_type=authorization_code \
  --data-urlencode "code=$auth_code" --data-urlencode "client_id=$client_id" \
  "$ha_url/auth/token" | jq -r .access_token)
echo "::add-mask::$ha_token"
[[ -n $ha_token && $ha_token != null ]] || fail "no token from Home Assistant's onboarding"

ha apps install core_mosquitto
ha apps start core_mosquitto
wait_for "the Mosquitto broker app" 300 started core_mosquitto
wait_for "Home Assistant's MQTT integration" 300 set_up_mqtt

gateways=$(inside docker network inspect hassio --format '{{range .IPAM.Config}}{{.Gateway}} {{end}}')
grep -qFx -- "$gateway" <<<"${gateways// /$'\n'}" || fail "the network hassio has the gateways $gateways, not $gateway"
docker cp "$fake_grid" "$container:/usr/local/bin/fake_grid"
inside bash -c "nohup /usr/local/bin/fake_grid --listen $gateway --relay-port $relay_port \
  >/var/log/fake_grid.log 2>&1 &"
wait_for "the fake relay and controller" 60 grid_up

docker save "$local_image" | docker exec -i "$container" docker load
inside docker run -d --name test-registry -p 5000:5000 docker.io/library/registry:3 >/dev/null
wait_for "the test registry" 120 registry_up
inside docker tag "$local_image" "$image:$version"
inside docker push --quiet "$image:$version"
inside docker rmi "$image:$version" "$local_image" >/dev/null
ha store reload
ha apps install "$slug" || wait_for "the add-on's installation" 600 installed "$slug"
inside docker rm -f test-registry >/dev/null

ha apps start "$slug"
wait_for "the add-on's first start" 120 log_has "not paired with a controller yet"
sleep 15
unpaired=$(log)
expect "starting as a Home Assistant add-on" "$unpaired"
expect "pairing_code" "$unpaired"
expect "the add-on keeps running and does nothing" "$unpaired"
started "$slug" || fail "the add-on did not keep running without a pairing code"
starts=$(grep -cF "starting as a Home Assistant add-on" <<<"$unpaired")
((starts == 1)) || fail "the add-on started $starts times without a pairing code"
app_container=$(inside docker ps --format '{{.Names}}' | grep -F "$slug")
environment=$(inside docker inspect "$app_container" --format '{{range .Config.Env}}{{println .}}{{end}}')
grep -q '^SUPERVISOR_SOCKET=' <<<"$environment" || fail "the add-on has no SUPERVISOR_SOCKET"
if grep -q '^SUPERVISOR_TOKEN=' <<<"$environment"; then
  fail "the add-on has a SUPERVISOR_TOKEN although supervisor_api_tcp is false"
fi

options=$(jq -cn --arg code "$code" '{options: {
  pairing_code: $code, app_name: "Supervisor test", poll_seconds: 60, read_only: true,
  log_level: "info", device_name: "Danfoss Link", topic_prefix: "danfoss",
  discovery_prefix: "homeassistant"}}')
supervisor_api "/addons/$slug/options" "$options"
ha apps restart "$slug"
wait_for "the pairing" 180 log_has "Paired. Remove the pairing code"
wait_for "the bridge's thermostats in Home Assistant" 300 thermostats
paired=$(last_run)
expect 'pairing with the controller as "Supervisor test"' "$paired"
expect 'source="SUPERVISOR_SOCKET"' "$paired"
expect "the MQTT broker from the Supervisor" "$paired"
expect "climate entities declared" "$paired"
refuse "$code" "$paired"
refuse "pairing failed" "$paired"
bridge_climates | jq -r '.[] | "\(.entity_id): \(.state), \(.attributes.current_temperature)"'

begin=$SECONDS
ha apps stop "$slug"
took=$((SECONDS - begin))
stopped=$(last_run)
expect "stopping" "$stopped"
expect "stopped" "$stopped"
if ((took >= stop_timeout)); then
  fail "the stop took ${took}s, the add-on's timeout is ${stop_timeout}s"
fi
echo "stopped in ${took}s"
if ha supervisor logs | grep -qF "App $slug called the Supervisor API over TCP"; then
  fail "the Supervisor says the add-on called its API over TCP"
fi
report
