# Search quality

`queries.json` holds 60 questions, half of them German, each with the domains a good
answer would come from. The runner prints, per engine and for what Sonde makes of all of
them:

| Column | Meaning |
|---|---|
| `n` | Queries the engine was really asked |
| `hit@5` | Share of queries with an expected domain among the first five results |
| `MRR` | Mean of 1 / rank of the first expected domain among the first ten |
| `sites` | Different sites among the first five results |
| `empty` | Share of queries without results, failures included |
| `ms` | Median time |

```sh
# Ask the live engines what is not recorded yet: slowly, one query at a time per engine.
SONDE_SEARXNG_URL=http://127.0.0.1:8888 cargo run -p sonde-search --example search_bench -- record
# Ask one engine again for everything. `sonde` is all of them together, live and uncached.
cargo run -p sonde-search --example search_bench -- record bing
# Score the recording. No network, same numbers every time. -v lists the results.
cargo run -p sonde-search --example search_bench -- replay
```

`record` reads `SONDE_FALLBACK_PROXY` (adds Startpage), `SONDE_SEARXNG_URL`,
`SONDE_BRAVE_API_KEY`, `SONDE_SERPER_API_KEY` and `SONDE_PARALLEL_SEARCH=1` from the
environment. It stops asking an engine that refuses twice in a row and waits when one asks
for a break, so a full run can take several minutes. Run it again later to fill the gaps.

`QUERIES` names another file with questions. `holdout.json` has 63 the ranking was not tuned on.
Write new ones once you have looked at what it gets wrong.

The recording goes to `recorded.json`, or to the file in `RECORDING`. It holds titles and
snippets of other people's pages and is therefore not part of the repository.

A recording has the answers after an engine's adapter has read them. Changes to ranking
show up in `replay`; changes to an adapter need a new recording.

Sixty queries are few: a difference of 0.02 is one query. Do not tune to the last digit.
