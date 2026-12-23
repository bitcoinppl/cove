#!/usr/bin/env bash
# Checks WalletDeletion.tla: the model must pass, each control must fail on the invariants its
# broken rule protects and on no other, and each witness must reach the case it names
#
# Usage: WARPSPEC=/path/to/warpspec docs/formal/check-wallet-deletion.sh
set -euo pipefail

cd "$(dirname "$0")"
warpspec="${WARPSPEC:-warpspec}"
export CUDA_VISIBLE_DEVICES=""

invariants=(
    TypeOK SuccessMeansGone LeftoversKeepTheRow KeysGoFirst NothingComesBack OtherWalletUntouched
)

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# a pass is exit 0 and a violated invariant is exit 12; anything else, a timeout included, is an error
check() {
    local name=$1 expected=$2 invariant=${3:-} cfg=${4:-$1.cfg}
    local status=0 found

    timeout 90s "$warpspec" check --cpu --threads 2 --cache-dir "$work/$name" \
        WalletDeletion.tla "$cfg" --json >"$work/$name.json" 2>"$work/$name.log" || status=$?

    if [[ $status != "$expected" ]]; then
        echo "FAIL $name: exit $status, expected $expected" >&2
        cat "$work/$name.json" "$work/$name.log" >&2
        exit 1
    fi

    found=$(jq -r '.violation.property // empty' "$work/$name.json")
    if [[ $found != "$invariant" ]]; then
        echo "FAIL $name: violated '$found', expected '$invariant'" >&2
        cat "$work/$name.json" >&2
        exit 1
    fi

    echo "ok $name: exit $status${invariant:+, $invariant violated as expected}"
}

# writes a copy of a configuration that checks only the given invariants
with_invariants() {
    local config=$1 copy=$2
    shift 2

    grep -v '^INVARIANTS ' "$config.cfg" >"$work/$copy.cfg"
    echo "INVARIANTS $*" >>"$work/$copy.cfg"
}

# a control breaks one rule. Each invariant that rule protects must fail on its own, and all the
# others must still hold together
control() {
    local config=$1 invariant broken=" ${*:2} " others=()
    shift

    for invariant in "$@"; do
        with_invariants "$config" "$config-$invariant" "$invariant"
        check "$config-$invariant" 12 "$invariant" "$work/$config-$invariant.cfg"
    done

    for invariant in "${invariants[@]}"; do
        [[ $broken == *" $invariant "* ]] || others+=("$invariant")
    done
    with_invariants "$config" "$config-others" "${others[@]}"
    check "$config-others" 0 "" "$work/$config-others.cfg"
}

check WalletDeletion 0
control WalletDeletionBackupBefore SuccessMeansGone LeftoversKeepTheRow NothingComesBack
control WalletDeletionBackupOrderBefore NothingComesBack
control WalletDeletionRowBefore SuccessMeansGone LeftoversKeepTheRow
control WalletDeletionKeysBefore KeysGoFirst
control WalletDeletionFailureBefore SuccessMeansGone
control WalletDeletionSweepBefore OtherWalletUntouched
check WalletDeletionCrashWitness 12 NeverFinishesAfterCrash
check WalletDeletionFailureWitness 12 NeverFinishesAfterFailure
check WalletDeletionUnreportedWitness 12 NeverGoneUnreported
check WalletDeletionHalfWitness 12 NeverHalfDeletedAtLaunch
