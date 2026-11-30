#!/usr/bin/env bash
# Re-extract one nexgen crate with Charon and import it with ruff_charon into a
# fresh store directory, in the TSV form `oracle/charon/` uses.
#
#   charon_extract.sh <nexgen tree> <crate dir name> <out store dir> [--sqlx-patch]
#
# Env:
#   CHARON_BIN     dir holding `charon` and `charon-driver` (AdaWorldAPI/charon c69e231)
#   RUFF_CHARON    path to the `ruff_charon` binary (AdaWorldAPI/ruff 52eb6c85)
#   XC_TARGET      cargo target dir for the extraction (large; delete afterwards)
#   SQLX_SRC       pristine sqlx-postgres-0.7.4 source (default: the cargo registry copy)
#
# --sqlx-patch applies `sqlx-postgres-0.7.4.extraction.patch` (the five
# `.recv_expect::<()>()` edits PROVENANCE.txt names) to a copy of SQLX_SRC and
# passes it with `cargo --config patch.crates-io...`. The nexgen tree is unchanged.
set -euo pipefail
tree=$1 crate=$2 out=$3 patch=${4:-}
here=$(cd "$(dirname "$0")" && pwd)
: "${CHARON_BIN:?}" "${RUFF_CHARON:?}" "${XC_TARGET:?}"
mkdir -p "$out" "$XC_TARGET"
llbc="$XC_TARGET/${crate//-/_}.llbc"
cargo_args=()
if [ "$patch" = "--sqlx-patch" ]; then
  # Looked up only here: an unpatched extraction (sqlx 0.8 trees) needs no sqlx 0.7 source.
  if [ -z "${SQLX_SRC:-}" ]; then
    SQLX_SRC=$(compgen -G "$HOME/.cargo/registry/src/*/sqlx-postgres-0.7.4" | head -1 || true)
  fi
  if [ -z "$SQLX_SRC" ] || [ ! -d "$SQLX_SRC" ]; then
    echo "--sqlx-patch needs a pristine sqlx-postgres-0.7.4 source; set SQLX_SRC" >&2
    exit 2
  fi
  p="$XC_TARGET/sqlx-postgres-0.7.4"
  if [ ! -d "$p" ]; then
    cp -r "$SQLX_SRC" "$p"
    (cd "$XC_TARGET" && patch -p0 < "$here/sqlx-postgres-0.7.4.extraction.patch")
  fi
  cargo_args+=(--config "patch.crates-io.sqlx-postgres.path=\"$p\"")
fi
cd "$tree/crates/$crate"
start=$(date +%s)
PATH="$CHARON_BIN:$PATH" CARGO_TARGET_DIR="$XC_TARGET/cargo" \
  charon cargo --dest-file "$llbc" -- "${cargo_args[@]}"
echo "charon_seconds	$crate	$(( $(date +%s) - start ))"
"$RUFF_CHARON" import "$out" "$llbc" "${crate//-/_}"
