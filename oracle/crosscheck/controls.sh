#!/usr/bin/env bash
# Negative controls: each one breaks one input and asserts the cross-check notices.
#   controls.sh <nexgen root> <ra.graph.tsv> <work dir> [charon kythe files...]
# Exit 1 if any control does not behave as stated.
set -euo pipefail
root=$1 ra=$2 work=$3; shift 3
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$work"
fail=0
cc() { local r=$1 c=$2 o=$3; python3 -I "$here/crosscheck.py" --root "$root" --store "$root/oracle/charon" \
          --ra "$r" --claims "$c" --out "$o" ${KYTHE:+--charon-kythe $KYTHE} 2>/dev/null; }
KYTHE="$*"
verdict() { awk -F'\t' -v row="$2" '$1==row{print $6}' "$1/claims.tsv"; }
expect() { # name, actual, wanted substring
  if [[ "$2" == *"$3"* ]]; then echo "PASS $1: $2"; else echo "FAIL $1: got '$2', wanted '$3'"; fail=1; fi; }

# 0. Baseline.
cc "$ra" "$here/claims.tsv" "$work/base"
expect "baseline R2" "$(verdict "$work/base" 10)" "EVIDENCED-by-RA"
expect "baseline row 8" "$(verdict "$work/base" 8)" "CORROBORATED"

# 1. The downgrade can fire: drop RA's call validate_has_predecessors_or_children
#    from admit_create (row 9, which Charon witnesses).
grep -vP '^call\top_contracts::work_packages/::admission/::admit_create\(\)\.\top_contracts::work_packages/::admission/::validate_has_predecessors_or_children\(\)\.' \
  "$ra" > "$work/ra.no9.tsv"
cc "$work/ra.no9.tsv" "$here/claims.tsv" "$work/c1"
expect "drop RA row-9 call -> downgrade fires" "$(verdict "$work/c1" 9)" "DOWNGRADE: DISPUTED-by-RA"
expect "row 9 line not corroborated" "$(awk -F'\t' '$1==9{print $13}' "$work/c1/lines.tsv")" "R"

# 2. EVIDENCED-by-RA needs every line: drop RA's create_in -> may call (R2).
grep -vP '^call\top_services::work_packages/::mutation/::create_in\(\)\.\top_services::work_packages/::mutation/::may\(\)\.' \
  "$ra" > "$work/ra.nomay.tsv"
cc "$work/ra.nomay.tsv" "$here/claims.tsv" "$work/c2"
expect "drop create_in->may -> R2 no longer EVIDENCED" "$(verdict "$work/c2" 10)" "PARTIAL"

# 3. Silence: an edge that does not exist is witnessed by nobody.
printf '99\t-\tcall\top_services::work_packages::mutation::create_in\top_contracts::work_packages::admission::is_writable\tcontrol: no such call\n' > "$work/fake.tsv"
cc "$ra" "$work/fake.tsv" "$work/c3"
expect "nonexistent edge" "$(verdict "$work/c3" 99)" "UNWITNESSED"

# 4. A missing RA artifact is not absence: with no call rows nothing is evidenced and nothing
#    Charon witnesses is disputed.
grep -P '^(file|node)\t' "$ra" > "$work/ra.nocalls.tsv"
cc "$work/ra.nocalls.tsv" "$here/claims.tsv" "$work/c4"
expect "no RA calls -> R2 not evidenced" "$(verdict "$work/c4" 10)" "UNWITNESSED (Charon NOT_STRUCTURED, RA UNOBSERVED)"
expect "no RA calls -> row 2 Charon-only" "$(verdict "$work/c4" 2)" "CHARON-ONLY"

exit $fail
