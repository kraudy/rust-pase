#!/usr/bin/env bash
set -euo pipefail

# Expand @response files first (preserving quoted/escaped tokens) so -o and all
# object paths are discovered even when emitted inside a response file.
expanded=()
expand_arg() {
  local arg="$1"
  case "$arg" in
    @*)
      local rsp="${arg#@}"
      if [ -f "$rsp" ]; then
        if command -v python3 >/dev/null 2>&1; then
          while IFS= read -r -d '' tok; do
            expand_arg "$tok"
          done < <(python3 -c 'import shlex, sys; sys.stdout.buffer.write(b"".join(t.encode() + b"\0" for t in shlex.split(open(sys.argv[1]).read())))' "$rsp")
        else
          while IFS= read -r line || [ -n "$line" ]; do
            [ -z "$line" ] && continue
            case "$line" in
              \"*\") line="${line#\"}"; line="${line%\"}" ;;
            esac
            expand_arg "$line"
          done < "$rsp"
        fi
        return
      fi
      ;;
  esac
  expanded+=("$arg")
}

for arg in "$@"; do
  expand_arg "$arg"
done

dest=""
prev=""
for arg in "${expanded[@]}"; do
  if [ "$prev" = "-o" ]; then
    dest="$arg"
  fi
  prev="$arg"
done

if [ -z "$dest" ]; then
  echo "rust-linker.sh: missing -o <output>" >&2
  exit 1
fi

if [ -n "${RUST_PASE_STAGE_DIR:-}" ]; then
  stage_dir="$RUST_PASE_STAGE_DIR"
else
  stage_dir="${dest}.stage"
fi
rm -rf "$stage_dir"
mkdir -p "$stage_dir/objs"
args_out="${stage_dir}/link.args"
: > "$args_out"

idx=0
for arg in "${expanded[@]}"; do
  prefix=""
  candidate="$arg"
  case "$arg" in
    -bE:*)
      prefix="-bE:"
      candidate="${arg#-bE:}"
      ;;
    -bI:*)
      prefix="-bI:"
      candidate="${arg#-bI:}"
      ;;
  esac

  if [ -f "$candidate" ]; then
    idx=$((idx + 1))
    base=$(printf "%04d_%s" "$idx" "$(basename "$candidate")")
    cp -f "$candidate" "$stage_dir/objs/$base"
    printf '%s\n' "${prefix}@STAGE@/objs/${base}" >> "$args_out"
  else
    printf '%s\n' "$arg" >> "$args_out"
  fi
done

# Placeholder executable so Cargo treats the build step as successful
printf '#!/bin/sh\necho "Stage artifact only; link on IBM i PASE with pase/link-on-ibmi.sh" >&2\nexit 1\n' > "$dest"
chmod 755 "$dest"
