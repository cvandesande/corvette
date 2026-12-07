#!/usr/bin/env bash
# Exercises publish_front_image.sh and check_front_oci_layout.sh with a stub podman:
# the push-confirmation refusals, the nginx -V flag stop, the confirmed
# build-then-push digest record, and layout verdicts on seeded good and broken archives.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SCRIPT_DIR="${PUBLISH_SCRIPTS_DIR:-$ROOT/scripts}"
unset CORVETTE_PUSH_CONFIRM
SCRATCH="$(mktemp -d)"
trap 'rm -r "$SCRATCH"' EXIT
export SCRATCH
mkdir -p "$SCRATCH/bin" "$SCRATCH/repo/scripts" "$SCRATCH/repo/docker"
TODAY="$(date -u +%Y%m%d)"
YESTERDAY="$(date -u -d yesterday +%Y%m%d)"
TAG="docker.io/cvandesande/corvette-front:front-$TODAY"
GOOD_DIGEST="sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"

cat >"$SCRATCH/bin/podman" <<'STUB'
#!/usr/bin/env bash
echo "$*" >>"$SCRATCH/podman.log"
case "${1:-}" in
  build) exit "${STUB_BUILD_RC:-99}" ;;
  run)
    if [ "${STUB_RUN_NO_AUTH:-0}" = 1 ]; then
      echo "nginx version: nginx/1.31.10"
    else
      echo "configure arguments: --with-http_auth_request_module"
    fi ;;
  save)
    [ "${STUB_SAVE_OK:-0}" = 1 ] || exit 99
    out=; prev=
    for a in "$@"; do [ "$prev" = --output ] && out="$a"; prev="$a"; done
    [ -n "$out" ] || exit 97
    if [ -n "${STUB_SAVE_SEED:-}" ]; then cp "$STUB_SAVE_SEED" "$out"; else : >"$out"; fi ;;
  push)
    [ -n "${STUB_PUSH_DIGEST:-}" ] || exit 99
    df=; prev=
    for a in "$@"; do [ "$prev" = --digestfile ] && df="$a"; prev="$a"; done
    [ -n "$df" ] || exit 97
    printf '%s\n' "$STUB_PUSH_DIGEST" >"$df" ;;
  *) exit 99 ;;
esac
STUB
chmod +x "$SCRATCH/bin/podman"
export PATH="$SCRATCH/bin:$PATH"

cp "$SCRIPT_DIR/publish_front_image.sh" "$SCRIPT_DIR/check_front_oci_layout.sh" "$SCRATCH/repo/scripts/"
touch "$SCRATCH/repo/docker/Dockerfile.front"
env -u GIT_INDEX_FILE -u GIT_DIR -u GIT_WORK_TREE git init -q "$SCRATCH/repo"
env -u GIT_INDEX_FILE -u GIT_DIR -u GIT_WORK_TREE git -C "$SCRATCH/repo" \
  -c user.name=test -c user.email=test@example.invalid commit -q --allow-empty -m test
SCRATCH_HEAD="$(git -C "$SCRATCH/repo" rev-parse HEAD)"

make_seed() {
  local tag="$1" cmd="$2" html_mode="${3:-files}" fs="$SCRATCH/fs-$1" d="$SCRATCH/seed-$1" cfg cfgd layd mand
  mkdir -p "$fs/usr/sbin" "$fs/etc/nginx" \
    "$fs/var/cache/nginx/client_temp" "$fs/var/cache/nginx/proxy_temp" \
    "$fs/var/cache/nginx/fastcgi_temp" "$fs/var/cache/nginx/uwsgi_temp" \
    "$fs/var/cache/nginx/scgi_temp" "$d/blobs/sha256"
  if [ "$html_mode" != absent ]; then
    mkdir -p "$fs/usr/share/nginx/html"
  fi
  if [ "$html_mode" = files ]; then
    printf '<html>ok</html>\n' >"$fs/usr/share/nginx/html/index.html"
  fi
  : >"$fs/usr/sbin/nginx"
  chmod +x "$fs/usr/sbin/nginx"
  printf 'text/html html;\n' >"$fs/etc/nginx/mime.types"
  printf '{"imageLayoutVersion":"1.0.0"}' >"$d/oci-layout"
  tar -cf "$SCRATCH/layer-$tag.tar" -C "$fs" .
  layd="sha256:$(sha256sum "$SCRATCH/layer-$tag.tar" | cut -d' ' -f1)"
  cp "$SCRATCH/layer-$tag.tar" "$d/blobs/sha256/${layd#sha256:}"
  cfg="$(jq -cn --argjson cmd "$cmd" '{architecture:"amd64",os:"linux",config:{User:"65532:65532",Entrypoint:null,Cmd:$cmd}}')"
  printf '%s' "$cfg" >"$d/config"
  cfgd="sha256:$(sha256sum "$d/config" | cut -d' ' -f1)"
  mv "$d/config" "$d/blobs/sha256/${cfgd#sha256:}"
  jq -cn --arg c "$cfgd" --arg l "$layd" '{schemaVersion:2,config:{digest:$c},layers:[{digest:$l}]}' >"$d/manifest"
  mand="sha256:$(sha256sum "$d/manifest" | cut -d' ' -f1)"
  mv "$d/manifest" "$d/blobs/sha256/${mand#sha256:}"
  jq -cn --arg m "$mand" '{schemaVersion:2,manifests:[{digest:$m}]}' >"$d/index.json"
  tar -cf "$SCRATCH/seed-$tag.tar" -C "$d" oci-layout index.json blobs
}
make_seed good '["nginx","-g","daemon off;"]'
make_seed bad '["nginx","-t"]'
make_seed empty-dir '["nginx","-g","daemon off;"]' empty
make_seed no-site-dir '["nginx","-g","daemon off;"]' absent

CASE_PATH="$SCRATCH/repo/scripts/publish_front_image.sh"
DIGEST_PATH="$SCRATCH/repo/.agents/issue-10/evidence/corvette-front-digest.txt"
failed=0
rc=0
run_case() {
  local name="$1"
  shift
  rm -f "$SCRATCH/podman.log"
  rc=0
  timeout 30 env -u GIT_INDEX_FILE -u GIT_DIR -u GIT_WORK_TREE "$@" </dev/null \
    >"$SCRATCH/${name}.out" 2>"$SCRATCH/${name}.err" || rc=$?
}
report() {
  if [ -n "$2" ]; then
    failed=1
    echo "FAIL $1: $2"
  else
    echo "ok $1"
  fi
}

name=unknown_argument_is_refused
run_case "$name" "$CASE_PATH" --bogus
problem=""
if [ "$rc" -ne 1 ]; then
  problem="exit $rc, want 1"
elif ! grep -qF 'unknown argument: --bogus' "$SCRATCH/${name}.err"; then
  problem="stderr lacked [unknown argument: --bogus]"
elif [ -s "$SCRATCH/podman.log" ]; then
  problem="podman ran: $(tr '\n' ' ' <"$SCRATCH/podman.log")"
fi
report "$name" "$problem"

name=push_without_confirmation_is_refused
run_case "$name" "$CASE_PATH" --push
problem=""
if [ "$rc" -ne 1 ]; then
  problem="exit $rc, want 1"
elif ! grep -qF 'refusing to push' "$SCRATCH/${name}.err"; then
  problem="stderr lacked [refusing to push]: $(tr '\n' ' ' <"$SCRATCH/${name}.err")"
elif ! grep -qF "CORVETTE_PUSH_CONFIRM=$TAG" "$SCRATCH/${name}.err"; then
  problem="stderr lacked today's exact tag"
elif [ -s "$SCRATCH/podman.log" ]; then
  problem="podman ran: $(tr '\n' ' ' <"$SCRATCH/podman.log")"
fi
report "$name" "$problem"

name=push_with_yesterdays_confirmation_is_refused
run_case "$name" env "CORVETTE_PUSH_CONFIRM=docker.io/cvandesande/corvette-front:front-$YESTERDAY" "$CASE_PATH" --push
problem=""
if [ "$rc" -ne 1 ]; then
  problem="exit $rc, want 1"
elif ! grep -qF 'refusing to push' "$SCRATCH/${name}.err"; then
  problem="stderr lacked [refusing to push]"
elif [ -s "$SCRATCH/podman.log" ]; then
  problem="podman ran: $(tr '\n' ' ' <"$SCRATCH/podman.log")"
fi
report "$name" "$problem"

name=push_with_todays_confirmation_reaches_the_build
run_case "$name" env "CORVETTE_PUSH_CONFIRM=$TAG" "$CASE_PATH" --push
problem=""
log="$SCRATCH/podman.log"
if [ "$rc" -eq 0 ]; then
  problem="exit 0, want non-zero (the stub build exits 99)"
elif [ ! -s "$log" ]; then
  problem="podman.log is empty; no stub call ran"
elif ! head -n 1 "$log" | grep -q '^build '; then
  problem="first log line is not a build: $(tr '\n' ' ' <"$log")"
elif grep -q '^push ' "$log"; then
  problem="push line present: $(tr '\n' ' ' <"$log")"
elif [ -e "$DIGEST_PATH" ]; then
  problem="digest log written after a failed build"
fi
report "$name" "$problem"

name=confirmed_push_builds_then_pushes_and_records_the_digest
run_case "$name" env "CORVETTE_PUSH_CONFIRM=$TAG" STUB_BUILD_RC=0 STUB_SAVE_OK=1 \
  STUB_SAVE_SEED="$SCRATCH/seed-good.tar" STUB_PUSH_DIGEST="$GOOD_DIGEST" "$CASE_PATH" --push
problem=""
log="$SCRATCH/podman.log"
if [ "$rc" -ne 0 ]; then
  problem="exit $rc, want 0; stderr: $(tr '\n' ' ' <"$SCRATCH/${name}.err")"
elif [ ! -f "$log" ] || [ "$(wc -l <"$log")" -ne 4 ]; then
  problem="podman.log does not hold build, run, save, push: [$(tr '\n' ' ' <"$log" 2>/dev/null)]"
elif [ "$(sed -n '1p;2p;3p;4p' "$log" | cut -d' ' -f1 | tr '\n' ' ')" != "build run save push " ]; then
  problem="log order is not build run save push: [$(tr '\n' ' ' <"$log")]"
elif ! sed -n 4p "$log" | grep -qF -- '--digestfile' || ! sed -n 4p "$log" | grep -qF -- "$TAG"; then
  problem="push line lacks --digestfile of today's tag: $(sed -n 4p "$log")"
else
  printf 'tag: %s\ndigest: %s\ncommit: %s\n' "$TAG" "$GOOD_DIGEST" "$SCRATCH_HEAD" >"$SCRATCH/expected-digest.txt"
  if [ ! -f "$DIGEST_PATH" ]; then
    problem="no digest log"
  elif ! cmp -s "$SCRATCH/expected-digest.txt" "$DIGEST_PATH"; then
    problem="digest log differs: [$(tr '\n' ' ' <"$DIGEST_PATH")]"
  fi
fi
report "$name" "$problem"

name=default_mode_builds_saves_and_checks_layout_without_pushing
run_case "$name" STUB_BUILD_RC=0 STUB_SAVE_OK=1 STUB_SAVE_SEED="$SCRATCH/seed-good.tar" "$CASE_PATH"
problem=""
log="$SCRATCH/podman.log"
if [ "$rc" -ne 0 ]; then
  problem="exit $rc, want 0; stderr: $(tr '\n' ' ' <"$SCRATCH/${name}.err")"
elif ! grep -qF 'built local OCI archive at' "$SCRATCH/${name}.out"; then
  problem="stdout lacks the success message: [$(tr '\n' ' ' <"$SCRATCH/${name}.out")]"
elif [ ! -f "$log" ] || [ "$(sed -n '1p;2p;3p' "$log" | cut -d' ' -f1 | tr '\n' ' ')" != "build run save " ]; then
  problem="log is not build run save: [$(tr '\n' ' ' <"$log" 2>/dev/null)]"
elif grep -q '^push ' "$log"; then
  problem="push line present: $(tr '\n' ' ' <"$log")"
fi
report "$name" "$problem"

name=missing_auth_request_flag_stops_before_save
rm -f "$DIGEST_PATH"
run_case "$name" STUB_BUILD_RC=0 STUB_RUN_NO_AUTH=1 "$CASE_PATH"
problem=""
log="$SCRATCH/podman.log"
if [ "$rc" -eq 0 ]; then
  problem="exit 0, want non-zero (the gate must refuse the image)"
elif ! grep -qF -- 'lacks --with-http_auth_request_module' "$SCRATCH/${name}.err"; then
  problem="stderr lacked the gate refusal: $(tr '\n' ' ' <"$SCRATCH/${name}.err")"
elif grep -q '^save ' "$log"; then
  problem="save ran after the failed gate: [$(tr '\n' ' ' <"$log")]"
fi
report "$name" "$problem"

name=layout_check_accepts_the_good_seed
rc=0
timeout 30 env -u GIT_INDEX_FILE -u GIT_DIR -u GIT_WORK_TREE \
  "$SCRATCH/repo/scripts/check_front_oci_layout.sh" "$SCRATCH/seed-good.tar" \
  >"$SCRATCH/${name}.out" 2>&1 || rc=$?
if [ "$rc" -ne 0 ]; then
  problem="exit $rc, want 0: [$(tr '\n' ' ' <"$SCRATCH/${name}.out")]"
else
  problem=""
fi
report "$name" "$problem"

name=layout_check_rejects_the_wrong_cmd_seed
rc=0
timeout 30 env -u GIT_INDEX_FILE -u GIT_DIR -u GIT_WORK_TREE \
  "$SCRATCH/repo/scripts/check_front_oci_layout.sh" "$SCRATCH/seed-bad.tar" \
  >"$SCRATCH/${name}.out" 2>&1 || rc=$?
problem=""
if [ "$rc" -eq 0 ]; then
  problem="exit 0, want non-zero (the seed config carries the wrong CMD)"
elif ! grep -qF 'FAIL cmd' "$SCRATCH/${name}.out"; then
  problem="output lacks the cmd failure line: [$(tr '\n' ' ' <"$SCRATCH/${name}.out")]"
fi
report "$name" "$problem"

name=layout_check_accepts_the_empty_site_dir
rc=0
timeout 30 env -u GIT_INDEX_FILE -u GIT_DIR -u GIT_WORK_TREE \
  "$SCRATCH/repo/scripts/check_front_oci_layout.sh" "$SCRATCH/seed-empty-dir.tar" \
  >"$SCRATCH/${name}.out" 2>&1 || rc=$?
problem=""
if [ "$rc" -ne 0 ]; then
  problem="exit $rc, want 0 (an empty site mount dir is the shipped shape): [$(tr '\n' ' ' <"$SCRATCH/${name}.out")]"
fi
report "$name" "$problem"

name=layout_check_rejects_the_missing_site_dir
rc=0
timeout 30 env -u GIT_INDEX_FILE -u GIT_DIR -u GIT_WORK_TREE \
  "$SCRATCH/repo/scripts/check_front_oci_layout.sh" "$SCRATCH/seed-no-site-dir.tar" \
  >"$SCRATCH/${name}.out" 2>&1 || rc=$?
problem=""
if [ "$rc" -eq 0 ]; then
  problem="exit 0, want non-zero (no site mount dir exists where the volume lands)"
elif ! grep -qF 'missing directory: /usr/share/nginx/html' "$SCRATCH/${name}.out"; then
  problem="output lacks the missing-directory failure line: [$(tr '\n' ' ' <"$SCRATCH/${name}.out")]"
fi
report "$name" "$problem"

if [ "$failed" -ne 0 ]; then
  exit 1
fi
