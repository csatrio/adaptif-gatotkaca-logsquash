#!/usr/bin/env bash
# Releases the version in Cargo.toml: checks, tags v<version>, pushes the branch and the tag, publishes to crates.io.
#
#   scripts/release.sh --dry-run   every check and `cargo publish --dry-run`; changes nothing
#   scripts/release.sh             the release
#
# It refuses to run unless: the branch is the default branch, the working tree is clean, the changelog has an entry
# for the version, and the tag does not exist yet. The order is tag, push, publish: a published version cannot be
# taken back, so it comes last, from a commit that is tagged and on the remote. A step that fails stops the script;
# what was done before it stays (run again after fixing: steps already done are skipped).
set -euo pipefail

cd "$(dirname "$0")/.."

dry_run=false
case "${1:-}" in
    "") ;;
    --dry-run) dry_run=true ;;
    *)
        echo "usage: scripts/release.sh [--dry-run]" >&2
        exit 2
        ;;
esac

default_branch=master
remote=origin

version=$(cargo metadata --no-deps --format-version 1 --manifest-path Cargo.toml | jq -r '.packages[] | select(.name == "adaptif-gatotkaca-logsquash") | .version')
name=$(cargo metadata --no-deps --format-version 1 --manifest-path Cargo.toml | jq -r '.packages[] | select(.name == "adaptif-gatotkaca-logsquash") | .name')
tag="v$version"

fail() {
    echo "release: $1" >&2
    exit 1
}

branch=$(git rev-parse --abbrev-ref HEAD)
[[ "$branch" == "$default_branch" ]] || fail "on branch $branch: a release is made from $default_branch."
[[ -z "$(git status --porcelain)" ]] || fail "the working tree is not clean: commit or remove the changes first."
grep -q "^## \[$version\]" CHANGELOG.md || fail "CHANGELOG.md has no entry for $version."

head_commit=$(git rev-parse HEAD)
tagged=false
if git rev-parse -q --verify "refs/tags/$tag" >/dev/null; then
    [[ "$(git rev-parse "$tag^{commit}")" == "$head_commit" ]] || fail "tag $tag exists on another commit."
    tagged=true
fi

echo "release: $name $version from $branch at ${head_commit:0:7}"
just verify
cargo package -p adaptif-gatotkaca-logsquash --list >/dev/null
cargo publish -p adaptif-gatotkaca-logsquash --dry-run

if $dry_run; then
    echo "release: dry run passed. Nothing was tagged, pushed or published."
    exit 0
fi

if $tagged; then
    echo "release: tag $tag is already on this commit."
else
    git tag -a "$tag" -m "$name $version"
fi
git push "$remote" "$default_branch"
git push "$remote" "$tag"
cargo publish -p adaptif-gatotkaca-logsquash
echo "release: $name $version is tagged ($tag), pushed to $remote and published."
