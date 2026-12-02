# Adaptive bandwidth and quality

Research and implementation date: 2026-12-02 (Asia/Taipei).

## Problem and scope

The comparison baseline is main commit
`c8d0f01417379341a972db9d7f6b5071fa6ef0bd`. Its preference list starts with
ZRLE and Hextile and places Tight after Raw. It advertises no JPEG quality
pseudo-encoding. A conforming Tight peer therefore cannot select JPEG, even
though the viewer already contains a JPEG decoder.

The change enables server-side Tight/JPEG selection and adapts its quality
using completed-update observations. It adds no dependency and keeps the
existing pixel format, framebuffer limits, persistent decompressors, partial
texture updates, and two in-flight update credits. It also enables TCP_NODELAY
for the connection's small input/control messages.

This work does not establish a general 300x improvement. The baseline already
uses compression and incremental updates. A ratio against forced full-screen
Raw would not measure improvement over that baseline. Byte reduction, CPU
completion, image error, and actual display latency are different measurements.

## User behavior

The CLI `--quality` and toolbar selector offer:

| Mode | JPEG hint | Compression hint | Automatic changes |
| --- | --- | --- | --- |
| Auto (default) | Starts at 6; selects 2, 6, or 8 | 2 | Yes |
| High | 8 | 2 | No |
| Balanced | 6 | 2 | No |
| Low bandwidth | 2 | 2 | No |
| Lossless | Omitted | 2 | No |

These are requested server settings. The server chooses the encoding, JPEG
mapping, and use of lossless Tight filters. Servers may ignore the preferences
and send the existing fallback encodings. Auto allows lossy images; Lossless
is available for exact-pixel work. The mode applies per window and is passed
to windows launched from the session manager, without changing saved-session
storage.

The status bar describes the last completed update: observed encoding,
requested JPEG level, consumed RFB bytes, and receive/decode duration. A peer
response already in flight may have used older settings. No actual JPEG quality
acknowledgement or link-capacity estimate is claimed.

## Adaptation and synchronization

`TimedStream` counts bytes consumed by the protocol decoder after security and
transport buffering. The counter has no per-read clock cost when optional CPU
profiling is disabled. A fixed pair of update-level timestamps measures payload
reception plus decoding. Server idle time before the update, waiting for UI
credits, snapshot preparation, and GPU/display work are outside that span.

Only substantial Tight updates qualify. An update needs at least 16 KiB of
Tight payload, or at least 1 KiB with 64 Ki pixels of decoded Tight area. The
second condition lets a compressed full image recover quality after a downgrade
has made its payload smaller. Empty updates, Fill-sized payloads, small damage,
CopyRect-only traffic, and mixed Raw/ZRLE/Hextile pixel updates do not qualify.
These thresholds are conservative policy choices, not protocol requirements.

- Two slow samples above 150 ms can reduce quality after one second since
  the first qualifying sample or previous change.
- Eight fast samples below 50 ms can increase quality after three seconds.
- Neutral or ineligible updates clear the consecutive evidence. More than
  two seconds of idle time between samples also clears it; the current payload
  duration is subtracted so a genuinely slow transfer is not mistaken for idle.
- Controller state is bounded and is new for every connection. Switching from
  a fixed mode to Auto starts again at Balanced.

Settings change at complete server-message boundaries. Every SetEncodings
contains the entire supported capability list, in the order CopyRect, Tight,
ZRLE, Hextile, Raw, then DesktopSize, Extended Clipboard and the quality hints.
The pixel format and all Tight/ZRLE streams remain intact. Automatic changes
keep incremental updates; they do not request a full-screen image and create
a self-induced adaptation loop.

Explicit entry into Lossless requests one full refresh to replace existing
JPEG pixels. An already outstanding incremental request can wait forever on a
static desktop, so its existing credit is reused for this full request. RFB can
satisfy several requests with one update. An additional response still takes
an unsolicited-update credit before any payload allocation. Duplicate queued
mode selections are coalesced.

Extended Clipboard requires a new server CAPS response after every
SetEncodings. The viewer replies and adopts new capabilities each time, but
only the first negotiation can re-announce a pending local clipboard offer.
Automatic quality changes therefore do not replay cached local text over a
newer remote clipboard. Explicit offers and PEEK remain functional.

## Reproducible comparison

`scripts/bandwidth_bench.py` starts an isolated loopback RFB peer and launches
the real viewer's `--profile-cpu` path. Both arms receive the same seeded RGB
images and update rectangles. The peer chooses from each binary's actual
SetEncodings list; it does not force Raw on the baseline. Runs are ordered ABBA
within each workload/rate block, and each must complete all ordered updates.

```bash
# Build current main and the candidate separately; preserve both binaries.
python3 scripts/bandwidth_bench.py --self-test
python3 scripts/bandwidth_bench.py \
  --baseline /absolute/path/to/baseline/ironvnc \
  --candidate /absolute/path/to/candidate/ironvnc \
  --width 512 --height 288 --updates 12 --warmup 2 \
  --mbps 1 3 10 50 --quality auto --blocks 1 \
  --output /absolute/path/to/new-results-directory
```

Pillow is a benchmark-only dependency. Each result records executable hashes,
source-image hashes, the negotiated settings, actual bidirectional RFB stream
bytes including handshake/renegotiation, framebuffer bytes, update samples and
completion status. Full-update totals include startup; timing distributions
omit the first two warmup updates. No failed or incomplete run is silently
included as a successful comparison.

The fixture has material limits:

- Its ZRLE encoder uses raw tiles with persistent zlib; it does not implement
  palette/RLE heuristics from production VNC servers. Tight chooses JPEG for
  the synthetic texture workload and basic zlib for sparse desktop text. Both
  fixture zlib compressors stay at level 6 and ignore the compression hint;
  this comparison does not measure the effect of the new compression hint.
- Its JPEG mapping is `10 + 10 * requested level`, with 4:2:0 subsampling.
  That is fixture policy, not a universal interpretation of the RFB hint.
- Source-send-to-CPU completion begins after fixture encoding and ends at
  the actual viewer's egui CPU preparation. It excludes server encoding,
  real Internet latency/loss, GPU rendering, and display scanout.
- Reported JPEG RMSE/PSNR measures Pillow reconstruction of the encoded image,
  not the viewer's pixels. A separate real-client JPEG regression checks
  dimensions, alpha and RGB error against an independent source image.
- The sparse desktop workload is retained even if it is neutral or regresses.
  It is not legitimate to report only the workload with the largest saving.

## Measured results

All **32 runs / 384 ordered updates** completed, with no failures or missing
samples. The locally measured candidate is commit
`955d070f0bb57f4aeed5dd980bad112a4d7b70b5`. Its published source commit is
[`d0cdf8292251740b889637632263de966b3c5fa0`](https://github.com/knowlet/ironvnc/commit/d0cdf8292251740b889637632263de966b3c5fa0);
both Git trees were verified equal to `1cde75f88e9be4442cb028f8cda2bb2ffcabc689`.
Commit metadata differs because publication used the authenticated GitHub
connection. Measurements were executed locally; this mapping is not hosted-CI
or exact-published-commit execution evidence. Subsequent documentation commits
do not change the measured implementation.
The environment was a shared Linux x86_64 cloud host, Intel Xeon Platinum
8573C, nine visible logical CPUs, Rust/Cargo 1.100.1, Python 3.12.16, Pillow
13.0.0 and zlib 1.3.2. There was no CPU affinity pinning. Builds and other
validation finished before timing began.

Each table entry is the median of **two run statistics per arm** (one ABBA
block), not a pooled percentile or confidence interval. Each timing statistic
contains ten post-warmup updates. Byte totals include all twelve updates,
handshake and both directions. Latency is milliseconds from after fixture
encoding to viewer CPU preparation, as defined above.

| Workload | Mbps | Total RFB bytes, baseline → candidate | Byte ratio | p50 ms, baseline → candidate | p95 ms, baseline → candidate |
| --- | ---: | ---: | ---: | ---: | ---: |
| Sparse desktop | 1 | 12,102 → 8,365 | 1.45x | 4.48 → 3.81 | 7.81 → 6.71 |
| Sparse desktop | 3 | 12,102 → 8,365 | 1.45x | 3.43 → 3.27 | 5.91 → 5.36 |
| Sparse desktop | 10 | 12,102 → 8,360 | 1.45x | 3.73 → 2.40 | 5.70 → 4.91 |
| Sparse desktop | 50 | 12,097 → 8,365 | 1.45x | 2.49 → 2.82 | 4.90 → 6.31 |
| Synthetic texture | 1 | 4,712,094 → 244,844 | 19.25x | 3155.59 → 104.39 | 3162.59 → 261.04 |
| Synthetic texture | 3 | 4,712,094 → 380,583 | 12.38x | 1056.43 → 88.21 | 1065.59 → 94.04 |
| Synthetic texture | 10 | 4,712,094 → 380,583 | 12.38x | 321.45 → 28.90 | 325.36 → 31.49 |
| Synthetic texture | 50 | 4,712,094 → 380,583 | 12.38x | 69.41 → 9.10 | 71.68 → 11.17 |

At 1 Mbps, both texture candidate runs actually changed from requested JPEG
6 to 2. The resulting **94.80% byte reduction (19.25x)** and **30.23x p50 /
12.12x p95 latency ratios** apply to this fixture only. At 3/10/50 Mbps the
short texture runs retained JPEG 6. They do not demonstrate sustained Auto
upgrade behavior; that behavior has separate real-client wire regressions.

The texture gain trades fidelity for bandwidth. Pillow reconstruction measured
RMSE **11.12** / PSNR **27.21 dB** at 1 Mbps, and RMSE **9.30** / PSNR
**28.76 dB** at the other rates (8-bit RGB). The desktop fixture used lossless
Tight and measured zero encoder reconstruction error. Neither metric certifies
visual readability, exact viewer output for the benchmark, or real-server
behavior.

Desktop traffic fell about **30.9%**, but latency is near the five-millisecond
CPU-consumer tick and is not consistently better. At 50 Mbps its p95 increased
from **4.90 to 6.31 ms**. The small run count and shared host do not establish a
robust general desktop latency improvement. The recorded
`cpu_updates_per_second` is a network-paced CPU-completion delivery rate; it
is not isolated decoder throughput or displayed FPS.

**No workload established 300x, native display performance, or production VNC
interoperability.** These results must not be advertised as TigerVNC/x11vnc,
macOS Screen Sharing, 4K desktop, WAN RTT/loss, or GPU acceptance.

The [machine-readable results](adaptive-bandwidth-results.json) include the
full matrix, each run's statistics, negotiations, environment and source/blob
provenance. The [compressed raw evidence](adaptive-bandwidth-raw.json.gz)
contains every per-update send record and CPU sample; hashes are in the results
file. To inspect it, run:

```bash
gzip -dc docs/research/adaptive-bandwidth-raw.json.gz > /tmp/ironvnc-bandwidth-raw.json
```

Executable SHA256:

```text
baseline  1cfab5ed6332d2a201a22000e686b7ed6c2b787007acf018822a2e1efd176bd8
candidate f421ae7fbb923a64b4ea5a81b6f07a42943516cfafc80a807fbfc5ffea367a9d
```

## Validation and remaining boundaries

On the same local Linux toolchain and locked dependencies:

| Check | Baseline | Candidate |
| --- | --- | --- |
| `cargo fmt --all -- --check` | Exit 0 | Exit 0 |
| `cargo test --locked --release --all-targets --jobs 2` | 131 passed | 153 passed |
| `cargo build --locked --release --bin ironvnc --jobs 2` | Exit 0 | Exit 0 |
| `python3 scripts/rfb_fixture.py --binary <binary>` | All 15 cases passed | All 15 cases passed |
| `cargo clippy --locked --release --all-targets --jobs 2 -- -D warnings` | Exit 101, 18 existing source sites | Exit 101, the same 18 sites; no new findings |
| `python3 scripts/bandwidth_bench.py --self-test` | Harness check | Exit 0 |

Both full Rust runs had zero failed, ignored or filtered tests. New tests cover
initial and live negotiation, fragmented updates, actual JPEG dimensions/alpha
and RGB error, persistent Tight/ZRLE state, fallback encodings, automatic
downgrade and recovery, idle Lossless refresh, clipboard renegotiation, byte
accounting and CLI validation. Existing resize, cancellation and backpressure
regressions also pass. The controller's standalone ten-test run passed; a
scratch-only mutant restoring the old byte-only eligibility failed the new
compact-frame recovery test (one failed, nine filtered, exit 101).

Strict Clippy remains failing; no lint was suppressed and no existing warning
was presented as fixed. Baseline and candidate source sites were compared by
diagnostic code, file, message and source text, retaining duplicate sites in
the same file. The Windows-only `winresource` manifest warning on Linux is
also present in both builds.

No native GUI/GPU interaction, real remote desktop, macOS/Windows execution,
merge, deployment or release is established by this local validation. Hosted
CI and external reviews are separate from these measurements.

## Primary sources and provenance

- [RFC 6143, SetEncodings and FramebufferUpdateRequest](https://www.rfc-editor.org/rfc/rfc6143.html#section-7.5.2): server preferences, Raw fallback, incremental requests and multiple-request semantics.
- [Community RFB extensions, commit 3e750973](https://github.com/rfbproto/rfbproto/blob/3e750973cfce804d2885e6c44127dc5727f1a211/rfbproto.rst): Tight, JPEG quality, compression level, persistent streams and repeated Extended Clipboard CAPS.
- [noVNC core/rfb.js, commit e8b5024d](https://github.com/novnc/noVNC/blob/e8b5024d4603587b29ffede4fbd28b1fa2939829/core/rfb.js): behavior reference for CopyRect/Tight preference and complete live capability lists (MPL-2.0).
- [TigerVNC CConn.cxx, commit 5a35119f](https://github.com/TigerVNC/tigervnc/blob/5a35119f14854a2d0a5ceb5d5c039e874c126426/vncviewer/CConn.cxx): behavior reference for adaptive Tight quality (GPL-2.0-or-later).

The controller and integration are independent implementations. No upstream
source was copied or translated, and no GPL code was incorporated.
