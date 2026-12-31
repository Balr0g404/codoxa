# Codoxa: build and run the editor with VS Code extension support.
#
# The development binary shares its application name with Codoxa, so `run` always
# uses its own data directory (DATA_DIR) and never touches ~/.local/share/codoxa.

# native-osscode-host, the sibling checkout (see crates/native_vscode_zed).
HOST_DIR ?= $(abspath ../native-osscode-host)
# Everything Codoxa stores while developing: database, settings, extensions.
DATA_DIR ?= $(HOME)/.local/share/codoxa-dev
# What to open at startup (a folder or files); empty opens an empty window.
PROJECT ?=
# A VS Code extension (a folder with package.json) installed by `install-demo`.
DEMO ?= $(HOST_DIR)/fixtures/hello-world
DEMO_NAME ?= native-osscode-host.hello-world-0.0.1
RUST_LOG ?= info,native_vscode_zed=debug

# Compiling Codoxa takes 20+ GB at 22 parallel rustc. When the desktop's
# systemd-oomd sees that pressure it kills the whole terminal. cargo therefore
# runs in its own memory-limited scope (the kernel slows it down instead) with
# fewer jobs. Override: BUILD_MEMORY=24G JOBS=22, or BUILD_MEMORY= to disable.
BUILD_MEMORY ?= 18G
BUILD_MAX ?= 24G
JOBS ?= 10
LIMIT := $(if $(and $(BUILD_MEMORY),$(shell command -v systemd-run 2>/dev/null)),systemd-run --user --scope -q -p MemoryHigh=$(BUILD_MEMORY) -p MemoryMax=$(BUILD_MAX) --,)
# The editor and everything it starts (rust-analyzer on a big workspace, language
# servers, extension runtimes) share one memory budget too. Over RUN_MEMORY the
# kernel slows them; over RUN_MAX Codoxa alone is killed, not the terminal.
RUN_MEMORY ?= 10G
RUN_MAX ?= 14G
RUN_LIMIT := $(if $(and $(RUN_MEMORY),$(shell command -v systemd-run 2>/dev/null)),systemd-run --user --scope -q -p MemoryHigh=$(RUN_MEMORY) -p MemoryMax=$(RUN_MAX) --,)
CARGO ?= $(LIMIT) cargo
export CARGO_BUILD_JOBS ?= $(JOBS)
# Codoxa's own build folder: ~/.cargo/config.toml shares one between every Rust
# project, but Codoxa's rustflags differ, so each project would keep its own
# variant of every common dependency in it. Debug information is reduced to
# line tables (backtraces keep file and line, binaries and tests shrink).
export CARGO_TARGET_DIR ?= $(HOME)/.cache/codoxa-target
export CARGO_PROFILE_DEV_DEBUG ?= line-tables-only
ZED := $(CARGO_TARGET_DIR)/debug/codoxa
EXTENSIONS_DIR := $(DATA_DIR)/vscode-extensions

.DEFAULT_GOAL := help
# How crates/native_vscode_zed finds native-osscode-host when pinned (see pin-host).
HOST_GIT ?= https://github.com/Balr0g404/native-osscode-host
NVZ_TOML := crates/native_vscode_zed/Cargo.toml

.PHONY: help host-rev preflight build run install-demo uninstall-demo check test clean-data pin-host unpin-host

help: ## Show this help
	@grep -E '^[a-z-]+:.*## ' $(MAKEFILE_LIST) | awk -F':.*## ' '{printf "  make %-15s %s\n", $$1, $$2}'
	@echo
	@echo "Variables (override with VAR=value):"
	@echo "  HOST_DIR=$(HOST_DIR)"
	@echo "  DATA_DIR=$(DATA_DIR)"
	@echo "  PROJECT=$(PROJECT)"

preflight: ## Check what running Codoxa with VS Code extensions needs
	@test -f $(HOST_DIR)/runtimes/node/host.js || { echo "native-osscode-host not found in $(HOST_DIR) (set HOST_DIR=...)"; exit 1; }
	@command -v node >/dev/null || { echo "node is not on PATH: VS Code extensions run under Node"; exit 1; }
	@rev=$$($(MAKE) -s host-rev); head=$$(git -C $(HOST_DIR) rev-parse HEAD 2>/dev/null); \
	[ -z "$$rev" ] || [ "$$rev" = "$$head" ] || echo "warning: $(HOST_DIR) is at $$head, the Rust code is pinned to $$rev: run 'make unpin-host' or check that revision out"
	@echo "host: $(HOST_DIR)"; echo "node: $$(node --version)"

# The language server relay of native-osscode-host (VS Code extensions' language
# features over LSP), built in a target folder of its own.
HOST_TARGET_DIR ?= $(HOME)/.cache/native-osscode-host-target
LSP_BIN := $(HOST_TARGET_DIR)/debug/native-osscode-lsp

build: ## Build the editor (debug) and the language server relay
	$(CARGO) build -p zed
	cd $(HOST_DIR) && CARGO_TARGET_DIR=$(HOST_TARGET_DIR) CARGO_PROFILE_DEV_DEBUG=line-tables-only $(CARGO) build -p native-osscode-lsp

install-demo: preflight ## Install the Hello World extension into DATA_DIR
	@mkdir -p $(EXTENSIONS_DIR)
	@test -d "$(EXTENSIONS_DIR)/$(DEMO_NAME)" || cp -r "$(DEMO)" "$(EXTENSIONS_DIR)/$(DEMO_NAME)"
	@echo "installed: $(EXTENSIONS_DIR)/$(DEMO_NAME)"

uninstall-demo: ## Remove the Hello World extension from DATA_DIR
	rm -rf "$(EXTENSIONS_DIR)/$(DEMO_NAME)"

run: build install-demo ## Build and start Codoxa (try: command palette > "Hello World: Say Hello")
	CODOXA_VSCODE_RUNTIMES_DIR=$(HOST_DIR)/runtimes CODOXA_VSCODE_LSP_BIN=$(LSP_BIN) RUST_LOG=$(RUST_LOG) \
		$(RUN_LIMIT) $(ZED) --user-data-dir $(DATA_DIR) $(PROJECT)

check: ## Type-check the adapter and the palette hook
	$(CARGO) check -p native_vscode_zed -p command_palette

test: preflight ## Run the adapter and palette tests (starts real Node processes)
	CODOXA_VSCODE_RUNTIMES_DIR=$(HOST_DIR)/runtimes $(CARGO) test -p native_vscode_zed -p command_palette_hooks
	$(CARGO) test -p command_palette test_commands_from_extensions

clean-data: ## Delete DATA_DIR (the development database, settings and extensions)
	@echo "removing $(DATA_DIR)"
	rm -rf "$(DATA_DIR)"

host-rev: ## Print the native-osscode-host revision Codoxa is pinned to (nothing when unpinned)
	@sed -nE 's#^native-osscode-core = .*rev = "([^"]*)".*#\1#p' $(NVZ_TOML)

pin-host: ## Depend on native-osscode-host by git revision (CI, or a clone without the sibling checkout)
	@test -z "$$(git -C $(HOST_DIR) status --porcelain)" || { echo "commit the host's changes first"; exit 1; }
	@rev=$$(git -C $(HOST_DIR) rev-parse HEAD); \
	git -C $(HOST_DIR) branch -r --contains $$rev | grep -q . || { echo "push $$rev (git -C $(HOST_DIR) push) first: the dependency would not resolve"; exit 1; }; \
	sed -i -E 's#^(native-osscode-[a-z]+) = \{ path = "[^"]*" \}#\1 = { git = "$(HOST_GIT)", rev = "'$$rev'" }#' $(NVZ_TOML); \
	echo "native-osscode-host pinned at $$rev in $(NVZ_TOML)"

unpin-host: ## Go back to the sibling checkout (path dependencies) for development
	@sed -i -E 's#^(native-osscode-[a-z]+) = \{ git = "[^"]*", rev = "[^"]*" \}#\1 = { path = "../../../native-osscode-host/crates/\1" }#' $(NVZ_TOML)
	@echo "native-osscode-host: path dependencies in $(NVZ_TOML)"
