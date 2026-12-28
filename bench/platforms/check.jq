# One answer of Sonde against what the page is known to hold. Prints a line of
# platform, cell, what is wrong, milliseconds, route, target, missing fields.
def known: [.title, .text, (.fields // {} | to_entries[] | "\(.key): \(.value)")] | join("\n");
def share($all): "\(length) of \($all | length)";
# What the answer should hold beside its text, by cell.
def wanted: {
    profile: (if $platform == "maps" or $platform == "trustpilot" then ["rating", "reviews"]
        else ["followers", "posts"] end),
    posts: ["likes", "comments"],
    post: ["author", "likes", "comments"],
    comments: ["author", "likes"],
    search: ["author", "likes"],
    transcript: ["duration_s"],
    reviews: ["author"]
}[$cell] // [];

($answer | try fromjson catch {}) as $a
| (if $cell == "search" then [$a.results[]? | .text = .snippet] else $a.page.records // [] end) as $all
| (["posts", "comments", "reviews", "search"] | index($cell) != null) as $is_list
| (if $cell == "search" then $all elif $is_list then $all[1:] else $all[:1] end) as $got
| ($got | map(.published_date | select(.))) as $times
| [
    if $expect[:1] == "!" then # `!login_required`: the honest answer is a refusal
        (if $a.status == 404 then "not_found"
            else $a.challenge.kind // $a.error.code // "nothing" end) as $why
        | select($why | test($expect[1:]) | not) | "said \($why)"
    else
        (select($all == [] and ($a.page.markdown // "") == "")
            | $a.challenge.kind // $a.error.code // $a.engines_failed[0].error.message // "no answer"),
        (($got | map(known) | join("\n")) as $text
            | if $all == [] then $a.page.markdown // "" else $text end
            | select($text != "" or ($is_list | not))
            | select(test($expect; "i") | not) | "not what the page says"),
        (select($is_list and ($got | length) < $n) | "\($got | length) of \($n)"),
        (select($is_list) | $got | map(select((.text // "") == "" and (.title // "") == ""
            and (.fields.media // []) == [] and .fields.rating == null))
            | select(. != []) | "empty: \(share($got))"),
        (select($cell != "profile" and $cell != "page" and $cell != "transcript" and $all != [])
            | $got | map(select(.published_date // "" | contains("T") | not))
            | select(. != []) | "no exact time: \(share($got))"),
        (select($cell == "posts" or ($cell == "reviews" and ($target | contains("sort=") | not)))
            | select($times != ($times | sort | reverse)) | "not newest first"),
        (select($cell == "reviews") | $got | map(select(.fields.rating == null))
            | select(. != []) | "no rating: \(share($got))"),
        (select($cell == "transcript" and ($got[0].fields.transcript // null) == null) | "no transcript"),
        (select($cell == "search") | $got | map(select(.url
            | test("^https?://([^/]*\\.)?" + ($site | gsub("\\."; "\\.")) + "/") | not))
            | select(. != []) | "other sites: \(share($got))"),
        ({day: 1, week: 7, month: 31, year: 366}[$target | split(":")[2] // ""]
            | select(.) as $days | $times
            | map(select((.[:10] + "T00:00:00Z" | fromdate) < now - ($days + 1) * 86400))
            | select($cell == "search" and . != []) | "too old: \(share($got))")
    end
] as $wrong
| [
    $platform, $cell, ($wrong | join("; ")), ((now - $start) * 1000 | round),
    (if $a.rendered then "browser" elif $all == [] then "page" else "http" end), $target,
    ([wanted[] as $f | select($got != []) | $got | map(select(.fields[$f] == null))
        | select(length > ($got | length) / 2) | $f] | join(","))
] | @tsv
