#!/usr/bin/env bash
set -euo pipefail

[[ $# == 1 && -x $1 ]] || { echo 'Usage: smoke-worker.sh /absolute/path/to/transpiler' >&2; exit 1; }
binary=$(cd "$(dirname "$1")" && pwd -P)/$(basename "$1")
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/execroot/_main" "$tmp/inputs/pkg"
printf 'export const value: number = 17;\n' >"$tmp/inputs/pkg/a.ts"

(
  cd "$tmp/execroot/_main"
  perl -e '
    sub string { my ($tag, $value) = @_; return chr($tag).chr(length($value)).$value }
    my $input = string(10, "pkg/a.ts");
    my $request = string(10, "--emit-js") . string(10, "pkg/a.ts")
      . string(10, "out/a.js") . string(18, $input) . "\x18\x07";
    print chr(length($request)), $request;
  ' | "$binary" --private-input-root=../../inputs --persistent_worker | perl -e '
    local $/; my $bytes = <STDIN> // die "missing worker response\n";
    my $length = ord(substr($bytes, 0, 1, ""));
    die "invalid response frame\n" if $length != length($bytes) || $length >= 128;
    die "missing success, request ID, or inline JavaScript\n"
      unless $bytes =~ /^\x08\x00\x18\x07\x2a/s && $bytes =~ /value\s*=\s*17/;
  '
)

# Startup must reject paths other than Bazel's fixed relative private input root.
if "$binary" --private-input-root=/tmp/inputs --persistent_worker </dev/null >"$tmp/rejected.log" 2>&1; then
  echo 'worker accepted an absolute private input root' >&2
  exit 1
fi
grep -Fq 'worker startup requires --private-input-root=../../inputs --persistent_worker' "$tmp/rejected.log"
