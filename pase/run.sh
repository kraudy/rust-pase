#!/QOpenSys/usr/bin/sh
set -e
DIR=$(cd "$(dirname "$0")" && pwd)

export LIBPATH=/QOpenSys/usr/lib:/usr/lib:/lib
export QIBM_MULTI_THREADED=Y
export QIBM_USE_DESCRIPTOR_STDIO=Y
export XPG_SUS_ENV=ON
export PASE_STDIO_ISATTY=N

exec "$DIR/ibmi-axum-app" "$@"
