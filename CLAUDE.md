# virtdev — project guide

`virtdev` is a per-project VM orchestrator built on KVM/QEMU. Each project gets
an isolated Arch Linux VM derived from a sealed base via qcow2 deltas. The
goal is hypervisor-level isolation between development environments as a
defense against supply-chain attacks (npm, etc.). Implemented as a set of
bash scripts in `bin/` with shared helpers in `lib/virtdev/`.

## Where to look first

| For | Read |
|---|---|
| User workflow, command reference, env vars | `README.md` |
| Architecture, threat model, lifecycle, qcow2 inheritance, locking model, ssh hardening, known limitations | `DESIGN.md` |
| Design specs for in-progress work | `docs/superpowers/specs/` (often untracked while in development) |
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
- Acquires the exclusive virtdev lock with `lock_acquire` (or
  `lock_acquire_for_maintain` from `virtdev-maintain`) before doing anything
  that mutates virtdev state. See `DESIGN.md`'s "Concurrency and Locking"
  section for which scripts lock and why.
- Defaults `VIRTDEV_HOME` via `: "${VIRTDEV_HOME:="${XDG_DATA_HOME:-${HOME}/.local/share}/virtdev"}"`.
- Calls `arguments_parse` and `arguments_usage` for typed argv. The narrow
  exception is `virtdev-ssh`, whose repeatable one-token client options and
  separate remote argv need a bounded manual grammar. It still handles
  `--help`/`-h` and `--color=yes|no|auto` before the remote `--` delimiter.
- Sends all user-facing messages (progress, banners, warnings, success)
  to stderr. Only machine-readable output (paths, port numbers, PIDs,
  table data) goes to stdout.

### The `virtdev` dispatcher

`bin/virtdev` is the unified entry point. `virtdev start myproject`
dispatches to `virtdev-start myproject`; `virtdev help start` dispatches
to `virtdev-start --help`. Resolution order: adjacent sibling scripts
first, then `PATH`. The dispatcher does not use the arguments library
(it has its own option handling since it pre-dates the library and its
parsing needs are different). Beyond the lifecycle commands (`start`,
`stop`, `create`, `destroy`, etc.), the dispatcher also routes to
query/utility commands: `log`, `port`, `path`, `pid`, `status`, `disk`,
`monitor`, `generation`, `stale`, and `inspect`.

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
| 79 | invalid snapshot format | `snapshot_validate_format` |
| 80 | trigger aborted the command | `trigger_fire` |
| 81 | corrupt port file | `port_require` |
| 82 | corrupt generation file | `generation_read` |
| 83 | network backend binary not found | private `virtdev-netexec` shim |
| 84 | network backend failed to initialise | private `virtdev-netexec` shim |
| 86 | QEMU command not found (pre-flight before exec) | private `virtdev-netexec` shim |
| 87 | no port assigned (virtual machine not running) | `port_require` |
| 103 | guest SSH host identity missing, corrupt, or unpublished | `ssh_host_identity_*` |
| 104 | guest SSH transport marker missing or incompatible | `ssh_guest_contract_require` |
| 105 | SSH config contains a forbidden client-identity directive | `ssh_config_require_safe` |

Per-script exit codes are still numbered locally for things that aren't
factored into a library (e.g., "project not found", "VM not running").
**Every exit code within a script must be unique** — distinct failure
modes get distinct codes so programmatic callers (like `virtdev-recreate`)
can discriminate them.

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
- `virtdev_bin_directory` — resolved path to `bin/`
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

`virtdev-recreate` and `virtdev-upgrade` use `virtdev_bin_directory`
(provided by the import module) to invoke sibling scripts by resolved
path, avoiding PATH ordering issues between the dev tree and the
installed package.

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

Process substitution (`<(...)`) cannot be used because ssh opens the
`-F` path by name; the `/dev/fd/N` path is inaccessible by the time
ssh reads it. A temp file with EXIT trap cleanup is required.

The user's `~/.ssh/config` is intentionally excluded. This prevents
dangerous global settings (`ForwardAgent`, `ControlMaster`) from
leaking into untrusted VM connections.

`ssh_transport_argv` is the only transport-policy builder. It pins the
project-local known-host file and exact `virtdev-<project>` alias, strict
ed25519 host checking, public-key-only authentication, client key, port, and
disabled control sockets. These command-line values win over all assembled
config. Poll, rsync, backup, restore, transfer, and maintenance call the same
builder.

Because identity files and certificates are additive in OpenSSH config,
`ssh_config_require_safe` rejects identity-source and `Include` directives
before the builder accepts an assembled config.

The interactive grammar is:

```
virtdev-ssh <project> [--client-option=<option>]... [-- [command...]]
```

Client options are bounded, self-contained tokens from a small forwarding and
session whitelist; they cannot set transport policy or destination. Agent and
GSSAPI credential forwarding (`-A`, `-K`), backgrounding (`-f`), and
connection-bypassing `-G`/`-V` are rejected. Arguments after `--` are remote
argv, including literal help/color tokens.

**Trap composition in `virtdev-ssh`:** ssh runs in the foreground. The EXIT
trap unlinks the config before optional post hooks. During cleanup, signal
traps record the final signal status; trigger supervision stops its process
group before re-raising the signal. `pre_ssh_fired` prevents a post hook when
the pre hook failed.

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
   (`acquire`, `acquire_for_maintain`, `project_name`). No `__` prefix,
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

## Bug patterns to watch for

These six recurring failure modes were extracted from the 2026-04-25
review and a series of hardening passes. Walk this list before declaring
a feature complete:

1. **Captured-but-unused metadata.** Don't read a value into a variable
   and then never use it (or use it only for a log line that nobody reads).
   Either make it load-bearing, or drop it.
2. **Asymmetric pairs.** A pre-flight check has a corresponding teardown;
   a setup has a corresponding cleanup; a writer has a corresponding
   validator. Missing the inverse half causes silent skew. Audit every
   "X happens here" for "where does X get cleaned up / validated / undone".
3. **TOCTOU on teardown.** Reading state and then acting on it without
   re-checking under the lock leaks a race. Particular hazards: VM
   running checks, port-bind checks, file-existence checks before `rm`.
4. **Cross-process state needs sync.** Anything systemd, anything fd-9
   flock, anything in `${VIRTDEV_HOME}/projects/<name>/` that another
   virtdev script might also touch — needs deliberate synchronization,
   not just "the lock is held". `virtdev-stop`'s ACPI vs SIGTERM
   escalation, `virtdev-start`'s post-systemd-run wait, and
   `virtdev-maintain`'s reset-failed coordination with `virtdev-stop`
   are the canonical examples.
5. **Doc-vs-tool drift.** When the docs say "X happens" but the tool no
   longer does X (or never did), users plan against the docs and get
   surprised. After any behavior change, grep `README.md`, `DESIGN.md`,
   and the script header comments for the old behavior.
6. **Unprotected critical sections.** Multi-step mutations (rename-aside,
   move-in, write-marker, remove-old) need signal traps around the
   critical section and auto-recovery on re-entry. `virtdev-detach`
   implements this pattern: `trap '' INT TERM HUP QUIT` before the
   convert swap, restore after, and an identity-bound `.detach.transaction` journal.
   In-place detach journals before rebasing and only repairs metadata
   after both bound disk inodes are proven standalone. A `.bak` name alone
   never authorizes recovery. `virtdev-maintain` uses
   `virtdev-exchange` (`renameat2(2)` with `RENAME_EXCHANGE`), which
   atomically swaps `system/` and `maintenance/` in a single syscall.
   Prefer atomic operations when possible; use signal traps when
   multi-step mutations cannot be avoided.

The meta-habit is "finish the 'and then what?' question" — when adding
or modifying a behavior, walk forward through what depends on it and
backward through what it depends on.

## Build and packaging

`packaging/arch/PKGBUILD` (and `.SRCINFO`) ship the project as `virtdev-git` for the AUR.
Install layout:

- `bin/virtdev-*` → `/usr/bin/virtdev-*` (mode 755)
- `lib/virtdev/*` → `/usr/lib/virtdev/*` (mode 644)
- `libexec/virtdev/*` → `/usr/libexec/virtdev/*` (mode 755)
- `iso/*` → `/usr/share/virtdev/profile/*`
- Docs → `/usr/share/doc/virtdev/`

`bash >= 5.3` is required (for `source -p`). Rust and the sibling liblinux
checkout build the static network helper; Python is optional for inspection.
The Arch recipe pins liblinux and uses `make install` for the canonical layout.

Public commands and private helpers are installed by separate `bin/` and
`libexec/virtdev/` packaging loops.

## Common gotchas

- **`VIRTDEV_HOME`** default is `${XDG_DATA_HOME:-${HOME}/.local/share}/virtdev`.
  Every script defaults it consistently.
- **Project name `maintenance`** is reserved by `virtdev-maintain`. The
  reservation is enforced at `virtdev-create` time. `virtdev-stop` skips
  lock acquisition when the target is `maintenance`, providing a lockless
  ACPI shutdown path for a stuck guest. To cancel the foreground maintenance
  transaction while preserving staging, press Ctrl-C in its terminal.
- **Sealed files (`system/*`)** are mode 444 by `chmod 444 system/*` glob
  in `virtdev-seal` and `virtdev-maintain`. Adding new files to `system/`
  means they get swept by the chmod too — fine today, but relevant for
  any future in-place update to a sealed file.
- **Guest SSH contract.** The installer must report
  `capability:ssh-host-identity=1` before `complete`. The host writes
  `guest-contract`; seal preserves it, create copies it into each project,
  start checks the project copy, and maintain/recreate/upgrade check the base.
  Detached projects keep their copy. Never add an insecure compatibility
  fallback: migrate an older image with its matching host tools, then rebuild.
- **Backup and restore over SSH.** Backup pulls a bounded tar stream; restore
  pushes the recorded tree with rsync. Neither touches project qcow2 images or
  takes the virtdev lock. A concurrent stop fails through the captured pipeline
  status.
- **Generation counter.** `virtdev-seal` writes the initial counter as `1`
  to `system/generation`; `virtdev-maintain` increments on reseal.
  `virtdev-create` copies the current value into the project's
  `projects/<name>/generation`; `virtdev-start` refuses to boot if the
  project's counter doesn't match the base's. Valid contents: a single
  non-negative integer, or the literal `detached` (written by
  `virtdev-detach`). Detached projects skip the generation check entirely.
  The `virtdev-list` GENERATION column and `virtdev-stale` use these files.
- **systemd `--user` units.** Project VMs run as transient
  `virtdev-<project>.service` units via `systemd-run --user`.
  `--collect` is intentionally omitted so failed units persist for
  `ExecMainStatus` queries until `reset-failed` clears them.
  `virtdev-start` calls `reset-failed` pre-launch; `virtdev-stop` calls
  it post-stop *unless* the target is `maintenance` (which would race
  `virtdev-maintain`'s own reset-failed coordination).
- **fw_cfg hostname injection.** `virtdev-start` passes
  `-fw_cfg name=opt/virtdev/project,string=<name>` to QEMU. The guest
  reads this at boot (via a systemd unit) and sets the machine's hostname
  from it. This is how each virtual machine knows its own project name
  without per-project disk customization.
- **Serial console autologin.** The guest's serial console (`ttyS0`)
  auto-logs in as the `dev` user. This is emergency access for when SSH
  is unavailable (e.g., network misconfiguration). Reachable from the
  host via `socat - UNIX-CONNECT:${VIRTDEV_HOME}/projects/<project>/console.sock`.
- **Lock visibility.** Store and cache locks live under
  `${XDG_RUNTIME_DIR}/virtdev/locks` (or the XDG state fallback), keyed by
  the canonical configured root. Contention prints the exact path and bounded
  holder PID. `${VIRTDEV_HOME}/lock` remains for older-client compatibility.
- **Network backend.** Every launch uses `virtdev-netexec` to supervise the
  static Rust backend and QEMU in the same unit. The private inherited pipe
  proves listening/connected states; `network.state` verifies PID/start ticks
  before readiness publication. Backend death leaves QEMU offline. Preserve
  the full offload-disabled stream argv in `lib/virtdev/qemu`.
- **Network socket cleanup.** `network.sock` lives next to `monitor.sock`,
  `qmp.sock`, and `console.sock` in the per-project directory. The socket set
  is single-sourced in `lib/virtdev/runtime` (`runtime_socket_basenames`),
  and every teardown routes through `runtime_clean` (sockets + port + launch
  provenance) or
  `runtime_clean_sockets` (sockets only), so all four sockets are swept
  together: `virtdev-stop`'s `stop_finalize`, `virtdev-maintain`'s
  `maintenance_cleanup` and its pre-launch sweep in `maintenance_boot`, and
  `virtdev-start`'s `cleanup_failed_start` trap and pre-launch sweep (now the
  full `runtime_clean` — it clears a stale port too, since the port is written
  last, after the QMP liveness confirm). `virtdev-netexec` accepts one secured
  runtime directory and refuses existing network endpoints. Only a caller with
  terminal unit proof clears stale controls. Installer cleanup also requires
  the supervisor's matching child-reaping record.
- **Per-project directory permissions (mode 0700).** `virtdev-create`
  and `virtdev-maintain` create project directories with mode 0700.
  Store lock acquisition also hardens `${VIRTDEV_HOME}`. This protects the
  socket files (`network.sock`, `monitor.sock`) from other local users.
- **Rootless zones.** `lib/virtdev/network` parses bounded complete host-side
  configuration. `none` is the default; explicit zones override the project
  default. Running backends retain policy until restart. Route discovery failure
  denies admission; host routing changes take networking offline. Status/list
  expose `running-offline`. See `network/CONTRACT.md` and the backend guide.

## Process notes

- **Design specs and dev narrative stay uncommitted.** This repo's
  convention is to leave design/brainstorm docs as untracked files in
  `docs/superpowers/`; the user strips dev narrative and publishes
  distilled versions after feature completion.
- **Per-step verification gate.** When refactoring, each commit ends in
  a verified state: `bash -n` clean, `shellcheck` clean, smoke test
  passes. No "let's revisit later" — fix in place before moving on.
