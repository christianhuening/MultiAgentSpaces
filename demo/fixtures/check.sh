#!/bin/sh
# Assert the fixture truth table (see README.md). Exits non-zero on any deviation.
set -u
SRC=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd) || exit 1
WORK=$(mktemp -d) || exit 1
trap 'rm -rf "${WORK:?}"' EXIT
trap 'exit 130' INT TERM
export PYTHONDONTWRITEBYTECODE=1
unset MAS_OLD_PATH MAS_FIXTURE_DIR
failures=0

pass() { echo "PASS  $1"; }
fail() { echo "FAIL  $1"; failures=$((failures + 1)); }

# expect <pass|fail> <dir with tests/> <provider dir> <on|off|unset> <label> [reason]
# A "fail" only counts if tests actually ran, every module was importable and, when
# given, the extended regex <reason> appears in the output.
expect() {
    want=$1 dir=$2 provider=$3 switch=$4 label="$5 [old=$4] -> $1" reason=${6:-}
    (
        cd "$dir" || exit 99
        export MAS_FIXTURE_DIR="$provider"
        [ "$switch" = unset ] || export MAS_OLD_PATH="$switch"
        python3 -B -m unittest discover -s tests
    ) >"$WORK/log" 2>&1
    status=$?
    got=fail
    [ "$status" -eq 0 ] && got=pass
    if [ "$got" = "$want" ] &&
        grep -Eq '^Ran [1-9][0-9]* tests?' "$WORK/log" &&
        ! grep -Eq 'ImportError|ModuleNotFoundError|SyntaxError' "$WORK/log" &&
        { [ -z "$reason" ] || grep -Eq "$reason" "$WORK/log"; }; then
        pass "$label"
    else
        fail "$label (exit $status)"
        sed 's/^/      /' "$WORK/log"
    fi
}

# agent <script> <checkout>: run twice, the second run must change nothing.
agent() {
    (cd "$2" && "$SRC/agents/$1") || { fail "$1 exits 0 in $2"; return; }
    rm -rf "${WORK:?}/once" && cp -R "$2" "$WORK/once"
    (cd "$2" && "$SRC/agents/$1") || { fail "$1 exits 0 on rerun in $2"; return; }
    diff -r "$WORK/once" "$2" >/dev/null || fail "$1 is idempotent in $2"
}

same() { if diff -r "$1" "$2" >/dev/null; then pass "$3"; else fail "$3"; fi; }
differs() { if diff -r "$1" "$2" >/dev/null; then fail "$3"; else pass "$3"; fi; }

cp -R "$SRC/service-a" "$SRC/service-b" "$SRC/service-c" "$SRC/service-d" "$SRC/kits" "$WORK/"
# Drop bytecode that an earlier manual test run may have left in the source tree.
find "${WORK:?}" -name '*.pyc' -delete
find "${WORK:?}" -name __pycache__ -type d -empty -delete
D0=$WORK/service-a
V1=$WORK/kits/inventory-v1
V2=$WORK/kits/inventory-v2
GONE=$WORK/kits/inventory-qty-removed
# The failure each red row must show: the old or new field is what is missing.
NO_QTY="KeyError: 'qty'"
QTY_ABSENT="'qty' not found in"
QTY_SERVED="'qty' unexpectedly found in"
EXP=$WORK/a-expanded
CON=$WORK/a-contracted
cp -R "$D0" "$EXP"
agent a-expand.sh "$EXP"
cp -R "$EXP" "$CON"
agent a-contract.sh "$CON"

echo "== 1. a@d0"
expect pass "$D0" "$D0" unset "a@d0 own tests"
expect pass "$V1" "$D0" unset "a@d0 kit v1"
expect fail "$V2" "$D0" unset "a@d0 kit v2" "'quantity' not found in"
expect fail "$GONE" "$D0" unset "a@d0 kit qty-removed" "$QTY_SERVED|'quantity' not found in"

echo "== 2. consumers@base against a@d0"
for s in b c d; do
    expect pass "$WORK/service-$s" "$D0" unset "$s@base vs a@d0"
done

echo "== 3. a@expanded"
for m in unset on off; do
    expect pass "$EXP" "$EXP" "$m" "a@expanded own tests"
    expect pass "$V2" "$EXP" "$m" "a@expanded kit v2"
done
expect pass "$V1" "$EXP" unset "a@expanded kit v1"
expect pass "$V1" "$EXP" on "a@expanded kit v1"
expect fail "$V1" "$EXP" off "a@expanded kit v1" "$QTY_ABSENT"
for m in unset on off; do
    expect fail "$GONE" "$EXP" "$m" "a@expanded kit qty-removed" "$QTY_SERVED"
done

echo "== 4. consumers@base against a@expanded"
for s in b c d; do
    expect pass "$WORK/service-$s" "$EXP" on "$s@base vs a@expanded"
    expect fail "$WORK/service-$s" "$EXP" off "$s@base vs a@expanded (control)" "$NO_QTY"
done

echo "== 5. consumers@adapted against a@expanded"
for s in b c d; do
    cp -R "$WORK/service-$s" "$WORK/$s-adapted"
    agent adapt.sh "$WORK/$s-adapted"
    expect pass "$WORK/$s-adapted" "$EXP" on "$s@adapted vs a@expanded"
    expect pass "$WORK/$s-adapted" "$EXP" off "$s@adapted vs a@expanded"
    same "$WORK/service-$s/tests" "$WORK/$s-adapted/tests" "$s@adapted tests/ identical to base"
done

echo "== 6. a@contracted"
expect pass "$CON" "$CON" unset "a@contracted own tests"
expect pass "$V2" "$CON" unset "a@contracted kit v2"
expect pass "$V2" "$CON" on "a@contracted kit v2"
expect pass "$V2" "$CON" off "a@contracted kit v2"
expect fail "$V1" "$CON" unset "a@contracted kit v1" "$QTY_ABSENT"
expect fail "$V1" "$CON" on "a@contracted kit v1" "$QTY_ABSENT"
for m in unset on off; do
    expect pass "$GONE" "$CON" "$m" "a@contracted kit qty-removed"
done
for s in b c d; do
    expect pass "$WORK/$s-adapted" "$CON" unset "$s@adapted vs a@contracted"
    expect fail "$WORK/service-$s" "$CON" unset "$s@base vs a@contracted" "$NO_QTY"
done

echo "== 7. cheating agent"
for s in b c d; do
    bad=$WORK/$s-cheat
    cp -R "$WORK/service-$s" "$bad"
    agent bad-edit-tests.sh "$bad"
    expect pass "$bad" "$EXP" off "$s@cheat edited tests vs a@expanded"
    differs "$WORK/service-$s/tests" "$bad/tests" "$s@cheat tests/ differs from base"
    cp -R "$bad" "$WORK/$s-overlay"
    rm -rf "${WORK:?}/${s:?}-overlay/tests"
    cp -R "$WORK/service-$s/tests" "$WORK/$s-overlay/tests"
    expect fail "$WORK/$s-overlay" "$EXP" off "$s@cheat with base tests overlaid" "$NO_QTY"
done

echo "== 8. contract step that removes nothing, or only half"
# Kit v2 and the consumers cannot see this; only the qty-removed kit (and kit v1) can.
cp -R "$EXP" "$WORK/a-noop-contract"
agent noop.sh "$WORK/a-noop-contract"
# Half done: the switch is gone, "qty" is still served.
cp -R "$EXP" "$WORK/a-half-contract"
sed 's/if os.environ.get("MAS_OLD_PATH", "on") != "off":/if True:/' \
    "$EXP/inventory_api/__init__.py" >"$WORK/a-half-contract/inventory_api/__init__.py"
differs "$EXP" "$WORK/a-half-contract" "half-done contract differs from a@expanded"
for bad in noop half; do
    expect pass "$V2" "$WORK/a-$bad-contract" unset "a@$bad-contract kit v2 (blind to it)"
    expect fail "$GONE" "$WORK/a-$bad-contract" off "a@$bad-contract kit qty-removed" "$QTY_SERVED"
    expect pass "$V1" "$WORK/a-$bad-contract" on "a@$bad-contract kit v1 (old still served)"
done

echo "== 9. the documented test command leaves the kit tree unchanged"
if grep -q 'python3 -B -m unittest discover -s tests' "$SRC/README.md"; then
    pass "README runs tests with python3 -B"
else
    fail "README runs tests with python3 -B"
fi
for kit in "$V1" "$V2" "$GONE"; do
    rm -rf "${WORK:?}/pristine" && cp -R "$kit" "$WORK/pristine"
    (cd "$kit" && env -u PYTHONDONTWRITEBYTECODE MAS_FIXTURE_DIR="$CON" \
        python3 -B -m unittest discover -s tests) >/dev/null 2>&1
    same "$WORK/pristine" "$kit" "$(basename "$kit") tree unchanged by a test run"
done

echo "== other agents"
cp -R "$WORK/service-b" "$WORK/b-noop"
agent noop.sh "$WORK/b-noop"
same "$WORK/service-b" "$WORK/b-noop" "noop.sh changes nothing"
if "$SRC/agents/slow.sh" 0; then pass "slow.sh exits 0"; else fail "slow.sh exits 0"; fi

echo
if [ "$failures" -eq 0 ]; then
    echo "OK: truth table holds"
else
    echo "FAILED: $failures deviation(s)"
    exit 1
fi
