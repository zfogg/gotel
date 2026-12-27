CMAKE_UTILS_SOURCE_DIR := c
CMAKE_UTILS_DEFAULT_BUILD_TYPE := Release
CMAKE_UTILS_ENABLE_TEST_TARGET := 0

include c/deps/cmake-utils/make/cmake.mk

UV ?= uv
GO ?= go
PNPM ?= pnpm

.PHONY: help sync format format-python format-cx format-c format-cpp lint typecheck test test-python test-go test-typescript test-c check

help:
	@echo 'Targets: all build configure reconfigure install uninstall clean distclean rebuild sync format lint typecheck test test-python test-go test-typescript test-c check help'
	@echo 'Options: DEBUG=$(DEBUG) RELEASE=$(RELEASE) BUILD_TYPE=$(BUILD_TYPE) BUILD_DIR=$(BUILD_DIR) PREFIX=$(PREFIX) DESTDIR=$(DESTDIR) JOBS=$(JOBS) CMAKE_ARGS=...'

sync:
	$(UV) sync --directory python --all-extras --locked

format:
	$(MAKE) format-python format-cx

format-python:
	$(UV) run --directory python --all-extras --locked ruff check --select I --fix src tests
	$(UV) run --directory python --all-extras --locked ruff format src tests

format-cx: format-c format-cpp

format-c:
	git ls-files -- '*.c' '*.h' ':!*.cc' ':!*.cpp' ':!*.cxx' ':!*.hh' ':!*.hpp' ':!*.hxx' | xargs clang-format -i

format-cpp:
	git ls-files -- '*.cc' '*.cpp' '*.cxx' '*.hh' '*.hpp' '*.hxx' | xargs clang-format -i

lint:
	$(UV) run --directory python --all-extras --locked ruff check src tests
	$(UV) run --directory python --all-extras --locked ruff format --check src tests

typecheck:
	$(UV) run --directory python --all-extras --locked ty check

test: test-python test-go test-typescript

test-python:
	$(UV) run --directory python --all-extras --locked pytest -q

test-go:
	$(GO) -C go test ./...
	$(GO) -C go vet ./...

test-typescript:
	$(PNPM) check

# Configure c/build first (or via `make`); see c/README.md for native dependency requirements.
test-c: build
	ctest --test-dir "$(BUILD_DIR)" --output-on-failure --parallel 4

check: lint typecheck test
