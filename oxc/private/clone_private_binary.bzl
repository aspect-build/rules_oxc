"""Create a physical tool; use APFS cloning for the opt-in macOS worker."""

def _clone_private_binary_impl(ctx):
    output = ctx.actions.declare_file("clone_private/transpiler_bin")
    ctx.actions.run_shell(
        command = 'case "$(/usr/bin/uname -s)" in Darwin) exec /bin/cp -c "$1" "$2" ;; *) exec /bin/cp "$1" "$2" ;; esac',
        arguments = [ctx.file.src.path, output.path],
        inputs = [ctx.file.src],
        outputs = [output],
        mnemonic = "ClonePrivateBinary",
        execution_requirements = {"no-cache": "1", "no-remote": "1"},
    )
    return DefaultInfo(
        executable = output,
        files = depset([output]),
        runfiles = ctx.runfiles(files = [output]),
    )

clone_private_binary = rule(
    implementation = _clone_private_binary_impl,
    executable = True,
    attrs = {
        "src": attr.label(allow_single_file = True, mandatory = True),
    },
)
