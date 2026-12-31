# Large platforms

What `sonde scrape` returns for public links to large platforms, tested without any login on
28 December 2026 from a server in Germany. "Right" means that the answer contained a fact the
page shows, such as the text of the post or a follower count of the right size.

A residential proxy is optional: set `SONDE_FALLBACK_PROXY`. Sonde uses it only after a site
refused the direct request, or where the last column says so.

| Platform | Page | You get | Right, no proxy | Right, with proxy | Median | Route |
|---|---|---|---|---|---|---|
| YouTube | video, short, live | Exact time, description, chapters, length, views, likes, transcript, up to `--max-items` comments | 10 of 10, day only, no transcript | 10 of 10 | 1.1 s | JSON of the page. Time and transcript need the proxy |
| YouTube | channel, its shorts or streams, playlist, hashtag | Description, followers, 50 videos with time, likes, comments and description | 16 of 16, time of the newest 15, else the day | 16 of 16 | 0.4 s, 50 videos 3 s | JSON of the page and the feed. Times of older videos need the proxy |
| X | post | Text, author, date, likes, reposts, replies, views, media, quoted post, up to 3 replies | 18 of 18 | not needed | 0.4 s | Public API of its web app, with a guest token |
| X | profile | Biography, exact followers and posts, kind of badge (`Government`, `Business`, `Blue`), the newest posts: as many as asked for from about half of the accounts, 5 from the others. `missing` says what is not in the list | 15 of 15 | not needed | 1.3 s | The same |
| LinkedIn | company, school, showcase | Headquarters, size, industry, website, followers, up to about 80 posts with likes, comments and media | 10 of 13 | 13 of 13 | 0.9 s, 50 posts 2.2 s | Guest page. Answers `rate_limited` for a minute after about ten companies in a row |
| LinkedIn | person | Role, employers, education, followers, connections up to 500, about 10 posts and the articles | 0 of 10 | 10 of 10 | 1.1 s | Page data, needs the proxy. One address gets about 15 people in a row, then `refused` for some minutes |
| LinkedIn | post | Text, author, time, likes, reposts, media, up to about 10 comments with their replies counted | 10 of 10 | 10 of 10 | 0.8 s | Page data and embed page |
| Instagram | profile | Biography, website, category, whether it is a business, followers, following, number of posts, 6 posts, or as many as `--max-items` says, newest first | 36 of 40 | not needed | 1.1 s, 1.4 s for 10 posts | Public JSON of its pages |
| Instagram | post, reel | Caption, exact time, likes, number of comments, images and video, 10 comments, or as many as `--max-items` says | 38 of 38 | not needed | 0.7 s | Public JSON of its pages |
| Instagram | hashtag | The newest posts of up to 36 accounts behind its popular reels, half of them from the last two days. No list of the latest of everybody | 34 of 39 | not needed | 4.3 s | Public JSON of its pages |
| TikTok | profile | Biography, website, exact followers, likes, 15 videos with all counts, or as many as `--max-items` says, newest first | 11 of 11 | not needed | 1.8 s for 20 videos, 2.7 s for 50 | Page data and public JSON |
| TikTok | video, photos | Caption, exact time, views, likes, shares, transcript where the video has captions, comment count and up to `--max-items` public comments ranked by likes, including pictures and stickers | 10 of 10 | not needed | 0.7 s, 1.0 s with 20 comments, 5.7 s with 200 | Page data and public JSON |
| TikTok | hashtag | About 10 popular videos, no list of the latest | 4 of 5 | not needed | 2.7 s | Embed page, then each video |
| Facebook | page | Intro, website, followers, 5 to 9 posts with exact time, likes, comments and shares. Some pages show only posts from years ago. Most posts have the address of the page, because Facebook does not tell theirs | 3 of 3, followers rounded, no website | 3 of 3 | 2.7 s | Page data and the plugin for other sites. After some pages an address is asked to log in, then the proxy |
| Threads | profile | Biography, website, followers, the 4 newest posts. With the proxy as many as `--max-items` says, until its address has asked too often | 12 of 12 | 10 of 10 | 1.4 s, 7.5 s for 20 posts | Page data, then public JSON |
| Threads | post | Text, exact time, likes, images and video, about 20 replies | 11 of 11 | 3 of 3 | 1.2 s | Page data |
| Bluesky | profile, post | 20 posts, or as many as `--max-items` says, or a post with its replies | 3 of 3 | 3 of 3 | 0.3 s | Public API |
| Mastodon | profile, any server | 20 posts, or as many as `--max-items` says | 3 of 3 | 3 of 3 | 1.0 s | Public API |
| Telegram | public channel, post | 20 posts with views | 3 of 3 | 3 of 3 | 0.2 s | Web preview |
| Hacker News | post | Text and up to 200 comments | 3 of 3 | 3 of 3 | 2.7 s | Public API |
| GitHub | any | The page as Markdown | 3 of 3 | 3 of 3 | 0.7 s | Normal |
| Google Maps | place, search, shared link | Address, phone, website, hours, rating | 4 of 4 | 4 of 4 | 0.8 s | List request |
| Google Maps | reviews, with `--max-items` | Text in its own language, rating, exact time, author, photos, the owner's reply | 4 of 4 | 4 of 4 | 4.4 s | The list on Google's search page, which takes 4 s for 1 review or 50 |
| Trustpilot | company | Rating, 20 reviews | 3 of 3 | 3 of 3 | 7.1 s | Chromium |
| Kununu | company | Score, number of reviews, the page as Markdown | 0 of 3 | 3 of 3 | 11.2 s | Chromium, mostly needs the proxy |
| XING | company | The page as Markdown | 3 of 3 | 3 of 3 | 0.6 s | Normal |
| Reddit | post | **Title and author.** Text, date, counts and comments when the archive Arctic Shift answers; it was down that day | 11 of 11 | not needed | 0.3 s | Official embed endpoint, archive |
| Reddit | subreddit | Posts with counts and sometimes members, from an archive: each record names it and says how old its counts are. While Arctic Shift is down, 3 to 25 posts of the last front page the Internet Archive copied, hours to 16 months old. About three communities a minute | 11 of 11, first round 10 | not needed | 4.3 s | Archives. Reddit itself refuses servers and the proxy |

Instagram was measured again on 30 December 2026 with 40 targets per row, once, from a server in
Germany. Of the four profiles, two are for adults only and ask visitors to log in, one is private, and
one has no embed page to tell its number of posts. 37 posts were compared with
another reader at the same time: text, time and author were the same on all 37, likes within 2 %.
Likes and views are missing where the account hides them, and `hidden` then names both.
A post that several accounts published together stands in the list of each, under the name of one.
`with` has the profile URLs of the others, as Instagram names them for that post.
The time for 10 posts is from before 12 more were read to find the newest.

Instagram, TikTok and Threads were read twice, half an hour apart, with the same result, and
compared with what the page or another reader shows. YouTube and LinkedIn were read twice too
and compared with yt-dlp and LinkedIn's embed pages; the table has the second round. In the
first a stalling proxy left up to 6 of 50 videos in 3 of 15 lists with only the day, and 2 of 10
people were refused after many reads. X and Reddit were read twice as well, the second time half
an hour later. X profiles were compared with the page in a browser, posts and replies with the
embed text, archived Reddit posts with what Reddit says of them now: 31 of 33 are the same, 2
were deleted since. The comments of TikTok and the posts of Facebook were added a day later and
read from three pages each, without a proxy. Three pages per row, as for the others, are few, and platforms change
without notice. Measure again with `SONDE_URL=http://127.0.0.1:7317 bench/platforms/check.sh`,
which asks for profile, posts, post, comments, search, transcript and reviews of each platform
in about a minute. The pages are in [bench/platforms/pages.txt](../bench/platforms/pages.txt).

## LinkedIn posts

A post that quotes another is a `post`, with the quoted one in its text. A `repost` was passed on
without a word. LinkedIn shows the numbers of the original beside it, so they are `original_likes`,
`original_comments` and `original_shares`, and `missing` names its own. `original_url`,
`original_author` and `original_published_date` tell which one it was, where LinkedIn does. The list
of a person does not tell when they passed it on, so there `published_date` is missing too.

LinkedIn draws a post in one of two designs, and only the rarer one, which about 1 new visitor in 7
gets, says how often the post was reposted and how many replies a comment has. The anonymous cookie
of the visitor decides, so Sonde keeps one visitor of each kind and asks as both. The first post
after a start takes some seconds longer for that. For about 3 posts in 100 the rarer design shows
nothing; then `missing` names `shares`. In a list only `--max-items` brings the reposts, because
each post is a page of about 120 KB. Visitors see at most 10 comments, on small threads often fewer
than the post counts.

A company address that does not exist answers with the error
`not_found`, and the right one may be close: `company/lego-group`, not `company/the-lego-group`.

The classic design has most pictures 800 wide. The rarer one, which is asked for anyway, has four of
a post's pictures in every size, so these come in the widest one, mostly 1,280. More than five
pictures are not shown to a visitor: `images` says how many there are.

## Reviews

`sonde scrape <place> --max-items 50` lists the newest reviews below the place. Every link that
Google hands out works: the address bar, the share button, `cid=` and `place_id:`. Add
`sort=lowest`, `sort=highest` or `sort=relevant` to the address for another order, for example
`https://www.google.com/maps?cid=10222232094831998944&sort=lowest`. Up to 200 are read, 60 every
4 s, and none comes twice. A line below the text says when Google has more than came. Trustpilot
shows 20 a page and has its own `?sort=recency`, `&stars=1` and `&page=2`; it needs Chromium,
because a script challenge guards everything else.

Google's newest list has gaps: reviews between half an hour and two hours old can be missing, and
most are filled in later. On 30 December 2026 this was so in the first 10 reviews of 13 of 39
places, as a second read three hours later showed. At one more place the whole list was a week
behind. Nothing in the answer shows it, and asking again at once mostly gives the same list. To miss
little, read again later and compare the last 24 hours, not only up to the first known review. In 14
lists by `highest` and `lowest` nothing changed within four hours.

`stars=3` lists only the reviews with three stars, by date. Google sorts by stars but does not
filter, so Sonde reads the newest 60 and enters the list by rating where the three stars begin. When
the newest hold too few it reads about 180 more, which takes 8 s in all. Reviews below those were
ranked high by Google, and newer ones with three stars may be missing between them: `reviews_since`
in the place gives the time from which on the list has no gap but those of Google above, and is not
there when it has no other at all. With `sort=lowest` or `highest` only the list by rating is read.
`reviews_read` in the place says how many Sonde looked through. Fewer than asked for, without the
line that Google has more, are all there are.

A review that Google lists in a form Sonde cannot read is left out, and `missing` in the place names
`some reviews`. A review or a gallery on Instagram or TikTok that lacks one of its pictures names
`media`, and a video on TikTok or YouTube whose captions did not load names `transcript`.

TikTok gives many counts twice, once exact and once rounded like 1.2 million. Only exact ones are
handed on: where the exact one is absent and the other could be rounded, `missing` names the count.
A caption that the page does not hold at all is `missing` as `text`, and so is a comment on
Instagram or TikTok that came with neither words nor a picture. A post without a caption is whole.

A picture on Instagram comes as it was posted, mostly 1,080 or 1,440 wide, and not in the 640 of the
page. Where Instagram names no whole one, it is the one of the page.

## Places

`sonde search "ramen" --topic place --location "Shinjuku"` first asks Google where the town is and
then searches there. Without a town Google looks around the server. What it finds nothing for, it
likes to answer with something else: it drops the words that no place has, or corrects an invented
town into a real one. Sonde then returns an empty list. It cannot tell when Google drops a word
without saying so, as in "Qxzvrblk Cafe" in Berlin, which lists cafés in Berlin.

A place has `place_id`, and `closed` when it is shut, `permanently` or `temporarily`. Name and
address are in English spelling, and where people write with other letters `local_name` and
`local_address` have what the sign says. `hours` are those of the next seven days, holidays
included, from Monday on. `special_hours` names those holidays with date, hours, and whether the
place has `confirmed` them.

A link with only a name, like `/maps/place/Starbucks/@47.61,-122.34,17z`, gives the branch of that
name nearest to the middle of its map. An address after the name must be that of the place. When no
branch fits, or several do and the link has no map, Sonde lets the page itself answer instead of
choosing one.

## Posts of an X account

X decides per account what visitors see, and the profile says in `missing` what the list below it
leaves out:

- **Whole list:** posts, reposts and replies to itself, page by page. Replies to others are
  `missing`. The list of @NASA was read 150 entries deep, to long before a reply it lacks. Such a
  reply can still be read by its own address.
- **5 posts:** the newest of the account's own, with the pinned one among them. Older posts, replies
  and reposts are `missing`. X also hands out about 100 popular posts of such an account, from all
  years. Sonde leaves them out, because they would pass for the newest.

When X refuses in the middle, `missing` names `older posts` or `newest posts` too.

Of 40 accounts of public bodies and brands, 25 showed visitors a whole list on 30 December 2026.

## A single post of X

A repost has the text and counts of the post it shares, with `original_author` and `parent_url`.
This takes one more request. When X does not answer it within 2 s, `missing` names `kind`, and
the counts too where they may be those of the repost, which X writes as 0.

X adds a short link to its own pictures and to a quoted post at the end of the text. Sonde takes
those out, one for the pictures and one for the quote, and leaves every other link. When the picture
or video belongs to another post, the text ends with the address of that post. `lang` is what X says
about the text, and is not there when X names no language.

## Search posts

`sonde search "sourdough starter" --topic post` asks these sources at once. Tested with 12
queries, a third of them technical and a third German:

| Source | Queries with results | Note |
|---|---|---|
| Bluesky | 12 of 12 | |
| YouTube | 12 of 12 | Exact time, likes and description with the proxy, else the day. Use `--depth advanced` to request comment counts too |
| Hacker News | 7 of 12 | English and technical. Slow on some days, left out after 5 s |
| Mastodon | 4 of 12 | Hashtags only: the words of the query joined to one tag |
| Instagram | 6 of 6 | Popular reels. For a single `#hashtag` the newest posts of the accounts behind them. Where Instagram has no popular ones, those of the accounts that web search finds |
| TikTok | 6 of 6 | About 10 popular videos of one hashtag: the words of the query joined to one tag. Seldom recent |
| Threads | 2 of 12 | Shows visitors results only for popular topics |

`--include-domain x.com` asks only that platform, `--exclude-domain` leaves one out, and
`--time-range month` drops what is older.

Instagram and TikTok were tested later, with 6 queries. X, LinkedIn, Facebook and Reddit show
visitors no search. When you name one of them, or one that finds nothing itself, Sonde asks web
search for its posts and then reads each from the platform, so they come back with text and author
like any other.

For X, LinkedIn and Reddit it cuts the time asked for into up to ten parts and asks for each,
because every part brings results of its own. It leaves out posts that lack more than about a
third of your words, or a phrase you put in quotes, so words of the subject find more than a whole
sentence. X is also looked up on Yahoo, which knows posts that are only hours old, and LinkedIn on
Parallel if you set `SONDE_PARALLEL_SEARCH`. `newest_first` and `published_after` work here too.

Such a list is never complete, and the answer says so. It depends on the search engines, at about
twelve requests a search: a server they block finds little without a proxy or a search key. When
Google's results are blocked and no other engine finds a post, you get the error, not an empty list.
When posts were found although a part of the search failed, `engines_failed` has that error too,
next to the `login_required` that every such list carries.

X lets a visitor read about 500 posts in 15 minutes, which is some 20 to 25 searches for 25 posts.
Then it wants to be left alone for a while, and Sonde does not go on with its other addresses: until
the pause is over, posts keep the excerpt of the result page, and `missing` names `text`.

A post that could not be read keeps the excerpt of the result page, and `missing` names `text`.
`published_after` leaves out what does not prove that it is newer: posts without a date, and those
of the same day whose hour is unknown.

## YouTube dates and counts

For video search alone, pass `{"query":"space telescope","topic":"post","engines":["youtube"],
"max_results":10,"search_depth":"advanced","newest_first":true,"published_after":"2026-12-01T00:00:00Z"}`
to `/api/search`. The cutoff is inclusive. With `time_range` too, the later cutoff wins.
Sonde sorts the last hour, day and requested range by time. YouTube ranks by popularity
and may omit recent uploads.
Basic search skips the extra request for each comment count. Advanced search, video pages and
channel lists with a limit report zero and `comments_disabled: true` when the page says
comments are off. Lists retry a missing total once within the same time budget. Sonde also
checks the comment panel for a count. Each record lists abbreviated counts in `rounded`.
For example, 2.1K likes gives `"likes": 2100, "rounded": ["likes"]`. An exact label like
2,135 likes takes precedence when available in the same response.
The `missing` list names unknown totals and absent channel IDs, `time` where the exact time of
publishing is not known, and `original text` where YouTube gave a title or description only in its
own translation. A missing `description` means no
full description was supplied. An explicitly empty description counts as present.
A channel's `verified` says whether its title carries a badge, the check mark or the note of an
official artist channel. When the title came in another form or with an icon Sonde does not
know, it is `missing`.
Views and likes come from several snapshots. Sonde keeps the highest of each. When comments were requested,
`comments_end: true` on the video means the last page of top-level comments was returned
or comments are off. The displayed total includes replies.
Channel profiles include `channel_id`, the original `description` and the creation date
in `joined`, with the UTC time when the channel feed supplies it.
On a channel list, `unchecked order` in the channel's `missing` means the playlist feed
could not confirm the sequence. A video may be missing between two results. This differs
from `older posts`, which concerns the end of the list. An empty feed needs no check when
the page already lists every video in its exact total.

## Transcripts

A YouTube transcript is in the language of the video: the captions that people wrote, else the
automatic ones. `transcript` names its language and `lang` the one spoken, so the two differ
where a video has captions only in others. YouTube dubs many videos by machine and lists captions
for every dub; these come last. Where people wrote all captions, YouTube does not say what is
spoken. Then the owner's description decides, `lang` is missing, and a song described in another
language may come with a translation. Sonde never asks YouTube to translate captions.

Add `&cc_load_policy=0` to a watch URL when the transcript is not needed: `lang` still comes, and
YouTube limits the text of captions sooner than anything else.

Add `&cc_lang_pref=en` to a watch URL to prefer an existing English track, including a
regional variant. Human captions come first, then automatic ones, including those of a dub.
Without a match the normal choice applies. `automatic_captions` identifies an automatic
track. A playable video with an explicitly empty track list has `captions_available: false`.
When the request failed, the text says so and neither field is present.

## When only a login helps

Sonde says so instead of returning the login form: the scrape has the challenge
`login_required` and an empty text. Open a browser session with a saved profile that is
signed in, or hand a session to a person who signs in. `refused` means that the site turns
away the address of the server.

Needs a login: X search, hashtags and more than three replies, LinkedIn search for people,
private profiles everywhere (an account of TikTok, Instagram or X has the field `private`),
some public Threads profiles, the latest posts of an Instagram hashtag, Facebook groups and
older posts. TikTok lists the latest videos of a hashtag only after a captcha.

## When Instagram refuses

An address that asked much gets no answer to its queries for a while. Sonde then reads the page
itself, which carries the same data: a post keeps its time, media and first comments, a profile its
biography and the number it follows. Only the list of posts is shorter, with the 6 newest that the
embed page shows. An answer that has less than usual says so in `missing`, for example
`older posts` or `comments`. Without `--max-items` a profile comes with 6 posts, because each one is a request.

A profile page may send the address of a server to the login form, and then needs the proxy. The
page of a post does not. Tested on 29 December 2026 with 6 profiles and 5 posts while Sonde's
queries were blocked on purpose: Instagram itself refused none of 410 from one address that day.
A hashtag takes about 50 requests, an account with 10 posts about 28: its list is only roughly by
time, so 12 more posts are read before the newest are chosen.

The list of an account is what Instagram counts. On 30 December 2026 it refused that query to one
address after roughly 2,000 of them within 13 minutes, while posts and profiles still answered. A
hashtag needs up to 36 lists, an account with 10 posts two. Posts that come from the embed page
instead are always named in `missing`, as `older posts` when there are fewer than asked for, else
as `some posts`. A list that ends before the number of posts that the profile tells is named too,
fewer comments than asked for and than the post tells are `more comments`, and a hashtag whose accounts or reels
broke off has `posts of some accounts`, or is an error when nothing was found. The number of
comments counts replies too, which visitors do not get and no answer tells apart. So a list can be
called short although it is whole: this was so for 3 of 38 posts, with 17 of 39, 12 of 13 and 17 of
20 comments.

## Terms and personal data

These readers see what any visitor sees without an account. Many platforms forbid automated
reading in their terms all the same, and a public profile is still personal data under the
GDPR. Whoever runs Sonde decides which pages to read, needs a reason to keep what comes back,
and has to delete it when that reason ends. Read single pages you need, not whole platforms.
