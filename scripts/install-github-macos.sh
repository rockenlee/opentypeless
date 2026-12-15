#!/usr/bin/env bash
# Download one known, successful macOS build from the project's Actions runs.
# Usage: ./scripts/install-github-macos.sh RUN_ID EXPECTED_COMMIT
set -euo pipefail
cd "$(dirname "$0")/.."
repo="rockenlee/opentypeless"
[[ $# == 2 && "$1" =~ ^[0-9]+$ && "$2" =~ ^[a-f0-9]{40}$ ]] || {
  echo "Usage: $0 RUN_ID EXPECTED_COMMIT" >&2
  exit 1
}
run="$1"
commit="$2"
metadata="$(gh api "repos/$repo/actions/runs/$run" --jq '[.head_sha,.conclusion,.path,.head_branch,.event,.head_repository.full_name] | @tsv')"
IFS=$'\t' read -r actual result workflow branch event source <<< "$metadata"
if [[ "$actual" != "$commit" || "$result" != success ||
      "$workflow" != .github/workflows/macos-arm64.yml ||
      "$branch" != build/macos-arm64-* || "$event" != push || "$source" != "$repo" ]]; then
  echo 'Unexpected source or unsuccessful workflow. Installation stopped.' >&2
  exit 1
fi
mkdir -p src-tauri/target
dest="$(mktemp -d "$PWD/src-tauri/target/github-download.XXXXXX")"
gh run download "$run" --repo "$repo" --name OpenTypeless-macOS-arm64 --dir "$dest"
[[ "$(cat "$dest/commit.txt")" == "$commit" ]] || { echo "Artifact commit mismatch" >&2; exit 1; }
read -r sha filename < "$dest/SHA256SUMS"
[[ "$filename" == OpenTypeless-macOS-arm64.zip ]] || { echo "Unexpected package name" >&2; exit 1; }
echo "Downloaded $dest/$filename"
exec ./scripts/build-install.sh --from-zip "$dest/$filename" "$sha"
