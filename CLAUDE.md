# virtdev — project guide

Each named KVM/QEMU guest owns a pair of standalone disks. Thin images are
confined to the offline backup archive. See `README.md` for examples,
`DESIGN.md` for invariants and `MIGRATION.md` for the legacy transition.

## Where to look first

| For | Read |
|---|---|
| User workflow, command reference, env vars | `README.md` |
| Architecture, threat model, lifecycle, archive dependencies, locking model, ssh hardening, known limitations | `DESIGN.md` |
| Implementation | `bin/virtdev-*` |
| Shared bash helpers | `lib/virtdev/*` |
| ISO build inputs | `iso/` |

`README.md` and `DESIGN.md` are authoritative for what the project does and
how it's structured. Don't duplicate their content here — point to them.

## Coding conventions

### Every script in `bin/`

- Starts with `#!/usr/bin/env bash` and `set -euo pipefail`.
- Uses the library bootstrap (see below) and imports what it needs by name.
- Writes errors via `error <exit-code>` with the message on stdin (heredoc
  or here-string). `error()` is from `lib/virtdev/error`.
- Validates project-name arguments with `validate_project_name "${project}"`
  from `lib/virtdev/validate` (ASCII `[a-zA-Z0-9_-]`, at most 64 bytes).
  VM creation and launch validate their exact socket paths separately.
- Use `lock_acquire` before changing the store and `lock_machine` before
  changing a VM's runtime or disks. Keep the order consistent. Use the
  canonical transfer-target lock for downloads. See `DESIGN.md`.
- Defaults `VIRTDEV_HOME` via `: "${VIRTDEV_HOME:="${XDG_DATA_HOME:-${HOME}/.local/share}/virtdev"}"`.
- Calls `arguments_parse` and `arguments_usage` for typed argv. The narrow
  exception is `virtdev-ssh`, whose repeatable one-token client options and
  separate remote argv need a bounded manual grammar. It still handles
  `--help`/`-h` and `--color=yes|no|auto` before the remote `--` delimiter.
- Sends all user-facing messages (progress, banners, warnings, success)
  to stderr. Only machine-readable output (paths, port numbers, PIDs,
  table data) goes to stdout.

### The `virtdev` dispatcher

Register new commands in `bin/virtdev` and update the independent inventory
in `tests/test-source-install.bash`. Keep retired commands and all private
helpers out of PATH extension discovery and dispatch. Put installed private
tools in `libexec/virtdev/` and register them explicitly in `GNUmakefile`.

### Library-owned exit codes

Each library reserves the codes it uses; consumers don't override them.
Same error → same code, everywhere:

| Code | Meaning | Source |
|---|---|---|
| 2 | invalid project name | `validate_project_name` |
| 3 | project not found | `project_require` |
| 64 | usage error (unknown flag, missing value, etc.) | `arguments_parse` |
| 75 | lock contention (BSD `EX_TEMPFAIL` — retry possible) | `lock_acquire*` |
| 76 | lock setup failure (cannot create/open the lock file) | `lock_acquire*` |
| 77 | SSH key not found | `ssh_key_validate` |
| 78 | SSH key permissions too open | `ssh_key_validate` |
| 80 | trigger aborted the command | `trigger_fire` |
| 81 | corrupt port file | `port_require` |
| 83 | network backend binary not found | private `virtdev-netexec` shim |
| 84 | network backend failed to initialise | private `virtdev-netexec` shim |
| 86 | QEMU command not found (pre-flight before exec) | private `virtdev-netexec` shim |
| 87 | no assigned port or offline SSH backend | `port_require`, `port_require_live` |
| 103 | guest SSH host identity missing, corrupt, or unpublished | `ssh_host_identity_*` |
| 104 | guest SSH transport marker missing or incompatible | `ssh_guest_contract_require` |
| 105 | SSH config contains a forbidden client-identity directive | `ssh_config_require_safe` |
| 106 | interrupted storage operation, inspect before retrying | `virtdev-store` |

Per-command statuses should distinguish outcomes that require different
recovery. Preserve the CLI status across optional cleanup.

### Bootstrap (top of every consumer script)

```bash
#!/usr/bin/env bash
set -euo pipefail

# shellcheck disable=SC1090
source "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")/../lib/virtdev/import"

import error validate lock      # whatever this script needs
# business logic follows
```

`lib/virtdev/import` is the bootstrap module. Sourcing it provides:

- `virtdev_library_directory` — resolved path to `lib/virtdev/`
- `virtdev_libexec_directory` resolves the private helper directory.
- `virtdev_loaded_libraries` — associative array tracking loaded libraries
- `import()` — source libraries by name, idempotent

The `../lib/virtdev` path resolves correctly for both the dev tree
(`~/dev/virtdev/bin → ~/dev/virtdev/lib/virtdev`) and the pacman-installed
package (`/usr/bin → /usr/lib/virtdev`) because `readlink -f` follows
symlinks and normalises to the script's actual location. Sourced
libraries inherit the import infrastructure automatically —
composition is free.

### Argument parsing (`lib/virtdev/arguments`)

The `arguments` library provides declarative flag parsing and usage
generation. A script declares its interface via associative arrays and
the library handles `--long`, `-s` short, `--flag=value`, `--`
terminator, and clustered short flags (`-vy`).

```bash
declare -A spec=([yes]=bool [provision]=value)
declare -A spec_short=([y]=yes [p]=provision)    # optional: short aliases
declare -A spec_placeholders=([provision]=path)   # optional: usage text
declare -a spec_positionals=(project)             # optional: usage text
declare -A flags=()
declare -a positional=()
arguments_parse spec flags positional "$@"
```

Spec types: `bool` (presence/absence), `value` (takes one arg —
defaults to `""` if absent), `required` (like value, but errors if
not given). `--help`/`-h` and `--color=yes|no|auto` are reserved
universal flags handled before the spec is checked; declaring them
in a spec does not shadow the universal handling. The "required"
check is syntactic — `--flag=` counts as given; consumers needing
non-empty validation must do it after parsing.

Parsing is **GNU-style**: flags and positionals may be interleaved.
`virtdev-destroy myproject --yes` works. Use `--` to force all
remaining arguments into positional regardless of prefix. `virtdev-ssh`
instead reserves `--` for the exact remote-command argv.

**Positional suffixes** (for `spec_positionals`, used only by
`arguments_usage`): bare name = required, `?` = optional, `+` =
variadic 1+, `*` = variadic 0+. Example: `(project "ssh-args*")`.

Companion arrays are discovered by naming convention:
`<spec>_short`, `<spec>_placeholders`, `<spec>_positionals`.

### Triggers (`lib/virtdev/trigger`)

The trigger library provides `trigger_fire <event> [sys_var proj_var]`.
Triggers are user-supplied executables at two levels:

    ${XDG_CONFIG_HOME}/virtdev/triggers/<event>              (system)
    ${XDG_CONFIG_HOME}/virtdev/projects/<name>/triggers/<event>  (per-project)

**Contract:**
- Standalone executables, run as child processes (not sourced).
- Inherit the caller's full environment. virtdev exports `VIRTDEV_*`
  variables; everything else comes from the user's session naturally.
- Stdout is captured through a bounded anonymous file (meaning is
  event-specific). Stderr passes through to the terminal.
- Each trigger gets `VIRTDEV_TRIGGER_TIMEOUT` seconds and
  `VIRTDEV_TRIGGER_OUTPUT_MAX_BYTES` bytes. Timeout sends TERM, then KILL
  after `VIRTDEV_TRIGGER_KILL_AFTER` seconds. The hook and stdout reader run
  in a supervised process group; leftover members are a failure. Hooks must
  not change process group, create a separate session, or daemonize.
- Pre-event failure, timeout, or overflow: `error 80` aborts the command.
  Post-event failure, timeout, or overflow: warning to stderr, no effect on the
  command's primary exit code.
- No arguments — all context via environment.
- Triggers determine their own applicability. virtdev fires them
  unconditionally (interactive and scripted). A trigger that should
  only act in tmux checks `$TMUX` itself.

**Interface:** `trigger_fire` accepts optional nameref variable names
for system and per-project output. When omitted, stdout is discarded
(used for post-ssh where output is irrelevant).

### SSH config assembly (`virtdev-ssh`)

`virtdev-ssh` assembles configuration from four sources via a temp
file passed to `ssh -F`. Priority order (SSH first-match-wins):

1. Per-project trigger output (most specific)
2. System trigger output
3. `${XDG_CONFIG_HOME}/virtdev/projects/<name>/ssh_config`
4. `${XDG_CONFIG_HOME}/virtdev/ssh_config`

Use `ssh_transport_argv` for interactive, batch and readiness checks.
All application connections use the ownership-checked OpenSSH descriptor
handoff. The session ID must stay pinned across slow hooks. A failed
project pre-hook must release completed system setup. Batch transfers
do not run interactive hooks. See `README.md` for supported options and
the exact hook budgets.

### Library file rules (`lib/virtdev/*`)

Library files are sourced into the calling shell. They share the caller's
variable scope, process, and shell options:

1. **Set strict mode at the top.** Each library starts with
   `set -euo pipefail`. Don't trust the caller; establish the contract on
   the library's own terms.
2. **Functions and constants only.** No top-level business logic. Sourcing
   a library must be free of side effects beyond function definitions,
   constants, and idempotent env-var defaulting.
3. **No `exit` — use `return`.** `error()` is the documented exception
   (intentionally terminal — treat it as `panic()`). Any other helper that
   exits the process is a bug.
4. **`local` for everything inside functions.** If a global must escape,
   namespace it with `VIRTDEV_*` so the consumer can see the contract.
   Top-level `declare -A` in a library creates a variable local to
   `import()` (since libraries are sourced from within that function).
   Use `declare -gA` for associative arrays that must be global.
5. **`readonly` for true constants only.** Library-level values that
   don't depend on mutable env vars get `readonly` (or `declare -r`)
   so they can't be accidentally rebound by a consumer. Values
   *derived* from mutable env vars (`VIRTDEV_HOME`, etc.) must be
   computed inside the functions that use them — `local -r` at
   function entry preserves immutability without freezing the env
   var's source-time value (which would break any consumer that
   rebinds the env var after `import`).
6. **Self-contained dependencies.** Each library imports the libraries it
   uses (e.g., `validate` does `import error` because it calls `error()`)
   and self-defaults the env vars it reads (e.g., `lock` defaults
   `VIRTDEV_HOME`). The consumer doesn't need to know a library's
   dependency chain or env-var requirements.
7. **Library-owned exit codes.** Each library reserves the exit codes it
   uses and documents them in its header.
8. **Naming: `<library>_<verb>_<rest>`.** The library prefix is the
   subsystem noun (`lock`, `validate`); the rest follows verb-noun
   (`acquire`, `acquire_cache`, `project_name`). No `__` prefix,
   no `virtdev_` namespace — the library is internal-only and descriptive
   names are sufficient.
9. **No file extension.** Files are imported as `import lock`, not
   `import lock.sh`.
10. **Header comment documents the contract.** A short block at the top
    names the public functions, their arguments, and any exit codes the
    library reserves.

### Imports

The `import` function de-duplicates via `virtdev_loaded_libraries` —
sourcing the same library twice (transitively or via duplicate `import`
calls) is a one-line check, not a re-source. The flag is set *before* the
source call so circular imports terminate at the second entry rather than
recursing forever.

## Verification gates

Run the canonical gate after a change:

```bash
make check
```

It runs Bash syntax checks, ShellCheck, the behavioral shell suite, and locked
offline Rust tests. The trigger containment test requires unified cgroup v2
and a reachable `systemd --user` manager; that integration coverage is
required and must not be silently skipped. Add a focused real invocation when
the changed runtime path needs evidence beyond the suite.

`.shellcheckrc` enables `external-sources=true` so shellcheck follows
`source -p` into the library files when warnings are suppressed for SC1090
at the call site.


## Storage and packaging checks

Validate the actual staging directory with the final name. Require the
saved server identity on restore. Only install and clone create a key.
Checks on a working VM cannot establish that a replacement is valid.
Keep both virtual sizes, byte comparisons, metadata and interrupted
publication cases covered by `tests/store.py`. Reuse `virtdev-publish` and
`virtdev-remove-tree` for publication and removal.

Build the static backend against the sibling liblinux revision pinned in
`packaging/arch/PKGBUILD`. Regenerate `.SRCINFO` when dependencies change.
`make install-built` copies an already verified build. Test the staged
installation in an empty prefix. The network smoke test is documented
in `network/linux/README.md`.
