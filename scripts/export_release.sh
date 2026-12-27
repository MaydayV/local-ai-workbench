#!/usr/bin/env bash
set -euo pipefail

# Export HEAD as a single, decoupled orphan commit for public release.
# Local dev history, reflogs, and git config are never copied to the exported repo.
#
# Usage:
#   scripts/export_release.sh <version> [options]
#
# Options:
#   --message <msg>         Commit message (default: "release: <repo-name> <version>")
#   --remote <name-or-url>  Remote to push to (default: "origin")
#   --branch <name>         Target branch name (default: "main")
#   --author-name <name>    Commit author/committer name (or RELEASE_AUTHOR_NAME / git user.name)
#   --author-email <email>  Commit author/committer email (or RELEASE_AUTHOR_EMAIL / git user.email)
#   --tag                   Also create an annotated tag <version>
#   --push                  Force-push with lease to remote (dry-run local export if omitted)
#   --allow-dirty           Skip clean-working-tree check (exports HEAD only)
#   --keep-temp             Keep exported temporary repo for inspection

if [[ $# -lt 1 || "$1" == "-h" || "$1" == "--help" ]]; then
  sed -n '3,22p' "$0" | sed 's/^# \{0,1\}//'
  exit 0
fi

VERSION="$1"
shift

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
REPO_NAME="$(basename "$(git -C "$REPO_ROOT" remote get-url origin 2>/dev/null || echo "local-ai-workbench")" .git)"

MESSAGE="release: ${REPO_NAME} ${VERSION}"
REMOTE="origin"
BRANCH="main"
AUTHOR_NAME="${RELEASE_AUTHOR_NAME:-$(git -C "$REPO_ROOT" config user.name || true)}"
AUTHOR_EMAIL="${RELEASE_AUTHOR_EMAIL:-$(git -C "$REPO_ROOT" config user.email || true)}"
DO_TAG=0
DO_PUSH=0
ALLOW_DIRTY=0
KEEP_TEMP=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --message)
      MESSAGE="${2:?missing value for --message}"; shift 2 ;;
    --remote)
      REMOTE="${2:?missing value for --remote}"; shift 2 ;;
    --branch)
      BRANCH="${2:?missing value for --branch}"; shift 2 ;;
    --author-name)
      AUTHOR_NAME="${2:?missing value for --author-name}"; shift 2 ;;
    --author-email)
      AUTHOR_EMAIL="${2:?missing value for --author-email}"; shift 2 ;;
    --tag)
      DO_TAG=1; shift ;;
    --push)
      DO_PUSH=1; shift ;;
    --allow-dirty)
      ALLOW_DIRTY=1; shift ;;
    --keep-temp)
      KEEP_TEMP=1; shift ;;
    *)
      echo "Unknown option: $1" >&2
      exit 2 ;;
  esac
done

if [[ "$ALLOW_DIRTY" -eq 0 && -n "$(git -C "$REPO_ROOT" status --porcelain)" ]]; then
  echo "Error: working tree is dirty. Commit or stash changes first (or pass --allow-dirty)." >&2
  exit 1
fi

if [[ -z "$AUTHOR_NAME" || -z "$AUTHOR_EMAIL" ]]; then
  echo "Error: author name and email are required (use --author-name/--author-email or RELEASE_AUTHOR_NAME/RELEASE_AUTHOR_EMAIL)." >&2
  exit 1
fi

if [[ "$REMOTE" == *"://"* || "$REMOTE" == git@* ]]; then
  REMOTE_URL="$REMOTE"
else
  REMOTE_URL="$(git -C "$REPO_ROOT" remote get-url "$REMOTE")"
fi

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/export-release.XXXXXX")"
cleanup() {
  if [[ "$KEEP_TEMP" -eq 1 ]]; then
    echo "Kept exported repo at: $TMP_DIR"
  else
    rm -rf "$TMP_DIR"
  fi
}
trap cleanup EXIT

echo "Exporting HEAD ($(git -C "$REPO_ROOT" rev-parse --short HEAD)) -> isolated repo..."
git -C "$REPO_ROOT" archive --format=tar HEAD | tar -xf - -C "$TMP_DIR"

echo "Running hygiene check on exported tree..."
bash "$TMP_DIR/scripts/check_hygiene.sh"

git -C "$TMP_DIR" init -q -b "$BRANCH"
git -C "$TMP_DIR" config user.name "$AUTHOR_NAME"
git -C "$TMP_DIR" config user.email "$AUTHOR_EMAIL"
git -C "$TMP_DIR" add -A

GIT_AUTHOR_NAME="$AUTHOR_NAME" \
GIT_AUTHOR_EMAIL="$AUTHOR_EMAIL" \
GIT_COMMITTER_NAME="$AUTHOR_NAME" \
GIT_COMMITTER_EMAIL="$AUTHOR_EMAIL" \
git -C "$TMP_DIR" commit -q -m "$MESSAGE"

EXPORT_SHA="$(git -C "$TMP_DIR" rev-parse HEAD)"
echo "Created clean orphan commit: ${EXPORT_SHA:0:7} ($AUTHOR_NAME <$AUTHOR_EMAIL>)"

if [[ "$DO_TAG" -eq 1 ]]; then
  GIT_COMMITTER_NAME="$AUTHOR_NAME" \
  GIT_COMMITTER_EMAIL="$AUTHOR_EMAIL" \
  git -C "$TMP_DIR" tag -a "$VERSION" -m "${REPO_NAME} ${VERSION}"
  echo "Created annotated tag: $VERSION"
fi

if [[ "$DO_PUSH" -eq 0 ]]; then
  echo "Dry-run complete (nothing pushed). Re-run with --push to publish to $REMOTE_URL ($BRANCH)."
  exit 0
fi

# Capture exact remote SHAs for strict --force-with-lease protection.
EXPECTED_BRANCH_SHA="$(git -C "$REPO_ROOT" ls-remote --heads "$REMOTE_URL" "refs/heads/${BRANCH}" | awk '{print $1}')"
PUSH_ARGS=(--force-with-lease="refs/heads/${BRANCH}:${EXPECTED_BRANCH_SHA}")
REF_ARGS=("refs/heads/${BRANCH}:refs/heads/${BRANCH}")

if [[ "$DO_TAG" -eq 1 ]]; then
  EXPECTED_TAG_SHA="$(git -C "$REPO_ROOT" ls-remote --tags "$REMOTE_URL" "refs/tags/${VERSION}" | awk '{print $1}')"
  PUSH_ARGS+=(--force-with-lease="refs/tags/${VERSION}:${EXPECTED_TAG_SHA}")
  REF_ARGS+=("refs/tags/${VERSION}:refs/tags/${VERSION}")
fi

TAG_LABEL=""
if [[ "$DO_TAG" -eq 1 ]]; then
  TAG_LABEL=", tag ${VERSION}"
fi
echo "Pushing to ${REMOTE_URL} (${BRANCH}${TAG_LABEL}) with --force-with-lease..."
git -C "$TMP_DIR" remote add target "$REMOTE_URL"
git -C "$TMP_DIR" push "${PUSH_ARGS[@]}" target "${REF_ARGS[@]}"

echo "Published ${VERSION} successfully (${EXPORT_SHA:0:7})."
