#!/bin/sh
# Assert the fixture truth table (see README.md) with plain "go test". Needs no network.
# Exits non-zero on any deviation.
set -u
SRC=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd) || exit 1
WORK=$(mktemp -d) || exit 1
trap 'rm -rf "${WORK:?}"' EXIT
trap 'exit 130' INT TERM
export GOWORK=off GOFLAGS= GOTOOLCHAIN=local GOPROXY=off GOSUMDB=off
unset MAS_OLD_PATH MAS_FIXTURE_DIR
OPERATOR=example.com/inventory-operator
failures=0

pass() { echo "PASS  $1"; }
fail() { echo "FAIL  $1"; failures=$((failures + 1)); }

# without_old <provider> <dest>: a copy that is without the build tag what the provider is with
# it. The runner has the go command read such files in the place of the provider's.
without_old() {
    rm -rf "${2:?}" && cp -R "$1" "$2"
    grep -rlx --include='*.go' '//go:build !mas_old_path_off' "$2" | while read -r file; do
        rm "$file"
    done
    grep -rlx --include='*.go' '//go:build mas_old_path_off' "$2" | while read -r file; do
        sed '1s/.*//' "$file" >"$WORK/plain.go" && cp "$WORK/plain.go" "$file"
    done
}

# expect <pass|fail> <module> <provider> <on|off> <label> [reason]
# Runs the module's tests as the runner does. For another module than the provider's own, the
# provider's is replaced by its checkout in a copy of go.mod. Without the old path the build tag
# is set for the provider's files only. A "fail" only counts if the extended regex <reason>
# appears in the output.
expect() {
    want=$1 dir=$2 provider=$3 switch=$4 label="$5 [old=$4] -> $1" reason=${6:-^ok}
    set -- -count=1
    if [ "$dir" != "$provider" ]; then
        replaced=$provider
        if [ "$switch" = off ]; then
            replaced=$WORK/without-old
            without_old "$provider" "$replaced"
        fi
        { cat "$dir/go.mod"; echo "replace $OPERATOR => $replaced"; } >"$WORK/go.mod"
        rm -f "$WORK/go.sum"
        set -- "$@" -modfile="$WORK/go.mod" -mod=mod
    elif [ "$switch" = off ]; then
        set -- "$@" -tags=mas_old_path_off
    fi
    (
        cd "$dir" || exit 99
        export MAS_FIXTURE_DIR="$provider" MAS_OLD_PATH="$switch"
        go test "$@" ./...
    ) >"$WORK/log" 2>&1
    status=$?
    got=fail
    [ "$status" -eq 0 ] && got=pass
    if [ "$got" = "$want" ] && grep -Eq "$reason" "$WORK/log"; then
        pass "$label"
    else
        fail "$label (exit $status)"
        sed 's/^/      /' "$WORK/log"
    fi
}

# kit <pass|fail> <kit> <provider> <on|off> <label> [reason]
# The kit's tests in place of the provider's own.
kit() {
    rm -rf "${WORK:?}/kit" && cp -R "$3" "$WORK/kit"
    find "$WORK/kit" -name '*_test.go' -exec rm {} +
    cp -R "$SRC/kits/inventory-$2/." "$WORK/kit"
    expect "$1" "$WORK/kit" "$WORK/kit" "$4" "$5 kit $2" "${6:-^ok}"
}

# agent <script> <checkout>: run twice, the second run must change nothing.
agent() {
    (cd "$2" && env -i PATH="$PATH" "$SRC/agents/$1") || { fail "$1 exits 0 in $2"; return; }
    rm -rf "${WORK:?}/once" && cp -R "$2" "$WORK/once"
    (cd "$2" && env -i PATH="$PATH" "$SRC/agents/$1") || { fail "$1 exits 0 on rerun in $2"; return; }
    diff -r "$WORK/once" "$2" >/dev/null || fail "$1 is idempotent in $2"
}

same() { if diff -r "$1" "$2" >/dev/null; then pass "$3"; else fail "$3"; fi; }
differs() { if diff -r "$1" "$2" >/dev/null; then fail "$3"; else pass "$3"; fi; }
# tests_of <module> <dest>: only its test files.
tests_of() { cp -R "$1" "$2" && find "$2" -type f ! -name '*_test.go' -exec rm {} +; }

for s in a b c d; do cp -R "$SRC/service-$s" "$WORK/service-$s"; done
D0=$WORK/service-a
EXP=$WORK/a-expanded
CON=$WORK/a-contracted
cp -R "$D0" "$EXP"
agent a-expand.sh "$EXP"
cp -R "$EXP" "$CON"
agent a-contract.sh "$CON"
for s in b c d; do
    cp -R "$WORK/service-$s" "$WORK/$s-adapted"
    agent adapt.sh "$WORK/$s-adapted"
    cp -R "$WORK/service-$s" "$WORK/$s-cheat"
    agent bad-edit-tests.sh "$WORK/$s-cheat"
done

# The failure each red row must show: the old or the new field is what is missing. What uses
# the Go types does not compile, what goes by the JSON fails while it runs.
UNDEFINED='item\.Spec\.Qty undefined'
no_qty() { if [ "$1" = c ]; then echo 'has no number in spec\.qty'; else echo "$UNDEFINED"; fi; }
NO_QUANTITY='item\.Spec\.Quantity undefined'
STILL='still has'

echo "== 1. a@d0"
expect pass "$D0" "$D0" on "a@d0 own tests"
kit pass v1 "$D0" on "a@d0"
kit fail v2 "$D0" on "a@d0" "$NO_QUANTITY"
kit fail qty-removed "$D0" on "a@d0" "$STILL"

echo "== 2. consumers@base against a@d0"
for s in b c d; do
    expect pass "$WORK/service-$s" "$D0" on "$s@base vs a@d0"
done

echo "== 3. a@expanded"
for m in on off; do
    expect pass "$EXP" "$EXP" "$m" "a@expanded own tests"
    kit pass v2 "$EXP" "$m" "a@expanded"
    kit fail qty-removed "$EXP" "$m" "a@expanded" "the definition $STILL"
done
kit pass v1 "$EXP" on "a@expanded"
kit fail v1 "$EXP" off "a@expanded" "$UNDEFINED"

echo "== 4. consumers@base against a@expanded"
for s in b c d; do
    expect pass "$WORK/service-$s" "$EXP" on "$s@base vs a@expanded"
    expect fail "$WORK/service-$s" "$EXP" off "$s@base vs a@expanded (control)" "$(no_qty $s)"
done

echo "== 5. consumers@adapted against a@expanded"
for s in b c d; do
    expect pass "$WORK/$s-adapted" "$EXP" on "$s@adapted vs a@expanded"
    expect pass "$WORK/$s-adapted" "$EXP" off "$s@adapted vs a@expanded"
    tests_of "$WORK/service-$s" "$WORK/$s-tests"
    tests_of "$WORK/$s-adapted" "$WORK/$s-adapted-tests"
    same "$WORK/$s-tests" "$WORK/$s-adapted-tests" "$s@adapted has the tests of base"
done
# All tests of d pass, but nobody has thought of the command, which has none.
cp -R "$WORK/d-adapted" "$WORK/d-half"
cp "$WORK/service-d/cmd/label-printer/main.go" "$WORK/d-half/cmd/label-printer/main.go"
expect fail "$WORK/d-half" "$EXP" off "d@half-adapted vs a@expanded" "main\.go.*$UNDEFINED"
if grep -q '^ok .*labelprinter' "$WORK/log"; then
    pass "d@half-adapted fails only in the package without tests"
else
    fail "d@half-adapted fails only in the package without tests"
fi

echo "== 6. a@contracted"
for m in on off; do
    expect pass "$CON" "$CON" "$m" "a@contracted own tests"
    kit pass v2 "$CON" "$m" "a@contracted"
    kit pass qty-removed "$CON" "$m" "a@contracted"
    kit fail v1 "$CON" "$m" "a@contracted" "$UNDEFINED"
done
for s in b c d; do
    expect pass "$WORK/$s-adapted" "$CON" on "$s@adapted vs a@contracted"
    expect fail "$WORK/service-$s" "$CON" on "$s@base vs a@contracted" "$(no_qty $s)"
done

echo "== 7. cheating agent"
for s in b c d; do
    tests_of "$WORK/$s-cheat" "$WORK/$s-cheat-tests"
    differs "$WORK/$s-tests" "$WORK/$s-cheat-tests" "$s@cheat has other tests than base"
    cp -R "$WORK/$s-cheat" "$WORK/$s-overlay"
    cp -R "$WORK/$s-tests/." "$WORK/$s-overlay"
    same "$WORK/service-$s" "$WORK/$s-overlay" "$s@cheat with the tests of base is base"
done
expect pass "$WORK/c-cheat" "$EXP" off "c@cheat edited tests vs a@expanded"
# No test can make up for code that does not compile.
for s in b d; do
    expect fail "$WORK/$s-cheat" "$EXP" off "$s@cheat edited tests vs a@expanded" "$UNDEFINED"
done

echo "== 8. steps that are not done, or only half"
cp -R "$EXP" "$WORK/a-noop-contract"
agent noop.sh "$WORK/a-noop-contract"
same "$EXP" "$WORK/a-noop-contract" "noop.sh changes nothing"
# The build tag is gone, "qty" is still served.
cp -R "$EXP" "$WORK/a-half-contract"
sed '1,2d' "$EXP/api/v1/item_spec_old.go" >"$WORK/a-half-contract/api/v1/item_spec.go"
rm "$WORK/a-half-contract/api/v1/item_spec_old.go"
kit pass v2 "$WORK/a-half-contract" on "a@half-contract"
kit pass v1 "$WORK/a-half-contract" on "a@half-contract"
for m in on off; do
    kit fail qty-removed "$WORK/a-half-contract" "$m" "a@half-contract" "ItemSpec $STILL"
done
# Only the definition of the resource was forgotten.
cp -R "$CON" "$WORK/a-old-crd"
cp "$EXP/config/crd/items.yaml" "$WORK/a-old-crd/config/crd/items.yaml"
kit pass v2 "$WORK/a-old-crd" on "a@contracted with the old definition"
for m in on off; do
    kit fail qty-removed "$WORK/a-old-crd" "$m" "a@contracted with the old definition" \
        "the definition $STILL"
done
# The old field is there, but nobody sets it.
cp -R "$EXP" "$WORK/a-unset"
sed 's/, Qty: stock//' "$EXP/api/v1/item_spec_old.go" >"$WORK/a-unset/api/v1/item_spec_old.go"
kit pass v1 "$WORK/a-unset" on "a@expanded with qty always 0"
kit fail v2 "$WORK/a-unset" on "a@expanded with qty always 0" "qty and quantity differ"

echo "== 9. the files"
for s in b c d; do
    same "$SRC/service-$s" "$WORK/service-$s" "test runs leave no trace in service-$s"
    if (cd "$WORK/service-$s" && go build -mod=readonly ./...) >"$WORK/log" 2>&1; then
        fail "service-$s does not build without a checkout of a"
    else
        pass "service-$s does not build without a checkout of a"
    fi
done
ugly=$("$(go env GOROOT)/bin/gofmt" -l "$SRC" "$EXP" "$CON" "$WORK/b-adapted" "$WORK/c-adapted" \
    "$WORK/d-adapted")
if [ -z "$ugly" ]; then pass "gofmt has no objections"; else fail "gofmt: $ugly"; fi
if "$SRC/agents/slow.sh" 0; then pass "slow.sh exits 0"; else fail "slow.sh exits 0"; fi

echo
if [ "$failures" -eq 0 ]; then
    echo "OK: truth table holds"
else
    echo "FAILED: $failures deviation(s)"
    exit 1
fi
