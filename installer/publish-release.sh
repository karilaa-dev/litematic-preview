#!/usr/bin/env bash
set -euo pipefail
cd "$1"
export GH_REPO="$GITHUB_REPOSITORY"

suffix=${LITEMATIC_NIGHTLY_DATE:+-$LITEMATIC_NIGHTLY_DATE}
# The workflow names the downloads: versioned for tags, dated for nightlies.
downloads=(
    "${MSI_ASSET:?MSI_ASSET is required}"
    "${ZIP_ASSET:?ZIP_ASSET is required}"
)
if [[ "$GITHUB_REF" != refs/heads/main ]]; then
    sha256sum "${downloads[@]}" > SHA256SUMS.txt
    flags=()
    if [[ "$LITEMATIC_BUILD_CHANNEL" == prerelease ]]; then
        flags+=(--prerelease --latest=false)
    fi
    printf '<!-- litematic-preview-build-run: %s -->\n' "$GITHUB_RUN_NUMBER" > "$RUNNER_TEMP/build-id.md"
    gh release create "$GITHUB_REF_NAME" --verify-tag --generate-notes --notes-file "$RUNNER_TEMP/build-id.md" \
        "${flags[@]}" "${downloads[@]}" SHA256SUMS.txt
    exit
fi

# A slower or retried run must not move the nightly back to an older commit.
repo="repos/$GITHUB_REPOSITORY"
tag_sha=$(gh api "$repo/git/matching-refs/tags/nightly" --jq '.[] | select(.ref == "refs/tags/nightly") | .object.sha')
if [[ -n "$tag_sha" && "$tag_sha" != "$GITHUB_SHA" ]]; then
    relation=$(gh api "$repo/compare/$tag_sha...$GITHUB_SHA" --jq .status)
    if [[ "$relation" == behind ]]; then
        echo "A newer commit is already published."
        exit 0
    fi
    if [[ "$relation" == diverged ]]; then
        # After a force-push, publish only commits still on main.
        relation=$(gh api "$repo/compare/$GITHUB_SHA...main" --jq .status)
        [[ "$relation" == ahead || "$relation" == identical ]] || exit 0
    fi
fi

# The workflow serializes publication, but same-commit runs can finish out of order.
# Listing also finds an incomplete draft so a failed first publication can be retried.
previous_title=$(gh api --paginate "$repo/releases" --jq '.[] | select(.tag_name == "nightly") | .name')
if [[ $previous_title =~ ^Nightly\ ([0-9]+)\.([0-9]+)\  ]]; then
    if (( BASH_REMATCH[1] > GITHUB_RUN_NUMBER || (BASH_REMATCH[1] == GITHUB_RUN_NUMBER && BASH_REMATCH[2] > GITHUB_RUN_ATTEMPT) )); then
        echo "A newer nightly build is already published."
        exit 0
    fi
fi

# Stage a distinct set so the previous links keep working throughout the upload.
build="-nightly-${GITHUB_RUN_NUMBER}.${GITHUB_RUN_ATTEMPT}"
title="Nightly ${GITHUB_RUN_NUMBER}.${GITHUB_RUN_ATTEMPT} · ${LITEMATIC_NIGHTLY_DATE:?nightly date is required}"
assets=()
notes="$RUNNER_TEMP/nightly-notes.md"
base_url="$GITHUB_SERVER_URL/$GITHUB_REPOSITORY"
printf 'Built from [`%s`](%s/commit/%s).\n\n' "${GITHUB_SHA:0:12}" "$base_url" "$GITHUB_SHA" > "$notes"
for file in "${downloads[@]}"; do
    filename=${file/"$suffix"/"$build$suffix"}
    mv -- "$file" "$filename"
    assets+=("$filename")
done
checksum="litematic-preview-SHA256SUMS${build}${suffix}.txt"
sha256sum "${assets[@]}" > "$checksum"
assets+=("$checksum")
for file in "${assets[@]}"; do
    printf -- '- [%s](%s/releases/download/nightly/%s)\n' "$file" "$base_url" "$file" >> "$notes"
done

if [[ -z "$previous_title" ]]; then
    gh release create nightly --draft --prerelease --latest=false --title "$title" --target "$GITHUB_SHA" --notes-file "$notes"
fi
gh release upload nightly "${assets[@]}" --clobber
gh release edit nightly --draft=false --prerelease --latest=false --target "$GITHUB_SHA" --title "$title" --notes-file "$notes"
if [[ -n "$tag_sha" && "$tag_sha" != "$GITHUB_SHA" ]]; then
    gh api --method PATCH "$repo/git/refs/tags/nightly" -f sha="$GITHUB_SHA" -F force=true --silent
fi

# Retire previous nightly files and checksums after the new set is linked.
old_names=$(gh release view nightly --json assets --jq '.assets[].name')
date_pattern='[0-9]{4}-[0-9]{2}-[0-9]{2}'
while IFS= read -r name; do
    [[ -n "$name" ]] || continue
    [[ " ${assets[*]} " != *" $name "* ]] || continue
    for file in "${downloads[@]}" "litematic-preview-SHA256SUMS${suffix}.txt"; do
        stem=${file%"$suffix"*}
        ext=${file#*"$suffix"}
        ext=${ext/./\\.}
        current="^$stem-nightly-[0-9]+\.[0-9]+-$date_pattern$ext$"
        if [[ $name =~ $current ]]; then
            gh release delete-asset nightly "$name" --yes
            break
        fi
    done
done <<< "$old_names"
