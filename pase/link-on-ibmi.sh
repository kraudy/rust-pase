#!/QOpenSys/usr/bin/sh
set -e
export PATH=/QOpenSys/pkgs/bin:/QOpenSys/usr/bin:$PATH
ulimit -d unlimited 2>/dev/null || true

BUNDLE_TAR=${1:-$HOME/bundle.tar.gz}
case "$BUNDLE_TAR" in
  /*) ;;
  *) BUNDLE_TAR="$(pwd)/$BUNDLE_TAR" ;;
esac
CC_BIN=${CC_BIN:-/QOpenSys/pkgs/bin/gcc}

# Unpack into a temporary stage directory first so link.env can supply defaults
TMP_STAGE="${TMPDIR:-/tmp}/pase_stage_$$"
rm -rf "$TMP_STAGE"
mkdir -p "$TMP_STAGE"
trap 'cd / && rm -rf "$TMP_STAGE"' EXIT

cd "$TMP_STAGE"
gzip -dc "$BUNDLE_TAR" | tar xf -

DEFAULT_BIN_NAME="ibmi-axum-app"
DEFAULT_LINK_DB400="1"
if [ -f "$TMP_STAGE/link.env" ]; then
  . "$TMP_STAGE/link.env"
fi

BIN_NAME=${BIN_NAME:-$DEFAULT_BIN_NAME}
LINK_DB400=${LINK_DB400:-$DEFAULT_LINK_DB400}
APP_HOME=${APP_HOME:-$HOME/$BIN_NAME}

mkdir -p "$APP_HOME/build/stage"
rm -rf "$APP_HOME/build/stage"/*
mv "$TMP_STAGE"/* "$APP_HOME/build/stage"/
cd "$APP_HOME/build/stage"

# 1. Compile 64-bit thread-safe paseat.o and link it directly into the executable so the
#    resulting XCOFF64 binary is 100% standalone and relocatable across any IBM i system
#    (no external libpaseat.a or user-specific -blibpath required at runtime).
"$CC_BIN" -maix64 -pthread -D_THREAD_SAFE -O2 -c -o paseat.o pase/paseat.c

# Verify thread-local _Errno (never global errno)
if /QOpenSys/usr/bin/nm -X64 -u paseat.o | grep -Eq '(^|[[:space:]])errno([[:space:]]|$)'; then
  echo "FATAL: paseat.o references global errno instead of _Errno" >&2
  exit 1
fi

# 2. Rewrite rustc link.args for IBM i PASE ld
STAGE_DIR=$(pwd)
LIBPATH_IBMI="/QOpenSys/usr/lib:/usr/lib:/lib"
CRTCXA=$("$CC_BIN" -maix64 -pthread -print-file-name=crtcxa.o)
LIBGCC_EH=$("$CC_BIN" -maix64 -pthread -print-file-name=libgcc_eh.a)
LIBGCC=$("$CC_BIN" -maix64 -pthread -print-file-name=libgcc.a)

sed -e "s|@STAGE@|$STAGE_DIR|g" -e '/^-bdbg:namedsects/d' link.args > link.ibmi.args

awk -v out="$APP_HOME/$BIN_NAME.new" \
    -v paseat_obj="$STAGE_DIR/paseat.o" \
    -v libpath="$LIBPATH_IBMI" \
    -v crtcxa="$CRTCXA" \
    -v libgcc_eh="$LIBGCC_EH" \
    -v libgcc="$LIBGCC" \
    -v link_db400="$LINK_DB400" '
    prev == "-o" { print out; prev = ""; next }
    prev == "-L" { prev = ""; if ($0 ~ /^\/(home|root|usr\/local|usr\/lib\/rustlib)\//) next; print "-L"; print $0; next }
    $0 == "-o" { print "-o"; prev = "-o"; next }
    $0 == "-L" { prev = "-L"; next }
    $0 ~ /^-L\/(home|root|usr\/local|usr\/lib\/rustlib)\// { next }
    $0 == "/usr/lib/crti_64.o" { print; if (crtcxa != "crtcxa.o") print crtcxa; next }
    !injected && ($0 == "-lthread" || $0 == "-lc" || $0 == "-lpthreads" || $0 == "-lpthread") {
        print paseat_obj
        if (link_db400 == "1") print "-ldb400"
        print "-liconv"
        print "-lpthreads"
        print "-blibpath:" libpath
        injected = 1
    }
    $0 == "-lunwind" {
        print "-bstatic"
        print libgcc_eh
        print libgcc
        print "-bdynamic"
        next
    }
    { print }
    ' link.ibmi.args > link.final.args

# Reconstruct argv line-by-line (safe against word splitting / globbing)
set -f
set --
while IFS= read -r arg || [ -n "$arg" ]; do
  [ -z "$arg" ] && continue
  set -- "$@" "$arg"
done < link.final.args
set +f

/QOpenSys/usr/bin/ld -b64 -s -bbigtoc "$@"
chmod 755 "$APP_HOME/$BIN_NAME.new"
mv -f "$APP_HOME/$BIN_NAME.new" "$APP_HOME/$BIN_NAME"

echo "Linked standalone $APP_HOME/$BIN_NAME (db400=$LINK_DB400):"
/QOpenSys/usr/bin/dump -X64 -Hv "$APP_HOME/$BIN_NAME" | sed -n '1,25p'
cd "$APP_HOME"
rm -rf "$APP_HOME/build/stage"
