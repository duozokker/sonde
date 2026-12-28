# Contact

The Sonde launch film: 36 seconds, 120 BPM, 1920×1080 at 60 fps, written in
[Bloodshot](https://github.com/anomalyco/bloodshot). A metal probe touches dark
glass and the page inside lights up.

| File | Purpose |
|---|---|
| [contact.blood](contact.blood) | Picture and sound of the whole film |
| [package.blood](package.blood) | Makes this folder a member of a Bloodshot workspace |
| [Dockerfile](Dockerfile) | Headless Linux toolchain with Bloodshot pinned to `db07b3c` |

Bloodshot 0.1.x cannot be used as a dependency from another repository. The film
therefore builds inside a Bloodshot checkout, in a folder named `trailer`.

## Figures

The film shows three measured figures. They come from `bench/results.json`, whose
format is described in [bench/README.md](../bench/README.md). The source is printed
under each figure.

| Slot | Shot |
|---|---|
| `html_to_md_p50` | Markdown |
| `sessions` | Sessions. Also sets how many tiles the grid draws, up to 144 |
| `binary_mb` | Binary |

- A missing file, a missing figure or a `status` other than `measured` stops the film with a message.
- `--set slots=preview` replaces each missing figure with a dash and the words `benchmark slot`. Use it for drafts.
- `--set binary_mb=VALUE` overrides one figure. The film then prints `set on the command line` as its source.

`./target/contact --params` lists every parameter.

## Render on GitHub

The [Trailer workflow](../.github/workflows/trailer.yml) renders the film on many
runners at once and uploads `contact.mp4`. Start it by hand.

## Render on a Mac (MetalRT)

Needs Apple Silicon, macOS 15 or newer, the Xcode Command Line Tools and FFmpeg.
Run this from the Sonde repository root:

```sh
SONDE="$PWD"
git clone https://github.com/anomalyco/bloodshot ../bloodshot
cd ../bloodshot
git checkout --detach db07b3c
./scripts/bloodshot setup
perl -pi -e 's/^(\s*)"tools",/$1"tools",\n$1"trailer",/' workspace.blood
mkdir trailer && cp "$SONDE"/trailer/*.blood trailer/

./scripts/bloodshot build trailer/contact.blood
./target/contact --lint --set results="$SONDE/bench/results.json"
BLOODSHOT_DENOISE=oidn ./target/contact --set results="$SONDE/bench/results.json" \
  --preset master --render target/contact.mp4
```

`--lint` must print `CLEAN`. After an edit, repeat the `cp` and `build` lines.

## Render on Linux (headless Docker)

Needs Docker on x86-64. No display and no GPU. Run this from the Sonde repository root:

```sh
docker build -t sonde-trailer trailer
mkdir -p target/trailer

film() {
  docker run --rm \
    -v "$PWD/trailer:/opt/bloodshot/trailer:ro" \
    -v "$PWD/bench:/opt/bloodshot/bench:ro" \
    -v sonde-trailer-target:/opt/bloodshot/target \
    -v "$PWD/target/trailer:/out" \
    sonde-trailer "$@"
}

film ./scripts/bloodshot build trailer/contact.blood
film ./target/contact --lint
film ./target/contact --preset master --render /out/contact.mp4
```

Without a GPU the 3D shots are traced on the CPU. On an 8-core machine one 3D
frame took about 24 seconds at 1080p and one 2D frame less than a second. The film
has 480 3D frames, so plan for about 4 hours there. `--resume` continues an
interrupted render.

## Drafts

These work without benchmark results. On a Mac, drop the word `film`, and write to
`target/` in place of `/out/`.

```sh
# Whole film at 960×540 and 30 fps, with sound.
film env BLOODSHOT_SPP=4 ./target/contact --set slots=preview --no-verify \
  --size 960x540 --scale 1 --fps 30 --shutter-samples 1 --render /out/draft.mp4

# Single frames.
film env BLOODSHOT_SPP=8 ./target/contact --set slots=preview \
  --size 960x540 --scale 1 --stills /out --at f330,f640,f1240,f2060
```

The 30 fps draft needs `--no-verify`: the check is tuned to the film's own 60 fps,
where its fades last six frames. Run `--lint` for the real verdict.

## Shots

One beat is 0.5 s, or 30 frames. Picture and sound read the same beat constants
at the top of `contact.blood`.

| Beats | Time | Shot | On the beat |
|---|---|---|---|
| 0–6 | 0:00 | `sonde scrape https://example.com` is typed | 5: Enter |
| 6–14 | 0:03 | 3D: the probe falls onto the glass | 10: contact, the page lights up |
| 14–24 | 0:07 | Bars turn into Markdown | 18: conversion time |
| 24–34 | 0:12 | Tavily, Firecrawl v2 and Browserbase v1 change one URL | 26, 28, 30: swaps. 32: "Your code stays." |
| 34–48 | 0:17 | Browser sessions: 1, 4, 16, all | 36, 38, 40: grid grows. 44: a person clicks in |
| 48–56 | 0:24 | The grid collapses into one file | 50: file. 52: size |
| 56–64 | 0:28 | CLI, MCP, REST, CDP | 57, 58, 59, 60 |
| 64–72 | 0:32 | 3D: second contact and end card | 66: contact. 67: name. 68: `duozokker/sonde` |

All sound is synthesized in `contact.blood`, with no samples or licensed music. The
fonts, Anton and IBM Plex Mono, ship with Bloodshot.
