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

Measured results and the final validation record are added after execution.

## Primary sources and provenance

- [RFC 6143, SetEncodings and FramebufferUpdateRequest](https://www.rfc-editor.org/rfc/rfc6143.html#section-7.5.2): server preferences, Raw fallback, incremental requests and multiple-request semantics.
- [Community RFB extensions, commit 3e750973](https://github.com/rfbproto/rfbproto/blob/3e750973cfce804d2885e6c44127dc5727f1a211/rfbproto.rst): Tight, JPEG quality, compression level, persistent streams and repeated Extended Clipboard CAPS.
- [noVNC core/rfb.js, commit e8b5024d](https://github.com/novnc/noVNC/blob/e8b5024d4603587b29ffede4fbd28b1fa2939829/core/rfb.js): behavior reference for CopyRect/Tight preference and complete live capability lists (MPL-2.0).
- [TigerVNC CConn.cxx, commit 5a35119f](https://github.com/TigerVNC/tigervnc/blob/5a35119f14854a2d0a5ceb5d5c039e874c126426/vncviewer/CConn.cxx): behavior reference for adaptive Tight quality (GPL-2.0-or-later).

The controller and integration are independent implementations. No upstream
source was copied or translated, and no GPL code was incorporated.
