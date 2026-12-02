#!/usr/bin/env python3
"""Paired real-client / synthetic-RFB bandwidth benchmark, without a GUI or GPU.

Requires Pillow. The server honors encoding order and Tight JPEG quality hints,
uses persistent zlib streams, and serializes framebuffer bytes at a fixed rate.
JPEG quality numbers are fixture-specific (10 + 10 * the RFB quality level).
Reconstruction error is measured with Pillow on the server's encoded JPEG, not
on the viewer's pixels. This is neither a real desktop nor a displayed-FPS test.
Loopback pacing adds no WAN round-trip delay or packet loss. The fixture uses
basic lossless Tight and raw ZRLE tiles, not a real server's encoding heuristics.
Both arms use zlib level 6; compression hints are recorded but not applied.
"""
import argparse
import concurrent.futures
import hashlib
import io
import json
import math
import os
from pathlib import Path
import platform
import random
import socket
import struct
import subprocess
import time
import zlib

from PIL import Image, ImageChops, ImageDraw, __version__ as PILLOW_VERSION

PIXEL_FORMAT = struct.pack(">BBBBHHHBBB3x", 32, 24, 0, 1, 255, 255, 255, 16, 8, 0)


class MeteredSocket:
    """RFB stream bytes, including negotiation; excludes TCP/IP framing."""
    def __init__(self, conn, totals):
        self.conn, self.totals = conn, totals

    def recv(self, size):
        data = self.conn.recv(size)
        self.totals["client_stream_bytes"] += len(data)
        return data

    def sendall(self, data):
        self.conn.sendall(data)
        self.totals["server_stream_bytes"] += len(data)


def exact(conn, size):
    data = bytearray()
    while len(data) < size:
        part = conn.recv(size - len(data))
        if not part:
            raise EOFError(f"EOF after {len(data)}/{size} bytes")
        data.extend(part)
    return bytes(data)


def compact(length):
    if not 0 <= length <= 0x3FFFFF:
        raise ValueError("Tight compact length exceeds 22 bits")
    data = bytearray([length & 0x7F])
    if length > 0x7F:
        data[0] |= 0x80
        data.append((length >> 7) & 0x7F)
        if length > 0x3FFF:
            data[1] |= 0x80
            data.append(length >> 14)
    return bytes(data)


def make_updates(workload, width, height, count):
    """Fixed seed; all pixels and update rectangles are identical in both arms."""
    if workload == "texture":
        noise = random.Random(20261202).randbytes(width * height)
        pixels = bytearray(width * height * 3)
        for y in range(height):
            for x in range(width):
                p = (y * width + x) * 3
                # Correlated grain over smooth colour surfaces; still synthetic,
                # not a photograph or a claim about typical desktop content.
                grain = (noise[y * width + x] - 128) // 6
                values = (50 + 110 * x / width + 40 * math.sin(y / 37),
                          40 + 130 * y / height + 30 * math.sin(x / 71),
                          80 + 55 * math.cos((x + y) / 55) + 35 * math.sin(x / 33))
                for channel, value in enumerate(values):
                    pixels[p + channel] = max(0, min(255, round(value) + grain))
        base = Image.frombytes("RGB", (width, height), bytes(pixels))
        return [(0, 0, ImageChops.offset(base, sequence * 7, sequence * 3))
                for sequence in range(count)]
    desktop = Image.new("RGB", (width, height), "#20252e")
    draw = ImageDraw.Draw(desktop)
    draw.rectangle((12, 12, width - 12, height - 12), fill="#f4f5f7")
    draw.rectangle((12, 12, width - 12, 38), fill="#386797")
    draw.text((22, 18), "Synthetic code editor", fill="white")
    for row, y in enumerate(range(48, height - 20, 18)):
        draw.text((22, y), f"{row:02d}  let value = calculate(input);", fill="#20252e")
    updates = [(0, 0, desktop.copy())]
    w, h = min(160, width - 32), min(32, height - 64)
    for sequence in range(1, count):
        x = 20 + (sequence % 2) * max(0, (width - w - 40) // 2)
        y = 48 + (sequence * 18) % max(1, height - h - 64)
        draw.rectangle((x, y, x + w - 1, y + h - 1), fill="#f4f5f7")
        draw.text((x + 2, y + 4), f"update {sequence:03d}: ready", fill="#20252e")
        updates.append((x, y, desktop.crop((x, y, x + w, y + h))))
    return updates


class Encoder:
    def __init__(self, workload):
        self.workload = workload
        self.encodings = []
        self.zrle = zlib.compressobj(6)
        self.tight = zlib.compressobj(6)

    def settings(self):
        encoding = next((value for value in self.encodings if value in (7, 16, 0)), None)
        if encoding is None:
            raise AssertionError("fixture requires Tight, ZRLE, or Raw")
        quality = next((value + 32 for value in self.encodings if -32 <= value <= -23), None)
        return encoding, quality

    def packet(self, update):
        x, y, source = update
        width, height = source.size
        encoding, quality = self.settings()
        rgb = source.tobytes()
        sse = 0
        jpeg = encoding == 7 and quality is not None and self.workload == "texture"
        if jpeg:
            output = io.BytesIO()
            source.save(output, format="JPEG", quality=10 + quality * 10, subsampling=2)
            encoded = output.getvalue()
            payload = b"\x90" + compact(len(encoded)) + encoded
            reconstructed = Image.open(io.BytesIO(encoded)).convert("RGB")
            histogram = ImageChops.difference(source, reconstructed).histogram()
            sse = sum((value % 256) ** 2 * frequency
                      for value, frequency in enumerate(histogram))
        elif encoding == 7:
            if len(rgb) < 12:
                payload = b"\x00" + rgb
            else:
                encoded = self.tight.compress(rgb) + self.tight.flush(zlib.Z_SYNC_FLUSH)
                payload = b"\x00" + compact(len(encoded)) + encoded
        elif encoding == 16:
            tiles = bytearray()
            for ty in range(0, height, 64):
                for tx in range(0, width, 64):
                    # ZRLE raw tile; the compact pixel is little-endian BGR.
                    tile = source.crop((tx, ty, min(tx + 64, width), min(ty + 64, height)))
                    tiles.append(0)
                    tiles.extend(tile.tobytes("raw", "BGR"))
            encoded = self.zrle.compress(tiles) + self.zrle.flush(zlib.Z_SYNC_FLUSH)
            payload = struct.pack(">I", len(encoded)) + encoded
        else:
            payload = source.tobytes("raw", "BGRX")
        packet = (b"\x00\x00\x00\x01" + struct.pack(">HHHHi", x, y, width, height, encoding)
                  + payload)
        return packet, {"encoding": encoding, "quality_hint": quality,
                        "jpeg": jpeg, "encoder_reconstruction_sse": sse,
                        "rgb_samples": len(rgb)}


def read_request(conn, encoder, negotiations):
    while True:
        message = exact(conn, 1)[0]
        if message == 2:
            header = exact(conn, 3)
            count = struct.unpack(">H", header[1:])[0]
            if count > 256:
                raise AssertionError("unbounded encoding list")
            encoder.encodings = list(struct.unpack(f">{count}i", exact(conn, count * 4)))
            negotiations.append(list(encoder.encodings))
        elif message == 3:
            return exact(conn, 9)
        elif message in (4, 5):
            exact(conn, 7 if message == 4 else 5)
        else:
            raise AssertionError(f"unexpected client message {message}")


def paced_send(conn, packet, mbps):
    # Deliver the message type first so receive timing includes serialization of
    # even a small compressed update. This excludes time waiting for a change.
    conn.sendall(packet[:1])
    start = time.monotonic()
    rate = mbps * 1_000_000 / 8
    for offset in range(1, len(packet), 4096):
        end = min(offset + 4096, len(packet))
        delay = start + (end - 1) / rate - time.monotonic()
        if delay > 0:
            time.sleep(delay)
        conn.sendall(packet[offset:end])


def serve(listener, updates, workload, args, rows, negotiations, totals):
    with listener.accept()[0] as socket_conn:
        socket_conn.settimeout(args.timeout)
        socket_conn.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        conn = MeteredSocket(socket_conn, totals)
        conn.sendall(b"RFB 003.008\n")
        assert exact(conn, 12) == b"RFB 003.008\n"
        conn.sendall(b"\x01\x01")
        assert exact(conn, 1) == b"\x01"
        conn.sendall(bytes(4))
        assert exact(conn, 1) == b"\x01"
        name = b"IronVNC synthetic bandwidth fixture"
        conn.sendall(struct.pack(">HH", args.width, args.height) + PIXEL_FORMAT
                     + struct.pack(">I", len(name)) + name)
        assert exact(conn, 4) == bytes(4)
        assert exact(conn, 16) == PIXEL_FORMAT
        encoder = Encoder(workload)
        framebuffer = Image.new("RGB", (args.width, args.height))
        for sequence, update in enumerate(updates, 1):
            request = read_request(conn, encoder, negotiations)
            assert struct.unpack(">HHHH", request[1:]) == (0, 0, args.width, args.height)
            assert request[0] in (0, 1)
            x, y, pixels = update
            framebuffer.paste(pixels, (x, y))
            requested_update = update if request[0] else (0, 0, framebuffer)
            encoding_started = time.monotonic_ns()
            packet, details = encoder.packet(requested_update)
            encode_ns = time.monotonic_ns() - encoding_started
            sent = time.time_ns()
            paced_send(conn, packet, args.current_mbps)
            rows.append({"sequence": sequence, "sent_unix_ns": sent,
                         "send_done_unix_ns": time.time_ns(), "wire_bytes": len(packet),
                         "request_incremental": bool(request[0]),
                         "fixture_encode_ns": encode_ns, **details})
        try:
            while conn.recv(4096):
                pass
        except ConnectionResetError:
            pass


def quantiles(values):
    ordered = sorted(values)
    return {"n": len(values), **{name: ordered[math.ceil(len(values) * fraction) - 1]
                                 if ordered else None
                                 for name, fraction in (("p50", .5), ("p95", .95))}}


def run(binary, arm, updates, workload, args, output, run_id):
    source, negotiations = [], []
    totals = {"client_stream_bytes": 0, "server_stream_bytes": 0}
    error = None
    command = [str(Path(binary).resolve()), "--profile-cpu", "--host", "127.0.0.1",
               "--profile-updates", str(args.updates), "--profile-refresh-ms", "5"]
    if arm == "candidate":
        command += ["--quality", args.quality]
    started = time.monotonic()
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        listener.settimeout(args.timeout)
        command += ["--port", str(listener.getsockname()[1])]
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            future = pool.submit(serve, listener, updates, workload, args, source, negotiations, totals)
            try:
                result = subprocess.run(command, capture_output=True, text=True,
                                        timeout=args.timeout, env=dict(os.environ, IRONVNC_PROFILE="1"))
                stdout, stderr, returncode = result.stdout, result.stderr, result.returncode
            except (OSError, subprocess.TimeoutExpired) as exc:
                stdout, stderr, returncode, error = "", str(exc), None, "viewer launch/timeout"
                listener.close()
            try:
                future.result(timeout=args.timeout)
            except Exception as exc:
                error = f"{error + '; ' if error else ''}{type(exc).__name__}: {exc}"
    samples = []
    for line in stdout.splitlines():
        try:
            row = json.loads(line)
            if isinstance(row, dict) and row.get("type") == "update":
                samples.append(row)
        except json.JSONDecodeError:
            pass
    measured = samples[args.warmup:]
    by_sequence = {row["sequence"]: row for row in source}
    valid = (returncode == 0 and error is None and len(samples) == args.updates
             and [row["sequence"] for row in samples] == list(range(1, args.updates + 1))
             and len(source) == args.updates)
    delays = [(row["completed_unix_ns"] - by_sequence[row["sequence"]]["sent_unix_ns"]) / 1e6
              for row in measured if row["sequence"] in by_sequence]
    valid = valid and len(delays) == len(measured) and all(value >= 0 for value in delays)
    encoded = source[args.warmup:]
    sse = sum(row["encoder_reconstruction_sse"] for row in encoded)
    count = sum(row["rgb_samples"] for row in encoded)
    rmse = math.sqrt(sse / count) if count else None
    delta = measured[-1]["completed_unix_ns"] - measured[0]["completed_unix_ns"] if len(measured) > 1 else 0
    summary = {"run": run_id, "arm": arm, "workload": workload, "mbps": args.current_mbps,
               "width": args.width, "height": args.height, "complete": valid,
               "returncode": returncode, "error": error, "updates": len(samples),
               "wire_bytes_all_updates": sum(row["wire_bytes"] for row in source),
               "wire_bytes_after_warmup": sum(row["wire_bytes"] for row in encoded),
               **totals,
               "source_sent_to_cpu_ms": quantiles(delays),
               "fixture_encode_ms": quantiles([row["fixture_encode_ns"] / 1e6 for row in encoded]),
               "cpu_updates_per_second": (len(measured) - 1) * 1e9 / delta if delta > 0 else None,
               "encoder_reconstruction_rmse": rmse,
               "encoder_reconstruction_psnr_db": 20 * math.log10(255 / rmse) if rmse else None,
               "lossless_encoder_reconstruction": sse == 0 and count > 0,
               "elapsed_seconds": time.monotonic() - started, "negotiations": negotiations,
               "source": source, "samples": samples}
    (output / f"{run_id}.stdout.jsonl").write_text(stdout)
    (output / f"{run_id}.stderr.txt").write_text(stderr)
    (output / f"{run_id}.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(json.dumps({key: value for key, value in summary.items()
                      if key not in ("source", "samples", "negotiations")}), flush=True)
    return summary


def self_test():
    assert compact(0) == b"\x00" and compact(127) == b"\x7f"
    assert compact(128) == b"\x80\x01" and compact(16384) == b"\x80\x80\x01"
    assert compact(0x3FFFFF) == b"\xff\xff\xff"
    encoder = Encoder("desktop")
    encoder.encodings = [1, 7, 16, -26]
    assert encoder.settings() == (7, 6)
    encoder.encodings = [16, 7]
    assert encoder.settings() == (16, None)  # Full replacement clears old hints.
    decoder = zlib.decompressobj()
    for color in ((12, 34, 56), (78, 90, 12)):
        source = Image.new("RGB", (2, 2), color)
        packet, details = encoder.packet((0, 0, source))
        size = struct.unpack(">I", packet[16:20])[0]
        assert size == len(packet) - 20
        assert decoder.decompress(packet[20:]) == b"\x00" + bytes(reversed(color)) * 4
        assert details["encoder_reconstruction_sse"] == 0
    assert quantiles([4, 1, 3, 2]) == {"n": 4, "p50": 2, "p95": 4}
    client, server = socket.socketpair()
    with client, server:
        first, second = [16, 7, -26], [7, 16]
        for encodings in (first, second):
            client.sendall(struct.pack(">BBH", 2, 0, len(encodings))
                           + struct.pack(f">{len(encodings)}i", *encodings))
        client.sendall(struct.pack(">BBHHHH", 3, 1, 0, 0, 160, 100))
        negotiations = []
        request = read_request(server, encoder, negotiations)
        assert request == struct.pack(">BHHHH", 1, 0, 0, 160, 100)
        assert negotiations == [first, second] and encoder.settings() == (7, None)
    for workload in ("desktop", "texture"):
        left = make_updates(workload, 160, 100, 3)
        right = make_updates(workload, 160, 100, 3)
        assert [(x, y, image.tobytes()) for x, y, image in left] == [
            (x, y, image.tobytes()) for x, y, image in right]
    print("PASS: compact lengths, negotiation replacement, persistent ZRLE pixels, percentiles, deterministic inputs")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline")
    parser.add_argument("--candidate")
    parser.add_argument("--output", type=Path)
    parser.add_argument("--quality", choices=("auto", "high", "balanced", "low", "lossless"), default="auto")
    parser.add_argument("--mbps", type=float, nargs="+", default=[3, 10, 50])
    parser.add_argument("--workloads", nargs="+", choices=("desktop", "texture"), default=["desktop", "texture"])
    parser.add_argument("--width", type=int, default=640)
    parser.add_argument("--height", type=int, default=360)
    parser.add_argument("--updates", type=int, default=12)
    parser.add_argument("--warmup", type=int, default=2)
    parser.add_argument("--blocks", type=int, default=1, help="ABBA blocks per workload/rate")
    parser.add_argument("--timeout", type=float, default=60)
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        self_test()
        return
    if not all((args.baseline, args.candidate, args.output)):
        parser.error("--baseline, --candidate, and --output are required")
    if not (160 <= args.width <= 2048 and 100 <= args.height <= 2160
            and 3 <= args.updates <= 200 and 0 <= args.warmup < args.updates - 1
            and args.width * args.height * args.updates * 3 <= 256 * 1024 * 1024
            and args.blocks >= 1 and all(math.isfinite(rate) and rate > 0 for rate in args.mbps)):
        parser.error("invalid dimensions/count/rate, or retained source pixels exceed 256 MiB")
    args.output.mkdir(parents=True, exist_ok=False)
    metadata = {"baseline": str(Path(args.baseline).resolve()), "candidate": str(Path(args.candidate).resolve()),
                "binary_sha256": {arm: hashlib.sha256(Path(binary).read_bytes()).hexdigest()
                                  for arm, binary in (("baseline", args.baseline), ("candidate", args.candidate))},
                "script_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
                "python": platform.python_version(), "platform": platform.platform(),
                "pillow": PILLOW_VERSION, "zlib": zlib.ZLIB_RUNTIME_VERSION,
                "settings": {key: getattr(args, key) for key in
                             ("width", "height", "updates", "warmup", "blocks", "mbps", "quality")},
                "fixture_zlib_level": 6, "profile_refresh_ms": 5, "source_seed": 20261202,
                "compression_hint_policy": "recorded in SetEncodings; fixed zlib level 6 in both arms",
                "jpeg_quality_mapping": "10 + 10 * RFB level, 4:2:0; synthetic fixture policy",
                "scope": "RFB framebuffer bytes and real viewer CPU completion; no GUI/GPU",
                "network_scope": "paced loopback writes; no added WAN RTT or packet loss",
                "quality_scope": "Pillow decoder reconstruction of server JPEG; not viewer pixel measurement",
                "source_sha256": {}, "runs": []}
    for workload in args.workloads:
        updates = make_updates(workload, args.width, args.height, args.updates)
        digest = hashlib.sha256()
        for x, y, source in updates:
            digest.update(struct.pack(">HHHH", x, y, *source.size) + source.tobytes())
        metadata["source_sha256"][workload] = digest.hexdigest()
        for rate in args.mbps:
            args.current_mbps = rate
            for block in range(args.blocks):
                for order, arm in enumerate(("baseline", "candidate", "candidate", "baseline")):
                    run_id = f"{workload}-{rate:g}mbps-{block}-{order}-{arm}"
                    result = run(getattr(args, arm), arm, updates, workload, args, args.output, run_id)
                    metadata["runs"].append({key: value for key, value in result.items()
                                             if key not in ("source", "samples")})
                    (args.output / "results.json").write_text(json.dumps(metadata, indent=2) + "\n")
                    if not result["complete"]:
                        raise SystemExit(f"incomplete run: {run_id}; results retained, comparison aborted")


if __name__ == "__main__":
    main()
