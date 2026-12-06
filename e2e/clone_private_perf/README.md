# Clone-private OXC whole-Bazel benchmark

Opt-in, macOS arm64 only. Run from any directory with a **patched Bazel**
executable that implements `--experimental_darwin_sandbox_clone_private_workers`
and OXC's clone-private proto-worker routing:

```sh
bash e2e/clone_private_perf/run.sh /absolute/path/to/patched-bazel
```

The default gate runs nine edited-source pairs. For a shorter development
check, append `--short` to run three pairs instead.

Requires `jq`, the usual Bazel/macOS build tools, and access to the public
Bazel module dependencies on a cold machine. The script does not install or
configure anything. It copies the rules and the isolated `transpiler/` module
into a new temporary session, source-builds one optimized OXC binary there,
and overrides the prebuilt-tool repository with that same binary for both
arms. Neither the checkout nor an existing Bazel output base is written to.

The older `clone-inline-oxc-bazel-v15-20261203` binary rejects this fixture's
declared multi-file request with `Unsafe clone-private inline multi-file request`
in Bazel's `putRequest`, before OXC receives it. Do not bypass that check or
count a fallback as a worker run. Use a patched Bazel with verified OXC
inline-multi routing; the runner fails explicitly if this rejection recurs.

The fixture generates 64 independent `.ts` files (64 each of JS, JS source
maps, declarations, and declaration maps: 256 outputs per build, the worker's
maximum). Each arm has its own fresh output base: stock uses one-shot
`darwin-sandbox`, opt-in uses the `worker` strategy. Both use the same
`OxcTranspile` rule and disable remote/disk action caching; the edited action
is explicitly marked `no-cache`. After a baseline (prime), nine successive
edits to one source are built in alternating order. Every edited run checks warm
analysis, one real strategy process and exactly one executed `OxcTranspile`
profile event; all 256 outputs must match byte-for-byte between arms, and all
four outputs for the edited source must change on every pair. Any unsupported
flag, missing worker routing, cache hit, stale output, or contained worker
fallback fails rather than being counted as a worker measurement.

The disposable session is retained on success and failure. `results/startup.tsv`
records cold first-analysis wall time (including Bazel startup), and
`results/times.tsv` records whole-Bazel wall time for baseline and each warm
edited build, including Bazel CLI startup/connection (output checking runs
after timing).
Logs, profiles, the Bazel and source-built transpiler executable hashes, the
copied `transpiler.rs` source hash and output snapshots are alongside them.
The runner refuses to mix Bazel binaries if the supplied executable changes.
Cold source-build/download time is excluded from the A/B timings.
The runner also verifies that both resolved executables match the staged
source-built binary byte-for-byte. `results/summary.txt` reports the
prime-plus-edited whole-Bazel totals per arm, edited-run medians and ratio,
all three hashes, correctness and one-action check counts. The same summary
is printed at the end of the run.
