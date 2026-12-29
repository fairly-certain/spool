# Spool — Local-first, agent-native media grabber, transcript store, and clip engine (Fairly Certain).

.PHONY: run build fmt fmt-fix clippy test pins path-deps tokens boundaries hygiene scripts-test ast-grep ruff shellcheck deny planted hooks check snap snap-all install-cli install install-app install-release install-dev install-dev-app clean

UNAME_S := $(shell uname -s)
CARGO ?= cargo
DIST_CARGO_ENV := env -u RUSTUP_TOOLCHAIN -u RUSTFLAGS -u CARGO_BUILD_BUILD_DIR

# Auto-wire Ohm's shared build directory and bundled wild linker on Linux x86_64 ONLY for pure
# local development goals. Stock Rust, release/install, clean, and mixed invocations stay isolated
# from Ohm env vars.
OHM_DEV_GOALS := run build fmt fmt-fix clippy test pins path-deps tokens boundaries hygiene scripts-test ast-grep ruff shellcheck deny planted check snap snap-all install-dev install-dev-app
ifeq ($(RUSTUP_TOOLCHAIN),ohm)
ifneq ($(strip $(MAKECMDGOALS)),)
ifeq ($(filter-out $(OHM_DEV_GOALS),$(MAKECMDGOALS)),)
export CARGO_BUILD_BUILD_DIR ?= $(HOME)/.cache/ohm-build-dir
ifeq ($(shell uname -s)-$(shell uname -m),Linux-x86_64)
export RUSTFLAGS :=
endif
endif
endif
endif
ifeq ($(UNAME_S),Linux)
ifneq ($(wildcard /usr/lib/x86_64-linux-gnu),)
export LD_LIBRARY_PATH := $(if $(LD_LIBRARY_PATH),$(if $(filter /usr/lib/x86_64-linux-gnu,$(subst :, ,$(LD_LIBRARY_PATH))),$(LD_LIBRARY_PATH),$(LD_LIBRARY_PATH):/usr/lib/x86_64-linux-gnu),/usr/lib/x86_64-linux-gnu)
endif
export RUST_MIN_STACK ?= 8388608
endif

SCENE ?= queue-active
THEME ?= dark
SNAP_OUT ?= /tmp/spool-$(SCENE)-$(THEME).png
INSTALL_DIR ?= /Applications

# In CI (CI=1 or CI=true), missing optional linters are a hard error.
# Locally they warn and skip so contributors without every binary can still run `make check`.
define RUN_OPTIONAL_TOOL
	@if command -v $(1) >/dev/null 2>&1; then \
		$(2); \
	elif [ "$${CI:-}" = "1" ] || [ "$${CI:-}" = "true" ]; then \
		echo "error: required tool '$(1)' is missing in CI" >&2; \
		exit 1; \
	else \
		echo "warn: '$(1)' not found on PATH; skipping $(3)" >&2; \
	fi
endef

run:
	$(CARGO) run -p spool-desktop

build:
	$(CARGO) build --workspace

fmt:
	$(CARGO) fmt --all -- --check

fmt-fix:
	$(CARGO) fmt --all

clippy:
	$(CARGO) clippy --workspace --all-targets --locked -- -D warnings

test:
	$(CARGO) test --workspace --locked

pins:
	python3 scripts/check-rune-pins.py

path-deps:
	python3 scripts/check-path-deps.py

tokens:
	python3 scripts/check-design-tokens.py

boundaries:
	python3 scripts/check-crate-boundaries.py

hygiene:
	python3 scripts/check-public-hygiene.py

scripts-test:
	python3 scripts/check-rune-pins.py --self-test
	python3 scripts/check-path-deps.py --self-test
	python3 scripts/check-design-tokens.py --self-test
	python3 scripts/check-crate-boundaries.py --self-test
	python3 scripts/check-public-hygiene.py --self-test

ast-grep:
	$(call RUN_OPTIONAL_TOOL,ast-grep,bash scripts/ast-grep.sh,ast-grep)

ruff:
	$(call RUN_OPTIONAL_TOOL,ruff,ruff check --select F,W,I,B,UP,SIM,ANN,ARG,PTH,RUF scripts/,ruff)

shellcheck:
	$(call RUN_OPTIONAL_TOOL,shellcheck,shellcheck -S style scripts/*.sh .githooks/pre-commit lint/planted/check.sh,shellcheck)

deny:
	$(CARGO) deny check

planted:
	bash lint/planted/check.sh

hooks:
	@current="$$(git config --get core.hooksPath || true)"; \
	if [ -n "$$current" ] && [ "$$current" != ".githooks" ] && [ "$${FORCE:-0}" != "1" ]; then \
		echo "error: core.hooksPath is already set to '$$current' (re-run with FORCE=1 to override)" >&2; \
		exit 1; \
	fi; \
	git config core.hooksPath .githooks

check: pins path-deps tokens boundaries hygiene scripts-test ast-grep ruff shellcheck fmt clippy test

snap:
	$(CARGO) run -p spool-desktop -- --snap "$(SNAP_OUT)" --scene "$(SCENE)" --theme "$(THEME)"

snap-all:
	mkdir -p /tmp/spool-snaps
	for scene in queue-active library-transcript doctor-degraded events-hooks; do \
		for theme in dark light; do \
			$(CARGO) run -p spool-desktop -- --snap "/tmp/spool-snaps/spool-$$scene-$$theme.png" --scene "$$scene" --theme "$$theme" || exit 1; \
		done; \
	done

install-cli:
	$(DIST_CARGO_ENV) $(CARGO) build --release --locked -p spool-cli
	mkdir -p "$(HOME)/.local/bin"
	install -m 755 "$${CARGO_TARGET_DIR:-target}/release/spool" "$(HOME)/.local/bin/.spool.new"
	mv -f "$(HOME)/.local/bin/.spool.new" "$(HOME)/.local/bin/spool"

install:
ifeq ($(UNAME_S),Linux)
	$(DIST_CARGO_ENV) bash scripts/install-linux.sh --profile fast-release
else
	$(DIST_CARGO_ENV) bash scripts/install-macos.sh --profile fast-release --dir "$(INSTALL_DIR)" --open
endif

install-app:
ifeq ($(UNAME_S),Linux)
	$(DIST_CARGO_ENV) bash scripts/install-linux.sh --profile fast-release --app-only
else
	$(DIST_CARGO_ENV) bash scripts/install-macos.sh --profile fast-release --app-only --dir "$(INSTALL_DIR)" --open
endif

install-release:
ifeq ($(UNAME_S),Linux)
	$(DIST_CARGO_ENV) bash scripts/install-linux.sh --profile release
else
	$(DIST_CARGO_ENV) bash scripts/install-macos.sh --profile release --dir "$(INSTALL_DIR)" --open
endif

install-dev:
ifeq ($(UNAME_S),Linux)
	bash scripts/install-linux.sh --profile dev
else
	bash scripts/install-macos.sh --profile dev --dir "$(INSTALL_DIR)" --open
endif

install-dev-app:
ifeq ($(UNAME_S),Linux)
	bash scripts/install-linux.sh --profile dev --app-only
else
	bash scripts/install-macos.sh --profile dev --app-only --dir "$(INSTALL_DIR)" --open
endif

clean:
	$(CARGO) clean
