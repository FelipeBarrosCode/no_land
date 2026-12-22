#!/usr/bin/env python3
"""Measure download capacity and score a completed restore on the same Linux VM."""
import argparse
import concurrent.futures
import json
import math
from pathlib import Path
import sqlite3
import statistics
import subprocess
import time
import uuid


def boot():
    return Path("/proc/sys/kernel/random/boot_id").read_text().strip()


ENDPOINTS = {
    "cloudflare": ("https://speed.cloudflare.com/__down?bytes=25000000", 25_000_000),
    "ovh": ("https://proof.ovh.net/files/100Mb.dat", 104_857_600),
    "rust-cdn": ("https://static.rust-lang.org/dist/rustc-1.94.1-x86_64-unknown-linux-gnu.tar.xz", 78_645_148),
}


def download(pack, endpoint):
    if pack is None:
        url, size = ENDPOINTS[endpoint]
        if endpoint == "cloudflare":
            url += f"&id={uuid.uuid4()}"
        command = ["curl", "-q", "-fsS", "--max-time", "60", url]
    else:
        # One whole encrypted object. Use only an already configured remote.
        command = ["rclone", "cat", "--retries", "1", "--", pack]
    with subprocess.Popen(command, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL if pack else None) as p:
        count = 0
        for block in iter(lambda: p.stdout.read(1024 * 1024), b""):
            count += len(block)
        if p.wait() or not count or (pack is None and count != size):
            raise ValueError("Incomplete download; check endpoint or rclone access")
        return count


def probe(packs, width, waves=1, endpoint="cloudflare"):
    samples = []
    with concurrent.futures.ThreadPoolExecutor(width) as pool:
        for i in range(3):
            inputs = packs[i * width:(i + 1) * width] if packs else [None] * width
            start = time.monotonic()
            size = 0
            for _ in range(waves):
                size += sum(pool.map(download, inputs, [endpoint] * width))
                if time.monotonic() - start >= 5:
                    break
            seconds = time.monotonic() - start
            samples.append(dict(bytes=size, seconds=seconds, mbps=size * 8e-6 / seconds))
    return dict(samples=samples, median_mbps=statistics.median(s["mbps"] for s in samples),
                short_samples=any(s["seconds"] < 5 for s in samples))


def score(io, elapsed, baselines):
    size = io.get("delivered_bytes", io.get("provider_bytes", 0))
    if size <= 0 or elapsed <= 0:
        raise ValueError("Need a timed remote restore, not an all-local reuse")
    phases = {k: io.get(f"pipeline_{k}_us") for k in ("setup", "transfer", "finalize")}
    durations = {"delivery": io.get("delivery_span_us"), "transfer": phases["transfer"],
                 "operation": elapsed * 1_000_000}
    if all(v is not None for v in phases.values()):
        durations["pipeline"] = sum(phases.values())
    rates = {}
    limits = {}
    for name, mbps in baselines.items():
        if not math.isfinite(mbps) or mbps <= 0:
            raise ValueError("Expected positive Mbps")
        limits[name] = dict(mbps=mbps, ideal_seconds=size * 8e-6 / mbps)
    for stage, us in durations.items():
        if us and us > 0:
            mbps = size * 8 / us
            rates[stage] = dict(seconds=us / 1e6, mbps=mbps,
                                percent={k: 100 * mbps / v for k, v in baselines.items()})
    return dict(bytes=size, byte_source="pack_delivery" if "delivered_bytes" in io else "provider_including_metadata",
                stream_restarts=io.get("stream_restarts"),
                phases_us=phases, baselines=limits, rates=rates,
                post_delivery_us=io.get("post_delivery_us"), readback_bytes=io.get("readback_bytes"))


def report(args):
    baseline = json.loads(args.baseline.read_text())
    if baseline["boot"] != boot() or baseline["instance"] != args.instance:
        raise ValueError("Different instance or boot; repeat the baseline")
    db = sqlite3.connect(args.db.resolve().as_uri() + "?mode=ro", uri=True)
    try:
        row = db.execute("""SELECT o.created_at, o.updated_at, o.detail_json, r.metrics_json
            FROM operations o LEFT JOIN operation_runtime r USING(operation_id)
            WHERE o.operation_id=? AND o.kind='restore' AND o.state='COMPLETED'""",
                         (str(args.operation),)).fetchone()
    finally:
        db.close()
    if not row or row[0] < baseline["finished"]:
        raise ValueError("Expected a successful restore started after the probe")
    start, end, detail, metrics = row
    limits = {"network": baseline["network"]["median_mbps"]}
    if "provider" in baseline:
        limits["provider"] = baseline["provider"]["median_mbps"]
    if args.advertised_mbps is not None:
        limits["advertised"] = args.advertised_mbps
    io = json.loads(detail).get("pipeline", {}).get("io", {})
    if "delivered_bytes" not in io:
        io["provider_bytes"] = json.loads(metrics or "{}").get("bytes_downloaded", 0)
    result = score(io, end - start, limits)
    return dict(instance=args.instance, operation=str(args.operation),
                baseline_age_seconds=start - baseline["finished"],
                short_samples=any(baseline[k]["short_samples"] for k in ("network", "provider")
                                  if k in baseline), **result)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--instance", type=int, required=True)
    commands = parser.add_subparsers(dest="mode", required=True)
    test = commands.add_parser("probe")
    test.add_argument("--endpoint", choices=ENDPOINTS, default="cloudflare")
    test.add_argument("--streams", type=int, choices=range(1, 17), default=4)
    test.add_argument("--max-waves", type=int, choices=range(1, 33), default=1,
                      help="Stop each network sample after 5 seconds or this many waves")
    test.add_argument("--packs", type=Path, help="One configured rclone remote:pack per line")
    compare = commands.add_parser("report")
    compare.add_argument("baseline", type=Path)
    compare.add_argument("operation", type=uuid.UUID)
    compare.add_argument("--db", type=Path, default=Path("/var/lib/noland/state/state.db"))
    compare.add_argument("--advertised-mbps", type=float)
    args = parser.parse_args()
    try:
        if args.mode == "probe":
            packs = args.packs.read_text().splitlines() if args.packs else []
            if args.packs and (len(packs) != 3 * args.streams or len(set(packs)) != len(packs)
                               or any(":" not in p for p in packs)):
                parser.error("Expected 3 × streams distinct remote pack paths")
            output = dict(instance=args.instance, boot=boot(), streams=args.streams,
                          endpoint=args.endpoint,
                          network=probe([], args.streams, args.max_waves, args.endpoint))
            if packs:
                output["provider"] = probe(packs, args.streams)
            output["finished"] = int(time.time())
        else:
            output = report(args)
        print(json.dumps(output, indent=2, allow_nan=False))
    except (ValueError, KeyError, OSError, sqlite3.Error) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
