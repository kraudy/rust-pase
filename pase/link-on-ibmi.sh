#!/QOpenSys/usr/bin/sh
set -e
export PATH=/QOpenSys/pkgs/bin:/QOpenSys/usr/bin:$PATH
ulimit -d unlimited 2>/dev/null || true

APP_HOME=${APP_HOME:-$HOME/ibmi-axum-app}
BUNDLE_TAR=${1:-$HOME/bundle.tar.gz}
CC_BIN=${CC_BIN:-/QOpenSys/pkgs/bin/gcc}

mkdir -p "$APP_HOME/lib" "$APP_HOME/build/stage"
cd "$APP_HOME/build/stage"
rm -rf ./*
gzip -dc "$BUNDLE_TAR" | tar xf -

# 1. Build 64-bit thread-safe libpaseat.a
tr -d '\r' < pase/paseat.exp > paseat.clean.exp
"$CC_BIN" -maix64 -pthread -D_THREAD_SAFE -O2 -fPIC -shared -static-libgcc \
    -o shr_64.o pase/paseat.c -Wl,-bE:paseat.clean.exp -liconv -lpthread

# Verify thread-local _Errno (never global errno)
if /QOpenSys/usr/bin/dump -X64 -Tv shr_64.o | grep -q " errno$"; then
  echo "FATAL: shr_64.o linked global errno instead of _Errno" >&2
  exit 1
fi
rm -f "$APP_HOME/lib/libpaseat.a"
/QOpenSys/usr/bin/ar -X64 -q "$APP_HOME/lib/libpaseat.a" shr_64.o

# 2. Rewrite rustc link.args for IBM i PASE ld
STAGE_DIR=$(pwd)
LIBPATH_IBMI="$APP_HOME/lib:/QOpenSys/pkgs/lib:/QOpenSys/usr/lib:/usr/lib:/lib"
CRTCXA=$("$CC_BIN" -maix64 -pthread -print-file-name=crtcxa.o)
LIBGCC_EH=$("$CC_BIN" -maix64 -pthread -print-file-name=libgcc_eh.a)
LIBGCC=$("$CC_BIN" -maix64 -pthread -print-file-name=libgcc.a)

sed -e "s|@STAGE@|$STAGE_DIR|g" -e '/^-bdbg:namedsects/d' link.args > link.ibmi.args

awk -v out="$APP_HOME/ibmi-axum-app.new" \
    -v libdir="$APP_HOME/lib" \
    -v libpath="$LIBPATH_IBMI" \
    -v crtcxa="$CRTCXA" \
    -v libgcc_eh="$LIBGCC_EH" \
    -v libgcc="$LIBGCC" '
    prev == "-o" { print out; prev = ""; next }
    prev == "-L" { prev = ""; if ($0 ~ /^\/(home|root|usr\/local|usr\/lib\/rustlib)\//) next; print "-L"; print $0; next }
    $0 == "-o" { print "-o"; prev = "-o"; next }
    $0 == "-L" { prev = "-L"; next }
    $0 ~ /^-L\/(home|root|usr\/local|usr\/lib\/rustlib)\// { next }
    $0 == "/usr/lib/crti_64.o" { print; if (crtcxa != "crtcxa.o") print crtcxa; next }
    !injected && ($0 == "-lthread" || $0 == "-lc" || $0 == "-lpthreads" || $0 == "-lpthread") {
        print "-L" libdir
        print "-lpaseat"
        print "-ldb400"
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
chmod 755 "$APP_HOME/ibmi-axum-app.new"
mv -f "$APP_HOME/ibmi-axum-app.new" "$APP_HOME/ibmi-axum-app"

echo "Linked $APP_HOME/ibmi-axum-app:"
/QOpenSys/usr/bin/dump -X64 -Hv "$APP_HOME/ibmi-axum-app" | sed -n '1,25p'
cd "$APP_HOME"
rm -rf "$APP_HOME/build/stage"
