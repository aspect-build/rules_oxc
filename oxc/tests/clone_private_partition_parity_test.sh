#!/usr/bin/env bash
set -euo pipefail

fail() { echo >&2 "$*"; exit 1; }
workspace=${TEST_WORKSPACE:?TEST_WORKSPACE is not set}
private=clonepartition
stock=clonepartition_stock
manifest=${RUNFILES_MANIFEST_FILE:-$0.runfiles_manifest}
runfiles=${RUNFILES_DIR:-$0.runfiles}
private_paths=()
stock_paths=()

output_index() {
    [[ $1 =~ ^bulk_(0|[1-9]|[1-5][0-9]|6[0-4])\.(js|js\.map|d\.ts|d\.ts\.map)$ ]] ||
        fail "Unexpected output: $1"
    local number=${BASH_REMATCH[1]} suffix=${BASH_REMATCH[2]} offset
    case "$suffix" in
        js) offset=0 ;;
        js.map) offset=1 ;;
        d.ts) offset=2 ;;
        d.ts.map) offset=3 ;;
    esac
    slot=$((10#$number * 4 + offset))
}

output_path() {
    local runfile="$workspace/oxc/tests/$1/$2"
    if [[ -f "$manifest" ]]; then
        output_index "$2"
        if [[ $1 == "$private" ]]; then
            result=${private_paths[$slot]:-}
        else
            result=${stock_paths[$slot]:-}
        fi
        [[ -n $result ]] || fail "Missing $runfile from runfiles manifest"
    else
        result="$runfiles/$runfile"
    fi
}

check_inventory() {
    local label=$1 dir path name runfile count=0
    local -a paths=()
    if [[ -f "$manifest" ]]; then
        local physical
        while read -r runfile physical; do
            [[ $runfile == "$workspace/oxc/tests/$label/"* ]] || continue
            name=${runfile##*/}
            [[ $runfile == "$workspace/oxc/tests/$label/$name" ]] ||
                fail "Unexpected nested output in $label: $runfile"
            output_index "$name"
            [[ -n $physical && -z ${paths[$slot]:-} ]] ||
                fail "Missing or duplicate runfile: $runfile"
            paths[$slot]=$physical
            ((count += 1))
        done < "$manifest"
    else
        dir="$runfiles/$workspace/oxc/tests/$label"
        [[ -d "$dir" ]] || fail "Missing runfiles directory: $dir"
        for path in "$dir"/* "$dir"/.[!.]* "$dir"/..?*; do
            [[ -e "$path" || -L "$path" ]] || continue
            name=${path##*/}
            [[ -f "$path" && "$name" =~ ^bulk_(0|[1-9]|[1-5][0-9]|6[0-4])\.(js|js\.map|d\.ts|d\.ts\.map)$ ]] ||
                fail "Unexpected output in $label: $name"
            ((count += 1))
        done
    fi
    [[ $count -eq 260 ]] || fail "$label has $count outputs, expected 260"
    if [[ -f "$manifest" ]]; then
        if [[ $label == "$private" ]]; then
            private_paths=("${paths[@]}")
        else
            stock_paths=("${paths[@]}")
        fi
    fi
}

check_inventory "$private"
check_inventory "$stock"

for ((i = 0; i < 65; i++)); do
    for suffix in js js.map d.ts d.ts.map; do
        name="bulk_$i.$suffix"
        output_path "$private" "$name"
        private_file=$result
        output_path "$stock" "$name"
        stock_file=$result
        [[ -f "$private_file" ]] || fail "Missing $private/$name"
        [[ -f "$stock_file" ]] || fail "Missing $stock/$name"
        cmp -s "$private_file" "$stock_file" || fail "Output differs: $name"
    done
done
