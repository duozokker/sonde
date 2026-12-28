#!/usr/bin/env bash
# Reads public pages of large platforms and prints how many came back right, as a Markdown
# table. Needs `sonde` and `jq`. Name platforms to check only those: ./check.sh youtube x
#
#   sonde serve &
#   SONDE_URL=http://127.0.0.1:7317 bench/platforms/check.sh
set -euo pipefail
cd "$(dirname "$0")"
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT

check() { # one platform, page by page
    grep -E "^$1 " pages.txt | while read -r platform page url expect; do
        answer=$("${SONDE_BIN:-sonde}" scrape "$url" --json 2>/dev/null </dev/null || true)
        jq -r '[.elapsed_ms // 0, .page.metadata.source // "page",
            (if .rendered then "browser" else "http" end), .challenge.kind // "failed"] | @tsv' \
            <<<"${answer:-{\}}" | {
            IFS=$'\t' read -r ms reader route wall
            markdown=$(jq -r '.page.markdown // ""' <<<"${answer:-{\}}")
            right=0
            grep -Eqi -- "$expect" <<<"$markdown" && right=1
            printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
                "$platform" "$page" "$right" "$ms" "$reader" "$route" "$wall"
            [ $right = 1 ] || echo "wrong: $url ($wall)" >&2
        }
    done >"$out/$1"
}

platforms=("$@")
[ $# -gt 0 ] || mapfile -t platforms < <(grep -v '^#' pages.txt | cut -d' ' -f1 | uniq)
for platform in "${platforms[@]}"; do check "$platform" & done
wait

echo "| Platform | Page | Right | Median | Reader | Route |"
echo "|---|---|---|---|---|---|"
for platform in "${platforms[@]}"; do cat "$out/$platform"; done | jq -Rrs '
    split("\n") | map(select(. != "") | split("\t")) | group_by(.[0:2]) | sort_by(.[0][0])[]
    | "| \(.[0][0]) | \(.[0][1]) | \(map(select(.[2] == "1")) | length) of \(length)"
    + " | \(map(.[3] | tonumber) | sort | .[length / 2 | floor] / 100 | round / 10) s"
    + " | \(map(.[4]) | unique | join(", ")) | \(map(.[5]) | unique | join(", ")) |"'
