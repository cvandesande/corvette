#!/usr/bin/env bash
# Builds the merged Corvette image with podman, saves it as a local OCI archive and checks its layout.
# With --push it publishes only on the exact-tag confirmation, after the layout check passes.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
DOCKERFILE="$REPO/docker/Dockerfile.corvette"
OCI_DEST="$REPO/out/corvette.oci"
IMAGE_REPOSITORY="docker.io/cvandesande/corvette"
tag_suffix="${CORVETTE_IMAGE_TAG_SUFFIX:-}"
if [[ ! "$tag_suffix" =~ ^[a-z0-9]{0,8}$ ]]; then
  echo "publish_corvette_image: invalid CORVETTE_IMAGE_TAG_SUFFIX: $tag_suffix (allowed: up to 8 lowercase letters or digits)" >&2
  exit 2
fi
TAG="$IMAGE_REPOSITORY:$(date -u +%Y%m%d)$tag_suffix"
DIGEST_LOG="$REPO/.agents/issue-1/evidence/corvette-digest.txt"

push_requested=0
case "${1:-}" in
  "") ;;
  --push) push_requested=1 ;;
  *)
    echo "publish_corvette_image: unknown argument: $1 (usage: publish_corvette_image.sh [--push])" >&2
    exit 1
    ;;
esac

cd "$REPO"

if [[ ! -d target/site-publish ]]; then
  echo "publish_corvette_image: no site bundle at target/site-publish -- stage it first with scripts/build_site.sh" >&2
  exit 1
fi
if ! ./scripts/check_site_shape.sh target/site-publish; then
  echo "publish_corvette_image: target/site-publish failed scripts/check_site_shape.sh" >&2
  exit 1
fi
BUILD_COMMIT="$(git -C "$REPO" rev-parse --short=12 HEAD)"

if [[ "$push_requested" -eq 0 ]]; then
  podman build --file "$DOCKERFILE" --tag "$TAG" --build-arg CORVETTE_BUILD_COMMIT="$BUILD_COMMIT" "$REPO"
  mkdir -p "$(dirname "$OCI_DEST")"
  podman save --format oci-archive --output "$OCI_DEST" "$TAG"
  ./scripts/check_corvette_oci_layout.sh "$OCI_DEST"
  echo "publish_corvette_image: built local OCI archive at $OCI_DEST (tag $TAG, not pushed)"
  exit 0
fi

echo "publish_corvette_image: push mode requested for $TAG" >&2
echo "publish_corvette_image: command that would run: podman build --file $DOCKERFILE --tag $TAG --build-arg CORVETTE_BUILD_COMMIT=$BUILD_COMMIT $REPO" >&2
echo "publish_corvette_image: command that would run: podman save --format oci-archive --output $OCI_DEST $TAG" >&2
echo "publish_corvette_image: command that would run: ./scripts/check_corvette_oci_layout.sh $OCI_DEST" >&2
echo "publish_corvette_image: command that would run: podman push --digestfile <tempfile> $TAG" >&2

confirm="${CORVETTE_PUSH_CONFIRM:-}"
if [[ "$confirm" != "$TAG" ]]; then
  echo "publish_corvette_image: refusing to push -- set CORVETTE_PUSH_CONFIRM=$TAG to authorize this exact tag" >&2
  exit 1
fi

podman build --file "$DOCKERFILE" --tag "$TAG" --build-arg CORVETTE_BUILD_COMMIT="$BUILD_COMMIT" "$REPO"
mkdir -p "$(dirname "$OCI_DEST")"
podman save --format oci-archive --output "$OCI_DEST" "$TAG"
./scripts/check_corvette_oci_layout.sh "$OCI_DEST"

digestfile="$(mktemp)"
trap 'rm -f "$digestfile"' EXIT
podman push --digestfile "$digestfile" "$TAG"
digest="$(tr -d '[:space:]' <"$digestfile")"
if [[ ! "$digest" =~ ^sha256:[0-9a-f]{64}$ ]]; then
  echo "publish_corvette_image: pushed but podman wrote no usable digest: $digest" >&2
  exit 1
fi

commit="$(git -C "$REPO" rev-parse HEAD)"
mkdir -p "$(dirname "$DIGEST_LOG")"
if [[ -f "$DIGEST_LOG" ]]; then
  previous_digest="$(sed -n 's/^digest: //p' "$DIGEST_LOG" | tail -n 1)"
  if [[ -n "$previous_digest" ]]; then
    echo "publish_corvette_image: previous push digest: $previous_digest"
  fi
fi
{
  echo "tag: $TAG"
  echo "digest: $digest"
  echo "commit: $commit"
} >>"$DIGEST_LOG"

echo "publish_corvette_image: pushed $TAG@$digest, recorded at $DIGEST_LOG"
