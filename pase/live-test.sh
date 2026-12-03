#!/QOpenSys/usr/bin/sh
set -e
export PATH=/QOpenSys/pkgs/bin:/QOpenSys/usr/bin:$PATH

APP_HOME=${APP_HOME:-$HOME/ibmi-axum-app}
APP_BIN="$APP_HOME/ibmi-axum-app"
PORT=${PORT:-18082}
APP_LIB=${APP_LIB:-ROBKRAUDY1}
LOG_FILE="$APP_HOME/live-test.log"
BASE_URL="http://127.0.0.1:$PORT"

rm -f "$LOG_FILE"
touch "$LOG_FILE"
setccsid 1208 "$LOG_FILE" 2>/dev/null || true

export QIBM_MULTI_THREADED=Y
export QIBM_USE_DESCRIPTOR_STDIO=Y
export XPG_SUS_ENV=ON
export PASE_STDIO_ISATTY=N
export BIND_ADDR="127.0.0.1:$PORT"
export APP_LIB="$APP_LIB"

"$APP_BIN" >> "$LOG_FILE" 2>&1 &
SRV_PID=$!

cleanup() {
  if kill -0 "$SRV_PID" 2>/dev/null; then
    kill -TERM "$SRV_PID" 2>/dev/null || true
    i=0
    while [ "$i" -lt 20 ] && kill -0 "$SRV_PID" 2>/dev/null; do
      sleep 1
      i=$((i + 1))
    done
    kill -KILL "$SRV_PID" 2>/dev/null || true
  fi
}
trap cleanup EXIT

# Pick curl or python3 as HTTP client
if command -v curl >/dev/null 2>&1; then
  HTTP_TOOL=curl
elif command -v python3 >/dev/null 2>&1; then
  HTTP_TOOL=python3
else
  echo "FATAL: neither curl nor python3 found in PATH" >&2
  exit 1
fi

http_req() {
  method="$1"
  path="$2"
  body="$3"
  if [ "$HTTP_TOOL" = "curl" ]; then
    if [ -n "$body" ]; then
      curl -sS -w "\nHTTP_CODE:%{http_code}" -X "$method" \
        -H "Content-Type: application/json" -d "$body" "$BASE_URL$path"
    else
      curl -sS -w "\nHTTP_CODE:%{http_code}" -X "$method" "$BASE_URL$path"
    fi
  else
    python3 - "$method" "$BASE_URL$path" "$body" <<'PY'
import sys, urllib.request, urllib.error
method, url, body = sys.argv[1], sys.argv[2], sys.argv[3]
data = body.encode('utf-8') if body else None
headers = {'Content-Type': 'application/json'} if body else {}
req = urllib.request.Request(url, data=data, headers=headers, method=method)
try:
    with urllib.request.urlopen(req, timeout=15) as r:
        print(r.read().decode('utf-8'))
        print(f"HTTP_CODE:{r.status}")
except urllib.error.HTTPError as e:
    print(e.read().decode('utf-8'))
    print(f"HTTP_CODE:{e.code}")
PY
  fi
}

# Wait until live server answers /health
i=0
while [ "$i" -lt 20 ]; do
  if out=$(http_req GET /health "" 2>/dev/null) && echo "$out" | grep -q "HTTP_CODE:200"; then
    break
  fi
  sleep 1
  i=$((i + 1))
done

echo "=== 1. GET /health ==="
http_req GET /health ""

echo "=== 2. GET /db/sysinfo ==="
http_req GET /db/sysinfo ""

echo "=== 3. POST /items (CREATE) ==="
CODE="RST_$(date +%s)"
CREATE_OUT=$(http_req POST /items "{\"code\":\"$CODE\",\"name\":\"Rust PASE Widget\",\"stock\":25,\"price\":\"10.00\"}")
echo "$CREATE_OUT"
echo "$CREATE_OUT" | grep -q "HTTP_CODE:201"
ITEM_ID=$(echo "$CREATE_OUT" | sed -n 's/.*"ID":"\([0-9]*\)".*/\1/p' | head -n 1)
if [ -z "$ITEM_ID" ]; then
  echo "FATAL: could not extract created item ID" >&2
  exit 1
fi
echo "Created ID=$ITEM_ID"

echo "=== 4. GET /items/$ITEM_ID (READ) ==="
READ_OUT=$(http_req GET "/items/$ITEM_ID" "")
echo "$READ_OUT"
echo "$READ_OUT" | grep -q "HTTP_CODE:200"
echo "$READ_OUT" | grep -q "Rust PASE Widget"

echo "=== 5. PUT /items/$ITEM_ID (UPDATE) ==="
UPD_OUT=$(http_req PUT "/items/$ITEM_ID" "{\"name\":\"Rust PASE Pro\",\"stock\":40,\"price\":\"20.00\"}")
echo "$UPD_OUT"
echo "$UPD_OUT" | grep -q "HTTP_CODE:200"
echo "$UPD_OUT" | grep -q "Rust PASE Pro"

echo "=== 6. GET /items (LIST) ==="
LIST_OUT=$(http_req GET /items "")
echo "$LIST_OUT"
echo "$LIST_OUT" | grep -q "HTTP_CODE:200"
echo "$LIST_OUT" | grep -q "$CODE"

echo "=== 7. POST /items/$ITEM_ID/quote (Db2 + direct ILE _PGMCALL RSTPRICE) ==="
# qty=12 >= 10 -> 12 * 20.00 = 240.00, bulk 10% off = 216.00, +15% IVA = 248.40
QUOTE_OUT=$(http_req POST "/items/$ITEM_ID/quote" "{\"qty\":12}")
echo "$QUOTE_OUT"
echo "$QUOTE_OUT" | grep -q "HTTP_CODE:200"
echo "$QUOTE_OUT" | grep -q "248.40"
echo "$QUOTE_OUT" | grep -q "BULK10+IVA15"

echo "=== 7b. POST /items/$ITEM_ID/srvquote (Db2 + direct ILE *SRVPGM _ILECALLX RSTCALC) ==="
SRVQUOTE_OUT=$(http_req POST "/items/$ITEM_ID/srvquote" "{\"qty\":12}")
echo "$SRVQUOTE_OUT"
echo "$SRVQUOTE_OUT" | grep -q "HTTP_CODE:200"
echo "$SRVQUOTE_OUT" | grep -q "\"rc\":0"
echo "$SRVQUOTE_OUT" | grep -q "248.40"
echo "$SRVQUOTE_OUT" | grep -q "\"net_cents\":24840"
echo "$SRVQUOTE_OUT" | grep -q "SRVPGM:"

echo "=== 8. DELETE /items/$ITEM_ID (DELETE) ==="
DEL_OUT=$(http_req DELETE "/items/$ITEM_ID" "")
echo "$DEL_OUT"
echo "$DEL_OUT" | grep -q "HTTP_CODE:200"

echo "=== 9. GET /items/$ITEM_ID (CONFIRM 404) ==="
GONE_OUT=$(http_req GET "/items/$ITEM_ID" "")
echo "$GONE_OUT"
echo "$GONE_OUT" | grep -q "HTTP_CODE:404"

echo "=== 10. Graceful SIGTERM shutdown (must exit 0 within 10s) ==="
kill -TERM "$SRV_PID"
i=0
while [ "$i" -lt 10 ] && kill -0 "$SRV_PID" 2>/dev/null; do
  sleep 1
  i=$((i + 1))
done
if kill -0 "$SRV_PID" 2>/dev/null; then
  echo "FATAL: server did not exit within 10s after SIGTERM" >&2
  exit 1
fi
wait "$SRV_PID"
EXIT_RC=$?
if [ "$EXIT_RC" -ne 0 ]; then
  echo "FATAL: server exited with non-zero status $EXIT_RC" >&2
  exit 1
fi
echo "--- server log ---"
cat "$LOG_FILE"
echo "=== LIVE TEST PASSED ==="
