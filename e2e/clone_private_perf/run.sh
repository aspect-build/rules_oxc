#!/usr/bin/env bash
set -euo pipefail

usage() { printf 'Usage: bash %s /absolute/path/to/patched-bazel\n' "$0" >&2; exit 2; }
[[ $# == 1 && $1 == /* && -x $1 ]] || usage
[[ $(uname -sm) == 'Darwin arm64' ]] || { echo 'Requires macOS arm64.' >&2; exit 1; }
command -v jq >/dev/null || { echo 'Requires jq for Bazel profile verification.' >&2; exit 1; }

bazel=$1
origin=$(cd "$(dirname "$0")/../.." && pwd -P)
session=$(mktemp -d "${TMPDIR:-/private/tmp}/oxc-clone-perf.XXXXXXXX")
fixture=$session/fixture
rules=$session/rules
builder=$session/transpiler
stage=$session/stage
results=$session/results
mkdir -p "$fixture/src" "$rules" "$builder" "$stage/file" "$results" \
  "$session/links/build" "$session/links/stock" "$session/links/worker"

die() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
trap 'printf "Session retained: %s\n" "$session" >&2' EXIT

# Copy only inputs, never the original worktree or its Bazel output symlinks.
cp "$origin/e2e/clone_private_perf/BUILD.bazel" "$origin/e2e/clone_private_perf/MODULE.bazel" "$fixture/"
cp "$origin/MODULE.bazel" "$rules/"
cp -R "$origin/oxc" "$rules/"
cp "$origin/transpiler/BUILD.bazel" "$origin/transpiler/MODULE.bazel" "$origin/transpiler/MODULE.bazel.lock" \
  "$origin/transpiler/Cargo.toml" "$origin/transpiler/Cargo.lock" "$origin/transpiler/transpiler.rs" "$builder/"
cp "$origin/tools/transpiler-override/REPO.bazel" "$stage/"
cp "$origin/tools/transpiler-override/file/BUILD.bazel" "$stage/file/"

for ((i=0; i<64; i++)); do
  printf -v id '%02d' "$i"
  printf 'export type Item%s = { readonly value: "item-%s" };\nexport const item%s: Item%s = { value: "item-%s" };\n' \
    "$id" "$id" "$id" "$id" "$id" >"$fixture/src/$id.ts"
done

printf 'Session: %s\nBuilding OXC from the copied public transpiler module...\n' "$session"
if ! (cd "$builder" && "$bazel" --ignore_all_rc_files --output_base="$session/build-ob" build //:transpiler \
  --compilation_mode=opt --@rules_rust//rust/settings:lto=fat \
  --@rules_rust//rust/settings:codegen_units=1 --symlink_prefix="$session/links/build/bazel-" \
  >"$results/source-build.log" 2>&1); then
  die "Source build failed: $results/source-build.log"
fi
cp "$session/links/build/bazel-bin/transpiler" "$stage/file/transpiler"
chmod u+x "$stage/file/transpiler"
shasum -a 256 "$stage/file/transpiler" >"$results/transpiler.sha256"
(cd "$fixture" && "$bazel" --version >"$results/bazel-version.txt") || die 'Patched Bazel is not runnable.'

printf 'pair\tarm\twhole_bazel_seconds\n' >"$results/times.tsv"
printf 'arm\tcold_analysis_startup_seconds\n' >"$results/startup.tsv"
target=//:bench

base() { printf '%s/%s-ob' "$session" "$1"; }
output() { printf '%s/links/%s/bazel-bin/dist' "$session" "$1"; }

bazel_flags() {
  local arm=$1 strategy=darwin-sandbox
  [[ $arm == worker ]] && strategy=worker
  flags=(
    --symlink_prefix="$session/links/$arm/bazel-"
    --override_module="aspect_rules_oxc=$rules"
    --override_repository="aspect_rules_oxc++http_file+transpiler_aarch64_apple_darwin=$stage"
    --override_repository="aspect_rules_oxc++_repo_rules+transpiler_aarch64_apple_darwin=$stage"
    --experimental_darwin_sandbox_clone_private_workers
    --strategy="OxcTranspile=$strategy"
    --modify_execution_info='OxcTranspile=+no-cache'
    --disk_cache= --remote_cache= --remote_executor=
    --lockfile_mode=off --jobs=2
  )
  if [[ $arm == worker ]]; then
    flags+=(--define=oxc_clone_private_perf=worker)
  fi
}

wall() {
  local value
  value=$(awk '$1 == "real" { n++; t=$2 } END { if (n == 1) print t }' "$1")
  [[ $value =~ ^[0-9]+([.][0-9]+)?$ ]] || die "Missing whole-Bazel wall time: $1"
  printf '%s' "$value"
}

analyze() {
  local arm=$1 phase=$2 text
  text="$results/$arm-$phase.aquery.txt"
  bazel_flags "$arm"
  if ! (cd "$fixture" && /usr/bin/time -p "$bazel" --ignore_all_rc_files --output_base="$(base "$arm")" \
    aquery 'mnemonic("OxcTranspile", //:bench)' --output=text "${flags[@]}" \
    >"$text" 2>"$results/$arm-$phase.aquery.log"); then
    die "Unsupported Bazel/rules or analysis failed: $results/$arm-$phase.aquery.log"
  fi
  [[ $(grep -c 'Mnemonic: OxcTranspile' "$text") == 1 ]] || die "Expected one OXC action: $text"
  [[ $(grep -Eo 'src/[0-9][0-9]\.ts' "$text" | sort -u | wc -l | tr -d ' ') == 64 ]] || die "Expected 64 source inputs: $text"
  if [[ $arm == worker ]]; then
    grep -q 'supports-darwin-clone-private-inline-multi: 1' "$text" || die "Worker routing absent: $text"
    grep -q 'supports-darwin-clone-private-worker-bootstrap: 1' "$text" || die "Worker bootstrap absent: $text"
    grep -q 'requires-worker-protocol: proto' "$text" || die "Proto worker absent: $text"
    grep -Eq 'Command Line: \(exec bazel-out/.*/oxc/private/clone_private/transpiler_bin ' "$text" || die "Wrong worker tool: $text"
  else
    ! grep -q 'supports-darwin-clone-private-inline-multi' "$text" || die "Stock arm selected worker: $text"
    grep -Eq 'Command Line: \(exec bazel-out/.*/oxc/private/transpiler_bin ' "$text" || die "Wrong one-shot tool: $text"
  fi
  if [[ $phase == baseline ]]; then
    printf '%s\t%s\n' "$arm" "$(wall "$results/$arm-$phase.aquery.log")" >>"$results/startup.tsv"
  fi
}

snapshot() {
  local arm=$1 phase=$2 root snap
  root=$(output "$arm")
  snap="$results/$arm-$phase-outputs"
  [[ -d $root && ! -e $snap ]] || die "Missing or reused outputs: $root / $snap"
  for extension in js js.map d.ts d.ts.map; do
    [[ $(find "$root" -type f -name "*.$extension" | wc -l | tr -d ' ') == 64 ]] || die "Expected 64 *.$extension outputs: $root"
  done
  mkdir "$snap"
  cp "$root"/*.js "$root"/*.js.map "$root"/*.d.ts "$root"/*.d.ts.map "$snap/"
  [[ $(find "$snap" -type f | wc -l | tr -d ' ') == 256 ]] || die "Expected 256 snapshotted outputs: $snap"
}

build() {
  local arm=$1 phase=$2 strategy=darwin-sandbox log profile tool execroot
  [[ $arm == worker ]] && strategy=worker
  log="$results/$arm-$phase.log"
  profile="$results/$arm-$phase.profile.gz"
  bazel_flags "$arm"
  if ! (cd "$fixture" && /usr/bin/time -p "$bazel" --ignore_all_rc_files --output_base="$(base "$arm")" \
    build "$target" "${flags[@]}" --profile="$profile" >"$log" 2>&1); then
    die "Build failed: $log"
  fi
  [[ -s $profile ]] || die "Missing profile: $profile"
  gzip -dc "$profile" | jq -e '[.traceEvents[] | select(.cat == "action processing" and (.name | startswith("OxcTranspile ")))] | length == 1' \
    >/dev/null || die "Expected exactly one executed OXC action: $profile"
  grep -Eq "^INFO: [0-9]+ processes?: .*1 $strategy(,|\\.)" "$log" || die "Expected one real $strategy process: $log"
  ! grep -Eiq 'remote cache hit|disk cache hit|action cache hit' "$log" || die "Cache hit: $log"
  if [[ $phase == baseline ]]; then
    execroot="$(base "$arm")/execroot/_main"
    tool=$(awk '/Command Line: \(exec / { print $4; exit }' "$results/$arm-baseline.aquery.txt")
    [[ $tool == bazel-out/* ]] || die "No declared OXC tool: $arm"
    cmp -s "$stage/file/transpiler" "$execroot/$tool" || die "OXC executable differs from source build: $arm"
    cmp -s "$stage/file/transpiler" "$execroot/external/aspect_rules_oxc++http_file+transpiler_aarch64_apple_darwin/file/transpiler" || die "Tool repository override failed: $arm"
  fi
  if [[ $phase != baseline ]]; then
    grep -Eq '^INFO: Analyzed target .*\(0 packages loaded, 0 targets configured\)\.' "$log" || die "Analysis was not warm: $log"
  fi
  snapshot "$arm" "$phase"
  printf '%s\t%s\t%s\n' "$phase" "$arm" "$(wall "$log")" >>"$results/times.tsv"
}

for arm in stock worker; do
  analyze "$arm" baseline
  build "$arm" baseline
done
diff -qr "$results/stock-baseline-outputs" "$results/worker-baseline-outputs" >/dev/null || die 'Baseline outputs differ.'

source_file="$fixture/src/00.ts"
for round in 1 2 3; do
  printf '\nexport type Edit%s = { readonly marker: "edit-%s" };\nexport const edit%s = "edit-%s";\n' \
    "$round" "$round" "$round" "$round" >>"$source_file"
  for arm in stock worker; do analyze "$arm" "edit$round"; done
  if (( round % 2 )); then order=(stock worker); else order=(worker stock); fi
  for arm in "${order[@]}"; do build "$arm" "edit$round"; done
  diff -qr "$results/stock-edit$round-outputs" "$results/worker-edit$round-outputs" >/dev/null || die "Pair $round output bytes differ."
  grep -q "Edit$round" "$results/stock-edit$round-outputs/00.d.ts" || die "Pair $round did not compile the edit."
  previous=baseline
  if (( round > 1 )); then previous=edit$((round-1)); fi
  for extension in js js.map d.ts d.ts.map; do
    cmp -s "$results/stock-$previous-outputs/00.$extension" "$results/stock-edit$round-outputs/00.$extension" && \
      die "Pair $round *.$extension output is stale."
  done
  printf 'Pair %s passed: warm, one compiler action per arm, identical bytes.\n' "$round"
done
stock_median=$(awk -F '\t' '$1 ~ /^edit[123]$/ && $2 == "stock" { print $3 }' "$results/times.tsv" | sort -n | sed -n '2p')
worker_median=$(awk -F '\t' '$1 ~ /^edit[123]$/ && $2 == "worker" { print $3 }' "$results/times.tsv" | sort -n | sed -n '2p')
printf 'Three-pair edited-source median: stock %ss, worker %ss (stock/worker %.2fx).\n' \
  "$stock_median" "$worker_median" "$(awk -v s="$stock_median" -v w="$worker_median" 'BEGIN { print s / w }')"
printf 'Cold analysis/startup and whole-Bazel baseline/edited times: %s\n' "$results"
