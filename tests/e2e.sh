#!/usr/bin/env bash
# End-to-end test: runs the proxy against tests/mock_pc.py and walks through
# sleep -> wake -> chat -> eject -> idle suspend, for Ollama (Ollama API) and
# Strata (separate OpenAI API listener).
set -euo pipefail
cd "$(dirname "$0")/.."
P=http://127.0.0.1:18434
S=http://127.0.0.1:18080
B=http://127.0.0.1:18091
AUTH="Authorization: Bearer e2e-test-key-0123456789abcdef"
SAUTH="Authorization: Bearer e2e-strata-client-key-0123456789"
BAUTH="Authorization: Bearer e2e-basalt-client-key-0123456"
CTL=http://127.0.0.1:17000
OM=qwen3.8-flash-next-coder:latest
SM=qwen3.8-flash-next
SM2=qwen3.8-flash-next-coder
jget() { python3 -c "import sys,json;d=json.load(sys.stdin);print(eval(sys.argv[1]))" "$1"; }
pass=0
ok()   { echo "  ✔ $*"; pass=$((pass+1)); }
fail() { echo "  ✘ $*"; exit 1; }
check(){ local desc=$1; shift; if "$@"; then ok "$desc"; else fail "$desc"; fi; }
has()  { grep -q -- "$2" <<<"$1"; }
lacks(){ ! grep -q -- "$2" <<<"$1"; }
pc()   { curl -s $CTL; }
waitfor() { local i; for i in $(seq 1 "$1"); do if eval "$2"; then return 0; fi; sleep 1; done; return 1; }

rm -rf target/e2e-data
mkdir -p target/e2e-data
# Basalt's config file and key file on the "PC": the proxy discovers both models and the key.
cat > target/e2e-data/basalt_config.json <<'JSON'
{"version": 2, "models": [
  {"model": "qwen4.basalt", "alias": "qwen4", "max-context": 262144},
  {"model": "deepseek.basalt", "alias": "deepseek", "max-context": 1048576}],
 "server": {"host": "127.0.0.1", "port": 17081}}
JSON
printf 'e2e-basalt-key\n' > target/e2e-data/basalt.key
python3 tests/mock_pc.py > target/mock_pc.log 2>&1 & MOCK=$!
rm -rf target/fake-state && mkdir -p target/fake-state
export FAKE_STATE="$PWD/target/fake-state"
rm -rf target/fake-xdg && export XDG_STATE_HOME="$PWD/target/fake-xdg"    # where the fake `strata runtime` writes its server log
# What the fake `strata` CLI reports (tests/fakebin/strata): the profiles with their run
# configs (the served id and API key the proxy reads), and the `strata launch` presets.
mkdir -p "$FAKE_STATE/cfg"
echo '{"model_name": "qwen3.8-flash-next"}' > "$FAKE_STATE/cfg/flash.json"
echo '{"model_name": "qwen3.8-flash-next-coder", "api_key": "e2e-coder-key"}' > "$FAKE_STATE/cfg/coder.json"
echo '{"model_name": "qwen-failing"}' > "$FAKE_STATE/cfg/failing.json"
echo '{"model_name": "localonly"}' > "$FAKE_STATE/cfg/localonly.json"
echo '{"model_name": "qwen3.6-35b-a3b", "arch": "qwen35moe"}' > "$FAKE_STATE/cfg/big64.json"
echo '{"model_name": "qwen3.6-35b-a3b", "api_key": "big-key"}' > "$FAKE_STATE/cfg/big128.json"
cat > "$FAKE_STATE/profiles.json" <<JSON
{"schema_version": 1, "ok": true, "profiles": [
 {"id": "flash", "revision": "r1", "source_config": "$FAKE_STATE/cfg/flash.json"},
 {"id": "launch-coder", "revision": "r1", "source_config": "$FAKE_STATE/cfg/coder.json"},
 {"id": "failing", "revision": "r1", "source_config": "$FAKE_STATE/cfg/failing.json"},
 {"id": "localonly", "revision": "r1", "source_config": "$FAKE_STATE/cfg/localonly.json"},
 {"id": "launch-big-64k", "revision": "r1", "source_config": "$FAKE_STATE/cfg/big64.json"},
 {"id": "launch-big-128k", "revision": "r1", "source_config": "$FAKE_STATE/cfg/big128.json"},
 {"id": "launch-laptop", "revision": "r1", "source_config": "$FAKE_STATE/cfg/big64.json"},
 {"id": "launch-tunnel", "revision": "r1", "source_config": "$FAKE_STATE/cfg/big64.json"},
 {"id": "launch-elsewhere", "revision": "r1", "source_config": "$FAKE_STATE/cfg/big64.json"}]}
JSON
cat > "$FAKE_STATE/presets.json" <<JSON
{"schema_version": 1, "ok": true, "presets": [
 {"name": "Big 64K", "access": "lan", "port": 17080, "api_key": null},
 {"name": "Big 128K", "access": "lan", "port": 17080, "api_key": "set"},
 {"name": "Coder", "access": "lan", "port": 17080, "api_key": "set"},
 {"name": "Laptop", "access": "local", "port": 17080},
 {"name": "Tunnel", "access": "cloudflare", "port": 17080},
 {"name": "Elsewhere", "access": "lan", "port": 9999},
 {"name": "Never run", "access": "lan", "port": 17080}]}
JSON
PATH="$PWD/tests/fakebin:$PATH" RUST_LOG=info CONFIG_PATH=tests/e2e.toml target/debug/switchyard > target/proxy.log 2>&1 & PROXY=$!
trap 'kill $MOCK $PROXY 2>/dev/null || true; pkill -x switchyard 2>/dev/null || true' EXIT
waitfor 10 "curl -sf $P/ >/dev/null" || fail "proxy did not start"

echo "1. PC asleep, nothing cached yet"
check "/api/ps empty"       has "$(curl -s $P/api/ps)" '"models":\[\]'
check "strata models listed on OpenAI port" has "$(curl -s -H "$SAUTH" $S/v1/models)" "\"id\":\"$SM\""
check "Strata port without key -> 401" test "$(curl -s -o /dev/null -w '%{http_code}' $S/v1/models)" = 401
check "Strata port with key -> 200"    test "$(curl -s -o /dev/null -w '%{http_code}' -H "$SAUTH" $S/v1/models)" = 200
check "strata NOT in Ollama list"           lacks "$(curl -s $P/api/tags)" "$SM"

echo "1b. Control API requires the key; the Ollama/OpenAI APIs don't"
code() { curl -s -o /dev/null -w '%{http_code}' "$@"; }
check "no key -> 401"            test "$(code $P/proxy/status)" = 401
check "wrong key -> 401"         test "$(code -H 'Authorization: Bearer nope' $P/proxy/status)" = 401
check "wake without key refused" test "$(code -X POST "$P/proxy/sleep")" = 401
check "Bearer key -> 200"        test "$(code -H "$AUTH" $P/proxy/status)" = 200
check "X-API-Key -> 200"         test "$(code -H 'X-API-Key: e2e-test-key-0123456789abcdef' $P/proxy/status)" = 200
check "/proxy/models lists both" has "$(curl -s -H "$AUTH" $P/proxy/models)" '"strata":\["qwen3.8-flash-next","qwen3.8-flash-next-coder","qwen-failing","localonly","badkey"\]'
check "Ollama API needs no key"  test "$(code $P/api/tags)" = 200
check "text status while asleep" has "$(curl -s -H "$AUTH" "$P/proxy/status?format=text")" '💤 AI PC is asleep'
check "JSON carries message"     has "$(curl -s -H "$AUTH" $P/proxy/status)" '"message":"💤 AI PC is asleep'
check "text 401"                 has "$(curl -s "$P/proxy/status?format=text")" '🔒 Missing or wrong API key'
check "sleep while asleep"       has "$(curl -s -X POST -H "$AUTH" "$P/proxy/sleep?format=text")" 'already asleep' 

echo "2. Ollama chat wakes the PC, starts Ollama and loads the model"
out=$(curl -s -N $P/api/chat -d "{\"model\":\"$OM\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "progress shown as thinking" has "$out" 'Wake-on-LAN'
check "model loading reported"     has "$out" "Loading $OM"
check "elapsed-time counter shown" has "$out" '⏳'
check "step completion shown"      has "$out" '✓ '"💤"' Waking AI PC' 
check "answer streamed"            has "$out" '"content":" ollama"'
check "stream completed"           has "$out" '"done":true'
check "PC awake, ollama running"   has "$(pc)" '"services":\["ollama"\]'
check "ollama model now cached"    has "$(curl -s $P/api/tags)" "$OM"
check "/api/ps shows model"        has "$(curl -s $P/api/ps)" "$OM"
t=$(curl -s -H "$AUTH" "$P/proxy/status?format=text")
check "text status awake"        has "$t" '🟢 AI PC is awake'
check "text status shows model"  has "$t" "Ollama: $OM loaded"
check "wake when ready"          has "$(curl -s -X POST -H "$AUTH" "$P/proxy/wake?backend=ollama&model=$OM&format=text")" '✅ Ollama with'
check "/api/show works"            has "$(curl -s $P/api/show -d "{\"model\":\"$OM\"}")" 'capabilities'

echo "3. Strata via its OpenAI API: stops Ollama, passes requests through untouched"
out=$(curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"stream\":true,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}],\"tools\":[{\"type\":\"function\",\"function\":{\"name\":\"get_time\",\"parameters\":{}}}]}")
check "wake progress as reasoning_content" has "$out" '"reasoning_content":"Stopping Ollama'
check "Strata started through its profile" has "$out" "Starting Strata ($SM)"
check "loading counter shown"             has "$out" "⏳ Starting Strata ($SM)"
check "start completion shown"            has "$out" "✓ Starting Strata ($SM)"
check "profile start command used"        grep -q "profile flash" target/mock_pc.log
check "Strata SSE relayed as-is"          has "$out" '"delta":{"content":" from strata"}'
check "tool call deltas relayed as-is"    has "$out" '"arguments":"\\"UTC\\"}"'
check "stream terminated"                 has "$out" 'data: \[DONE\]'
check "only strata running"   has "$(pc)" '"services":\["strata"\]'
check "Ollama /api/ps empty"  has "$(curl -s $P/api/ps)" '"models":\[\]'
out=$(curl -s -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}],\"custom_field\":42}")
check "non-streaming response"        has "$out" '"content":"Hello from strata"'
check "unknown fields reach Strata"   has "$out" '"custom_field":42'
out=$(curl -s -N -H "$SAUTH" $S/v1/responses -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"stream\":true,\"input\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "responses API relayed"         has "$out" '"delta":"Hello"'
check "  completes"                   has "$out" 'response.completed'
check "status shows strata loaded"    has "$(curl -s -H "$AUTH" $P/proxy/status)" "\"strata_loaded\":\"$SM\""
check "Ollama /v1/models has only Ollama" has "$(curl -s $P/v1/models)" "$OM"
m=$(curl -s -H "$SAUTH" $S/v1/models)
check "Strata model reported loaded (llama.cpp style)" has "$m" '"loaded":true'
check "status.value = loaded"                         has "$m" '"status":{"value":"loaded"}' 

echo "4. Eject Strata in Open WebUI (llama.cpp POST /models/unload) -> PC suspended after the grace period"
check "unload accepted" has "$(curl -s -X POST -H "$SAUTH" $S/models/unload -H 'Content-Type: application/json' -d "{\"model\":\"$SM\"}")" '"success":true'
check "model now unloaded" has "$(curl -s -H "$SAUTH" $S/v1/models)" '"status":{"value":"unloaded"}'
check "suspend pending"    has "$(curl -s -H "$AUTH" $P/proxy/status)" '"eject_suspend_in_secs":[0-9]'
check "PC suspended right after eject (well before idle timeout)" waitfor 8 "has \"\$(pc)\" '\"awake\":false'"
check "models still listed while asleep" has "$(curl -s $P/api/tags)" "$OM"
check "strata still listed while asleep" has "$(curl -s -H "$SAUTH" $S/v1/models)" "$SM"
check "/api/show served from cache"      has "$(curl -s $P/api/show -d "{\"model\":\"$OM\"}")" 'capabilities'

echo "5. Unload while asleep must not wake the PC"
curl -s $P/api/generate -d "{\"model\":\"$OM\",\"keep_alive\":0}" >/dev/null
sleep 2
check "still asleep" has "$(pc)" '"awake":false'

echo "6. PC goes to sleep on its own -> model reported ejected"
curl -s -H "$AUTH" -X POST "$P/proxy/wake?backend=ollama&model=$OM" >/dev/null
check "pre-warm via /proxy/wake" waitfor 20 "has \"\$(curl -s $P/api/ps)\" '$OM'"
curl -s -X POST $CTL/ctl/suspend >/dev/null
check "/api/ps empty after external sleep" waitfor 10 "has \"\$(curl -s $P/api/ps)\" '\"models\":\[\]'"

echo "6b. Ollama eject suspends; a request within the grace period cancels it"
curl -s $P/api/chat -d "{\"model\":\"$OM\",\"stream\":false,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}" >/dev/null
check "ollama model loaded" has "$(curl -s $P/api/ps)" "$OM"
curl -s $P/api/generate -d "{\"model\":\"$OM\",\"keep_alive\":0}" >/dev/null
check "suspend pending after eject" has "$(curl -s -H "$AUTH" $P/proxy/status)" '"eject_suspend_in_secs":[0-9]'
check "Ollama still unloading it"   has "$(pc)" "\"loaded\":\[\"$OM\"\]"
check "  but shown ejected at once" has "$(curl -s $P/api/ps)" '"models":\[\]'
sleep 1.5
check "  and the pending sleep survives the next poll" has "$(curl -s -H "$AUTH" $P/proxy/status)" '"eject_suspend_in_secs":[0-9]'
curl -s $P/api/chat -d "{\"model\":\"$OM\",\"stream\":false,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}" >/dev/null
check "new request cancelled it" has "$(curl -s -H "$AUTH" $P/proxy/status)" '"eject_suspend_in_secs":null'
sleep 4
check "still awake" has "$(pc)" '"awake":true'
check "reloaded model counts as loaded" has "$(curl -s $P/api/ps)" "$OM"
curl -s $P/api/embed -d '{"model":"nomic-embed-text","input":"hi"}' >/dev/null
curl -s $P/api/generate -d "{\"model\":\"$OM\",\"keep_alive\":0}" >/dev/null
check "second eject suspends the PC (an embedding model doesn't hold it)" waitfor 10 "has \"\$(pc)\" '\"awake\":false'"
waitfor 10 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"host_up\":false'" || fail "proxy saw sleep"

echo "6c. /proxy/eject: Strata and Ollama, and saying when nothing was loaded"
check "Strata, nothing loaded"            has "$(curl -s -X POST -H "$AUTH" "$P/proxy/eject?backend=strata&format=text")" 'Strata has no model loaded'
check "Ollama, nothing loaded"            has "$(curl -s -X POST -H "$AUTH" "$P/proxy/eject?backend=ollama&format=text")" 'Ollama has no model loaded'
check "unknown backend refused"           has "$(curl -s -X POST -H "$AUTH" "$P/proxy/eject?backend=nope&format=text")" "Unknown backend 'nope'"
check "  and the PC stays asleep"         has "$(pc)" '"awake":false'
curl -s -H "$AUTH" -X POST "$P/proxy/wake?backend=ollama&model=$OM" >/dev/null
waitfor 30 "has \"\$(curl -s $P/api/ps)\" '$OM'" || fail "ollama preheat"
check "Ollama, another model: nothing ejected" has "$(curl -s -X POST -H "$AUTH" "$P/proxy/eject?backend=ollama&model=nope:7b&format=text")" "nope:7b isn't loaded in Ollama"
check "  still loaded"                    has "$(curl -s $P/api/ps)" "$OM"
check "Ollama, its model: ejected"        has "$(curl -s -X POST -H "$AUTH" "$P/proxy/eject?backend=ollama&model=${OM%:latest}&format=text")" "⏏️ $OM ejected. AI PC sleeps in"
check "  gone from /api/ps"               has "$(curl -s $P/api/ps)" '"models":\[\]'
check "  Ollama asked to unload it"       waitfor 8 "lacks \"\$(pc)\" '\"loaded\":\[\"$OM\"\]'"
check "  and the PC sleeps"               waitfor 10 "has \"\$(pc)\" '\"awake\":false'"
waitfor 10 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"host_up\":false'" || fail "proxy saw sleep"
curl -s -H "$AUTH" -X POST "$P/proxy/wake?model=$SM" >/dev/null
waitfor 30 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"strata_loaded\":\"$SM\"'" || fail "strata preheat"
check "Strata, another model: nothing ejected" has "$(curl -s -X POST -H "$AUTH" "$P/proxy/eject?backend=strata&model=$SM2&format=text")" "$SM2 isn't loaded ($SM is)"
check "  still loaded"                    has "$(curl -s -H "$AUTH" $P/proxy/status)" "\"strata_loaded\":\"$SM\""
check "Strata: ejected, named"            has "$(curl -s -X POST -H "$AUTH" "$P/proxy/eject?format=text")" "⏏️ $SM ejected. AI PC sleeps in"
check "  and the PC sleeps"               waitfor 10 "has \"\$(pc)\" '\"awake\":false'"
waitfor 10 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"host_up\":false'" || fail "proxy saw sleep"

echo "7. Strata keep-alive expiry counts as eject, then suspend"
curl -s -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}" >/dev/null
check "strata loaded" has "$(curl -s -H "$AUTH" $P/proxy/status)" "\"strata_loaded\":\"$SM\""
check "strata ejected after idle_unload" waitfor 10 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"strata_loaded\":null'"
check "PC suspended" waitfor 25 "has \"\$(pc)\" '\"awake\":false'"

echo "8. A PC woken by someone else is never auto-suspended"
waitfor 10 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"host_up\":false'" || fail "proxy saw sleep"
python3 - <<'EOF'
import socket; s=socket.socket(socket.AF_INET,socket.SOCK_DGRAM); s.sendto(b"\xff"*6+bytes.fromhex("aabbccddeeff")*16,("127.0.0.1",17009))
EOF
waitfor 10 "has \"\$(pc)\" '\"awake\":true'" || fail "manual wake"
sleep 15
check "still awake after idle period" has "$(pc)" '"awake":true'
st=$(curl -s -H "$AUTH" $P/proxy/status); check "status: not woken by proxy" has "$st" '"woken_by_proxy":false'
check "status: services down"      has "$st" '"ollama_up":false'

echo "8b. Keep-awake: the sleep countdown is cancelled until it is resumed"
curl -s -X POST -H "$AUTH" "$P/proxy/sleep" >/dev/null
waitfor 15 "has \"\$(pc)\" '\"awake\":false'" || fail "sleep before keep-awake test"
waitfor 10 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"host_up\":false'" || fail "proxy saw sleep"
check "keep-awake while asleep refused" has "$(curl -s -X POST -H "$AUTH" "$P/proxy/keep-awake?format=text")" 'asleep'
curl -s -H "$AUTH" -X POST "$P/proxy/wake?backend=none" >/dev/null
check "idle countdown running" waitfor 10 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"suspend_in_secs\":[0-9]'"
check "  and shown in the text" has "$(curl -s -H "$AUTH" "$P/proxy/status?format=text")" 'Sleeps in'
check "cancel the countdown" has "$(curl -s -X POST -H "$AUTH" "$P/proxy/keep-awake?format=text")" 'Keep-awake on'
st=$(curl -s -H "$AUTH" $P/proxy/status)
check "status: keep_awake" has "$st" '"keep_awake":true'
check "status: no countdown" has "$st" '"suspend_in_secs":null'
check "  and the text says so" has "$(curl -s -H "$AUTH" "$P/proxy/status?format=text")" "Keep-awake: won't auto-sleep"
sleep 15
check "PC still awake past the idle timeout" has "$(pc)" '"awake":true'
curl -s -H "$AUTH" -X POST "$P/proxy/wake?backend=ollama&model=$OM" >/dev/null
waitfor 20 "has \"\$(curl -s $P/api/ps)\" '$OM'" || fail "preheat for the eject-fuse test"
curl -s -X POST -H "$AUTH" "$P/proxy/keep-awake?on=false&format=text" >/dev/null
curl -s -X POST -H "$AUTH" "$P/proxy/eject?backend=ollama" >/dev/null
check "eject fuse pending" has "$(curl -s -H "$AUTH" $P/proxy/status)" '"eject_suspend_in_secs":[0-9]'
check "keep-awake cancels the eject fuse too" has "$(curl -s -X POST -H "$AUTH" "$P/proxy/keep-awake?format=text")" 'cancelled the pending sleep from Eject'
check "  fuse gone" has "$(curl -s -H "$AUTH" $P/proxy/status)" '"eject_suspend_in_secs":null'
sleep 4
check "  and no sleep follows" has "$(pc)" '"awake":true'
check "resume the countdown" has "$(curl -s -X POST -H "$AUTH" "$P/proxy/keep-awake?on=false&format=text")" 'Keep-awake off'
st=$(curl -s -H "$AUTH" $P/proxy/status)
check "status: keep_awake off" has "$st" '"keep_awake":false'
check "status: a fresh countdown" has "$st" '"suspend_in_secs":1[0-2]'
check "the PC sleeps when idle again" waitfor 16 "has \"\$(pc)\" '\"awake\":false'"
waitfor 10 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"host_up\":false'" || fail "proxy saw sleep"


echo "9. A brief network blip doesn't mark the PC down"
curl -s -X POST -H "$AUTH" "$P/proxy/sleep" >/dev/null
waitfor 15 "has \"\$(pc)\" '\"awake\":false'" || fail "sleep before blip test"
waitfor 10 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"host_up\":false'" || fail "proxy saw sleep"
curl -s -X POST -H "$AUTH" "$P/proxy/wake?backend=ollama&model=$OM" >/dev/null
waitfor 20 "has \"\$(curl -s $P/api/ps)\" '$OM'" || fail "wake before blip"
curl -s -X POST $CTL/ctl/blip >/dev/null
sleep 3
st=$(curl -s -H "$AUTH" $P/proxy/status)
check "still reported awake after blip"   has "$st" '"host_up":true'
check "model still reported loaded"       has "$(curl -s $P/api/ps)" "$OM"
check "woken-by-proxy flag survived"      has "$st" '"woken_by_proxy":true'

echo "10. Client disconnects mid-wake: the transition still completes cleanly"
curl -s -X POST -H "$AUTH" "$P/proxy/sleep" >/dev/null
waitfor 15 "has \"\$(pc)\" '\"awake\":false'" || fail "sleep before cancel test"
waitfor 10 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"host_up\":false'" || fail "proxy saw sleep"
curl -s --max-time 1 -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}" >/dev/null || true
check "Strata ends up loaded anyway"   waitfor 20 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"strata_loaded\":\"$SM\"'"
st=$(curl -s -H "$AUTH" $P/proxy/status)
check "not stuck in loading"           has "$st" '"strata_loading":false'
check "woken-by-proxy recorded"        has "$st" '"woken_by_proxy":true'
check "phase back to idle"             has "$st" '"phase":"idle"'

echo "11. Blob upload check (first step of ollama create) wakes the PC"
curl -s -X POST -H "$AUTH" "$P/proxy/sleep" >/dev/null
waitfor 15 "has \"\$(pc)\" '\"awake\":false'" || fail "sleep before blob test"
waitfor 10 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"host_up\":false'" || fail "proxy saw sleep"
curl -s -o /dev/null -I $P/api/blobs/sha256:0000
check "HEAD /api/blobs woke the PC and started Ollama" has "$(pc)" '"services":\["ollama"\]'

echo "12. Progress in every situation"
# a) joining a wake someone else started (e.g. a Shortcut preheat)
curl -s -X POST -H "$AUTH" "$P/proxy/sleep" >/dev/null
waitfor 15 "has \"\$(pc)\" '\"awake\":false'" || fail "sleep before join test"
waitfor 10 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"host_up\":false'" || fail "proxy saw sleep"
curl -s -X POST -H "$AUTH" "$P/proxy/wake?backend=strata" >/dev/null
sleep 0.3
out=$(curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"stream\":true,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "joined wake: progress shown"      has "$out" 'Waking AI PC'
check "joined wake: Strata start shown"  has "$out" 'Starting Strata'
check "joined wake: answer arrives"      has "$out" '"content":" from strata"'
# b) a chat during the eject grace period
curl -s -X POST -H "$SAUTH" $S/models/unload -H 'Content-Type: application/json' -d "{\"model\":\"$SM\"}" >/dev/null
out=$(curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"stream\":true,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "eject cancel shown in thinking"   has "$out" 'cancelled the pending sleep from Eject'
curl -s -X POST -H "$SAUTH" $S/models/unload -H 'Content-Type: application/json' -d "{\"model\":\"$SM\"}" >/dev/null
check "eject pending again"              has "$(curl -s -H "$AUTH" $P/proxy/status)" '"eject_suspend_in_secs":[0-9]'
curl -s -X POST -H "$AUTH" "$P/proxy/wake?model=$SM" >/dev/null
check "a preheat cancels it too"         has "$(curl -s -H "$AUTH" $P/proxy/status)" '"eject_suspend_in_secs":null'
waitfor 30 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"ready_models\":\[\"$SM\"\]'" || fail "preheat after eject"
# c) model switch to Ollama shows stop/start/load
out=$(curl -s -N $P/api/chat -d "{\"model\":\"$OM\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "switch: stopping Strata shown"    has "$out" 'Stopping Strata'
check "switch: Ollama load shown"        has "$out" "Loading $OM"
check "switch: answer arrives"           has "$out" '"content":" ollama"'
# d) already ready: no noise, just the answer
out=$(curl -s -N $P/api/chat -d "{\"model\":\"$OM\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "ready: answer streamed"           has "$out" '"content":" ollama"'
check "ready: no progress lines"         lacks "$out" 'thinking'
# e) a chat while the PC is going to sleep: waits, then wakes it again
curl -s -X POST -H "$AUTH" "$P/proxy/sleep" >/dev/null
sleep 0.2
out=$(curl -s -N $P/api/chat -d "{\"model\":\"$OM\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "suspend in progress shown"        has "$out" 'Putting AI PC to sleep\|Waiting for the current operation'
check "then woken again"                 has "$out" 'Waking AI PC'
check "answer after re-wake"             has "$out" '"content":" ollama"'

echo "13. Several Strata models"
m=$(curl -s -H "$SAUTH" $S/v1/models)
check "both Strata models listed"        has "$m" "\"id\":\"$SM2\""
curl -s -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}" >/dev/null
check "PC runs $SM"                      has "$(pc)" "\"strata_model\":\"$SM\""
out=$(curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM2\",\"stream\":true,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "switch announced"                 has "$out" "Switching Strata model: $SM → $SM2"
check "old instance stopped"             has "$out" "Stopping Strata ($SM)"
check "new instance started"             has "$out" "Starting Strata ($SM2)"
check "new model loaded before it answered" has "$out" "✓ Starting Strata ($SM2)"
check "  through its preset's profile"   grep -q "profile launch-coder" target/mock_pc.log
check "answer from the new model"        has "$out" '"content":" from strata"'
check "PC now runs $SM2"                 has "$(pc)" "\"strata_model\":\"$SM2\""
r=$(curl -s -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM2\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "  an old chat naming it with a space works" has "$r" 'Hello from strata'
check "  with the key from its run config" has "$r" '"x-api-key":"e2e-coder-key"'
check "  answered"                       has "$r" 'Hello from strata'
x=$(jget "json.dumps(d['x_received'], sort_keys=True)" <<<"$r")
check "  its thinking-off defaults apply" has "$x" '"reasoning_effort": "none"'
r=$(curl -s -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM2\",\"think\":true,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
x=$(jget "json.dumps(d['x_received'], sort_keys=True)" <<<"$r")
check "  Think on beats the default: no effort" lacks "$x" 'reasoning_effort'
check "    and no enable_thinking false"   lacks "$x" 'enable_thinking'
check "    other nested defaults kept"     has "$x" '"chat_template_kwargs": {"foo": 1}'
st=$(curl -s -H "$SAUTH" $S/v1/models | jget "{m['id']:m['status']['value'] for m in d['data']}")
check "Loaded indicator on $SM2"         has "$st" "'$SM2': 'loaded'"
check "$SM shown unloaded"               has "$st" "'$SM': 'unloaded'"
check "status names running model"       has "$(curl -s -H "$AUTH" $P/proxy/status)" "\"strata_running\":\"$SM2\""
curl -s -X POST -H "$SAUTH" $S/models/unload -H 'Content-Type: application/json' -d "{\"model\":\"$SM\"}" >/dev/null
check "ejecting a model that isn't loaded changes nothing" has "$(curl -s -H "$AUTH" $P/proxy/status)" "\"strata_loaded\":\"$SM2\""
t=$(curl -s -X POST -H "$AUTH" "$P/proxy/wake?model=$SM&format=text")
check "wake?model= infers Strata, says switching" has "$t" "Switching Strata from $SM2 to $SM"
check "switched back"                    waitfor 15 "has \"\$(pc)\" '\"strata_model\":\"$SM\"'"
waitfor 10 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"phase\":\"idle\"'" || true
t=$(curl -s -X POST -H "$AUTH" "$P/proxy/wake?model=$SM&format=text")
check "same model again: already ready"  has "$t" "already ready"
code404=$(curl -s -o /dev/null -w '%{http_code}' -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d '{"model":"nope","messages":[]}')
check "unknown model -> 404 on Strata port" test "$code404" = 404
check "unknown model rejected by wake"   has "$(curl -s -X POST -H "$AUTH" "$P/proxy/wake?backend=strata&model=nope&format=text")" 'Unknown Strata model'
check "unknown Ollama model rejected too" has "$(curl -s -X POST -H "$AUTH" "$P/proxy/wake?backend=ollama&model=nope:7b&format=text")" "Unknown Ollama model 'nope:7b'"
check "/proxy/models all"                has "$(curl -s -H "$AUTH" $P/proxy/models)" '"all":\["qwen3.8-flash-next","qwen3.8-flash-next-coder","qwen-failing","localonly","badkey","qwen4","deepseek","qwen3.8-flash-next-coder:latest","nomic-embed-text:latest"\]'
t=$(curl -s -X POST -H "$AUTH" "$P/proxy/wake?model=$OM&format=text")
check "Ollama model name infers Ollama"  has "$t" "Ollama with $OM"
check "Strata stopped for Ollama"        waitfor 15 "has \"\$(pc)\" '\"services\":\[\"ollama\"\]'"

echo "14. A service that dies while starting fails fast, with its logs (systemd)"
curl -s -X POST $CTL/ctl/ollama/stop >/dev/null
sed -e 's/^listen = "127.0.0.1:18434"/listen = "127.0.0.1:18439"/' -e 's#^data_dir = .*#data_dir = "target/e2e-data6"#' \
    -e 's/^listen = "127.0.0.1:18080"/listen = "127.0.0.1:18085"/' -e 's/^listen = "127.0.0.1:18091"/listen = "127.0.0.1:18092"/' \
    -e 's#^start_cmd = "curl -sf -X POST http://127.0.0.1:17000/ctl/ollama/start"#start_cmd = "systemctl --user start ollama-broken"#' \
    -e 's/^\[power\]/[power]\nauto_suspend = false/' tests/e2e.toml > target/e2e-unit.toml
grep -q 'ollama-broken' target/e2e-unit.toml || fail "test config"
PATH="$PWD/tests/fakebin:$PATH" CONFIG_PATH=target/e2e-unit.toml target/debug/switchyard > target/proxy6.log 2>&1 & P6PID=$!
waitfor 10 "curl -sf http://127.0.0.1:18439/ >/dev/null" || fail "sixth proxy did not start"
t0=$(date +%s)
out=$(curl -s -N http://127.0.0.1:18439/api/chat -d "{\"model\":\"$OM\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
t1=$(date +%s)
check "time limit shown"                 has "$out" 'Starting Ollama… (gives up after 10 s)'
check "failure shown in thinking"        has "$out" '✗ Starting Ollama failed'
check "names the dead service"           has "$out" 'the service ollama-broken is failed'
check "shows the service log"            has "$out" 'CUDA error: out of memory'
check "fails fast, not at the timeout"   test $((t1 - t0)) -lt 9
check "error in status text"             has "$(curl -s -H "$AUTH" "http://127.0.0.1:18439/proxy/status?format=text")" 'Last error: Ollama stopped while starting'
check "  counted"                         has "$(curl -s -H "$AUTH" http://127.0.0.1:18439/proxy/status)" '"error_count":1'
curl -s -N http://127.0.0.1:18439/api/chat -d "{\"model\":\"$OM\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}" >/dev/null
check "  the same error again counts again" has "$(curl -s -H "$AUTH" http://127.0.0.1:18439/proxy/status)" '"error_count":2'
kill $P6PID 2>/dev/null || true
out=$(curl -s -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "Strata still starts afterwards"   has "$out" 'Hello from strata'

echo "15. Strata answering 503 (GPU busy, engine restarting): retried, shown with Strata's reason"
curl -s -X POST "$CTL/ctl/busy?n=2" >/dev/null
out=$(curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"stream\":true,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "the wait and Strata's reason shown" has "$out" 'Waiting for Strata: the GPU is in use by another program'
check "  then done"                      has "$out" '✓ Waiting for Strata'
check "  answer arrives"                 has "$out" '"content":" from strata"'
curl -s -X POST "$CTL/ctl/busy?n=1" >/dev/null
r=$(curl -s -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "non-streamed request retried too" has "$r" 'Hello from strata'
check "a read (GET /props) is passed on" has "$(curl -s -H "$SAUTH" $S/props)" 'n_ctx'
curl -s -X POST "$CTL/ctl/busy?n=1" >/dev/null
t0=$(date +%s)
check "  a 503 to a read comes back at once" test "$(code -H "$SAUTH" $S/props)" = 503
check "    without waiting"                 test $(( $(date +%s) - t0 )) -lt 2
check "    and the model isn't 'loading'"   lacks "$(curl -s -H "$SAUTH" $S/v1/models)" '"loading"'

echo "16. Wrong API key fails fast with a clear message"
t0=$(date +%s)
out=$(curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d '{"model":"badkey","stream":true,"messages":[{"role":"user","content":"hi"}]}')
check "key problem explained"            has "$out" 'Strata rejected the proxy'"'"'s API key (HTTP 401)'
check "fails fast"                       test $(( $(date +%s) - t0 )) -lt 8

echo "17. Strata listening on an unreachable address is diagnosed"
t0=$(date +%s)
out=$(curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d '{"model":"localonly","stream":true,"messages":[{"role":"user","content":"hi"}]}')
check "service log line shown"           has "$out" '↳ Strata server listening on http://192.168.77.1:17080'
check "address problem explained"        has "$out" 'listens on 192.168.77.1:17080 on the PC, but the proxy connects to 127.0.0.1:17080'
check "fix suggested"                    has "$out" 'host=0.0.0.0'
check "before the timeout"               test $(( $(date +%s) - t0 )) -lt 10
out=$(curl -s -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "a working model still starts afterwards" has "$out" 'Hello from strata'

echo "18. Open WebUI options, headers and model management"
loads() { pc | jget "d['ollama_loads']"; }
chat_ctx() { curl -s -N $P/api/chat -d "{\"model\":\"$OM\",\"options\":{\"num_ctx\":$1,\"temperature\":0.6},\"keep_alive\":\"30m\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}"; }
curl -s -X POST -H "$AUTH" "$P/proxy/sleep" >/dev/null
waitfor 15 "has \"\$(pc)\" '\"awake\":false'" || fail "sleep before options test"
waitfor 10 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"host_up\":false'" || fail "proxy saw sleep"
l0=$(loads)
out=$(chat_ctx 16384)
check "preload uses the request's context" has "$out" "Loading $OM (context 16384)"
check "answer arrives"                     has "$out" '"content":" ollama"'
check "model loaded once, not twice"       test "$(loads)" = "$((l0 + 1))"
out=$(chat_ctx 32768)
check "context change = visible reload"    has "$out" "Reloading $OM with context 32768 (was 16384)"
check "still only one load for it"         test "$(loads)" = "$((l0 + 2))"
out=$(chat_ctx 32768)
check "same context: no reload, no progress" lacks "$out" 'thinking'
check "no extra load"                      test "$(loads)" = "$((l0 + 2))"
r=$(curl -s $P/api/chat -H 'X-Custom-Header: hello-ollama' -d "{\"model\":\"$OM\",\"stream\":false,\"options\":{\"num_ctx\":32768},\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "custom headers reach Ollama"        has "$r" '"x-custom-header":"hello-ollama"'
check "Ollama gets a single JSON content type" has "$r" '"content-type":"application/json"'
r=$(curl -s -H "$SAUTH" -H 'X-Custom-Header: hello-strata' -H 'X-OpenWebUI-User-Name: alice' $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "custom headers reach Strata"        has "$r" '"x-custom-header":"hello-strata"'
check "user-info headers reach Strata"     has "$r" '"x-openwebui-user-name":"alice"'
check "proxy's client key is not passed on" lacks "$r" 'e2e-strata-client-key'
check "Strata running"                     has "$(pc)" '"services":\["strata"\]'
e=$(curl -s $P/api/embed -d '{"model":"nomic-embed-text","input":"hi"}')
check "embeddings answered"                has "$e" '"embeddings"'
check "embeddings didn't stop Strata"      has "$(pc)" '"strata"'
check "Ollama started next to it"          has "$(pc)" '"ollama"'
out=$(curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"stream\":true,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "Strata chat keeps the embedding Ollama" lacks "$out" 'Stopping Ollama'
check "answer from Strata"                 has "$out" '"content":" from strata"'
curl -s $P/api/pull -d '{"model":"pulled-model:latest"}' >/dev/null
check "pulled model listed right away"     waitfor 2 "has \"\$(curl -s $P/api/tags)\" 'pulled-model:latest'"

echo "19. Strata: model params, keep_alive, x-api-key"
XKEY='x-api-key: e2e-strata-client-key-0123456789'
check "x-api-key accepted on the Strata port" test "$(code -H "$XKEY" $S/v1/models)" = 200
schat() { curl -s -H "$XKEY" $S/v1/chat/completions -H 'Content-Type: application/json' -d "$1"; }
r=$(schat "{\"model\":\"$SM\",\"temperature\":0.2,\"chat_template_kwargs\":{\"foo\":1},\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "answer via x-api-key"               has "$r" 'Hello from strata'
check "x-api-key not passed on"            lacks "$r" 'e2e-strata-client-key'
check "request's own value wins"           has "$r" '"temperature":0.2'
check "model default added"                has "$r" '"top_k":20'
check "nested default merged"              has "$r" '"chat_template_kwargs":{"enable_thinking":true,"foo":1}'
r=$(schat "{\"model\":\"$SM\",\"keep_alive\":-1,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "keep_alive not sent to Strata"      lacks "$r" 'keep_alive'
check "keep_alive -1 recorded"             has "$(curl -s -H "$AUTH" $P/proxy/status)" '"strata_keep_alive":"forever"'
sleep 6
check "-1: not idle-ejected after idle_unload_secs" has "$(curl -s -H "$AUTH" $P/proxy/status)" "\"strata_loaded\":\"$SM\""
schat "{\"model\":\"$SM\",\"keep_alive\":\"2s\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}" >/dev/null
check "keep_alive 2s recorded"             has "$(curl -s -H "$AUTH" $P/proxy/status)" '"strata_keep_alive":2'
check "2s: ejected soon after"             waitfor 6 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"strata_loaded\":null'"
schat "{\"model\":\"$SM\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}" >/dev/null
check "loaded again by a request"          has "$(curl -s -H "$AUTH" $P/proxy/status)" "\"strata_loaded\":\"$SM\""
schat "{\"model\":\"$SM\",\"keep_alive\":0,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}" >/dev/null
check "keep_alive 0: ejected after the answer" waitfor 2 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"strata_loaded\":null'"
check "Ollama /v1/models/{id}"             has "$(curl -s $P/v1/models/$OM)" "\"id\":\"$OM\""
check "unknown /v1/models/{id} -> 404"     test "$(code $P/v1/models/nope)" = 404

echo "20. A chat with keep_alive 0 really preloads, then unloads after the reply"
curl -s -X POST -H "$AUTH" "$P/proxy/sleep" >/dev/null
waitfor 15 "has \"\$(pc)\" '\"awake\":false'" || fail "sleep before keep_alive 0 test"
waitfor 10 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"host_up\":false'" || fail "proxy saw sleep"
l0=$(loads); pre0=$(grep -c "ollama loaded $OM" target/mock_pc.log || true)
out=$(curl -s -N $P/api/chat -d "{\"model\":\"$OM\",\"keep_alive\":0,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "loading step shown"                 has "$out" "Loading $OM"
check "answer arrives"                     has "$out" '"content":" ollama"'
check "exactly one load"                   test "$(loads)" = "$((l0 + 1))"
check "the preload loaded it (not the chat)" test "$(grep -c "ollama loaded $OM" target/mock_pc.log)" = "$((pre0 + 1))"
check "unloaded after the reply"           lacks "$(pc | jget "d['loaded']")" "$OM"

echo "21. Ollama caps num_ctx: no reload on every message; stale /api/ps"
out=$(chat_ctx 131072)
check "first: loads"                       has "$out" "(context 131072)"
check "cap explained"                      has "$out" "runs $OM with context 65536 (asked for 131072"
out=$(chat_ctx 131072)
check "second: no bogus reload"            lacks "$out" 'thinking'
curl -s -X POST $CTL/ctl/expire >/dev/null
out=$(chat_ctx 131072)
check "unloaded by Ollama itself: load shown, not silent" has "$out" "Loading $OM"
r=$(schat "{\"model\":\"$SM\",\"drop_me\":1,\"continue_final_message\":true,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "drop_params removed before Strata"  lacks "$r" 'drop_me'
check "the rest still arrives"             has "$r" '"continue_final_message":true'

echo "22. Reads, preflights and model management never wake the PC"
curl -s -X POST -H "$AUTH" "$P/proxy/sleep" >/dev/null
waitfor 15 "has \"\$(pc)\" '\"awake\":false'" || fail "sleep before no-wake test"
waitfor 10 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"host_up\":false'" || fail "proxy saw sleep"
code -X OPTIONS $P/api/chat >/dev/null
code -X OPTIONS -H "$SAUTH" $S/v1/chat/completions >/dev/null
code -I -H "$SAUTH" $S/v1/chat/completions >/dev/null
check "POST /models (download) -> 501"     test "$(code -X POST -H "$SAUTH" $S/models -d "{\"model\":\"$SM\"}")" = 501
check "DELETE /models -> 501"              test "$(code -X DELETE -H "$SAUTH" "$S/models?model=$SM")" = 501
sleep 3
check "PC still asleep"                    has "$(pc)" '"awake":false'
ev=$(curl -s -N --max-time 3 -H "$SAUTH" $S/models/sse || true)
check "/models/sse sends status events"    has "$ev" "\"event\":\"status_change\",\"model\":\"$SM\""
check "  with llama.cpp status values"     has "$ev" '"data":{"status":"unloaded"}'

echo "23. Optional key on the Ollama port"
sed -e 's/^listen = "127.0.0.1:18434"/listen = "127.0.0.1:18435"/' -e 's#^data_dir = .*#data_dir = "target/e2e-data2"#' \
    -e 's/^listen = "127.0.0.1:18080"/listen = "127.0.0.1:18081"/' -e 's/^listen = "127.0.0.1:18091"/listen = "127.0.0.1:18093"/' \
    -e 's/^\[ollama\]/[ollama]\nclient_api_key = "e2e-ollama-key-0123456789abcd"/' tests/e2e.toml > target/e2e-key.toml
grep -q 18081 target/e2e-key.toml || fail "test config"
CONFIG_PATH=target/e2e-key.toml target/debug/switchyard > target/proxy2.log 2>&1 & P2PID=$!
waitfor 10 "curl -sf http://127.0.0.1:18435/ >/dev/null" || fail "second proxy did not start"
check "no key -> 401"                      test "$(code http://127.0.0.1:18435/api/tags)" = 401
check "Bearer key -> 200"                  test "$(code -H 'Authorization: Bearer e2e-ollama-key-0123456789abcd' http://127.0.0.1:18435/api/tags)" = 200
check "control API keeps its own key"      test "$(code -H "$AUTH" http://127.0.0.1:18435/proxy/status)" = 200
check "root still answers (health checks)" test "$(code http://127.0.0.1:18435/)" = 200
kill $P2PID

echo "24. Downloading models from Open WebUI"
r=$(curl -s -X POST -H "$SAUTH" $S/models -d "{\"model\":\"some/repo\"}")
check "Strata download explains what to do" has "$r" "save a preset on AI PC with \`strata launch\`"
out=$(curl -s -N $P/api/pull -d '{"model":"asleep-pull:latest"}')
check "pull while asleep: wake shown in its status lines" has "$out" '{"status":"💤 Waking AI PC'
check "pull completes"                     has "$out" '"status":"success"'
check "pulled model listed"                waitfor 3 "has \"\$(curl -s $P/api/tags)\" 'asleep-pull:latest'"
schat "{\"model\":\"$SM\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}" >/dev/null
check "Strata running"                     has "$(pc)" '"strata"'
out=$(curl -s -N $P/api/pull -d '{"model":"while-strata:latest"}')
check "pull next to Strata completes"      has "$out" '"status":"success"'
check "pull didn't stop Strata"            has "$(pc)" '"strata"'
check "no progress when nothing to wait for" lacks "$out" 'Stopping'
r=$(curl -s $P/api/pull -d '{"model":"nostream:latest","stream":false}')
check "stream:false pull: one plain reply" lacks "$r" 'Waking'

echo "25. model_management_keeps_strata = false: a pull stops Strata"
sed -e 's/^listen = "127.0.0.1:18434"/listen = "127.0.0.1:18436"/' -e 's#^data_dir = .*#data_dir = "target/e2e-data3"#' \
    -e 's/^listen = "127.0.0.1:18080"/listen = "127.0.0.1:18082"/' -e 's/^listen = "127.0.0.1:18091"/listen = "127.0.0.1:18094"/' \
    -e 's/^\[power\]/[power]\nmodel_management_keeps_strata = false\nauto_suspend = false/' tests/e2e.toml > target/e2e-mgmt.toml
grep -q 'model_management_keeps_strata = false' target/e2e-mgmt.toml || fail "test config"
PATH="$PWD/tests/fakebin:$PATH" CONFIG_PATH=target/e2e-mgmt.toml target/debug/switchyard > target/proxy3.log 2>&1 & P3PID=$!
waitfor 10 "curl -sf http://127.0.0.1:18436/ >/dev/null" || fail "third proxy did not start"
check "Strata running before the pull"     has "$(pc)" '"strata"'
out=$(curl -s -N http://127.0.0.1:18436/api/pull -d '{"model":"stop-strata:latest"}')
check "pull completes"                     has "$out" '"status":"success"'
check "  and says it stopped Strata"       has "$out" 'Stopping Strata'
check "Strata stopped"                     lacks "$(pc)" '"services":\[[^]]*strata'
kill $P3PID

echo "26. Wake only (backend=none)"
curl -s -X POST -H "$AUTH" "$P/proxy/sleep" >/dev/null
waitfor 15 "has \"\$(pc)\" '\"awake\":false'" || fail "sleep before wake-only test"
waitfor 10 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"host_up\":false'" || fail "proxy saw sleep"
t=$(curl -s -X POST -H "$AUTH" "$P/proxy/wake?backend=none&format=text")
check "message says nothing is started"    has "$t" 'Waking AI PC (nothing is started)'
check "PC wakes"                           waitfor 15 "has \"\$(pc)\" '\"awake\":true'"
check "no service started"                 has "$(pc)" '"services":\[\]'
check "already awake"                      has "$(curl -s -X POST -H "$AUTH" "$P/proxy/wake?backend=none&format=text")" 'already awake'

echo "27. An Ollama preheat uses the context size of the model's last chat"
curl -s -X POST -H "$AUTH" "$P/proxy/sleep" >/dev/null
waitfor 15 "has \"\$(pc)\" '\"awake\":false'" || fail "sleep before preheat-context test"
waitfor 10 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"host_up\":false'" || fail "proxy saw sleep"
t=$(curl -s -X POST -H "$AUTH" "$P/proxy/wake?model=$OM&format=text")
check "reply names the remembered context"  has "$t" "(context 131072)"
check "preloaded with it (capped by Ollama)" waitfor 30 "has \"\$(curl -s $P/api/ps)\" '\"context_length\":65536'"
l0=$(loads)
out=$(chat_ctx 131072)
check "first chat: no reload, no progress"  lacks "$out" 'thinking'
check "  and no extra load"                 test "$(loads)" = "$l0"
curl -s $P/api/chat -d "{\"model\":\"$OM\",\"stream\":false,\"messages\":[{\"role\":\"user\",\"content\":\"title?\"}]}" >/dev/null
check "a background task doesn't overwrite it" has "$(curl -s -X POST -H "$AUTH" "$P/proxy/wake?model=$OM&format=text")" "(context 131072)"
t=$(curl -s -X POST -H "$AUTH" "$P/proxy/wake?model=$OM&num_ctx=8192&format=text")
check "num_ctx= overrides it"               has "$t" "(context 8192)"
check "  and reloads with it"               waitfor 15 "has \"\$(curl -s $P/api/ps)\" '\"context_length\":8192'"

echo "28. Strata readiness from its /health; ready_models"
curl -s -X POST -H "$AUTH" "$P/proxy/sleep" >/dev/null
waitfor 15 "has \"\$(pc)\" '\"awake\":false'" || fail "sleep before readiness test"
waitfor 10 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"host_up\":false'" || fail "proxy saw sleep"
check "nothing ready while asleep"         has "$(curl -s -H "$AUTH" $P/proxy/status)" '"ready_models":\[\]'
curl -s -X POST -H "$AUTH" "$P/proxy/wake?model=$SM&format=text" >/dev/null
check "Strata model becomes ready"         waitfor 40 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"ready_models\":\[\"$SM\"\]'"
check "text status says loaded"            has "$(curl -s -H "$AUTH" "$P/proxy/status?format=text")" "Strata: $SM loaded"
out=$(curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"stream\":true,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "first chat after it: no waiting"    lacks "$out" 'thinking\|Loading'
check "  answer arrives"                   has "$out" '"content":" from strata"'
curl -s -X POST -H "$AUTH" "$P/proxy/wake?model=$SM2&format=text" >/dev/null
check "ready after a switch"               waitfor 40 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"ready_models\":\[\"$SM2\"\]'"
check "  learned from /health"             grep -q "Strata reports its model as loaded (/health)" target/proxy.log

echo "29. Strata unloading its model by itself between polls: the next chat shows the load"
curl -s -X POST -H "$AUTH" "$P/proxy/wake?model=$SM&format=text" >/dev/null
waitfor 40 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"ready_models\":\[\"$SM\"\]'" || fail "preheat $SM"
s0=$(pc | jget "d['silent_loads']")
curl -s -X POST "$CTL/ctl/strata_selfunload" >/dev/null
out=$(curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"stream\":true,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "load shown as a step"               has "$out" "✓ Loading $SM into memory"
check "  not a silent load"                test "$(pc | jget "d['silent_loads']")" = "$s0"
check "  answer arrives"                   has "$out" '"content":" from strata"'

echo "30. Strata 0.2: profiles, /v1/load and /v1/unload, its own unloads, the Host check"
mpc() { pc | jget "d['$1']"; }
# a) a profile whose server dies while loading: runtime status explains it
t0=$(date +%s)
out=$(curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d '{"model":"qwen-failing","stream":true,"messages":[{"role":"user","content":"hi"}]}')
check "failed profile named"               has "$out" "Strata's profile failing is failed (server_exited, engine exit code 1)"
check "  with the server's last log lines" has "$out" 'CUDA error: out of memory'
check "  fails fast"                       test $(( $(date +%s) - t0 )) -lt 9
check "  chat gets an error"               has "$out" '"error":{"message":"AI PC not available'
# b) a working profile again
out=$(curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"stream\":true,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "profile start works afterwards"     has "$out" '"content":" from strata"'
check "  running profile flash"            has "$(pc)" '"strata_profile":"flash"'
# c) Eject: Strata frees the GPU (POST /v1/unload), the server keeps running
u0=$(mpc strata_unloads)
curl -s -X POST -H "$SAUTH" $S/models/unload -H 'Content-Type: application/json' -d "{\"model\":\"$SM\"}" >/dev/null
check "eject unloads the model in Strata"  waitfor 5 "test \"\$(mpc strata_unloads)\" -gt $u0"
check "  server still running"             has "$(pc)" '"services":\["strata"\]'
check "  shown as unloaded"                test "$(curl -s -H "$SAUTH" $S/v1/models | jget "[m['status']['value'] for m in d['data'] if m['id']=='$SM'][0]")" = unloaded
l0=$(mpc strata_loads)
out=$(curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"stream\":true,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "next chat: visible load via /v1/load" has "$out" "✓ Loading $SM into memory"
check "  no restart of the server"         lacks "$out" 'Starting Strata'
check "  loaded once"                      test "$(mpc strata_loads)" = "$((l0 + 1))"
check "  answer arrives"                   has "$out" '"content":" from strata"'
# d) Strata unloading by itself (its idle_unload_s): the proxy follows
curl -s -X POST "$CTL/ctl/strata_selfunload" >/dev/null
check "Strata's own unload seen"           waitfor 5 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"strata_loaded\":null'"
check "  logged"                           grep -q "Strata reports $SM unloaded" target/proxy.log
# e) lazy_load: a preheat asks Strata to load (POST /v1/load)
curl -s -X POST -H "$AUTH" "$P/proxy/sleep" >/dev/null
waitfor 15 "has \"\$(pc)\" '\"awake\":false'" || fail "sleep before lazy test"
waitfor 10 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"host_up\":false'" || fail "proxy saw sleep"
curl -s -X POST "$CTL/ctl/strata_mode?m=lazy" >/dev/null
s0=$(pc | jget "d['silent_loads']")
curl -s -X POST -H "$AUTH" "$P/proxy/wake?model=$SM&format=text" >/dev/null
check "lazy Strata: ready after the preheat" waitfor 40 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"ready_models\":\[\"$SM\"\]'"
check "  loaded through /v1/load"          grep -q "Strata loaded its model (/v1/load)" target/proxy.log
check "  not by a request"                 test "$(pc | jget "d['silent_loads']")" = "$s0"
curl -s -X POST "$CTL/ctl/strata_mode?m=v02" >/dev/null
# f) unload_on_eject: the idle timer also frees the GPU (idle_unload_secs = 4 here)
u0=$(mpc strata_unloads)
check "idle eject unloads in Strata"       waitfor 12 "test \"\$(mpc strata_unloads)\" -gt $u0"

echo "31. Strata's Host check (a name instead of an IP in [strata] url) is explained"
curl -s -X POST -H "$AUTH" "$P/proxy/sleep" >/dev/null
waitfor 15 "has \"\$(pc)\" '\"awake\":false'" || fail "sleep before host test"
curl -s -X POST "$CTL/ctl/host_check?on=strict" >/dev/null
sed -e 's/^listen = "127.0.0.1:18434"/listen = "127.0.0.1:18438"/' -e 's#^data_dir = .*#data_dir = "target/e2e-data5"#' \
    -e 's/^listen = "127.0.0.1:18080"/listen = "127.0.0.1:18084"/' -e 's/^listen = "127.0.0.1:18091"/listen = "127.0.0.1:18095"/' -e 's#^url = "http://127.0.0.1:17080"#url = "http://localhost:17080"#' \
    -e 's/^\[power\]/[power]\nauto_suspend = false/' tests/e2e.toml > target/e2e-host.toml
grep -q 'localhost:17080' target/e2e-host.toml || fail "test config"
PATH="$PWD/tests/fakebin:$PATH" CONFIG_PATH=target/e2e-host.toml target/debug/switchyard > target/proxy5.log 2>&1 & P5PID=$!
waitfor 10 "curl -sf http://127.0.0.1:18438/ >/dev/null" || fail "fifth proxy did not start"
out=$(curl -s -N -H "$SAUTH" http://127.0.0.1:18084/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"stream\":true,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "Host refusal explained"             has "$out" 'Strata refuses the host name in \[strata\] url (http://localhost:17080)'
check "  fix suggested"                    has "$out" "Use the PC's IP address in \[strata\] url"
check "  not mistaken for a wrong key"     lacks "$out" 'rejected the proxy'
kill $P5PID 2>/dev/null || true
curl -s -X POST "$CTL/ctl/host_check?on=0" >/dev/null

echo "32. Strata 0.2: live server log while a profile starts; Origin not passed on"
curl -s -X POST "$CTL/ctl/load_secs?s=8" >/dev/null
out=$(curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"stream\":true,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "the profile's server log is shown"  has "$out" '↳ strata-q36: loading weights for flash'
check "  answer arrives"                   has "$out" '"content":" from strata"'
curl -s -X POST "$CTL/ctl/load_secs?s=3" >/dev/null
r=$(curl -s -H "$SAUTH" -H 'Origin: http://some-page.example' $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "answered"                           has "$r" 'Hello from strata'
check "  browser Origin not passed to Strata" bash -c "! grep -qi '\"origin\"' <<<'$r'"

echo "33. Open WebUI's model parameters reach Strata; Ollama-only names translated"
r=$(schat "{\"model\":\"$SM\",\"think\":false,\"num_predict\":128,\"top_k\":40,\"min_p\":0.05,\"repeat_penalty\":1.1,\"repeat_last_n\":64,\"seed\":7,\"stop\":[\"END\"],\"logit_bias\":{\"42\":-100},\"response_format\":{\"type\":\"json_object\"},\"stream_options\":{\"include_usage\":true},\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
x=$(jget "json.dumps(d['x_received'], sort_keys=True)" <<<"$r")
check "think:false -> reasoning_effort none" has "$x" '"reasoning_effort": "none"'
check "  think itself not sent"           lacks "$x" '"think"'
check "num_predict -> max_tokens"         has "$x" '"max_tokens": 128'
check "  num_predict itself not sent"     lacks "$x" '"num_predict"'
for kv in '"top_k": 40' '"min_p": 0.05' '"repeat_penalty": 1.1' '"repeat_last_n": 64' '"seed": 7' '"stop": \["END"\]' '"logit_bias": {"42": -100}' '"response_format": {"type": "json_object"}' '"include_usage": true'; do
  check "  passed as-is: $kv"            has "$x" "$kv"
done
r=$(schat "{\"model\":\"$SM\",\"think\":\"low\",\"reasoning_effort\":\"high\",\"max_tokens\":5,\"num_predict\":9,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
x=$(jget "json.dumps(d['x_received'], sort_keys=True)" <<<"$r")
check "Strata's own names win"            has "$x" '"max_tokens": 5, "messages"'
check "  reasoning_effort kept"           has "$x" '"reasoning_effort": "high"'

echo "34. Strata's aliases, image model and model metadata"
curl -s -X POST "$CTL/ctl/aliases?on=1" >/dev/null
check "alias learned"                     waitfor 5 "has \"\$(curl -s -H \"\$SAUTH\" $S/v1/models)\" '\"id\":\"coder-alias\"'"
m=$(curl -s -H "$SAUTH" $S/v1/models)
check "  listed with alias_of"            has "$m" "\"alias_of\":\"$SM\""
check "  image model listed"              has "$m" '"id":"flux-mini"'
check "  context size passed on"          has "$m" '"meta":{"n_ctx":131072}'
check "  image input passed on"           has "$m" '"input_modalities":\["text","image"\]'
st=$(jget "{m['id']:m['status']['value'] for m in d['data']}" <<<"$m")
check "  alias shares the model's status" has "$st" "'coder-alias': 'loaded'"
ev=$(curl -s -N --max-time 2 -H "$SAUTH" $S/models/sse || true)
check "  live status events for the alias" has "$ev" '"model":"coder-alias"'
check "  and for the image model"         has "$ev" '"model":"flux-mini"'
out=$(curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d '{"model":"coder-alias","stream":true,"messages":[{"role":"user","content":"hi"}]}')
check "chat by alias: no switch"          lacks "$out" 'Switching\|Stopping Strata'
check "  answer arrives"                  has "$out" '"content":" from strata"'
check "  model still counted loaded"      has "$(curl -s -H "$AUTH" $P/proxy/status)" "\"strata_loaded\":\"$SM\""
r=$(curl -s -H "$SAUTH" $S/v1/images/generations -H 'Content-Type: application/json' -d '{"model":"flux-mini","prompt":"a cat"}')
check "image generation passes through"   has "$r" 'b64_json'
check "  without a switch"                has "$(pc)" "\"strata_model\":\"$SM\""
check "wake by alias: already ready"      has "$(curl -s -X POST -H "$AUTH" "$P/proxy/wake?model=coder-alias&format=text")" 'already ready'
curl -s -X POST "$CTL/ctl/aliases?on=0" >/dev/null
check "a removed alias is forgotten"      waitfor 5 "lacks \"\$(curl -s -H \"\$SAUTH\" $S/v1/models)\" 'coder-alias'"

echo "35. By default a switch stops the other backend at once, cutting its answer off"
waitfor 40 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"ready_models\":\[\"$SM\"\]'" || curl -s -X POST -H "$AUTH" "$P/proxy/wake?model=$SM" >/dev/null
waitfor 40 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"ready_models\":\[\"$SM\"\]'" || fail "Strata ready before the switch test"
curl -s -X POST "$CTL/ctl/slow?s=0.7" >/dev/null
curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"stream\":true,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}" > target/long-answer.txt &
LONG=$!
sleep 1
out=$(curl -s -N $P/api/chat -d "{\"model\":\"$OM\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
wait $LONG || true
curl -s -X POST "$CTL/ctl/slow?s=0.02" >/dev/null
check "Ollama doesn't wait"               lacks "$out" 'Waiting for'
check "  stops Strata"                    has "$out" '✓ Stopping Strata'
check "  and answers"                     has "$out" '"content":" ollama"'
check "Strata's answer was cut off"       bash -c "! grep -q 'data: \[DONE\]' target/long-answer.txt"

echo "35b. A backend stopped behind the proxy's back is started again by the next request"
curl -s $P/api/chat -d "{\"model\":\"$OM\",\"stream\":false,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}" >/dev/null
curl -s -X POST "$CTL/ctl/ollama/stop" >/dev/null
out=$(curl -s -N $P/api/chat -d "{\"model\":\"$OM\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "Ollama gone: started again"       has "$out" 'Starting Ollama'
check "  answer arrives"                  has "$out" '"content":" ollama"'
curl -s -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}" >/dev/null
curl -s -X POST "$CTL/ctl/strata/stop" >/dev/null
out=$(curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"stream\":true,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "Strata gone: started again"       has "$out" "Starting Strata ($SM)"
check "  answer arrives"                  has "$out" '"content":" from strata"'

echo "36. Purging the model cache"
curl -s -X POST -H "$AUTH" "$P/proxy/wake?model=$SM2&format=text" >/dev/null
waitfor 40 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"ready_models\":\[\"$SM2\"\]'" || fail "preheat $SM2"
check "Ollama models cached (Ollama stopped)" has "$(curl -s $P/api/tags)" "$OM"
t=$(curl -s -X POST -H "$AUTH" "$P/proxy/purge?backend=ollama&format=text")
check "purge says what it did"            has "$t" '🧹 Ollama: forgot [0-9]* cached models. They come back the next time Ollama runs.'
check "  Ollama list now empty"           has "$(curl -s $P/api/tags)" '"models":\[\]'
check "  model details gone too"          test "$(code -X POST $P/api/show -d "{\"model\":\"$OM\"}")" = 404
check "  Strata list untouched"           has "$(curl -s -H "$SAUTH" $S/v1/models)" "\"id\":\"$SM2\""
t=$(curl -s -X POST -H "$AUTH" "$P/proxy/purge?backend=strata&format=text")
check "Strata purge: configured models stay" has "$t" 'stay listed'
check "  still listed"                    has "$(curl -s -H "$SAUTH" $S/v1/models)" "\"id\":\"$SM\""
check "  but Strata's running one re-read" has "$t" 'it runs, so its list was read again'
check "unknown backend refused"           test "$(code -X POST -H "$AUTH" "$P/proxy/purge?backend=nope")" = 400

echo "37. A restarted proxy finds which model runs, though each has its own key; a disabled Ollama is forgotten"
pkill -x switchyard || true
waitfor 10 "! pgrep -x switchyard >/dev/null" || fail "main proxy did not stop"
rm -rf target/e2e-data8 && cp -r target/e2e-data target/e2e-data8
python3 - <<'PY'
import json; p="target/e2e-data8/cache.json"; c=json.load(open(p))
c["ollama_models"]=[{"name":"uninstalled-model:latest"}]; json.dump(c,open(p,"w"))
PY
sed -e 's/^listen = "127.0.0.1:18434"/listen = "127.0.0.1:18441"/' -e 's#^data_dir = .*#data_dir = "target/e2e-data8"#' \
    -e 's/^listen = "127.0.0.1:18080"/listen = "127.0.0.1:18087"/' -e 's/^\[ollama\]/[ollama]\nenabled = false/' \
    -e 's/^\[power\]/[power]\nauto_suspend = false/' tests/e2e.toml > target/e2e-restart.toml
PATH="$PWD/tests/fakebin:$PATH" CONFIG_PATH=target/e2e-restart.toml target/debug/switchyard > target/proxy8.log 2>&1 & P8PID=$!
P8=http://127.0.0.1:18441; S8=http://127.0.0.1:18087
waitfor 10 "curl -sf $P8/ >/dev/null" || fail "eighth proxy did not start"
check "running model learned with its key" waitfor 10 "has \"\$(curl -s -H \"\$AUTH\" $P8/proxy/status)\" '\"strata_running\":\"$SM2\"'"
out=$(curl -s -N -H "$SAUTH" $S8/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM2\",\"stream\":true,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "  chat: no restart, no switch"     lacks "$out" 'Starting Strata\|Switching'
check "  answer arrives"                  has "$out" '"content":" from strata"'
check "disabled Ollama's cache forgotten" test "$(curl -s -H "$AUTH" $P8/proxy/status | jget "len(d['cached_models']['ollama'])")" = 0
check "a preheat of the disabled Ollama is refused" has "$(curl -s -X POST -H "$AUTH" "$P8/proxy/wake?backend=ollama&format=text")" 'Ollama is disabled in the proxy config'
curl -s -X POST "$CTL/ctl/strata/stop" >/dev/null
curl -s -X POST "$CTL/ctl/strata/start?profile=flash" >/dev/null
check "a model switched by hand on the PC is noticed" waitfor 15 "has \"\$(curl -s -H \"\$AUTH\" $P8/proxy/status)\" '\"strata_running\":\"$SM\"'"
out=$(curl -s -N -H "$SAUTH" $S8/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"stream\":true,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}")
check "  a chat to it: no restart"        lacks "$out" 'Starting Strata\|Switching'
check "  answer arrives"                  has "$out" '"content":" from strata"'
kill $P8PID 2>/dev/null || true

echo "38. finish_answers_before_switch = true: a switch lets the other backend finish its answer"
sed -e 's/^listen = "127.0.0.1:18434"/listen = "127.0.0.1:18443"/' -e 's#^data_dir = .*#data_dir = "target/e2e-data10"#' \
    -e 's/^listen = "127.0.0.1:18080"/listen = "127.0.0.1:18089"/' -e 's/^listen = "127.0.0.1:18091"/listen = "127.0.0.1:18096"/' \
    -e 's/^\[power\]/[power]\nauto_suspend = false\nfinish_answers_before_switch = true/' tests/e2e.toml > target/e2e-finish.toml
grep -q '^finish_answers_before_switch = true' target/e2e-finish.toml || fail "test config"
PATH="$PWD/tests/fakebin:$PATH" CONFIG_PATH=target/e2e-finish.toml target/debug/switchyard > target/proxy10.log 2>&1 & P10PID=$!
P=http://127.0.0.1:18443; S=http://127.0.0.1:18089
waitfor 10 "curl -sf $P/ >/dev/null" || fail "tenth proxy did not start"
curl -s -X POST -H "$AUTH" "$P/proxy/wake?model=$SM" >/dev/null
waitfor 40 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"ready_models\":\[\"$SM\"\]'" || fail "Strata ready before the switch test"
curl -s -X POST "$CTL/ctl/slow?s=0.7" >/dev/null
curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"stream\":true,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}" > target/long-answer.txt &
LONG=$!
sleep 1
curl -s -N $P/api/chat -d "{\"model\":\"$OM\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}" > target/switch-ollama.txt &
OLL=$!
sleep 1
# a new Strata chat while the switch away from Strata waits: not sent to the leaving server
curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d "{\"model\":\"$SM\",\"stream\":true,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}" > target/late-strata.txt &
LATE=$!
wait $LONG $OLL $LATE || true
curl -s -X POST "$CTL/ctl/slow?s=0.02" >/dev/null
out=$(cat target/switch-ollama.txt)
check "Ollama waits for Strata's answer"   has "$out" 'Waiting for 1 Strata answer to finish first'
check "  then stops Strata"               has "$out" '✓ Stopping Strata'
check "  and answers"                     has "$out" '"content":" ollama"'
check "Strata's answer was not cut off"   grep -q '"content":" from strata"' target/long-answer.txt
check "  it ended normally"               grep -q 'data: \[DONE\]' target/long-answer.txt
late=$(cat target/late-strata.txt)
check "a Strata chat during the switch waited for it" has "$late" 'Waiting for the current operation'
check "  then got Strata back"            has "$late" 'Starting Strata'
check "  and its answer"                  has "$late" '"content":" from strata"'
check "  the switch didn't wait for it"   lacks "$out" '2 Strata answers'
kill $P10PID 2>/dev/null || true

echo "39. auto_presets: the strata launch presets on the PC become models"
sed -e 's/^listen = "127.0.0.1:18434"/listen = "127.0.0.1:18444"/' -e 's#^data_dir = .*#data_dir = "target/e2e-data11"#' \
    -e 's/^listen = "127.0.0.1:18080"/listen = "127.0.0.1:18090"/' -e 's/^listen = "127.0.0.1:18091"/listen = "127.0.0.1:18097"/' -e 's/^auto_presets = false/auto_presets = true/' \
    -e 's/^\[power\]/[power]\nauto_suspend = false/' tests/e2e.toml > target/e2e-presets.toml
rm -rf target/e2e-data11
PATH="$PWD/tests/fakebin:$PATH" CONFIG_PATH=target/e2e-presets.toml target/debug/switchyard > target/proxy11.log 2>&1 & P11PID=$!
P=http://127.0.0.1:18444; S=http://127.0.0.1:18090
waitfor 10 "curl -sf $P/ >/dev/null" || fail "eleventh proxy did not start"
curl -s -X POST -H "$AUTH" "$P/proxy/wake?backend=none" >/dev/null
check "presets found and listed"          waitfor 20 "has \"\$(curl -s -H \"\$SAUTH\" $S/v1/models)\" '\"id\":\"Big-128K\"'"
m=$(curl -s -H "$SAUTH" $S/v1/models)
check "  each under its preset name"      has "$m" '"id":"Big-64K"'
check "  (no spaces: Open WebUI refuses them in ids)" lacks "$m" '"id":"Big 64K"'
check "  shown with its own name"         has "$m" '"name":"Big 64K"'
check "  the configured Coder entry wins" lacks "$m" '"id":"Coder"'
check "  configured models still listed"  has "$m" "\"id\":\"$SM\""
check "  this-computer-only skipped"      lacks "$m" 'Laptop'
check "  other port skipped"              lacks "$m" 'Elsewhere'
check "  never-started skipped"           lacks "$m" 'Never run'
log=$(sed 's/\x1b\[[0-9;]*m//g' target/proxy11.log)
check "  reasons logged: access"          has "$log" 'Laptop: it serves on the PC only (Access "This computer only"): choose "My local network"'
check "  a Cloudflare-tunnel preset too"  has "$log" 'Tunnel: it serves on the PC only (Access "Cloudflare tunnel")'
check "  and isn't listed"                lacks "$m" 'Tunnel'
check "  reasons logged: port"            has "$log" 'Elsewhere: it serves on port 9999, the proxy expects 17080'
check "  reasons logged: never started"   has "$log" 'Never run: it has never been started: run `strata launch --preset "Never run"` once'
check "  in /proxy/models"                has "$(curl -s -H "$AUTH" $P/proxy/models)" '"Big-64K","Big-128K"'
check "  with their names"                has "$(curl -s -H "$AUTH" $P/proxy/models)" '"names":{"Big-128K":"Big 128K","Big-64K":"Big 64K"}'
out=$(curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d '{"model":"Big-64K","stream":true,"messages":[{"role":"user","content":"hi"}]}')
check "chat to a found preset starts it"  has "$out" '"content":" from strata"'
check "  through its profile"             has "$(pc)" '"strata_profile":"launch-big-64k"'
out=$(curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d '{"model":"Big-128K","stream":true,"messages":[{"role":"user","content":"hi"}]}')
check "same model, other preset: switched" has "$out" 'Switching Strata model: Big-64K → Big-128K'
check "  answer arrives"                  has "$out" '"content":" from strata"'
check "  now its profile runs"            has "$(pc)" '"strata_profile":"launch-big-128k"'
r=$(curl -s -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d '{"model":"Big 128K","messages":[{"role":"user","content":"hi"}]}')
check "  with the key from its run config" has "$r" '"x-api-key":"big-key"'
check "  no switch the second time"       lacks "$(curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d '{"model":"Big-128K","stream":true,"messages":[{"role":"user","content":"hi"}]}')" 'Switching'
st=$(curl -s -H "$SAUTH" $S/v1/models | jget "{m['id']:m['status']['value'] for m in d['data']}")
check "  Loaded: the 128K preset"         has "$st" "'Big-128K': 'loaded'"
check "  not the 64K one (same model)"    has "$st" "'Big-64K': 'unloaded'"
check "kept for while the PC sleeps"      grep -q '"Big 128K"' target/e2e-data11/cache.json
check "  readable by the proxy only (it holds keys)" test "$(python3 -c "import os;print(oct(os.stat('target/e2e-data11/cache.json').st_mode & 0o777)[-3:])")" = 600
check "a model URL with a space works"    has "$(curl -s -H "$SAUTH" "$S/v1/models/Big%20128K")" '"id":"Big-128K"'
check "  and with its id"                 has "$(curl -s -H "$SAUTH" "$S/v1/models/Big-128K")" '"name":"Big 128K"'
check "  a preheat by name finds its id"  has "$(curl -s -X POST -H "$AUTH" "$P/proxy/wake?model=Big%20128K&format=text")" 'is already ready'
ctx=$(curl -s -H "$SAUTH" $S/v1/models | jget "{m['id']:m.get('meta',{}).get('n_ctx') for m in d['data']}")
check "each preset shows its own context" has "$ctx" "'Big-64K': 65536"
check "  (same model, other context)"     has "$ctx" "'Big-128K': 131072"
# started by hand on the PC: the other preset of the same model, with its own key
curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d '{"model":"Big-64K","stream":true,"messages":[{"role":"user","content":"hi"}]}' >/dev/null
curl -s -X POST "$CTL/ctl/strata/stop" >/dev/null
curl -s -X POST "$CTL/ctl/strata/start?profile=launch-big-128k" >/dev/null
check "a hand switch between presets of one model is noticed (by key)" waitfor 20 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"strata_running\":\"Big-128K\"'"
r=$(curl -s -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d '{"model":"Big-128K","messages":[{"role":"user","content":"hi"}]}')
check "  and a chat to it works, no restart" has "$r" 'Hello from strata'
# a preset deleted on the PC while it runs can still be stopped for a switch
python3 - <<'PY'
import json, os; p = os.environ["FAKE_STATE"] + "/presets.json"; d = json.load(open(p))
d["presets"] = [x for x in d["presets"] if x["name"] != "Big 128K"]; json.dump(d, open(p, "w"))
PY
curl -s -X POST -H "$AUTH" "$P/proxy/purge?backend=strata" >/dev/null
check "  the deleted preset is gone"       lacks "$(curl -s -H "$SAUTH" $S/v1/models)" '"Big-128K"'
out=$(curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d '{"model":"Big-64K","stream":true,"messages":[{"role":"user","content":"hi"}]}')
check "  switching away still stops it"    has "$out" '✓ Stopping Strata (Big-128K)'
check "  and starts the other"             has "$(pc)" '"strata_profile":"launch-big-64k"'
# Strata's server away for a moment while its runtime stays live (engine
# restarting, too busy to accept): mid-way through an agent's tool calls
curl -s -X POST "$CTL/ctl/strata_restart?secs=3" >/dev/null
out=$(curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d '{"model":"Big-64K","stream":true,"messages":[{"role":"user","content":"hi"}]}')
check "a server away for a moment: answered" has "$out" '"content":" from strata"'
check "  without starting it again"       lacks "$out" 'Starting Strata'
curl -s -X POST "$CTL/ctl/strata_restart?secs=12" >/dev/null
out=$(curl -s -N -H "$SAUTH" $S/v1/chat/completions -H 'Content-Type: application/json' -d '{"model":"Big-64K","stream":true,"messages":[{"role":"user","content":"hi"}]}')
check "away longer, runtime live: answered" has "$out" '"content":" from strata"'
check "  no 'live managed runtime' error" lacks "$out" 'live managed runtime'
check "  its runtime was waited for"      has "$(sed 's/\x1b\[[0-9;]*m//g' target/proxy11.log)" 'is already running (its runtime says so)'
check "  and never stopped"               has "$(pc)" '"strata_profile":"launch-big-64k"'
kill $P11PID 2>/dev/null || true

echo "39b. [pc] name: the PC's name in every message"
sed -e 's/^\[pc\]/[pc]\nname = "Gaming Rig"/' -e 's/^listen = "127.0.0.1:18434"/listen = "127.0.0.1:18445"/' \
    -e 's/^listen = "127.0.0.1:18080"/listen = "127.0.0.1:18098"/' -e 's/^listen = "127.0.0.1:18091"/listen = "127.0.0.1:18099"/' -e 's|^data_dir = .*|data_dir = "target/e2e-data-name"|' \
    tests/e2e.toml > target/e2e-name.toml
rm -rf target/e2e-data-name
PATH="$PWD/tests/fakebin:$PATH" CONFIG_PATH=target/e2e-name.toml target/debug/switchyard > target/proxy-name.log 2>&1 & PNPID=$!
waitfor 10 "curl -sf http://127.0.0.1:18445/ >/dev/null" || fail "named proxy did not start"
t=$(curl -s -H "$AUTH" "http://127.0.0.1:18445/proxy/status?format=text")
check "status uses the name"              has "$t" 'Gaming Rig is'
check "  and says it in the JSON"         has "$(curl -s -H "$AUTH" http://127.0.0.1:18445/proxy/status)" '"pc_name":"Gaming Rig"'
check "  no 'AI PC' left"                 lacks "$t" 'AI PC'
kill $PNPID 2>/dev/null || true

echo "40. An old config gets told what replaced a removed option"
sed -e 's/^\[strata\]/[strata]\napi_key = "old-key"/' tests/e2e.toml > target/e2e-old.toml
out=$(CONFIG_PATH=target/e2e-old.toml target/debug/switchyard 2>&1 || true) # a bad config exits at once
check "removed option explained"          has "$out" "\[strata\] api_key was removed: Strata's keys are read from each model's run config"

echo "41. Basalt: discovered from its config on the PC, router switching, eject, metrics"
# The main proxy was replaced by section 38's; restart it on the usual ports for this section.
sed -e 's/^\[power\]/[power]\nauto_suspend = true/' tests/e2e.toml > target/e2e-basalt.toml
grep -q '127.0.0.1:18091' target/e2e-basalt.toml || fail "test config"
CONFIG_PATH=target/e2e-basalt.toml target/debug/switchyard > target/proxy-basalt.log 2>&1 & PB=$!
P=http://127.0.0.1:18434; S=http://127.0.0.1:18080; B=http://127.0.0.1:18091
waitfor 10 "curl -sf $P/ >/dev/null" || fail "basalt proxy did not start"
waitfor 10 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"host_up\":true'" || true
curl -s -X POST -H "$AUTH" "$P/proxy/sleep" >/dev/null
waitfor 15 "has \"\$(pc)\" '\"awake\":false'" || fail "sleep before basalt test"
waitfor 10 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"host_up\":false'" || fail "proxy saw sleep"
check "basalt models discovered and listed while asleep" has "$(curl -s -H "$BAUTH" $B/v1/models)" '"id":"qwen4"'
check "  both of them"      has "$(curl -s -H "$BAUTH" $B/v1/models)" '"id":"deepseek"'
check "  shown unloaded"    has "$(curl -s -H "$BAUTH" $B/v1/models)" '"status":{"value":"unloaded"}'
check "  with their context" has "$(curl -s -H "$BAUTH" $B/v1/models)" '"context_length":262144'
check "Basalt port without key -> 401" test "$(curl -s -o /dev/null -w '%{http_code}' $B/v1/models)" = 401
check "in /proxy/models"    has "$(curl -s -H "$AUTH" $P/proxy/models)" '"basalt":\["qwen4","deepseek"\]'
check "unknown basalt model rejected by wake" has "$(curl -s -X POST -H "$AUTH" "$P/proxy/wake?backend=basalt&model=nope&format=text")" 'Unknown Basalt model'
check "basalt metrics while stopped -> 503" test "$(curl -s -o /dev/null -w '%{http_code}' -H "$AUTH" $P/proxy/basalt-metrics)" = 503
check "basalt monitor while stopped -> 503" test "$(curl -s -o /dev/null -w '%{http_code}' -H "$AUTH" $P/proxy/basalt-monitor)" = 503
out=$(curl -s -N -H "$BAUTH" $B/v1/chat/completions -H 'Content-Type: application/json' -d '{"model":"qwen4","stream":true,"messages":[{"role":"user","content":"hi"}]}')
check "wake progress shown"        has "$out" 'Waking AI PC'
check "Basalt started"             has "$out" 'Starting Basalt'
check "model loaded through the router" has "$out" 'Loading qwen4 into memory'
check "answer arrives (with the discovered key)" has "$out" '"content":" from basalt"'
check "only basalt running"        has "$(pc)" '"services":\["basalt"\]'
check "status shows basalt loaded" has "$(curl -s -H "$AUTH" $P/proxy/status)" '"basalt_loaded":\["qwen4"\]'
check "text status says loaded"    has "$(curl -s -H "$AUTH" "$P/proxy/status?format=text")" 'Basalt: qwen4 loaded'
check "ready_models has it"        has "$(curl -s -H "$AUTH" $P/proxy/status)" '"ready_models":\["qwen4"\]'
m=$(curl -s -H "$BAUTH" $B/v1/models)
check "Loaded indicator on qwen4"  has "$m" '"loaded":true'
check "metrics through the proxy"  has "$(curl -s -H "$AUTH" $P/proxy/basalt-metrics)" '"tok_s":41.2'
mon=$(curl -s -H "$AUTH" $P/proxy/basalt-monitor)
check "monitor through the proxy"       has "$mon" '"requests":\['
check "  slots alongside"               has "$mon" '"slots":\['
check "  monitor verbatim (in_flight)"  has "$mon" '"capacity":4,"in_flight":1'
check "  a generating record"           has "$mon" '"finished_at":null.*"state":"generating"'
check "  a completed record's draft"    has "$mon" '"draft_n":6,"draft_n_accepted":4'
check "  busy slot with tok_s"          has "$mon" '"is_processing":true,"state":"decoding","tok_s":20.0'
r=$(curl -s -H "$BAUTH" $B/v1/chat/completions -H 'Content-Type: application/json' -d '{"model":"qwen4","drop_me":1,"custom_field":42,"messages":[{"role":"user","content":"hi"}]}')
check "non-streaming response"     has "$r" '"content":"Hello from basalt"'
check "drop_params removed"        lacks "$r" 'drop_me'
check "custom fields reach Basalt" has "$r" '"custom_field":42'
r=$(curl -s -H "$BAUTH" $B/v1/messages -H 'Content-Type: application/json' -d '{"model":"qwen4","messages":[{"role":"user","content":"hi"}]}')
check "Anthropic /v1/messages passes through" has "$r" 'Hello from basalt'
out=$(curl -s -N -H "$BAUTH" $B/v1/responses -H 'Content-Type: application/json' -d '{"model":"deepseek","stream":true,"input":[{"role":"user","content":"hi"}]}')
check "responses API: Basalt's events relayed" has "$out" 'response.completed'
check "  answer arrives"                        has "$out" 'Hello'
out=$(curl -s -N -H "$BAUTH" $B/v1/chat/completions -H 'Content-Type: application/json' -d '{"model":"deepseek","stream":true,"messages":[{"role":"user","content":"hi"}]}')
check "router switch: answer arrives" has "$out" '"content":" from basalt"'
check "  no server restart"        lacks "$out" 'Starting Basalt'
check "  Basalt swapped inside"    has "$(pc)" '"basalt_loaded":\["deepseek"\]'
st=$(curl -s -H "$BAUTH" $B/v1/models | jget "{m['id']:m['status']['value'] for m in d['data']}")
check "Loaded indicator moved"     has "$st" "'deepseek': 'loaded'"
check "  qwen4 now unloaded"       has "$st" "'qwen4': 'unloaded'"
code404=$(curl -s -o /dev/null -w '%{http_code}' -H "$BAUTH" $B/v1/chat/completions -H 'Content-Type: application/json' -d '{"model":"nope","messages":[]}')
check "unknown model -> 404 on Basalt port" test "$code404" = 404
check "eject via llama.cpp unload" has "$(curl -s -X POST -H "$BAUTH" $B/models/unload -H 'Content-Type: application/json' -d '{"model":"deepseek"}')" '"success":true'
check "  model now unloaded"       has "$(curl -s -H "$BAUTH" $B/v1/models)" '"status":{"value":"unloaded"}'
check "  suspend pending"          has "$(curl -s -H "$AUTH" $P/proxy/status)" '"eject_suspend_in_secs":[0-9]'
check "PC suspended after eject"   waitfor 10 "has \"\$(pc)\" '\"awake\":false'"
check "basalt still listed while asleep" has "$(curl -s -H "$BAUTH" $B/v1/models)" '"id":"deepseek"'
curl -s -H "$AUTH" -X POST "$P/proxy/wake?backend=basalt&model=deepseek" >/dev/null
check "preheat loads through the router" waitfor 20 "has \"\$(curl -s -H \"\$AUTH\" $P/proxy/status)\" '\"ready_models\":\[\"deepseek\"\]'"
check "/proxy/eject basalt"        has "$(curl -s -X POST -H "$AUTH" "$P/proxy/eject?backend=basalt&format=text")" '⏏️ deepseek ejected. AI PC sleeps in'
check "  and the PC sleeps"        waitfor 10 "has \"\$(pc)\" '\"awake\":false'"
# A Responses-API request wakes the PC like a chat does, and shows the wake as
# thinking: Open WebUI passes the proxy's chat-completions chunks through its
# Responses converter untouched (that is how the loading log reaches the chat).
out=$(curl -s -N -H "$BAUTH" $B/v1/responses -H 'Content-Type: application/json' -d '{"model":"deepseek","stream":true,"input":[{"role":"user","content":"hi"}]}')
check "responses wake: progress as thinking" has "$out" '"reasoning_content"'
check "  PC waking shown"                    has "$out" 'Waking AI PC'
check "  Basalt started"                     has "$out" 'Starting Basalt'
check "  model loaded"                       has "$out" 'Loading deepseek into memory'
check "  answer arrives"                     has "$out" 'Hello'
check "  Basalt's events follow"             has "$out" 'response.completed'
kill $PB 2>/dev/null || true

echo "42. Strata and Basalt sharing one port: Strata's liveness tells them apart"
# A proxy whose [strata] url is Basalt's port — the collision the two have by
# default (both 8080). Without the fingerprint, Strata's probe accepted
# Basalt's answers: a phantom "Stopping Strata" step on every Basalt request
# and a "strata_up" that never went down while Basalt ran.
sed -e 's|^listen = "127.0.0.1:18434"|listen = "127.0.0.1:18435"|' \
    -e 's|^url = "http://127.0.0.1:17080"|url = "http://127.0.0.1:17081"|' \
    -e 's|^listen = "127.0.0.1:18080"|listen = "127.0.0.1:18085"|' \
    -e 's|^listen = "127.0.0.1:18091"|listen = "127.0.0.1:18095"|' \
    tests/e2e.toml > target/e2e-crosstalk.toml
grep -q 'url = "http://127.0.0.1:17081"' target/e2e-crosstalk.toml || fail "crosstalk test config"
CONFIG_PATH=target/e2e-crosstalk.toml target/debug/switchyard > target/proxy-crosstalk.log 2>&1 & PC2=$!
P=http://127.0.0.1:18435; B=http://127.0.0.1:18095
waitfor 10 "curl -sf $P/ >/dev/null" || fail "crosstalk proxy did not start"
curl -s -X POST -H "$AUTH" "$P/proxy/sleep" >/dev/null
waitfor 15 "has \"\$(pc)\" '\"awake\":false'" || fail "sleep before crosstalk test"
out=$(curl -s -N -H "$BAUTH" $B/v1/chat/completions -H 'Content-Type: application/json' -d '{"model":"qwen4","stream":true,"messages":[{"role":"user","content":"hi"}]}')
check "basalt chat answered"           has "$out" '"content":" from basalt"'
check "  no phantom Strata stop"       lacks "$out" 'Stopping Strata'
check "  basalt up"                    has "$(curl -s -H "$AUTH" $P/proxy/status)" '"basalt_up":true'
check "  strata not up"                has "$(curl -s -H "$AUTH" $P/proxy/status)" '"strata_up":false'
sleep 3   # polls ran: Basalt keeps answering on the shared port
check "strata still down after polls"  has "$(curl -s -H "$AUTH" $P/proxy/status)" '"strata_up":false'
out=$(curl -s -N -H "$BAUTH" $B/v1/chat/completions -H 'Content-Type: application/json' -d '{"model":"deepseek","stream":true,"messages":[{"role":"user","content":"hi"}]}')
check "second basalt chat answered"    has "$out" '"content":" from basalt"'
check "  still no phantom stop"        lacks "$out" 'Stopping Strata'
kill $PC2 2>/dev/null || true

echo "All $pass checks passed."
