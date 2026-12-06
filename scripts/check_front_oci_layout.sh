#!/usr/bin/env bash
# Checks a front OCI archive before a human pushes it: the nginx binary and the mime.types
# its prefix expects, the site tree at the ConfigMap's root, the temp dirs, the foreground
# CMD and nonroot user the pod runs, and that no nginx.conf is baked in.
set -euo pipefail

OCI_TAR="${1:?usage: check_front_oci_layout.sh <path-to-oci-tar>}"
if [[ ! -f "$OCI_TAR" ]]; then
  echo "check_front_oci_layout: no such file: $OCI_TAR" >&2
  exit 1
fi

workdir="$(mktemp -d)"
trap 'rm -rf "$workdir"' EXIT
tar -xf "$OCI_TAR" -C "$workdir"

manifest_digest="$(jq -r '.manifests[0].digest' "$workdir/index.json")"
if [[ ! "$manifest_digest" =~ ^sha256:[0-9a-f]{64}$ ]]; then
  echo "check_front_oci_layout: index.json has no usable manifest digest" >&2
  exit 1
fi
manifest_blob="$workdir/blobs/sha256/${manifest_digest#sha256:}"
config_digest="$(jq -r '.config.digest' "$manifest_blob")"
config_blob="$workdir/blobs/sha256/${config_digest#sha256:}"
if [[ ! -f "$config_blob" ]]; then
  echo "check_front_oci_layout: missing config blob: $config_digest" >&2
  exit 1
fi

fail=0
fail_line() {
  printf 'check_front_oci_layout: FAIL %s: %s\n' "$1" "$2" >&2
  fail=1
}

cmd="$(jq -c '.config.Cmd' "$config_blob")"
if [[ "$cmd" != '["nginx","-g","daemon off;"]' ]]; then
  fail_line cmd "got $cmd, want the foreground nginx CMD"
fi
entrypoint="$(jq -c '.config.Entrypoint' "$config_blob")"
if [[ "$entrypoint" != "null" && "$entrypoint" != "[]" ]]; then
  fail_line entrypoint "got $entrypoint, want null or an empty array"
fi
user="$(jq -r '.config.User' "$config_blob")"
case "$user" in
  65532 | 65532:65532) ;;
  *) fail_line user "got '$user', want 65532 or 65532:65532" ;;
esac

mapfile -t layer_digests < <(jq -r '.layers[].digest' "$manifest_blob")
if [[ "${#layer_digests[@]}" -eq 0 ]]; then
  echo "check_front_oci_layout: image manifest has no layers" >&2
  exit 1
fi
merged="$workdir/merged"
mkdir -p "$merged"
for layer_digest in "${layer_digests[@]}"; do
  layer_blob="$workdir/blobs/sha256/${layer_digest#sha256:}"
  if [[ ! -f "$layer_blob" ]]; then
    fail_line layer "missing layer blob: $layer_digest"
    continue
  fi
  tar -xf "$layer_blob" -C "$merged"
done

if [[ ! -x "$merged/usr/sbin/nginx" ]]; then
  fail_line tree "missing or not executable: /usr/sbin/nginx"
fi
if [[ ! -s "$merged/etc/nginx/mime.types" ]]; then
  fail_line tree "missing or empty: /etc/nginx/mime.types"
fi
if [[ ! -s "$merged/usr/share/nginx/html/index.html" ]]; then
  fail_line tree "missing or empty: /usr/share/nginx/html/index.html"
fi
for temp_dir in client proxy fastcgi uwsgi scgi; do
  if [[ ! -d "$merged/var/cache/nginx/${temp_dir}_temp" ]]; then
    fail_line tree "missing temp dir: /var/cache/nginx/${temp_dir}_temp"
  fi
done
if [[ -e "$merged/etc/nginx/nginx.conf" ]]; then
  fail_line tree "nginx.conf is baked in; the config comes from the ConfigMap"
fi

if [[ "$fail" -ne 0 ]]; then
  exit 1
fi

echo "check_front_oci_layout: ok ($OCI_TAR: nginx binary, mime.types, site tree, temp dirs present; foreground CMD as 65532; no baked config)"
