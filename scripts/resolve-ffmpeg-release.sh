#!/usr/bin/env bash
set -euo pipefail

refs=$(git ls-remote --tags https://github.com/FFmpeg/FFmpeg.git 'refs/tags/n9*')
tag=$(awk '
    $2 ~ /^refs\/tags\/n9\.[0-9]+(\.[0-9]+)?$/ {
        sub(/^refs\/tags\//, "", $2)
        print $2
    }
' <<< "$refs" | sort -V | tail -n 1)
if [[ -z $tag ]]; then
    echo 'No stable FFmpeg n9 release tag found.' >&2
    exit 1
fi

commit=$(awk -v ref="refs/tags/$tag" '
    $2 == ref { tag_commit = $1 }
    $2 == ref "^{}" { peeled_commit = $1 }
    END { print peeled_commit ? peeled_commit : tag_commit }
' <<< "$refs")
if [[ ! $commit =~ ^[0-9a-f]{40}$ ]]; then
    echo "Cannot resolve FFmpeg $tag to a Git commit." >&2
    exit 1
fi
printf '%s %s\n' "$tag" "$commit"
