# Large platforms

What `sonde scrape` returns for public links to large platforms, tested without any login on
28 December 2026 from a server in Germany. "Right" means that the answer contained a fact the
page shows, such as the text of the post or a follower count of the right size.

A residential proxy is optional: set `SONDE_FALLBACK_PROXY`. Sonde uses it only after a site
refused the direct request, or where the last column says so.

| Platform | Page | You get | Right, no proxy | Right, with proxy | Median | Route |
|---|---|---|---|---|---|---|
| YouTube | video, short | Description, chapters, views, likes, transcript | 2 of 3 | 3 of 3 | 0.9 s | Page data. The transcript needs the proxy |
| YouTube | channel | Description, subscribers, last 30 videos | 3 of 3 | 3 of 3 | 0.8 s | Page data |
| X | post | Text, author, date. No counts, no replies | 3 of 3 | 3 of 3 | 0.2 s | Official embed endpoint |
| X | profile | A few posts, no follower count | 3 of 3 | 3 of 3 | 7.4 s | Chromium |
| LinkedIn | company | Address, size, industry, website, followers, up to 10 posts | 0 of 3 | 3 of 3 | 0.9 s | Page data, needs the proxy |
| LinkedIn | person | Role, employers, education, followers | 0 of 3 | 3 of 3 | 0.9 s | Page data, needs the proxy |
| LinkedIn | post | Text, author, date, likes, number of comments | 3 of 3 | 3 of 3 | 0.7 s | Page data |
| Instagram | profile | Followers, 6 posts with counts. No biography | 3 of 3 | 3 of 3 | 0.7 s | Embed page |
| Instagram | post | Caption, likes, number of comments | 3 of 3 | 3 of 3 | 0.5 s | Embed page |
| TikTok | profile | Biography, followers, about 10 videos with views | 3 of 3 | 3 of 3 | 0.6 s | Embed page |
| TikTok | video | Caption, views, likes, comments, shares. No transcript | 3 of 3 | 3 of 3 | 11.6 s | Chromium |
| Facebook | page | Intro, website, followers, 1 post | 0 of 3 | 3 of 3 | 2.7 s | Page data. After some pages an address is asked to log in, then the proxy |
| Threads | profile | Biography, followers, about 5 posts | 3 of 3 | 3 of 3 | 1.2 s | Page data |
| Threads | post | Text, likes, number of replies | 3 of 3 | 3 of 3 | 1.0 s | Page data |
| Bluesky | profile, post | 20 posts, or a post with its replies | 3 of 3 | 3 of 3 | 0.3 s | Public API |
| Mastodon | profile, any server | 20 posts | 3 of 3 | 3 of 3 | 1.0 s | Public API |
| Telegram | public channel, post | 20 posts with views | 3 of 3 | 3 of 3 | 0.2 s | Web preview |
| Hacker News | post | Text and up to 200 comments | 3 of 3 | 3 of 3 | 2.7 s | Public API |
| GitHub | any | The page as Markdown | 3 of 3 | 3 of 3 | 0.7 s | Normal |
| Google Maps | place, search, shared link | Address, phone, website, hours, rating | 4 of 4 | 4 of 4 | 0.8 s | List request |
| Google Maps | reviews, with `--max-items` | Text in its own language, rating, exact time, author, photos, the owner's reply | 4 of 4 | 4 of 4 | 4.4 s | The list on Google's search page, which takes 4 s for 1 review or 50 |
| Trustpilot | company | Rating, 20 reviews | 3 of 3 | 3 of 3 | 7.1 s | Chromium |
| Kununu | company | Score, number of reviews, the page as Markdown | 0 of 3 | 3 of 3 | 11.2 s | Chromium, mostly needs the proxy |
| XING | company | The page as Markdown | 3 of 3 | 3 of 3 | 0.6 s | Normal |
| Reddit | post | **Title and author only** | 3 of 3 | 3 of 3 | 0.1 s | Official embed endpoint |
| Reddit | subreddit, comments | Nothing: Reddit refuses servers and the proxy | 0 of 3 | 0 of 3 | | |

Three pages per row are few, and platforms change without notice. Measure again with
`SONDE_URL=http://127.0.0.1:7317 bench/platforms/check.sh`, which asks for profile, posts, post,
comments, search, transcript and reviews of each platform in about a minute. The pages are in
[bench/platforms/pages.txt](../bench/platforms/pages.txt).

## Reviews

`sonde scrape <place> --max-items 50` lists the newest reviews below the place. Every link that
Google hands out works: the address bar, the share button, `cid=` and `place_id:`. Add
`sort=lowest`, `sort=highest` or `sort=relevant` to the address for another order, for example
`https://www.google.com/maps?cid=10222232094831998944&sort=lowest`. Up to 200 are read, 50 every
4 s. Trustpilot shows 20 a page and has its own `?sort=recency`, `&stars=1` and `&page=2`; it
needs Chromium, because a script challenge guards everything else.

## Search posts

`sonde search "sourdough starter" --topic post` asks these sources at once. Tested with 12
queries, a third of them technical and a third German:

| Source | Queries with results | Note |
|---|---|---|
| Bluesky | 12 of 12 | |
| YouTube | 12 of 12 | Age as "2 years ago", no exact date |
| Hacker News | 7 of 12 | English and technical. Slow on some days, left out after 5 s |
| Mastodon | 4 of 12 | Hashtags only: the words of the query joined to one tag |
| Threads | 2 of 12 | Shows visitors results only for popular topics |

`--include-domain x.com` asks only that platform, `--exclude-domain` leaves one out, and
`--time-range month` drops what is older.

X, LinkedIn, Instagram, TikTok, Facebook and Reddit show visitors no search. When you name one of
them, Sonde asks web search for its posts and then reads each from the platform, so they come back
with text and author like any other. Such a list is never complete, favours older and popular posts,
and the answer says so. It depends on the search engines: a server they block finds little without
a proxy or a search key.

## When only a login helps

Sonde says so instead of returning the login form: the scrape has the challenge
`login_required` and an empty text. Open a browser session with a saved profile that is
signed in, or hand a session to a person who signs in. `refused` means that the site turns
away the address of the server.

Needs a login: X replies and search, LinkedIn search for people, private profiles
everywhere, Instagram comments, Facebook groups and older posts.

## Terms and personal data

These readers see what any visitor sees without an account. Many platforms forbid automated
reading in their terms all the same, and a public profile is still personal data under the
GDPR. Whoever runs Sonde decides which pages to read, needs a reason to keep what comes back,
and has to delete it when that reason ends. Read single pages you need, not whole platforms.
