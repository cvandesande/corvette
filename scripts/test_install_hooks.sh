#!/usr/bin/env bash
set -euo pipefail
unset GIT_INDEX_FILE GIT_DIR GIT_WORK_TREE
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
INSTALLER="$SCRIPT_DIR/install_hooks.sh"
SCRATCH="$(mktemp -d)"
trap 'rm -r "$SCRATCH"' EXIT

REPO="$SCRATCH/repo"
git init -q "$REPO"
HOOK="$REPO/.git/hooks/pre-commit"

failed=0
expect_rc() {
	if [ "$2" -eq "$3" ]; then echo "ok $1"; else failed=1; echo "FAIL $1: exit $2, want $3"; fi
}
expect_hook_contains() {
	if grep -qF -- "$2" "$HOOK"; then echo "ok $1"; else failed=1; echo "FAIL $1: hook lacks: $2"; fi
}
expect_hook_is() {
	if cmp -s "$2" "$HOOK"; then echo "ok $1"; else failed=1; echo "FAIL $1: hook is not $2"; fi
}

run_installer() {
	( cd "$REPO" && GIT_DIR="$REPO/.git" bash "$INSTALLER" "$@" ) \
		> "$SCRATCH/out" 2> "$SCRATCH/err"
}

OLD="$SCRATCH/old_hook"
cat > "$OLD" <<'HOOK'
#!/usr/bin/env bash
set -eu
cd "$(git rev-parse --show-toplevel)" || exit 1
make check-standards
staged="$(git diff --cached --name-only)"
if grep -qE '(\.rs|Cargo\.(toml|lock))$' <<<"$staged"; then
	if command -v cargo >/dev/null 2>&1; then
		make check-rust
	else
		nix develop --no-write-lock-file "$(git rev-parse --show-toplevel)" --command make check-rust
	fi
fi
HOOK

rc=0; run_installer || rc=$?
expect_rc fresh_install_exit_zero "$rc" 0
expect_hook_contains fresh_install_runs_audit "make check-audit"
expect_hook_contains fresh_install_runs_standards "make check-standards"
if [ -x "$REPO/.git/hooks/commit-msg" ]; then
	echo "ok fresh_install_commit_msg_executable"
else
	failed=1; echo "FAIL fresh_install_commit_msg_executable"
fi

rc=0; run_installer || rc=$?
expect_rc rerun_identical_exit_zero "$rc" 0

cp "$OLD" "$HOOK"
rc=0; run_installer || rc=$?
expect_rc previous_text_refused_without_update "$rc" 1
expect_hook_is previous_text_left_in_place "$OLD"

rc=0; run_installer --update || rc=$?
expect_rc previous_text_updated_with_flag "$rc" 0
expect_hook_contains update_writes_audit_line "make check-audit"

FOREIGN="$SCRATCH/foreign_hook"
printf '#!/bin/sh\necho foreign\n' > "$FOREIGN"
cp "$FOREIGN" "$HOOK"
rc=0; run_installer --update || rc=$?
expect_rc foreign_hook_refused_with_update "$rc" 1
expect_hook_is foreign_hook_left_in_place "$FOREIGN"

rc=0; run_installer --frobnicate || rc=$?
expect_rc unknown_flag_refused "$rc" 2

exit "$failed"
