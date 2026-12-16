#!/usr/bin/env python3
"""Cross-platform termrs perf/server smoke harness (stdlib only).

Measures release binary size, CLI startup, full window selftest (optional) and
an isolated `--server --master` instance controlled through the HTTP API
(readiness, /status latency, /panes, /command control, /screenshot, /quit).

Exit code 0 only when every enabled check passes.
"""

import argparse
import hashlib
import http.client
import json
import os
import platform
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def p95(values):
    if not values:
        return None
    ordered = sorted(values)
    idx = min(len(ordered) - 1, int(len(ordered) * 0.95))
    return ordered[idx]


def stats(values):
    if not values:
        return None
    return {
        "n": len(values),
        "min": round(min(values), 3),
        "median": round(statistics.median(values), 3),
        "p95": round(p95(values), 3),
        "max": round(max(values), 3),
    }


def default_bin():
    suffix = ".exe" if os.name == "nt" else ""
    return str(Path("target") / "release" / f"termrs{suffix}")


def sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def run_ok(argv, timeout=30, env=None):
    return subprocess.run(
        argv,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=timeout,
        env=env,
    )


def measure_cli(binary, runs):
    results = {}
    cases = {
        "version": (["--version"], "termrs"),
        "print_default_config": (["--print-default-config"], "[general]"),
    }
    for name, (args, needle) in cases.items():
        times = []
        for i in range(runs):
            t0 = time.perf_counter()
            r = run_ok([binary, *args])
            elapsed = (time.perf_counter() - t0) * 1000
            if r.returncode != 0:
                raise RuntimeError(f"{args} exited {r.returncode}: {r.stderr.decode(errors='replace')[:300]}")
            if needle.encode() not in r.stdout:
                raise RuntimeError(f"{args} output missing {needle!r}")
            if i > 0:  # first run is warm-up
                times.append(elapsed)
        results[name] = stats(times)
        print(f"cli {name:22s} {results[name]}")
    return results


def measure_selftest(binary, runs):
    times = []
    for i in range(max(1, runs)):
        root = Path(tempfile.mkdtemp(prefix="termrs-selftest-"))
        try:
            cfg = root / "config.toml"
            layout = root / "layout.toml"
            logs = root / "logs"
            t0 = time.perf_counter()
            r = run_ok(
                [binary, "--selftest", "--config", str(cfg), "--layout", str(layout), "--debug-dir", str(logs)],
                timeout=60,
            )
            elapsed = (time.perf_counter() - t0) * 1000
            if r.returncode != 0:
                raise RuntimeError(
                    f"selftest exited {r.returncode}: {r.stderr.decode(errors='replace')[:500]} "
                    f"{r.stdout.decode(errors='replace')[:500]}"
                )
            out = r.stdout.decode(errors="replace")
            if "selftest ok" not in out:
                raise RuntimeError(f"selftest output missing marker: {out[:500]}")
            if i > 0 or runs <= 1:
                times.append(elapsed)
        finally:
            shutil.rmtree(root, ignore_errors=True)
    result = stats(times) or {"n": 0, "min": 0, "median": 0, "p95": 0, "max": 0}
    print(f"selftest                   {result}")
    return result


def free_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def http_req(port, method, path, body=None, timeout=5.0):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        headers = {}
        payload = None
        if body is not None:
            payload = json.dumps(body).encode()
            headers["Content-Type"] = "application/json"
        conn.request(method, path, body=payload, headers=headers)
        resp = conn.getresponse()
        data = resp.read()
        return resp.status, dict(resp.getheaders()), data
    finally:
        conn.close()


def wait_tcp(port, proc, deadline):
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"server exited early with {proc.returncode}")
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                return
        except OSError:
            time.sleep(0.02)
    raise RuntimeError("server TCP did not become ready in time")


def wait_status(port, proc, deadline):
    last = None
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"server exited early with {proc.returncode}")
        try:
            code, _, body = http_req(port, "GET", "/status", timeout=1.0)
            if code == 200:
                return body.decode(errors="replace")
            last = f"HTTP {code}"
        except OSError as e:
            last = str(e)
        time.sleep(0.02)
    raise RuntimeError(f"/status never returned 200 ({last})")


def wait_marker(port, marker, proc, deadline):
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"server exited early with {proc.returncode}")
        code, _, body = http_req(port, "GET", "/status", timeout=1.0)
        if code == 200 and marker in body.decode(errors="replace"):
            return True
        time.sleep(0.05)
    return False


def stop_server(proc, port):
    try:
        http_req(port, "POST", "/quit", timeout=2.0)
    except OSError:
        pass
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.terminate()
        try:
            proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            if os.name == "nt":
                subprocess.run(["taskkill", "/PID", str(proc.pid), "/T", "/F"],
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            else:
                proc.kill()
            try:
                proc.wait(timeout=2)
            except subprocess.TimeoutExpired:
                pass


def server_run(binary, default_cfg, status_samples=5):
    root = Path(tempfile.mkdtemp(prefix="termrs-server-"))
    tmp = root / "tmp"
    tmp.mkdir()
    cfg = root / "config.toml"
    layout = root / "layout.toml"
    logs = root / "logs"
    cfg.write_text(default_cfg, encoding="utf-8")
    out_path = root / "stdout.log"
    err_path = root / "stderr.log"
    port = free_port()
    env = os.environ.copy()
    env["TMP"] = str(tmp)
    env["TEMP"] = str(tmp)
    metrics = {}
    proc = None
    out_f = open(out_path, "wb")
    err_f = open(err_path, "wb")
    try:
        t0 = time.perf_counter()
        proc = subprocess.Popen(
            [
                binary,
                "--server", f"127.0.0.1:{port}",
                "--master",
                "--config", str(cfg),
                "--layout", str(layout),
                "--debug-dir", str(logs),
            ],
            stdout=out_f,
            stderr=err_f,
            env=env,
        )
        deadline = time.monotonic() + 45
        wait_tcp(port, proc, deadline)
        metrics["tcp_ready_ms"] = round((time.perf_counter() - t0) * 1000, 3)
        wait_status(port, proc, deadline)
        metrics["status_ready_ms"] = round((time.perf_counter() - t0) * 1000, 3)

        # /panes sanity
        code, _, body = http_req(port, "GET", "/panes")
        if code != 200:
            raise RuntimeError(f"/panes HTTP {code}")
        panes = json.loads(body.decode())
        items = panes.get("panes", [])
        if not items or not any(p.get("focused") and p.get("rows", 0) > 0 and p.get("cols", 0) > 0 for p in items):
            raise RuntimeError(f"/panes unexpected: {panes}")

        # Control round-trip: type echo marker and wait for it in /status.
        marker = f"TERMRS_{os.getpid()}_{int(time.time() * 1000) % 1000000}"
        sent = False
        for _ in range(20):
            code, _, _ = http_req(port, "POST", "/command", {"command": f"echo {marker}"})
            if code == 200:
                sent = True
                break
            time.sleep(0.1)
        if not sent:
            raise RuntimeError("/command failed")
        if not wait_marker(port, marker, proc, time.monotonic() + 15):
            raise RuntimeError("marker not observed in /status")
        metrics["control_ok"] = True

        # /status latency samples
        lat = []
        for _ in range(status_samples):
            t1 = time.perf_counter()
            code, _, _ = http_req(port, "GET", "/status")
            if code != 200:
                raise RuntimeError(f"/status HTTP {code}")
            lat.append((time.perf_counter() - t1) * 1000)
        metrics["status_latency_ms"] = stats(lat)

        # /screenshot PNG sanity
        t1 = time.perf_counter()
        code, headers, png = http_req(port, "GET", "/screenshot", timeout=10.0)
        metrics["screenshot_ms"] = round((time.perf_counter() - t1) * 1000, 3)
        ctype = {k.lower(): v for k, v in headers.items()}.get("content-type", "")
        if code != 200 or "image/png" not in ctype or not png.startswith(b"\x89PNG\r\n\x1a\n"):
            raise RuntimeError(f"/screenshot bad response HTTP {code} {ctype} bytes={len(png)}")
        metrics["screenshot_bytes"] = len(png)

        t1 = time.perf_counter()
        code, _, _ = http_req(port, "POST", "/quit")
        if code != 200:
            raise RuntimeError(f"/quit HTTP {code}")
        try:
            code_exit = proc.wait(timeout=5)
            metrics["quit_ok"] = code_exit == 0
            metrics["quit_ms"] = round((time.perf_counter() - t1) * 1000, 3)
        except subprocess.TimeoutExpired:
            metrics["quit_ok"] = False
    finally:
        out_f.close()
        err_f.close()
        if proc is not None:
            stop_server(proc, port)
        if metrics.get("quit_ok") is None:
            metrics["quit_ok"] = False
        if not metrics.get("quit_ok", True):
            try:
                metrics["server_stderr_tail"] = err_path.read_text(errors="replace")[-500:]
                metrics["server_stdout_tail"] = out_path.read_text(errors="replace")[-300:]
            except OSError:
                pass
        shutil.rmtree(root, ignore_errors=True)
    return metrics


def measure_server(binary, default_cfg, runs):
    runs_metrics = []
    for i in range(runs):
        m = server_run(binary, default_cfg)
        if not m.get("quit_ok"):
            raise RuntimeError(f"server run {i} quit failed: {m}")
        runs_metrics.append(m)
    agg = {
        "runs": runs,
        "tcp_ready_ms": stats([m["tcp_ready_ms"] for m in runs_metrics]),
        "status_ready_ms": stats([m["status_ready_ms"] for m in runs_metrics]),
        "status_latency_ms": stats(
            [m["status_latency_ms"]["median"] for m in runs_metrics]
        ),
        "screenshot_ms": stats([m["screenshot_ms"] for m in runs_metrics]),
        "screenshot_bytes": stats([m["screenshot_bytes"] for m in runs_metrics]),
        "all_ok": all(m.get("control_ok") and m.get("quit_ok") for m in runs_metrics),
    }
    print(f"server                     {agg}")
    return agg


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", default=default_bin(), help="release binary path")
    parser.add_argument("--runs", type=int, default=10, help="CLI timing runs (1 warm-up + runs)")
    parser.add_argument("--server-runs", type=int, default=3, help="full server timing runs")
    parser.add_argument("--json", help="write JSON report here")
    parser.add_argument("--no-server", action="store_true", help="skip full server runs")
    parser.add_argument("--no-selftest", action="store_true", help="skip window selftest")
    args = parser.parse_args()

    binary = str(Path(args.bin).resolve())
    if not os.path.isfile(binary):
        print(f"missing binary: {binary}", file=sys.stderr)
        return 2

    report = {
        "binary": binary,
        "binary_bytes": os.path.getsize(binary),
        "binary_sha256": sha256(binary),
        "platform": platform.platform(),
        "python": platform.python_version(),
    }
    print(f"binary {report['binary_bytes']} bytes sha256={report['binary_sha256'][:16]}")

    default_cfg = run_ok([binary, "--print-default-config"]).stdout.decode(errors="replace")
    report["cli"] = measure_cli(binary, args.runs)
    if not args.no_selftest:
        report["selftest"] = measure_selftest(binary, 1)
    if not args.no_server:
        report["server"] = measure_server(binary, default_cfg, args.server_runs)

    if args.json:
        Path(args.json).write_text(json.dumps(report, indent=2), encoding="utf-8")
        print(f"wrote {args.json}")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception as exc:  # noqa: BLE001 - CLI harness reports failure text
        print(f"HARNESS FAILED: {exc}", file=sys.stderr)
        raise SystemExit(1)
