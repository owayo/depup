# Measurement: batching OSV lookups and checking in two stages

[日本語](README.ja.md)

Measured on 2026-12-03. OSV lookups that wait at the same time are now sent together through `/v1/querybatch`. Checking a dependency is also split into two stages, fetching versions and then judging candidates with the OSV check, and the first OSV lookup starts as soon as the first stage ends.

## Background

After [checking dependencies across manifests](../manifest-concurrency/README.md), `sixty` (60 crates.io dependencies in one manifest) still took about 2.6 seconds with OSV and about 0.6 seconds with `--no-osv`; the difference of about 2 seconds was spent waiting for OSV round trips. The previous depup POSTed each update candidate to `/v1/query` on its own, as many at a time as the check concurrency (up to 16). Fetching versions and checking OSV ran one after the other in the same slot, so while a check waited for OSV, no other dependency check could start in that slot.

Asking the OSV API directly about the same 60 update targets is faster with one `/v1/querybatch` request than with 16 parallel `/v1/query` requests (see "OSV API round trips" below).

## Change

- `OsvChecker` sends at most 16 requests to OSV at a time. A lookup that arrives while every slot is busy waits in a queue; when a slot frees up, up to 100 waiting lookups are taken from the front of the queue and sent together through `/v1/querybatch`. A single waiting lookup is sent through `/v1/query` as before.
- A querybatch response contains only the IDs and modification times of the records, so a lookup is answered right away only when it is known to have no records (`vulns` is empty and there is no next page). A lookup with records fetches them again through `/v1/query`. If the querybatch is refused (400), its response cannot be read, or the number of results does not match, every lookup falls back to its own `/v1/query`. A transport failure or any other non-2xx response fails every lookup in the batch.
- Checking a dependency is split into a first stage (fetching versions and release dates, git dependencies) and a second stage (judging candidates and the OSV check), each with up to 16 dependencies at a time. A dependency that finished the first stage starts the lookup for the first version it will ask about while it waits for a second-stage slot. The first stage keeps going while the second stage waits for OSV, and the lookups queued meanwhile go out in the next querybatch.
- Individual release-date lookups (Maven, for example) are called from both stages, so a dedicated semaphore (16) limits them.

## Conditions

- Windows x86_64, AMD Ryzen 7 5700X, 8 cores / 16 logical processors. rustc 1.100.0 (`0ef1bc386`), MSVC target, `cargo build --release --locked` (LTO, codegen-units=1, strip).
- Before is `32e6e63` (after checking across manifests); after is `e596c5f` (the core of the querybatch change) plus this change. SHA-256 of the binaries: before `15ae27bc71212ed79c7c5e353d1d33975de85ead796a68a2f6eed50b0f08cda2`, after `6d4430b3e741485c06febf50a01f53704762aea125701a403dcaf3c3d43a79f9`.
- `bash benchmarks/manifest-concurrency/measure.sh <name> <depup> 5` ran in the order before-a, after-a, after-b, before-b (10 runs per implementation and scenario). `--dry-run` with the default age (1 week) and the OSV check enabled. The scenarios are the same as in [the measurement of checking across manifests](../manifest-concurrency/README.md): `sixty` puts 60 dependencies in one manifest, `workspace4` and `workspace12` split the same 60 into a Cargo workspace of 4 and 12 members, and `depup-own` is depup's own Cargo.toml (everything is current and OSV is not queried; the control).
- Results depend on the network and on the state of the registries and OSV. Nothing else (builds, tests) ran during the measurement. On Windows, depup reads the global configuration from the user profile rather than `HOME`, so both binaries ran with the same user configuration.

## Results

Times are the median of 10 runs (min–max) in seconds. Raw data: [before-a](before-a.csv), [after-a](after-a.csv), [after-b](after-b.csv), [before-b](before-b.csv); summary: [comparison.csv](comparison.csv).

| Scenario | Before | After | Reduction |
|---|---:|---:|---:|
| sixty | 2.611 (2.122–3.330) | 1.583 (1.474–4.331) | 39.39% |
| workspace4 | 2.274 (2.058–7.315) | 1.806 (1.496–4.771) | 20.56% |
| workspace12 | 2.492 (2.065–7.605) | 1.673 (1.530–2.594) | 32.88% |
| depup-own | 0.418 (0.370–0.441) | 0.432 (0.385–0.608) | -3.23% |

Every implementation has runs of 4–8 seconds when an OSV response is slow.

### Controls

`depup-own` does not query OSV, so the only difference is the extra work of the two stages. Its median looked slower, so the same binaries were measured again in the order before, after, after, before, 10 runs each, 20 runs per implementation ([control.csv](control.csv)). The median went from 0.419 s (0.377–0.479) to 0.404 s (0.365–0.556) with overlapping ranges, so there is no regression.

The time without the OSV check (`--no-osv`) was also measured in the order before, after, after, before, 5 runs each, 10 runs per implementation ([no-osv.csv](no-osv.csv)). The differences are within the variation, so the reduction comes from the time spent waiting for OSV.

| Scenario | Before | After | Reduction |
|---|---:|---:|---:|
| sixty | 0.611 (0.561–0.796) | 0.602 (0.555–0.804) | 1.47% |
| workspace4 | 0.635 (0.516–0.747) | 0.598 (0.525–0.835) | 5.83% |
| workspace12 | 0.666 (0.549–0.931) | 0.669 (0.590–0.812) | -0.38% |

The OSV part of `sixty` (the difference between the medians with and without OSV) went from 2.000 s to 0.981 s, about half.

### Requests to OSV

A debug build with a temporary change that writes one line to standard error per request (not committed) ran each scenario 3 times to count the requests to OSV ([requests.csv](requests.csv)). Every scenario asks about 60 update targets (there is no lock file, so there are no lookups of locked versions). The previous implementation sends one `/v1/query` per lookup, so the same lookups take 60 requests (counted from the code, not measured).

| Scenario | Requests | Single `/v1/query` | `/v1/querybatch` (lookups in it) | Records fetched again |
|---|---:|---:|---:|---:|
| sixty | 18, 24, 18 | 16, 22, 16 | 1 (44, 38, 44) | 1 |
| workspace4 | 18 (all 3 runs) | 16 | 1 (44) | 1 |
| workspace12 | 18 (all 3 runs) | 16 | 1 (44) | 1 |

The first 16 lookups find free slots and go out one at a time through `/v1/query`; the lookups queued while those responses are pending go out in one querybatch through the first slot that frees up. The one lookup that the querybatch reported with records fetches them again through `/v1/query`. The OSV wait went from about four rounds of 16 parallel `/v1/query` requests to three round trips (single lookups, the querybatch, and the refetch). In the second `sixty` run, six dependencies whose versions arrived late reached OSV after slots had freed up, so they went out one at a time.

### OSV API round trips

The 60 update targets (crates.io names and versions) in the `--dry-run --json` output of `sixty` with the new binary were sent to OSV directly with [probe.py](probe.py) (`python3 benchmarks/osv-querybatch/probe.py <output> 16 2 5 10 16`, 3 times). `/v1/query` sends one lookup per request with 16 workers; `/v1/querybatch` sends the lookups, repeated to reach the given count, in one request. Raw data: [probe.csv](probe.csv).

| Request | Lookups | Time (median of 3, min–max) | Lookups with records |
|---|---:|---:|---:|
| `/v1/query` (16 workers) | 60 | 1.984 (1.923–2.344) | 2 |
| `/v1/querybatch` | 60 | 0.542 (0.530–0.569) | 2 |
| `/v1/querybatch` | 120 | 0.688 (0.563–0.820) | 4 |
| `/v1/querybatch` | 300 | 0.853 (0.733–0.952) | 10 |
| `/v1/querybatch` | 600 | 1.490 (1.103–2.046) | 20 |
| `/v1/querybatch` | 960 | 1.894 (1.786–2.474) | 32 |

Up to about 120 lookups, a querybatch takes about as long as a single round trip; beyond that it slows down with the number of lookups. The API documentation does not state a limit. depup sends at most 100 lookups per querybatch and splits a longer queue into several requests sent in parallel through free slots.

## Assessment

- The JSON output of `sixty`, `workspace4`, and `workspace12` was the same as before (compared by running both binaries back to back on the same input). Results are put back in input order (manifest order, then dependency order), so the text, diff, and JSON output and the exit code do not change.
- What changes is the order of messages and the shape of the requests to OSV. Progress and live OSV diagnostics interleave differently because the two stages overlap. Concurrent requests to OSV are still at most 16.
- A lookup with records takes one more round trip, since the records are fetched again through `/v1/query` after the querybatch. Rejecting a vulnerable candidate and asking about the next one still waits for the previous answer, so it stays sequential per dependency.
- The lookup started at the end of the first stage predicts the version the second stage asks about first. A wrong prediction only costs one extra lookup; the judgment always uses the lookups of the second stage.
- A querybatch result with a next page (`next_page_token`) is not treated as free of records, so that lookup is asked again through `/v1/query`. At the time of this measurement, `/v1/query` did not follow next pages; [#242](https://github.com/owayo/depup/issues/242) made it read every page. Only lookups that get a next page (more than 1,000 records, or a query that ran over 20 seconds) send more requests.
- The total CLI time varies a lot with the number of dependencies, the number of update candidates, and the network. Manifests with no update candidates see no difference.
