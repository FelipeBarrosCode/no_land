"""Record the next Docker restore's native timings and Linux resource counters.

Usage: python3 measure-container-restore.py RENTAL_ID NEW_OUTPUT_DIRECTORY
Read-only access to agent state; no cloud credentials or manifest contents.
Runs for at most one hour and stops after the first new restore terminates.
"""
import json
import os
from pathlib import Path
import sqlite3
import sys
import time


def text(path):
    try:
        return Path(path).read_text()
    except OSError:
        return None


def resources():
    processes = []
    for path in Path("/proc").iterdir():
        if not path.name.isdecimal():
            continue
        name = (text(path / "comm") or "").strip()
        if name not in ("noland-state-ag", "noland-state-agent", "rclone", "pipewire", "pipewire-pulse"):
            continue
        processes.append(dict(pid=int(path.name), name=name, io=text(path / "io"),
                              stat=text(path / "stat")))
    return dict(processes=processes, cpu=text("/proc/stat"), network=text("/proc/net/dev"),
                io_pressure=text("/proc/pressure/io"), cpu_pressure=text("/proc/pressure/cpu"),
                memory=text("/proc/meminfo"))

def stream_totals(db, operation):
    """Retained per-pack snapshots; cumulative transfer times overlap workers."""
    keys = ("network_wait_us", "consumer_us", "process_exit_wait_us",
            "limiter_wait_us", "retry_wait_us", "idle_restarts", "slow_restarts",
            "exit_restarts")
    totals = {key: 0 for key in keys}
    phases = {}
    count = 0
    for row in db.execute(
            "SELECT json_extract(detail_json,'$.stream') FROM sync_journal_items "
            "WHERE operation_id=?", (operation,)):
        if row[0] is None:
            continue
        value = json.loads(row[0])
        count += 1
        phase = value.get("phase", "unknown")
        phases[phase] = phases.get(phase, 0) + 1
        for key in keys:
            totals[key] += value.get(key, 0)
    return dict(items_with_diagnostics=count, phases=phases, totals=totals,
                note="Cumulative per-transfer timings; not additive wall time or raw socket timings.")


def measure(instance, directory):
    meta = json.loads(Path("/opt/noland/runtime/manifest.json").read_text())
    if not instance.isdecimal() or str(meta["instance_id"]) != instance:
        raise RuntimeError("Managed rental identity mismatch")
    os.umask(0o077)
    output = Path(directory)
    output.mkdir(mode=0o700, parents=False, exist_ok=False)
    db = sqlite3.connect("file:/var/lib/noland/state/state.db?mode=ro", uri=True, timeout=1)
    db.row_factory = sqlite3.Row
    previous = {row[0] for row in db.execute("SELECT operation_id FROM operations WHERE kind='restore'")}
    print(json.dumps(dict(status="waiting_for_restore", instance=instance,
                          output=str(output))), flush=True)
    operation = None
    started = time.monotonic()
    latest_progress = None
    with (output / "samples.jsonl").open("x") as stream:
        while time.monotonic() - started < 3600:
            rows = db.execute(
                "SELECT o.operation_id,o.state,o.created_at,o.updated_at,o.last_error,"
                "r.progress_json,r.metrics_json FROM operations o "
                "LEFT JOIN operation_runtime r USING(operation_id) "
                "WHERE o.kind='restore' ORDER BY o.created_at DESC LIMIT 20").fetchall()
            if operation is None:
                operation = next((row["operation_id"] for row in rows
                                  if row["operation_id"] not in previous), None)
            row = next((dict(row) for row in rows if row["operation_id"] == operation), None)
            sample = dict(timestamp=time.time(), elapsed_seconds=time.monotonic() - started,
                          resources=resources(), operation=row)
            if row:
                for field in ("progress_json", "metrics_json"):
                    row[field] = json.loads(row[field]) if row[field] else None
                if row["progress_json"]:
                    latest_progress = row["progress_json"]
            stream.write(json.dumps(sample, separators=(",", ":")) + "\n")
            stream.flush()
            if row and row["state"] in ("COMPLETED", "FAILED", "CANCELLED", "ROLLED_BACK"):
                # Completion clears live progress but retains these compact,
                # credential-free diagnostics on the operation itself.
                keys = ("pipeline", "transfer_plan", "remote_metadata", "remote_index_cache_us",
                        "post_commit_cache_us", "repository_admission", "completion",
                        "complete_published_files", "complete_reused_files")
                columns = ",".join(f"json_extract(detail_json,'$.{key}')" for key in keys)
                final = db.execute(f"SELECT {columns} FROM operations WHERE operation_id=?",
                                   (operation,)).fetchone()
                diagnostics = {}
                for key, value in zip(keys, final):
                    if isinstance(value, str) and value.startswith(("{", "[")):
                        value = json.loads(value)
                    diagnostics[key] = value
                (output / "summary.json").write_text(json.dumps(
                    dict(operation=row, diagnostics=diagnostics, last_progress=latest_progress,
                         pack_stream_totals=stream_totals(db, operation),
                         note="Worker timings overlap; do not sum them as wall-clock time."),
                    indent=2))
                print(json.dumps(dict(operation_id=operation, state=row["state"],
                                      output=str(output))), flush=True)
                return
            time.sleep(2)
    raise RuntimeError("Measurement deadline reached; partial samples retained")


if __name__ == "__main__":
    measure(*sys.argv[1:])
