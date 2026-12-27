# Spool — Local-first, agent-native media grabber, transcript store, and clip engine (Fairly Certain).

.PHONY: run build fmt fmt-fix clippy test pins path-deps tokens boundaries scripts-test check snap snap-all install-cli install install-dev clean

UNAME_S := $(shell uname -s)
CARGO ?= cargo
DIST_CARGO_ENV := env -u RUSTUP_TOOLCHAIN -u RUSTFLAGS -u CARGO_BUILD_BUILD_DIR

# Auto-wire Ohm's shared build directory and bundled wild linker on Linux x86_64 ONLY for pure
# local development goals. Stock Rust, release/install, clean, and mixed invocations stay isolated
# from Ohm env vars.
OHM_DEV_GOALS := run build fmt fmt-fix clippy test pins path-deps tokens boundaries scripts-test check snap snap-all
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

run:
	$(CARGO) run -p spool-desktop

build:
	$(CARGO) build --workspace

fmt:
	$(CARGO) fmt --all -- --check

fmt-fix:
	$(CARGO) fmt --all

clippy:
	$(CARGO) clippy --workspace --all-targets -- -D warnings

test:
	$(CARGO) test --workspace

pins:
	python3 scripts/check-rune-pins.py --self-test
	python3 scripts/check-rune-pins.py

path-deps:
	python3 scripts/check-path-deps.py

tokens:
	python3 scripts/check-design-tokens.py

boundaries:
	python3 scripts/check-crate-boundaries.py

scripts-test:
	python3 scripts/check-design-tokens.py --self-test
	python3 scripts/check-crate-boundaries.py --self-test

check: pins path-deps tokens boundaries scripts-test fmt clippy test

snap:
	$(CARGO) run -p spool-desktop -- --snap "$(SNAP_OUT)" --scene "$(SCENE)" --theme "$(THEME)"

snap-all:
	mkdir -p /tmp/spool-snaps
	for scene in queue-active library-transcript doctor-degraded; do \
		for theme in dark light; do \
			$(CARGO) run -p spool-desktop -- --snap "/tmp/spool-snaps/spool-$$scene-$$theme.png" --scene "$$scene" --theme "$$theme" || exit 1; \
		done; \
	done

install-cli:
	$(DIST_CARGO_ENV) $(CARGO) build --release -p spool-cli
	mkdir -p "$(HOME)/.local/bin"
	install -m 755 "$${CARGO_TARGET_DIR:-target}/release/spool" "$(HOME)/.local/bin/.spool.new"
	mv -f "$(HOME)/.local/bin/.spool.new" "$(HOME)/.local/bin/spool"

install:
ifeq ($(UNAME_S),Linux)
	$(DIST_CARGO_ENV) bash scripts/install-linux.sh --profile release
else
	$(DIST_CARGO_ENV) bash scripts/install-macos.sh --profile release --dir "$(INSTALL_DIR)" --open
endif

install-dev:
ifeq ($(UNAME_S),Linux)
	$(DIST_CARGO_ENV) bash scripts/install-linux.sh --profile dev
else
	$(DIST_CARGO_ENV) bash scripts/install-macos.sh --profile dev --dir "$(INSTALL_DIR)" --open
endif

clean:
	$(CARGO) clean
