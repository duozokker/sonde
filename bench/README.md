# Benchmarks

The runner writes `bench/results.json`. The launch film reads that file and nothing
else, so a figure reaches the screen only after it was measured.
[results.example.json](results.example.json) shows the shape with every value empty.

## File format

Top level:

| Field | Type | Meaning |
|---|---|---|
| `schema_version` | integer | `1` |
| `status` | string | `"measured"` once every value below comes from one real run. The film rejects any other status. |
| `measured_at` | string | UTC time, RFC 3339 |
| `commit` | string | Sonde commit that was measured |
| `command` | string | Exact command that reproduces the run |
| `machine` | object | `cpu`, `cores`, `memory_gb`, `os`, `chromium` |
| `measurements` | object | One entry per slot |

Each entry in `measurements` has `value`, `unit` and `samples`, and `error` when
something went wrong.

| Slot | Unit | Rule | On screen |
|---|---|---|---|
| `html_to_md_p50` | `ms` | Median over 200 conversions of a generated 40 KB article, in process, no network | Beat 18, 0:09 |
| `sessions` | `count` | Whole number. All sessions open at once, each with its own Chromium, and each returns a snapshot of its page | Beat 40, 0:20 |
| `binary_mb` | `MB` | `sonde`, release profile, stripped, 1 MB = 1,000,000 bytes | Beat 52, 0:26 |

The film prints `value` exactly as it is written, so write it with the precision
you want to show: `1.4`, not `1.3987216`. `samples` appears in the source line
under the figure. Extra fields and extra measurements are allowed.

## Rules for a run

The [Bench workflow](../.github/workflows/bench.yml) does all of this on a fresh
GitHub runner. Start it by hand and commit the file it uploads.

1. Build with `cargo build --release --locked` and `SONDE_COMMIT` set. Measure that binary.
2. Record at least 100 samples for a median.
3. Leave a slot `null` when its run failed. The film then stops and names the slot.
4. Write the file in one step: a temporary file, then a rename.

## Check a file against the film

After building the film ([trailer/README.md](../trailer/README.md)):

```sh
./target/contact --lint --set results=/path/to/sonde/bench/results.json
```

`CLEAN` means every slot was read and fits the layout.
