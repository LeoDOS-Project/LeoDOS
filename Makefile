#
# Core Flight Software CMake / GNU make wrapper
#
# ABOUT THIS MAKEFILE:
# It is a GNU-make wrapper that calls the CMake tools appropriately
# so that setting up a new build is fast and easy with no need to
# learn the CMake commands.  It also makes it easier to integrate
# the build with IDE tools such as Eclipse by providing a default
# makefile that has the common targets such as all/clean/etc.
#
# Use of this file is optional.
#
# This file is intended to be placed at the TOP-MOST level of the mission
# source tree, i.e. a level above "cfe".  Note this is outside the cfe
# repository which is why it cannot be delivered directly in place.
# To use it, simply copy it to the top directory.  As this just contains
# wrappers for the CMake targets, it is unlikely to change.  Projects
# are also free to customize this file and add their own targets after
# copying it to the top of the source tree.
#
# For _ALL_ targets defined in this file the build tree location may
# be specified via the "O" variable (i.e. make O=<my-build-dir> all).
# If not specified then the "build" subdirectory will be assumed.
#
# This wrapper defines the following major targets:
#  prep -- Runs CMake to create a new or re-configure an existing build tree
#    Note that multiple build trees can exist from a single source
#    Other control options (such as "SIMULATION") may be passed to CMake via
#    make variables depending on the mission build scripts.  These will be
#    cached in the build tree so they do not need to be set again thereafter.
#
#  all -- Build all targets in the CMake build tree
#
#  install -- Copy all files to the installation tree and run packaging scripts
#     The "DESTDIR" environment variable controls where the files are copied
#
#  clean -- Clean all targets in the CMake build tree, but not the build tree itself.
#
#  distclean -- Entirely remove the build directory specified by "O"
#      Note that after this the "prep" step must be run again in order to build.
#      Use caution with this as it does an rm -rf - don't set O to your home dir!
#
#  doc -- Build all doxygen source documentation.  The HTML documentation will be
#      generated under the build tree specified by "O".
#
#  usersguide -- Build all API/Cmd/Tlm doxygen documentation.  The HTML documentation
#      will be generated under the build tree specified by "O".
#
#  osalguide -- Build OSAL API doxygen documentation.  The HTML documentation will
#      be generated under the build tree specified by "O".
#
#  test -- Run all unit tests defined in the build.  Unit tests will typically only
#      be executable when building with the "SIMULATION=native" option.  Otherwise
#      it is up to the user to copy the executables to the target and run them.
#
#  lcov -- Runs the "lcov" tool on the build tree to collect all code coverage
#      analysis data and build the reports.  Code coverage data may be output by
#      the "make test" target above.
#

# Establish default values for critical variables.  Any of these may be overridden
# on the command line or via the make environment configuration in an IDE
O ?= build
ARCH ?= native/default_cpu1
BUILDTYPE ?= debug
INSTALLPREFIX ?= /exe
DESTDIR ?= $(O)

# The "DESTDIR" variable is a bit more complicated because it should be an absolute
# path for CMake, but we want to accept either absolute or relative paths.  So if
# the path does NOT start with "/", prepend it with the current directory.
ifeq ($(filter /%, $(DESTDIR)),)
DESTDIR := $(CURDIR)/$(DESTDIR)
endif

# The "LOCALTGTS" defines the top-level targets that are implemented in this makefile
# Any other target may also be given, in that case it will simply be passed through.
LOCALTGTS := doc docs usersguide osalguide prep all clean install distclean test lcov check docker-build docker-prep docker-all docker-install docker-run docker-shell docker-test cfs-test spacecomp-coverage spacecomp-wordcount-smoke nos3-demo-build nos3-demo-up nos3-demo-down eosim-gen
OTHERTGTS := $(filter-out $(LOCALTGTS),$(MAKECMDGOALS))

# As this makefile does not build any real files, treat everything as a PHONY target
# This ensures that the rule gets executed even if a file by that name does exist
.PHONY: $(LOCALTGTS) $(OTHERTGTS)

# If the target name appears to be a directory (ends in /), do a make all in that directory
DIRTGTS := $(filter %/,$(OTHERTGTS))
ifneq ($(DIRTGTS),)
$(DIRTGTS):
	$(MAKE) -C $(O)/$(patsubst $(O)/%,%,$(@)) all
endif

# For any other goal that is not one of the known local targets, pass it to the arch build
# as there might be a target by that name.  For example, this is useful for rebuilding
# single unit test executable files while debugging from the IDE
FILETGTS := $(filter-out $(DIRTGTS),$(OTHERTGTS))
ifneq ($(FILETGTS),)
$(FILETGTS):
	$(MAKE) -C $(O)/$(ARCH) $(@)
endif

# The "prep" step requires extra options that are specified via environment variables.
# Certain special ones should be passed via cache (-D) options to CMake.
# These are only needed for the "prep" target but they are computed globally anyway.
PREP_OPTS :=

ifneq ($(INSTALLPREFIX),)
PREP_OPTS += -DCMAKE_INSTALL_PREFIX=$(INSTALLPREFIX)
endif

ifneq ($(VERBOSE),)
PREP_OPTS += --trace
endif

ifneq ($(BUILDTYPE),)
PREP_OPTS += -DCMAKE_BUILD_TYPE=$(BUILDTYPE)
endif

ifneq ($(CMAKE_PREFIX_PATH),)
PREP_OPTS += -DCMAKE_PREFIX_PATH=$(CMAKE_PREFIX_PATH)
endif

# cFE's mission-config selection. With two *_defs trees in the repo
# (leodos_defs, sample_defs), cmake's auto-detection refuses to pick.
# Default to the LeoDOS mission; override with `MISSIONCONFIG=sample`
# to build against sample_defs.
MISSIONCONFIG ?= leodos
PREP_OPTS += -DMISSIONCONFIG=$(MISSIONCONFIG)

# Build cFE's unit-test stub libraries (libut_core_api_stubs.a,
# libut_psp-*_stubs.a) alongside the flight build. These mock the cFE
# public API surface and let leodos-libcfs unit-test its wrappers
# against scriptable stubs instead of real cFE. Override with
# `ENABLE_UNIT_TESTS=0 make prep` to skip if build time matters.
ENABLE_UNIT_TESTS ?= 1
ifneq ($(ENABLE_UNIT_TESTS),)
PREP_OPTS += -DENABLE_UNIT_TESTS=$(ENABLE_UNIT_TESTS)
endif

all:
	$(MAKE) --no-print-directory -C "$(O)" mission-all

install:
	$(MAKE) --no-print-directory -C "$(O)" DESTDIR="$(DESTDIR)" mission-install

prep $(O)/.prep:
	mkdir -p "$(O)"
	(cd "$(O)" && cmake $(PREP_OPTS) "$(CURDIR)/cfe")
	# tools/elf2cfetbl's install rule reads from tables/staging,
	# which is only created when an app registers a table object.
	# Pre-create it so install doesn't fail when no app has tables.
	mkdir -p "$(O)/tables/staging"
	echo "$(PREP_OPTS)" > "$(O)/.prep"

clean:
	$(MAKE) --no-print-directory -C "$(O)" mission-clean

distclean:
	rm -rf "$(O)"

# Grab lcov baseline before running tests
test:
	lcov --capture --initial --directory $(O)/$(ARCH) --output-file $(O)/$(ARCH)/coverage_base.info
	(cd $(O)/$(ARCH) && ctest -O ctest.log)

lcov:
	lcov --capture --rc lcov_branch_coverage=1 --directory $(O)/$(ARCH) --output-file $(O)/$(ARCH)/coverage_test.info
	lcov --rc lcov_branch_coverage=1 --add-tracefile $(O)/$(ARCH)/coverage_base.info --add-tracefile $(O)/$(ARCH)/coverage_test.info --output-file $(O)/$(ARCH)/coverage_total.info
	genhtml $(O)/$(ARCH)/coverage_total.info --branch-coverage --output-directory $(O)/$(ARCH)/lcov
	@/bin/echo -e "\n\nCoverage Report Link: file:$(CURDIR)/$(O)/$(ARCH)/lcov/index.html\n"

doc:
	$(MAKE) --no-print-directory -C "$(O)" mission-doc

usersguide:
	$(MAKE) --no-print-directory -C "$(O)" cfe-usersguide

osalguide:
	$(MAKE) --no-print-directory -C "$(O)" osal-apiguide

# Make all the commands that use the build tree depend on a flag file
# that is used to indicate the prep step has been done.  This way
# the prep step does not need to be done explicitly by the user
# as long as the default options are sufficient.
$(filter-out prep distclean check docs docker-build docker-prep docker-all docker-install docker-run docker-shell docker-test cfs-test spacecomp-wordcount-smoke nos3-demo-build nos3-demo-up nos3-demo-down eosim-gen,$(LOCALTGTS)): $(O)/.prep

# Docker targets for building on macOS
docker-build:
	docker compose build

docker-prep:
	docker compose run --rm cfs-build bash -c "make SIMULATION=native prep"

docker-all:
	docker compose run --rm cfs-build make

docker-install:
	docker compose run --rm cfs-build make install

docker-run:
	docker compose run --service-ports --rm cfs-build bash -c "cd build/exe/cpu1 && ./core-cpu1"

docker-shell:
	docker compose run --rm cfs-build bash

docker-test:
	docker compose run --rm cfs-test bash -c \
		"[ -f build/.prep ] || make SIMULATION=native prep && cd crates/leodos-protocols && cargo test --features=cfs"

# Build the documentation site and the Rust API documentation published within it.
docs:
	cd site && npm ci && npm run build
	$(MAKE) docker-build
	$(MAKE) docker-prep
	docker compose run --rm cfs-build \
		cargo doc --manifest-path crates/leodos-protocols/Cargo.toml \
		--features=cfs,tokio --no-deps
	docker compose run --rm cfs-build \
		cargo doc --manifest-path crates/leodos-spacecomp/Cargo.toml --no-deps
	docker compose run --rm cfs-build \
		cargo doc --manifest-path crates/leodos-libcfs/Cargo.toml --no-deps
	mkdir -p site/build/rustdoc
	cp -R crates/leodos-protocols/target/doc/. site/build/rustdoc/
	cp -R crates/leodos-spacecomp/target/doc/. site/build/rustdoc/
	cp -R crates/leodos-libcfs/target/doc/. site/build/rustdoc/

# Run cFE-stub-linked unit tests inside the cFS build container.
# Requires `make prep && make` to have built
# build/native/default_cpu1/{core_api,psp,osal}/ut-stubs/*.a (which
# happens automatically when ENABLE_UNIT_TESTS=1, the default).
#
# `--test-threads=1` is required: the OSAL BSP no-op shims in our
# test crates don't actually lock, so cargo's default test parallelism
# would race the UT framework's global state and SIGSEGV.
#
# Override CFS_TEST_ARGS to pass extra `cargo test` flags, e.g.:
#   make cfs-test CFS_TEST_ARGS=link_resolves_cfe_psp_get_spacecraft_id
CFS_TEST_ARGS ?=
cfs-test:
	docker compose run --rm cfs-build bash -c \
		"CFE_DIR=/cFS/cfe OSAL_DIR=/cFS/osal PSP_DIR=/cFS/psp BUILD_DIR=/cFS/build \
		 cargo test -p leodos-libcfs --features=cfs-stubs --tests $(CFS_TEST_ARGS) -- --test-threads=1 && \
		 cargo test -p leodos-protocols --features=cfs-stubs --tests $(CFS_TEST_ARGS) -- --test-threads=1"

spacecomp-wordcount-smoke:
	docker compose run --rm cfs-build bash -lc \
		"make SIMULATION=native prep && make -j$$(nproc) && make install && tools/spacecomp/wordcount_smoke.sh"

# Coverage report for the stub-linked test path. Defaults to a
# concise summary; override with COV_MODE=--text for line-level
# uncovered output, or COV_MODE=--json --output-path coverage.json
# for structured form.
COV_MODE ?= --summary-only
cfs-coverage:
	docker compose run --rm cfs-build bash -c \
		"CFE_DIR=/cFS/cfe OSAL_DIR=/cFS/osal PSP_DIR=/cFS/psp BUILD_DIR=/cFS/build \
		 cargo llvm-cov -p leodos-libcfs -p leodos-protocols \
		   --features=cfs-stubs $(COV_MODE) -- --test-threads=1"

spacecomp-coverage:
	mkdir -p tmp/coverage
	docker compose run --rm cfs-build bash -lc \
		"rustup toolchain install nightly --profile minimal >/dev/null && \
		 rustup component add llvm-tools-preview --toolchain nightly >/dev/null && \
		 CFE_DIR=/cFS/cfe OSAL_DIR=/cFS/osal PSP_DIR=/cFS/psp BUILD_DIR=/cFS/build \
		 cargo +nightly llvm-cov --workspace \
		   $$(python3 tools/spacecomp/coverage_scope.py cargo-args) \
		   --features leodos-spacecomp/cfs,leodos-protocols/cfs-stubs \
		   --json --summary-only --branch \
		   --output-path /cFS/tmp/coverage/spacecomp-coverage.json \
		   -- --test-threads=1"
	python3 tools/spacecomp/coverage_scope.py summary tmp/coverage/spacecomp-coverage.json

check:
	cd crates/leodos-analysis && cargo check --tests
	cd crates/leodos-protocols && cargo check --tests --features=cfs
	cd crates/leodos-libcfs && cargo check
	cd crates/leodos-spacecomp && cargo check --tests
	cd apps/spacecomp_wildfire/fsw && cargo check
	cd apps/spacecomp_wordcount/fsw && cargo check

# Legacy NOS3 multi-satellite wildfire workflow. Kept for explicit
# NOS3 experiments only; the ping-pong demo does not use NOS3.
MAX_ORB ?= 3
MAX_SAT ?= 3
GROUND_STATION_ID ?= 0
GROUND_STATION_LAT ?= 67.86
GROUND_STATION_LON ?= 20.22
NOS3_DC = docker compose -f docker-compose.nos3.yml
NOS3_RUN_STANDALONE = docker run --rm -v "$$(pwd):/cFS" -v "$${HOME}/.nos3:/root/.nos3" -w /cFS nos3-rust:latest

nos3-demo-build:
	docker build -f Dockerfile.nos3 -t nos3-rust:latest .
	$(NOS3_RUN_STANDALONE) bash -c "cd libs/42 && make clean && make 42PLATFORM=__linux__ GUIFLAG= SHADERFLAG= && mkdir -p /root/.nos3/42/NOS3InOut && tar --exclude=.git -cf - . | tar -xf - -C /root/.nos3/42/"
	$(NOS3_RUN_STANDALONE) bash -c "cd libs/nos3 && make config && make build-sim && make build-fsw"

nos3-demo-up:
	python3 tools/constellation/gen_nos3_config.py \
		--orbits $(MAX_ORB) --sats-per-orbit $(MAX_SAT) \
		--ground-station-id $(GROUND_STATION_ID) \
		--ground-station-lat $(GROUND_STATION_LAT) \
		--ground-station-lon $(GROUND_STATION_LON) \
		--output-dir tools/constellation/generated
	cp tools/constellation/generated/InOut/* ~/.nos3/42/NOS3InOut/ 2>/dev/null || true
	cp tools/constellation/generated/nos3-simulator.xml libs/nos3/sims/build/bin/ 2>/dev/null || true
	cp tools/constellation/generated/sim-names.txt libs/nos3/sims/build/bin/ 2>/dev/null || true
	cp libs/nos3/fsw/build/amd64-posix/default_cpu1/cpu1/core-cpu1 libs/nos3/fsw/build/exe/cpu1/core-cpu1 2>/dev/null || true
	@echo '{"plugins":["uart"],"server_uris":[{"name":"all","server_uri":"tcp://nos-engine-server:12000"}]}' > libs/nos3/sims/build/bin/nos_engine_server_config.json
	@printf '%s\n' \
		'CFE_LIB, cryptolib, Crypto_SC_Init, CRYPTOLIB, 0, 0, 0x0, 0;' \
		'CFE_LIB, hwlib, hwlib_Init, HW_LIB, 0, 0, 0x0, 0;' \
		'CFE_LIB, io_lib, IO_LibInit, IO_LIB, 0, 0, 0x0, 0;' \
		'CFE_APP, sch, SCH_AppMain, SCH, 40, 16384, 0x0, 0;' \
		'CFE_APP, ci, CI_AppMain, CI, 41, 16384, 0x0, 0;' \
		'CFE_APP, to, TO_AppMain, TO, 42, 32768, 0x0, 0;' \
		'CFE_APP, ci_lab, CI_Lab_AppMain, CI_LAB_APP, 80, 16384, 0x0, 0;' \
		'CFE_APP, to_lab, TO_LAB_AppMain, TO_LAB_APP, 81, 32768, 0x0, 0;' \
		'CFE_APP, router, ROUTER_AppMain, ROUTER_APP, 82, 65536, 0x0, 0;' \
		'CFE_APP, sc_wildfire, SC_WILDFIRE_AppMain, WILDFIRE_APP, 90, 262144, 0x0, 0;' \
		'CFE_APP, sb_echo, SB_ECHO_AppMain, SB_ECHO, 91, 32768, 0x0, 0;' \
		'CFE_APP, ping, PING_AppMain, PING_APP, 92, 262144, 0x0, 0;' \
		'!' > libs/nos3/fsw/build/exe/cpu1/cf/cfe_es_startup.scr
	MAX_ORB=$(MAX_ORB) MAX_SAT=$(MAX_SAT) $(NOS3_DC) up -d

nos3-demo-down:
	$(NOS3_DC) down

# Synthetic sensor data generation (eosim)
EOSIM_DIR = tools/eosim
EOSIM_SCENARIO ?= $(EOSIM_DIR)/examples/california_wildfire.yaml
EOSIM_OUTPUT = $(EOSIM_DIR)/output

eosim-gen:
	cd $(EOSIM_DIR) && uv run eosim wildfire $(abspath $(EOSIM_SCENARIO)) -o $(abspath $(EOSIM_OUTPUT)) --fmt bin
