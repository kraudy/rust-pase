#!/usr/bin/env bash
set -euo pipefail

INFRA_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
PROJECT_DIR="${PROJECT_DIR:-$INFRA_DIR}"
BIN_NAME="${BIN_NAME:-ibmi-axum-app}"
CARGO_FEATURES="${CARGO_FEATURES:-}"
EXTRA_RUSTFLAGS="${EXTRA_RUSTFLAGS:-}"
LINK_DB400="${LINK_DB400:-1}"
OUT_BUNDLE="${OUT_BUNDLE:-}"
TARGET="powerpc64-ibm-aix"
PATCH_REV="aix-no-weak-v1"

while [ $# -gt 0 ]; do
  case "$1" in
    --project-dir) PROJECT_DIR="$2"; shift 2 ;;
    --bin) BIN_NAME="$2"; shift 2 ;;
    --features) CARGO_FEATURES="$2"; shift 2 ;;
    --extra-rustflags) EXTRA_RUSTFLAGS="$2"; shift 2 ;;
    --link-db400) LINK_DB400="$2"; shift 2 ;;
    --out) OUT_BUNDLE="$2"; shift 2 ;;
    -h|--help)
      echo "Usage: $0 [--project-dir DIR] [--bin NAME] [--features FEATS] [--extra-rustflags FLAGS] [--link-db400 0|1] [--out FILE]"
      exit 0
      ;;
    *)
      echo "ERROR: unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

PROJECT_DIR=$(cd "$PROJECT_DIR" && pwd)
RAW_TARGET_DIR="${CARGO_TARGET_DIR:-$PROJECT_DIR/target}"
mkdir -p "$RAW_TARGET_DIR"
TARGET_DIR=$(cd "$RAW_TARGET_DIR" && pwd)
export CARGO_TARGET_DIR="$TARGET_DIR"
if [ -z "$OUT_BUNDLE" ]; then
  OUT_BUNDLE="$TARGET_DIR/bundle.tar.gz"
fi

# Support either rustup +nightly or system rustc + RUSTC_BOOTSTRAP=1
if command -v rustup >/dev/null 2>&1 && rustup toolchain list 2>/dev/null | grep -q '^nightly'; then
  RUSTC_CMD=(rustc +nightly)
  CARGO_CMD=(cargo +nightly)
else
  RUSTC_CMD=(rustc)
  CARGO_CMD=(cargo)
  export RUSTC_BOOTSTRAP=1
fi

SYSROOT=$("${RUSTC_CMD[@]}" --print sysroot)
SYS_RUST_SRC="$SYSROOT/lib/rustlib/src/rust"
SYS_LIBRARY="$SYS_RUST_SRC/library"

if [ ! -d "$SYS_LIBRARY" ]; then
  echo "ERROR: rust-src not found at $SYS_LIBRARY" >&2
  echo "Install rust-src (e.g. 'pacman -S rust-src' or 'rustup component add rust-src --toolchain nightly')." >&2
  exit 1
fi

# Build an immutable, content-addressed local rust-src tree under $TARGET_DIR/rust-src-<hash>
# coordinated via a lockdir so concurrent builds never overwrite or delete an in-use source tree.
CUR_STAMP="$("${RUSTC_CMD[@]}" -V) | ${PATCH_REV}"
RUST_SRC_ID=$(printf '%s' "$CUR_STAMP" | sha256sum | cut -c1-12)
LOCAL_SRC="$TARGET_DIR/rust-src-${RUST_SRC_ID}"
LOCAL_LIB="$LOCAL_SRC/library"
PATCH_REL="compiler-builtins/compiler-builtins/src/macros.rs"
STAMP_FILE="$LOCAL_SRC/.rust-version"

LOCK_HELD=""
TMP_SRC=""
STAGE=""
cleanup() {
  [ -n "$STAGE" ] && rm -rf "$STAGE"
  [ -n "$TMP_SRC" ] && rm -rf "$TMP_SRC"
  [ -n "$LOCK_HELD" ] && rmdir "$LOCK_HELD" 2>/dev/null || true
}
trap cleanup EXIT INT TERM

if [ ! -f "$STAMP_FILE" ] || [ ! -f "$LOCAL_LIB/$PATCH_REL" ]; then
  LOCK_DIR="$TARGET_DIR/.rust-src-${RUST_SRC_ID}.lock"
  LOCK_WAIT=0
  while ! mkdir "$LOCK_DIR" 2>/dev/null; do
    LOCK_WAIT=$((LOCK_WAIT + 1))
    if [ "$LOCK_WAIT" -gt 120 ]; then
      echo "ERROR: timed out waiting for rust-src lock $LOCK_DIR" >&2
      exit 1
    fi
    sleep 0.5
  done
  LOCK_HELD="$LOCK_DIR"
  # Re-check after acquiring lock in case a sibling build just finished publishing it
  if [ ! -f "$STAMP_FILE" ] || [ ! -f "$LOCAL_LIB/$PATCH_REL" ]; then
    echo "Staging immutable patched rust-src in $LOCAL_SRC ..."
    TMP_SRC=$(mktemp -d "$TARGET_DIR/.rust-src.XXXXXX")
    TMP_LIB="$TMP_SRC/library"
    mkdir -p "$TMP_LIB"

    for entry in "$SYS_LIBRARY"/*; do
      name=$(basename "$entry")
      case "$name" in
        compiler-builtins|Cargo.lock) continue ;;
        *) ln -s "$entry" "$TMP_LIB/$name" ;;
      esac
    done

    # Keep a local Cargo.lock so Cargo never tries to write into /usr/lib/rustlib
    if [ -f "$SYS_LIBRARY/Cargo.lock" ]; then
      cp -f "$SYS_LIBRARY/Cargo.lock" "$TMP_LIB/Cargo.lock"
      chmod u+w "$TMP_LIB/Cargo.lock"
    fi

    # Materialize compiler-builtins directory with only macros.rs copied & patched
    mkdir -p "$TMP_LIB/compiler-builtins/compiler-builtins/src"
    for entry in "$SYS_LIBRARY/compiler-builtins"/*; do
      name=$(basename "$entry")
      [ "$name" = "compiler-builtins" ] && continue
      ln -s "$entry" "$TMP_LIB/compiler-builtins/$name"
    done
    for entry in "$SYS_LIBRARY/compiler-builtins/compiler-builtins"/*; do
      name=$(basename "$entry")
      [ "$name" = "src" ] && continue
      ln -s "$entry" "$TMP_LIB/compiler-builtins/compiler-builtins/$name"
    done
    for entry in "$SYS_LIBRARY/compiler-builtins/compiler-builtins/src"/*; do
      name=$(basename "$entry")
      [ "$name" = "macros.rs" ] && continue
      ln -s "$entry" "$TMP_LIB/compiler-builtins/compiler-builtins/src/$name"
    done

    cp -f "$SYS_LIBRARY/$PATCH_REL" "$TMP_LIB/$PATCH_REL"
    chmod u+w "$TMP_LIB/$PATCH_REL"

    # Exclude target_os = "aix" from weak linkage to avoid IBM i PASE ld 0711-407
    if grep -q 'target_os = "cygwin")), linkage = "weak"' "$TMP_LIB/$PATCH_REL"; then
      sed -i 's/target_os = "cygwin")), linkage = "weak"/target_os = "cygwin", target_os = "aix")), linkage = "weak"/g' \
        "$TMP_LIB/$PATCH_REL"
    elif ! grep -q 'target_os = "aix")), linkage = "weak"' "$TMP_LIB/$PATCH_REL"; then
      echo "ERROR: expected weak-linkage pattern not found in $PATCH_REL" >&2
      exit 1
    fi

    printf '%s\n' "$CUR_STAMP" > "$TMP_SRC/.rust-version"
    mv "$TMP_SRC" "$LOCAL_SRC"
    TMP_SRC=""
  fi
  rmdir "$LOCK_HELD"
  LOCK_HELD=""
fi

chmod +x "$INFRA_DIR/cross/rust-linker.sh"
mkdir -p "$TARGET_DIR/$TARGET/release"
STAGE=$(mktemp -d "$TARGET_DIR/$TARGET/release/.stage_${BIN_NAME}.XXXXXX")

export __CARGO_TESTS_ONLY_SRC_ROOT="$LOCAL_LIB"
export CARGO_TARGET_POWERPC64_IBM_AIX_LINKER="$INFRA_DIR/cross/rust-linker.sh"
export RUST_PASE_STAGE_DIR="$STAGE"

BASE_RUSTFLAGS="--cap-lints warn -Z function-sections=no"
if [ -n "$EXTRA_RUSTFLAGS" ]; then
  export CARGO_TARGET_POWERPC64_IBM_AIX_RUSTFLAGS="$BASE_RUSTFLAGS $EXTRA_RUSTFLAGS"
else
  export CARGO_TARGET_POWERPC64_IBM_AIX_RUSTFLAGS="$BASE_RUSTFLAGS"
fi

# Force Cargo to re-link only this binary so link.args is freshly captured in $STAGE.
BIN_STEM="${BIN_NAME//-/_}"
rm -rf "$TARGET_DIR/$TARGET/release/$BIN_NAME"
rm -rf "$TARGET_DIR/$TARGET/release/deps/$BIN_STEM" "$TARGET_DIR/$TARGET/release/deps/${BIN_STEM}-"*

BUILD_ARGS=(build --release -Z build-std=std,panic_abort --target "$TARGET" --bin "$BIN_NAME")
if [ -n "$CARGO_FEATURES" ]; then
  BUILD_ARGS+=(--features "$CARGO_FEATURES")
fi

(cd "$PROJECT_DIR" && "${CARGO_CMD[@]}" "${BUILD_ARGS[@]}")

if [ ! -f "$STAGE/link.args" ]; then
  echo "ERROR: failed to locate staged link.args in $STAGE" >&2
  exit 1
fi

rm -rf "$STAGE/pase"
cp -r "$INFRA_DIR/pase" "$STAGE/pase"
cat > "$STAGE/link.env" <<EOF
DEFAULT_BIN_NAME=$BIN_NAME
DEFAULT_LINK_DB400=$LINK_DB400
EOF

mkdir -p "$(dirname "$OUT_BUNDLE")"
tar -C "$STAGE" -czf "$OUT_BUNDLE" .
echo "Built $OUT_BUNDLE ($(du -h "$OUT_BUNDLE" | awk '{print $1}')) for bin=$BIN_NAME (db400=$LINK_DB400)"
