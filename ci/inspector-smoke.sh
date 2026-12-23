#!/usr/bin/env bash
# Smoke test of the MCP endpoint with the MCP Inspector CLI
# (https://github.com/modelcontextprotocol/inspector).
#
# Starts the server binary on a scratch database without OPS credentials. Through the web pages,
# as people would, the admin creates an account, the account chooses its password with the setup
# link and creates a token; then the token's key lists tools and prompts and calls a tool. No call
# reaches OPS, so no EPO credentials are needed. Then the `admin` commands set up another account
# and token beside the running server, and SIGTERM stops it.
#
#   ci/inspector-smoke.sh [path/to/anteria-server]     (default: target/release/anteria-server)
set -euo pipefail

BIN=${1:-target/release/anteria-server}
INSPECTOR=${INSPECTOR:-@modelcontextprotocol/inspector@2.14.0}
PORT=${PORT:-18080}
BASE="http://127.0.0.1:$PORT"
WORK=$(mktemp -d)
PASSWORD="ci-smoke-password-$RANDOM$RANDOM"

cleanup() {
  [[ -n "${SERVER_PID:-}" ]] && kill "$SERVER_PID" 2>/dev/null || true
  if [[ "${FAILED:-1}" == 1 ]]; then echo "--- server log ---"; cat "$WORK/server.log" || true; fi
  rm -rf "$WORK"
}
trap cleanup EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }

ANTERIA_BIND="127.0.0.1:$PORT" \
ANTERIA_ADMIN_PASSWORD="$PASSWORD" \
ANTERIA_DATABASE="$WORK/anteria.db" \
ANTERIA_KEY_FILE="$WORK/anteria.key" \
ANTERIA_CPC_TITLES="$WORK/cpc-titles.db" \
ANTERIA_OPS_BASE_URL="http://127.0.0.1:9/3.2" \
RUST_LOG="anteria=debug,warn" \
  "$BIN" >"$WORK/server.log" 2>&1 &
SERVER_PID=$!

for _ in $(seq 1 50); do
  curl -fs -o /dev/null "$BASE/admin/login" && break
  kill -0 "$SERVER_PID" 2>/dev/null || fail "server exited"
  sleep 0.2
done
curl -fs -o /dev/null "$BASE/admin/login" || fail "server did not start"

csrf_of() { grep -o 'name="csrf" value="[^"]*"' | head -1 | sed 's/.*value="//; s/"$//'; }

# Admin login, then create an account with every tool and service (the form's defaults).
JAR="$WORK/cookies"
curl -fs -o /dev/null -c "$JAR" --data-urlencode "username=admin" --data-urlencode "password=$PASSWORD" \
  "$BASE/admin/login"
NEW=$(curl -fs -b "$JAR" "$BASE/admin/users/new")
CSRF=$(csrf_of <<<"$NEW")
[[ -n "$CSRF" ]] || fail "no CSRF token on the new-account form"
# Post every checkbox and field the form shows, as a browser would.
FORM=(--data-urlencode "csrf=$CSRF" --data-urlencode "name=ci-smoke" --data-urlencode "enabled=on"
      --data-urlencode "services_all=on"
      --data-urlencode "rate_per_minute=600" --data-urlencode "daily_requests=10000" --data-urlencode "daily_mb=200")
for t in $(grep -o 'name="tool\.[a-z_]*"' <<<"$NEW" | sed 's/name="//; s/"$//' | sort -u); do
  FORM+=(--data-urlencode "$t=on")
done
CREATED=$(curl -fs -b "$JAR" "${FORM[@]}" "$BASE/admin/users")
LINK=$(grep -o '<div class="key">[^<]*/admin/welcome/[0-9a-f]*' <<<"$CREATED" | sed 's/.*>//')
[[ -n "$LINK" ]] || fail "no setup link on the account-created page"
echo "created account ci-smoke"

# The account chooses its password with the link (which signs it in), then creates a token.
MINE="$WORK/cookies-account"
ACCOUNT_PASSWORD="ci-smoke-account-$RANDOM$RANDOM"
WELCOME="/admin/welcome/${LINK##*/admin/welcome/}"
curl -fs -o /dev/null -c "$MINE" --data-urlencode "password=$ACCOUNT_PASSWORD" \
  --data-urlencode "password2=$ACCOUNT_PASSWORD" "$BASE$WELCOME"
grep -q anteria_session "$MINE" || fail "the setup link did not sign the account in"
TCSRF=$(curl -fs -b "$MINE" "$BASE/admin/tokens/new" | csrf_of)
[[ -n "$TCSRF" ]] || fail "no CSRF token on the new-token form"
TOKEN=$(curl -fs -b "$MINE" --data-urlencode "csrf=$TCSRF" --data-urlencode "name=inspector" \
  --data-urlencode "same_tools=on" --data-urlencode "same_services=on" "$BASE/admin/tokens")
KEY=$(grep -o '<div class="key">anteria_[0-9a-f]*' <<<"$TOKEN" | sed 's/.*>//')
[[ -n "$KEY" ]] || fail "no API key on the token-created page"
echo "created token inspector (key ${KEY:0:11}…)"

inspector() {
  npx -y "$INSPECTOR" --cli "$BASE/mcp" --transport http \
    --header "Authorization: Bearer $KEY" "$@"
}

echo "== tools/list"
TOOLS=$(inspector --method tools/list)
for t in published_search portfolio_stats published_retrieve family legal register_search \
         cpc_retrieve cpc_title_search number_convert continue_result read_guide; do
  jq -e --arg t "$t" '.tools | any(.name == $t)' <<<"$TOOLS" >/dev/null || fail "tool $t not listed"
done
jq -e '.tools | all(.inputSchema.type == "object")' <<<"$TOOLS" >/dev/null || fail "a tool lacks an object inputSchema"
jq -e '.tools | map(select(.name != "published_image" and .name != "continue_result")) | all(.outputSchema.type == "object")' \
  <<<"$TOOLS" >/dev/null || fail "a tool lacks an object outputSchema"
echo "$(jq '.tools | length' <<<"$TOOLS") tools listed"

echo "== prompts/list (this version ships none)"
inspector --method prompts/list | jq -e '.prompts == []' >/dev/null || fail "prompts/list should be empty"

# The Inspector CLI has no skills methods: send JSON-RPC directly (the server keeps no sessions).
rpc() {
  curl -fs "$BASE/mcp" -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
    -H "Accept: application/json, text/event-stream" -H "MCP-Protocol-Version: 2025-11-25" \
    -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"$1\",\"params\":$2}"
}

echo "== skills (SEP-2640, this version ships none)"
rpc skills/list '{}' | jq -e '.result.skills == []' >/dev/null || fail "skills/list should be empty"

echo "== tools/call read_guide (structured content that matches its output schema)"
OUT=$(inspector --method tools/call --tool-name read_guide --tool-arg name=cql)
jq -se 'any(.[]; .isError == false and (.structuredContent.text | startswith("# CQL")))' <<<"$OUT" >/dev/null \
  || fail "read_guide cql did not return the guide as structured content"

echo "== tools/call continue_result (unknown id: a tool error, not a protocol error)"
OUT=$(inspector --method tools/call --tool-name continue_result --tool-arg continuation=c_nonexistent || true)
echo "$OUT" | head -c 400; echo
jq -se 'any(.[]; has("content") and .isError == true)' <<<"$OUT" >/dev/null || fail "continue_result with an unknown id should be a tool error"

echo "== tools/call published_search (no OPS credentials: a tool error)"
OUT=$(inspector --method tools/call --tool-name published_search --tool-arg 'query=ti=plastic' || true)
echo "$OUT" | head -c 400; echo
jq -se 'any(.[]; has("content") and .isError == true)' <<<"$OUT" >/dev/null || fail "published_search without OPS credentials should be a tool error"

echo "== a wrong key is refused"
if npx -y "$INSPECTOR" --cli "$BASE/mcp" --transport http --header "Authorization: Bearer anteria_wrong" \
     --method tools/list >/dev/null 2>&1; then
  fail "tools/list with a wrong key succeeded"
fi

echo "== admin commands, beside the running server"
printf 'ANTERIA_DATABASE=%s\nANTERIA_KEY_FILE=%s\n' "$WORK/anteria.db" "$WORK/anteria.key" >"$WORK/anteria.env"
admin() { "$BIN" admin "$@" --env "$WORK/anteria.env"; }
admin account ensure ci-cli | jq -e '.changed' >/dev/null || fail "account ensure changed nothing"
(umask 077; admin token new-key >"$WORK/token.key")
admin token ensure --account ci-cli --name smoke --key-file "$WORK/token.key" | jq -e '.changed' >/dev/null \
  || fail "token ensure changed nothing"
admin token ensure --account ci-cli --name smoke --key-file "$WORK/token.key" | jq -e '.changed == false' >/dev/null \
  || fail "token ensure is not repeatable"
KEY=$(cat "$WORK/token.key")
rpc tools/list '{}' | jq -e '.result.tools | length > 0' >/dev/null \
  || fail "the running server does not accept the new token"
admin backup "$WORK/backups" | jq -e '.file' >/dev/null || fail "backup"
admin status | jq -e '.admin and .master_key == "key file"' >/dev/null || fail "status"
STATUS=0
admin nonsense 2>/dev/null || STATUS=$?
[[ "$STATUS" == 2 ]] || fail "wrong usage should exit 2, not $STATUS"

echo "== SIGTERM (what systemd sends) stops the server cleanly"
kill -TERM "$SERVER_PID"
STATUS=0
wait "$SERVER_PID" || STATUS=$?
SERVER_PID=
[[ "$STATUS" == 0 ]] || fail "the server exited with status $STATUS on SIGTERM"

FAILED=0
echo "inspector smoke test passed"
