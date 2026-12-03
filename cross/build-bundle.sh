#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$ROOT_DIR"

BIN_NAME="ibmi-axum-app"
TARGET="powerpc64-ibm-aix"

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

# Build a non-destructive local rust-src tree under target/rust-src so we never
# mutate /usr/lib/rustlib/src/rust (read-only on Arch Linux) or global toolchains.
LOCAL_SRC="$ROOT_DIR/target/rust-src"
LOCAL_LIB="$LOCAL_SRC/library"
PATCH_REL="compiler-builtins/compiler-builtins/src/macros.rs"
STAMP_FILE="$LOCAL_SRC/.rust-version"
CUR_VER=$("${RUSTC_CMD[@]}" -V)

if [ ! -f "$STAMP_FILE" ] || [ "$(cat "$STAMP_FILE")" != "$CUR_VER" ] || [ ! -f "$LOCAL_LIB/$PATCH_REL" ]; then
  echo "Staging local patched rust-src in $LOCAL_SRC ..."
  rm -rf "$LOCAL_SRC"
  mkdir -p "$LOCAL_LIB"

  for entry in "$SYS_LIBRARY"/*; do
    name=$(basename "$entry")
    case "$name" in
      compiler-builtins|Cargo.lock) continue ;;
      *) ln -s "$entry" "$LOCAL_LIB/$name" ;;
    esac
  done

  # Keep a local Cargo.lock so Cargo never tries to write into /usr/lib/rustlib
  if [ -f "$SYS_LIBRARY/Cargo.lock" ]; then
    cp -f "$SYS_LIBRARY/Cargo.lock" "$LOCAL_LIB/Cargo.lock"
    chmod u+w "$LOCAL_LIB/Cargo.lock"
  fi

  # Materialize compiler-builtins directory with only macros.rs copied & patched
  mkdir -p "$LOCAL_LIB/compiler-builtins/compiler-builtins/src"
  for entry in "$SYS_LIBRARY/compiler-builtins"/*; do
    name=$(basename "$entry")
    [ "$name" = "compiler-builtins" ] && continue
    ln -s "$entry" "$LOCAL_LIB/compiler-builtins/$name"
  done
  for entry in "$SYS_LIBRARY/compiler-builtins/compiler-builtins"/*; do
    name=$(basename "$entry")
    [ "$name" = "src" ] && continue
    ln -s "$entry" "$LOCAL_LIB/compiler-builtins/compiler-builtins/$name"
  done
  for entry in "$SYS_LIBRARY/compiler-builtins/compiler-builtins/src"/*; do
    name=$(basename "$entry")
    [ "$name" = "macros.rs" ] && continue
    ln -s "$entry" "$LOCAL_LIB/compiler-builtins/compiler-builtins/src/$name"
  done

  cp -f "$SYS_LIBRARY/$PATCH_REL" "$LOCAL_LIB/$PATCH_REL"
  chmod u+w "$LOCAL_LIB/$PATCH_REL"

  # Exclude target_os = "aix" from weak linkage to avoid IBM i PASE ld 0711-407
  if grep -q 'target_os = "cygwin")), linkage = "weak"' "$LOCAL_LIB/$PATCH_REL"; then
    sed -i 's/target_os = "cygwin")), linkage = "weak"/target_os = "cygwin", target_os = "aix")), linkage = "weak"/g' \
      "$LOCAL_LIB/$PATCH_REL"
  else
    echo "WARNING: expected weak-linkage pattern not found in $PATCH_REL" >&2
  fi

  printf '%s\n' "$CUR_VER" > "$STAMP_FILE"
fi

chmod +x "$ROOT_DIR/cross/rust-linker.sh"
export __CARGO_TESTS_ONLY_SRC_ROOT="$LOCAL_LIB"
export CARGO_TARGET_POWERPC64_IBM_AIX_LINKER="$ROOT_DIR/cross/rust-linker.sh"
export CARGO_TARGET_POWERPC64_IBM_AIX_RUSTFLAGS="--cap-lints warn -Z function-sections=no"

find "$ROOT_DIR/target/$TARGET/release" -type d -name "*.stage" -exec rm -rf {} + 2>/dev/null || true
rm -f "$ROOT_DIR/target/$TARGET/release/$BIN_NAME"
rm -f "$ROOT_DIR/target/$TARGET/release/deps/${BIN_NAME//-/_}" "$ROOT_DIR/target/$TARGET/release/deps/${BIN_NAME//-/_}-"*

"${CARGO_CMD[@]}" build --release -Z build-std=std,panic_abort --target "$TARGET"

STAGE=$(dirname "$(find "$ROOT_DIR/target/$TARGET/release/deps" -maxdepth 2 -type f -name "link.args" | head -n 1)")
if [ -z "$STAGE" ] || [ ! -f "$STAGE/link.args" ]; then
  echo "ERROR: failed to locate staged link.args" >&2
  exit 1
fi

rm -rf "$STAGE/pase"
cp -r "$ROOT_DIR/pase" "$STAGE/pase"
tar -C "$STAGE" -czf "$ROOT_DIR/target/bundle.tar.gz" .
echo "Built $ROOT_DIR/target/bundle.tar.gz ($(du -h "$ROOT_DIR/target/bundle.tar.gz" | awk '{print $1}'))"
