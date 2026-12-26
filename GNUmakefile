# SPDX-License-Identifier: AGPL-3.0-or-later

MAKEFLAGS += --no-builtin-variables --no-builtin-rules

CC ?= cc
CC := $(CC)

CFLAGS ?= -Wall -Wextra -Wpedantic -O2
CFLAGS := $(CFLAGS)

CARGO ?= cargo

LDFLAGS ?=
LDFLAGS := $(LDFLAGS)

SCDOC ?= scdoc
SCDOC := $(SCDOC)

PREFIX ?= /usr
DESTDIR ?=
bindir ?= $(PREFIX)/bin
libdir ?= $(PREFIX)/lib/virtdev
libexecdir ?= $(PREFIX)/libexec/virtdev
datadir ?= $(PREFIX)/share
docdir ?= $(datadir)/doc/virtdev
licensedir ?= $(datadir)/licenses/virtdev
mandir ?= $(datadir)/man
profiledir ?= $(datadir)/virtdev/profile

scripts := $(wildcard bin/virtdev bin/virtdev-*)
compiled_helpers := libexec/virtdev/virtdev-copy-tree \
	libexec/virtdev/virtdev-archive-gate \
	libexec/virtdev/virtdev-publish \
	libexec/virtdev/virtdev-remove-tree
network_helper := libexec/virtdev/virtdev-net
inspection_helper := libexec/virtdev/virtdev-inspect-packets
private_scripts := libexec/virtdev/virtdev-netexec libexec/virtdev/virtdev-stop-acpi \
	libexec/virtdev/virtdev-connect libexec/virtdev/virtdev-rsync-ssh \
	libexec/virtdev/virtdev-vfio libexec/virtdev/virtdev-store
libraries := $(wildcard lib/virtdev/*)
iso_scripts := iso/profiledef.sh \
	iso/airootfs/root/virtdev/install.sh \
	iso/airootfs/root/virtdev/timezone \
	iso/airootfs/root/virtdev/virtdev-ssh-hostkeys
test_scripts := $(wildcard tests/run tests/test-*.bash tests/fixtures/* tests/support/*.bash)
shell_sources := $(scripts) $(filter-out libexec/virtdev/virtdev-vfio libexec/virtdev/virtdev-store,$(private_scripts)) $(libraries) $(iso_scripts) $(test_scripts)
manpages := $(patsubst %.scd,%,$(wildcard man/*.scd))

all: $(compiled_helpers) $(network_helper) $(inspection_helper) $(manpages)

# Cargo tracks the complete vendored/path dependency graph. A single release
# build supplies the exact executable used in the source tree and install image.
# Keep build products under network/target and select Cargo's reported artifact;
# a configured target triple adds a subdirectory even for the native target.
$(network_helper): FORCE
	@set -eu; report="$$(mktemp)"; trap 'rm -f -- "$$report"' EXIT; \
	$(CARGO) build --manifest-path network/Cargo.toml --target-dir network/target --package network-linux --features runtime --release --locked --offline --message-format=json-render-diagnostics > "$$report"; \
	helper="$$(jq -ser '[.[] | select(.reason == "compiler-artifact" and .target.name == "virtdev-net" and .target.kind == ["bin"] and .executable != null) | .executable] | if length == 1 then .[0] else error("expected one network executable") end' "$$report")"; \
	install -m 0755 -- "$$helper" "$@"

$(inspection_helper): network/tools/inspect_packets.py
	install -m 0755 $< $@

FORCE:

libexec/virtdev/virtdev-copy-tree: source/virtdev/copy-tree.c
	$(CC) -std=c99 $(CFLAGS) $(LDFLAGS) -o $@ $<

libexec/virtdev/virtdev-archive-gate: source/virtdev/archive-gate.c
	$(CC) -std=c99 $(CFLAGS) $(LDFLAGS) -o $@ $<

libexec/virtdev/virtdev-publish: source/virtdev/publish.c
	$(CC) -std=c99 $(CFLAGS) $(LDFLAGS) -o $@ $<

libexec/virtdev/virtdev-remove-tree: source/virtdev/remove-tree.c
	$(CC) -std=c99 $(CFLAGS) $(LDFLAGS) -o $@ $<

man/%: man/%.scd
	$(SCDOC) < $< > $@

install: all

# For an already built tree, sudo make install-built only copies files.
install install-built:
	@set -e; for name in create detach generation maintain move recreate seal stale upgrade; do \
		path="$(DESTDIR)$(bindir)/virtdev-$$name"; \
		if test -e "$$path" || test -L "$$path"; then \
			echo "Legacy launcher $$path found. Preserve the old release and install in a separate prefix." >&2; exit 1; \
		fi; \
	done
	install -d "$(DESTDIR)$(bindir)" "$(DESTDIR)$(libdir)" \
		"$(DESTDIR)$(libexecdir)" "$(DESTDIR)$(profiledir)"
	install -m 0755 $(scripts) "$(DESTDIR)$(bindir)"
	install -m 0755 $(compiled_helpers) $(network_helper) $(inspection_helper) $(private_scripts) \
		"$(DESTDIR)$(libexecdir)"
	install -m 0644 $(libraries) "$(DESTDIR)$(libdir)"
	cp -a --no-preserve=ownership -- iso/. "$(DESTDIR)$(profiledir)/"
	install -Dm0644 README.md "$(DESTDIR)$(docdir)/README.md"
	install -Dm0644 MIGRATION.md "$(DESTDIR)$(docdir)/MIGRATION.md"
	install -Dm0644 DESIGN.md "$(DESTDIR)$(docdir)/DESIGN.md"
	install -d "$(DESTDIR)$(docdir)/network/linux"
	install -m 0644 network/CONTRACT.md network/MIGRATION.md network/SUPPLY-CHAIN.md "$(DESTDIR)$(docdir)/network/"
	install -m 0644 network/linux/README.md "$(DESTDIR)$(docdir)/network/linux/README.md"
	install -Dm0644 LICENSE.AGPLv3 "$(DESTDIR)$(licensedir)/LICENSE"
	install -Dm0644 ../liblinux/LICENSE.MIT "$(DESTDIR)$(licensedir)/liblinux/LICENSE.MIT"
	@set -e; for license in network/vendor/*/LICENSE* network/vendor/*/COPYING; do \
		install -Dm0644 "$$license" "$(DESTDIR)$(licensedir)/$${license#network/vendor/}"; \
	done
	@for page in $(manpages); do \
		section=$${page##*.}; \
		install -Dm0644 "$${page}" \
			"$(DESTDIR)$(mandir)/man$${section}/$${page##*/}"; \
	done

clean:
	rm -f $(compiled_helpers) $(network_helper) $(inspection_helper) $(manpages)

check: $(compiled_helpers) $(network_helper) $(inspection_helper)
	@set -e; for script in $(shell_sources); do \
		printf 'CHECK %s\n' "$${script}"; \
		bash -n "$${script}"; \
		shellcheck "$${script}"; \
	done
	bash tests/run
	$(CARGO) fmt --manifest-path network/Cargo.toml -p network -p network-linux -- --check
	$(CARGO) build --manifest-path network/Cargo.toml --target-dir network/target --workspace --features runtime --locked --offline
	$(CARGO) test --manifest-path network/Cargo.toml --target-dir network/target --workspace --features runtime --locked --offline
	python3 -B -m unittest discover -s network/tools -p 'test_*.py'

.PHONY: all install install-built clean check FORCE
