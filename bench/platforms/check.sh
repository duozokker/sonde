#!/usr/bin/env bash
# Asks Sonde for everything it should know about large platforms and prints how much came back
# right, as a Markdown table. Needs `sonde` and `jq`; takes about a minute with a daemon.
#
#   sonde serve &
#   SONDE_URL=http://127.0.0.1:7317 bench/platforms/check.sh
#   bench/platforms/check.sh youtube x/comments    # only these
#   PAGES=mine.txt bench/platforms/check.sh        # other pages, same columns
set -euo pipefail
cd "$(dirname "$0")"
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
export out

one() { # platform cell number target expected
    platform=$1 cell=$2 n=$3 target=$4 expect=$5
    if [ "$cell" = search ]; then # site:words+of+the+query[:month]
        IFS=: read -r site words since <<<"$target"
        ask=(search "${words//+/ }" --topic post --include-domain "$site" --max "$n")
        [ -z "$since" ] || ask+=(--time-range "$since")
    else
        site='' ask=(scrape "$target")
        [ "$n" = 0 ] || ask+=(--max-items "$n")
    fi
    start=$(jq -n now)
    answer=$("${SONDE_BIN:-sonde}" "${ask[@]}" --json 2>/dev/null </dev/null || true)
    jq -rn --arg platform "$platform" --arg cell "$cell" --argjson n "$n" --arg site "$site" \
        --arg target "$target" --arg expect "$expect" --argjson start "$start" \
        --rawfile answer <(printf %s "${answer:-null}") -f check.jq >"$out/$BASHPID.tsv"
}
export -f one

rows() { # the lines for "youtube" or "youtube/post"
    awk -v p="${1%%/*}" -v c="${1#"${1%%/*}"}" \
        '!/^#/ && $1 == p && (c == "" || c == "/" $2)' "${PAGES:-pages.txt}"
}
("${SONDE_BIN:-sonde}" status --json || true) | jq -r '"Sonde \(.health.version // "not running") at \(.url)\n"'
wanted=("$@")
[ $# -gt 0 ] || mapfile -t wanted < <(awk '!/^#/ && NF && !seen[$1]++ {print $1}' "${PAGES:-pages.txt}")
for part in "${wanted[@]}"; do
    # At most four questions at once per platform.
    rows "$part" | while read -r platform cell n target expect; do
        printf '%s\0' "$platform" "$cell" "$n" "$target" "$expect"
    done | xargs -0 -r -n 5 -P 4 bash -c 'one "$@"' _ &
done
wait

echo "| Platform | Cell | Right | Median | 95 % within | Route | Often missing |"
echo "|---|---|---|---|---|---|---|"
cat "$out"/*.tsv | jq -Rrs '
    def at($share): sort | .[(length * $share | ceil) - 1] / 100 | round / 10 | "\(.) s";
    split("\n") | map(select(. != "") | split("\t")) | group_by(.[0:2])[]
    | length as $all
    | ([.[] | .[6] | split(",")[]] | group_by(.) | map(select(length > $all / 2)[0])) as $gaps
    | "| \(.[0][0]) | \(.[0][1]) | \(map(select(.[2] == "")) | length) of \($all)"
    + " | \(map(.[3] | tonumber) | at(0.5)) | \(map(.[3] | tonumber) | at(0.95))"
    + " | \(map(.[4]) | unique | join(", ")) | \($gaps | join(", ")) |"'
awk -F'\t' '$3 != "" {print "wrong: " $1 "/" $2 " " $6 " (" $3 ")"}' "$out"/*.tsv | sort >&2
