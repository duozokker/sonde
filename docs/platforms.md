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
| X | post | Text, author, date, likes, reposts, replies, views, media, quoted post, up to 3 replies | 18 of 18 | 18 of 18 | 0.4 s | Public API of its web app, with a guest token |
| X | profile | Biography, exact followers and posts, the newest posts: as many as asked for from about half of the accounts, 5 from the others | 15 of 15 | 15 of 15 | 1.3 s | The same |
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
| Google Maps | place, search, shared link | Address, phone, website, hours, rating. No review texts | 3 of 3 | 3 of 3 | 0.5 s | List request |
| Trustpilot | company | Rating, 20 reviews without the names of their authors | 3 of 3 | 3 of 3 | 7.1 s | Chromium |
| Kununu | company | Score, number of reviews, the page as Markdown | 0 of 3 | 3 of 3 | 11.2 s | Chromium, mostly needs the proxy |
| XING | company | The page as Markdown | 3 of 3 | 3 of 3 | 0.6 s | Normal |
| Reddit | post | **Title and author.** Text, date, counts and comments when the archive Arctic Shift answers; it was down that day | 11 of 11 | 11 of 11 | 0.3 s | Official embed endpoint, archive |
| Reddit | subreddit | Posts with counts and sometimes members, from an archive: each record names it and says how old its counts are. While Arctic Shift is down, 3 to 25 posts of the last front page the Internet Archive copied, hours to months old. About three communities a minute | 10 of 11 | 10 of 11 | 2.9 s | Archives. Reddit itself refuses servers and the proxy |

Three pages in most rows are few, and platforms change without notice. Measure again with
`SONDE_URL=http://127.0.0.1:7317 bench/platforms/check.sh`; the pages are in
[bench/platforms/pages.txt](../bench/platforms/pages.txt).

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

X, LinkedIn, Instagram, TikTok, Facebook and Reddit show no search results without a login.

## When only a login helps

Sonde says so instead of returning the login form: the scrape has the challenge
`login_required` and an empty text. Open a browser session with a saved profile that is
signed in, or hand a session to a person who signs in. `refused` means that the site turns
away the address of the server.

Needs a login: X search, hashtags and more than three replies, LinkedIn search for people,
private profiles everywhere, Instagram comments, Facebook groups and older posts.

## Terms and personal data

These readers see what any visitor sees without an account. Many platforms forbid automated
reading in their terms all the same, and a public profile is still personal data under the
GDPR. Whoever runs Sonde decides which pages to read, needs a reason to keep what comes back,
and has to delete it when that reason ends. Read single pages you need, not whole platforms.
