#!/usr/bin/env sh
# Cut a Gateway stable release: verify human-written release notes exist, bump
# Cargo.toml + Cargo.lock on a release branch, merge the pull request into
# `main`, and manually dispatch `.github/workflows/release.yml` on `main`.
#
#   ./release.sh patch                      0.14.2 -> 0.14.3
#   ./release.sh minor                      0.14.2 -> 0.15.0
#   ./release.sh major                      0.14.2 -> 1.0.0
#   ./release.sh 0.14.3                     set an explicit version
#   ./release.sh --dispatch [product]       dispatch release.yml (gateway|desktop|both) on main
#
# Stable releases are published exclusively via manual `workflow_dispatch` on
# `main`: CI verifies and builds every platform target first, then creates the
# Git tag, GitHub Release, and Cloudflare R2 mirror atomically once all targets
# succeed.
set -eu

die() { printf '\033[1;31mError:\033[0m %s\n' "$1" >&2; exit 1; }
info() { printf '\033[1;36m==>\033[0m %s\n' "$1"; }

command -v gh >/dev/null 2>&1 || die "the GitHub CLI (gh) is required; see https://cli.github.com"
[ "$(git rev-parse --abbrev-ref HEAD)" = "main" ] || die "release from main only."
[ -z "$(git status --porcelain)" ] || die "working tree is not clean; commit or stash first."

if [ "${1:-}" = "--dispatch" ] || [ "${1:-}" = "--tag" ]; then
  product="${2:-gateway}"
  case "$product" in
    gateway|desktop|both) ;;
    *) die "usage: release.sh --dispatch [gateway|desktop|both]" ;;
  esac
  git fetch origin main --quiet
  git merge --ff-only origin/main >/dev/null 2>&1 || die "local main is not origin/main; pull first."
  info "Dispatching release.yml (product=$product) on main ($(git rev-parse --short HEAD))"
  gh workflow run release.yml --ref main -f "product=$product"
  printf '\033[1;32mDispatched release.yml (product=%s).\033[0m Track progress at: https://github.com/osuki-dev/muqun-desktop/actions\n' "$product"
  exit 0
fi

git fetch origin main --quiet
[ "$(git rev-parse HEAD)" = "$(git rev-parse origin/main)" ] || die "main is not in sync with origin/main; pull first."

current="$(grep -m1 '^version' Cargo.toml | sed 's/[^"]*"\([^"]*\)".*/\1/')"
maj="${current%%.*}"
rest="${current#*.}"
min="${rest%%.*}"
pat="${rest#*.}"

case "${1:-}" in
  major) next="$((maj + 1)).0.0" ;;
  minor) next="$maj.$((min + 1)).0" ;;
  patch) next="$maj.$min.$((pat + 1))" ;;
  [0-9]*.[0-9]*.[0-9]*) next="$1" ;;
  *) die "usage: release.sh patch|minor|major|X.Y.Z|--dispatch [gateway|desktop|both] (current: $current)" ;;
esac

tag="v$next"
notes="release-notes/$tag.md"
branch="release/$tag"
[ -s "$notes" ] || die "write human-written $notes before cutting $tag."
git rev-parse "$tag" >/dev/null 2>&1 && die "tag $tag already exists."
git ls-remote --exit-code --tags origin "refs/tags/$tag" >/dev/null 2>&1 && die "tag $tag already exists on the remote."

info "Priming the registry cache from Cargo.lock"
cargo fetch --locked >/dev/null

info "Bumping $current -> $next on $branch"
git checkout -q -b "$branch"
sed -i.bak "s/^version = \"$current\"/version = \"$next\"/" Cargo.toml
rm -f Cargo.toml.bak

info "Rebuilding so Cargo.lock and tests reflect the new version"
cargo build --release --offline >/dev/null
cargo test --offline >/dev/null

git add Cargo.toml Cargo.lock "$notes"
git commit -q -m "release: $tag"
git push -q -u origin "$branch"

info "Opening the pull request"
gh pr create --base main --head "$branch" \
  --title "release: $tag" \
  --body "The version bump and release notes for \`$tag\`. Once merged into \`main\`, \`release.yml\` is dispatched manually to build and publish all platform targets." \
  >/dev/null

info "Merging it"
if ! gh pr merge "$branch" --squash --delete-branch >/dev/null 2>&1; then
  git checkout -q main
  die "the pull request could not be merged automatically -- merge https://github.com/osuki-dev/muqun-desktop/pulls yourself, then run:  ./release.sh --dispatch gateway"
fi

git checkout -q main
git fetch origin main --quiet
git merge --ff-only origin/main >/dev/null 2>&1 \
  || die "main moved underneath this release; reconcile it, then run: ./release.sh --dispatch gateway"

info "Dispatching release.yml (product=gateway) on $(git rev-parse --short HEAD)"
gh workflow run release.yml --ref main -f product=gateway

printf '\033[1;32mDispatched %s release.\033[0m CI is now building and publishing the binaries: https://github.com/osuki-dev/muqun-desktop/actions\n' "$tag"
