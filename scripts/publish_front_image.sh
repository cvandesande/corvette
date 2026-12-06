#!/usr/bin/env bash
# Builds the front image with podman, refuses it unless the built nginx reports
# --with-http_auth_request_module, saves it as a local OCI archive and checks its layout.
# With --push it publishes only when CORVETTE_PUSH_CONFIRM equals this run's exact dated tag.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
DOCKERFILE="$REPO/docker/Dockerfile.front"
OCI_DEST="$REPO/out/corvette-front.oci"
IMAGE_REPOSITORY="docker.io/cvandesande/corvette-front"
TAG="$IMAGE_REPOSITORY:front-$(date -u +%Y%m%d)"
DIGEST_LOG="$REPO/.agents/issue-10/evidence/corvette-front-digest.txt"

push_requested=0
case "${1:-}" in
  "") ;;
  --push) push_requested=1 ;;
  *)
    echo "publish_front_image: unknown argument: $1 (usage: publish_front_image.sh [--push])" >&2
    exit 1
    ;;
esac

cd "$REPO"
./scripts/build_site.sh
./scripts/check_site_shape.sh target/site-publish

if [[ "$push_requested" -eq 0 ]]; then
  podman build --file "$DOCKERFILE" --tag "$TAG" "$REPO"
  if ! podman run --rm --entrypoint nginx "$TAG" -V 2>&1 | grep -q -- '--with-http_auth_request_module'; then
    echo "publish_front_image: the built image's nginx -V lacks --with-http_auth_request_module" >&2
    exit 1
  fi
  mkdir -p "$(dirname "$OCI_DEST")"
  podman save --format oci-archive --output "$OCI_DEST" "$TAG"
  ./scripts/check_front_oci_layout.sh "$OCI_DEST"
  echo "publish_front_image: built local OCI archive at $OCI_DEST (tag $TAG, not pushed)"
  exit 0
fi

echo "publish_front_image: push mode requested for $TAG" >&2
echo "publish_front_image: command that would run: podman build --file $DOCKERFILE --tag $TAG $REPO" >&2
echo "publish_front_image: command that would run: podman run --rm --entrypoint nginx $TAG -V" >&2
echo "publish_front_image: command that would run: podman save --format oci-archive --output $OCI_DEST $TAG" >&2
echo "publish_front_image: command that would run: ./scripts/check_front_oci_layout.sh $OCI_DEST" >&2
echo "publish_front_image: command that would run: podman push --digestfile <tempfile> $TAG" >&2

confirm="${CORVETTE_PUSH_CONFIRM:-}"
if [[ "$confirm" != "$TAG" ]]; then
  echo "publish_front_image: refusing to push -- set CORVETTE_PUSH_CONFIRM=$TAG to authorize this exact tag" >&2
  exit 1
fi

podman build --file "$DOCKERFILE" --tag "$TAG" "$REPO"
if ! podman run --rm --entrypoint nginx "$TAG" -V 2>&1 | grep -q -- '--with-http_auth_request_module'; then
  echo "publish_front_image: the built image's nginx -V lacks --with-http_auth_request_module" >&2
  exit 1
fi
mkdir -p "$(dirname "$OCI_DEST")"
podman save --format oci-archive --output "$OCI_DEST" "$TAG"
./scripts/check_front_oci_layout.sh "$OCI_DEST"

digestfile="$(mktemp)"
trap 'rm -f "$digestfile"' EXIT
podman push --digestfile "$digestfile" "$TAG"
digest="$(tr -d '[:space:]' <"$digestfile")"
if [[ ! "$digest" =~ ^sha256:[0-9a-f]{64}$ ]]; then
  echo "publish_front_image: pushed but podman wrote no usable digest: $digest" >&2
  exit 1
fi

commit="$(git -C "$REPO" rev-parse HEAD)"
mkdir -p "$(dirname "$DIGEST_LOG")"
{
  echo "tag: $TAG"
  echo "digest: $digest"
  echo "commit: $commit"
} >>"$DIGEST_LOG"

echo "publish_front_image: pushed $TAG@$digest, recorded at $DIGEST_LOG"
