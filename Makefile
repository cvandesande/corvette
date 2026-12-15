.PHONY: check check-audit check-cpp check-nginx-parity check-nix check-no-go2rtc check-no-mutation \
	check-no-trailing-slash-hrefs check-oci-layout check-progress check-rust check-standards \
	check-standards-range check-shell check-site-shape check-ui check-whitespace \
	issue-staleness serve-ui

check: check-rust check-cpp check-shell check-nix check-ui check-whitespace check-site-shape \
	check-nginx-parity check-no-mutation check-no-go2rtc check-no-trailing-slash-hrefs \
	check-oci-layout check-audit

check-rust:
	cargo fmt --all -- --check
	cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
	cargo test --workspace --all-targets --all-features --locked

# A published vulnerability we choose to live with is recorded as a GitHub issue
# with the reason and added to this target as `--ignore <RUSTSEC-id>` (none today).
check-audit:
	@if command -v cargo-audit >/dev/null 2>&1; then \
		audit="cargo audit"; \
	else \
		audit="nix shell nixpkgs#cargo-audit -c cargo audit"; \
	fi; \
	online="$$($$audit 2>&1)" && rc=0 || rc=$$?; \
	printf '%s\n' "$$online"; \
	if [ "$$rc" -eq 0 ]; then exit 0; fi; \
	if printf '%s\n' "$$online" | grep -q '^Crate:'; then exit "$$rc"; fi; \
	echo "check-audit: the RustSec database could not be fetched; retrying with the cached copy, which may be stale"; \
	cached="$$($$audit --no-fetch 2>&1)" && rc2=0 || rc2=$$?; \
	printf '%s\n' "$$cached"; \
	if printf '%s\n' "$$cached" | grep -q '^Crate:'; then exit "$$rc2"; fi; \
	if [ "$$rc2" -ne 0 ]; then \
		echo "check-audit: no usable cached RustSec database; run this target online once to populate it" >&2; \
		exit "$$rc2"; \
	fi

check-cpp:
	clang-format --dry-run --Werror crates/ncnn-sys/csrc/c_api_ext.cpp \
		crates/ncnn-sys/csrc/c_api_ext.h

check-shell:
	shellcheck $(shell git ls-files '*.sh')

check-standards:
	bash docs/standards/gate.sh d8 staged
	bash docs/standards/gate.sh comment staged
	bash docs/standards/gate.sh obs deps
	bash docs/standards/gate.sh progress check
	bash docs/standards/gate.sh selftest
	bash docs/standards/gate.sh comment selftest
	bash docs/standards/gate.sh d8 selftest
	bash docs/standards/gate.sh obs selftest
	bash docs/standards/gate.sh progress selftest

check-standards-range:
	@if [ -z '$(BASE)' ]; then echo "check-standards-range: BASE is empty; pass a range base, e.g. make check-standards-range BASE=HEAD~1"; exit 2; fi
	bash docs/standards/gate.sh d8 range $(BASE)..HEAD
	bash docs/standards/gate.sh comment check $(BASE)..HEAD
	bash docs/standards/gate.sh obs deps

check-progress:
	bash docs/standards/gate.sh progress check

check-nix:
	nixfmt --check flake.nix

check-ui:
	NO_COLOR=false cargo leptos build --release --split
	cp crates/corvette-ui/public/app.html target/site/index.html
	playwright test

check-site-shape:
	./scripts/build_site.sh
	./scripts/check_site_shape.sh target/site-publish
	./scripts/check_app_manifest.sh target/site-publish index.html

# Runs after check-site-shape, which stages the publish tree this serves.
check-nginx-parity:
	./scripts/run_nginx_parity.sh

check-no-mutation:
	./scripts/check_no_mutation.sh

check-no-go2rtc:
	./scripts/check_no_go2rtc.sh

check-no-trailing-slash-hrefs:
	./scripts/check_no_trailing_slash_hrefs.sh

# Local-only: builds an OCI layout under out/, no registry contact.
check-oci-layout:
	./scripts/publish_site_image.sh
	./scripts/check_oci_layout.sh out/corvette-ui.oci

check-whitespace:
	git diff --check

issue-staleness:
	./scripts/issue_staleness.sh

serve-ui:
	./scripts/serve_ui.sh
