PYTHON ?= python3
CARGO ?= cargo
NAME := vesc-profile-toggle
TARGET ?= armv7-unknown-linux-gnueabihf
ARM_LINKER ?= arm-linux-gnueabihf-gcc
VERSION := $(shell git describe --tags --always --dirty 2>/dev/null || echo dev)
BUNDLE := dist/$(NAME)-$(VERSION)
ARTIFACT := dist/$(NAME)-$(VERSION).tar.gz

.PHONY: build build-host test bundle clean

build:
	CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER=$(ARM_LINKER) $(CARGO) build --locked --release --target $(TARGET)

build-host:
	$(CARGO) build --locked --release

test:
	$(CARGO) test --locked
	$(PYTHON) -m unittest discover -s tests -v

bundle: test build
	mkdir -p $(BUNDLE)/data/extensions/bin $(BUNDLE)/data/extensions/vesc-profiles
	install -m 755 target/$(TARGET)/release/$(NAME) $(BUNDLE)/data/extensions/bin/$(NAME)
	install -m 644 rules/vesc-profile-toggle.toml $(BUNDLE)/data/extensions/vesc-profile-toggle.toml
	install -m 600 fixtures/default.frames $(BUNDLE)/data/extensions/vesc-profiles/default.frames
	install -m 600 fixtures/limited.frames $(BUNDLE)/data/extensions/vesc-profiles/limited.frames
	cp README.md $(BUNDLE)/README.md
	cd $(BUNDLE) && find . -type f ! -name SHA256SUMS -print0 | sort -z | xargs -0 sha256sum > SHA256SUMS
	tar -C dist -czf $(ARTIFACT) $(NAME)-$(VERSION)
	@echo "built $(ARTIFACT)"

clean:
	$(CARGO) clean
