#!/usr/bin/env python3
"""Run the libFuzzer targets under fixed budgets and report what happened.

    python3 fuzz/campaign.py run --seconds 60
    python3 fuzz/campaign.py replay parse_sql path/to/input
    python3 fuzz/campaign.py self-test

`run` starts from fuzz/seeds, tests/fuzz_regressions and fuzz/corpus. New inputs
go to fuzz/corpus, so a later run resumes from them. It writes summary.md,
summary.json, logs and failures to fuzz/artifacts/campaign.

Exit status: 0 no failure, 1 a target failed, 2 the campaign itself broke.
"""
import argparse
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

FUZZ = Path(__file__).resolve().parent
ROOT = FUZZ.parent
CORPUS = FUZZ / "corpus"
OUT = FUZZ / "artifacts" / "campaign"
TARGETS = ["parse_sql", "execute_sql", "decode_column", "decode_blocks", "catalog", "open_file", "sqlite_import"]

RSS_MB = 2048
MALLOC_MB = 1024
INPUT_TIMEOUT = 10  # seconds one input may run
MAX_LEN = 65536
MINIMIZE_SECONDS = 60
MERGE_SECONDS = 300
GRACE_SECONDS = 120  # extra wall clock before the campaign kills a target
LOG_TAIL = 200_000

OK, CORRECTNESS, TIMEOUT, RESOURCE, INFRA = "completed", "correctness", "timeout", "resource", "infrastructure"


def output(*cmd):
    return subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True, check=True).stdout.strip()


def binary(target):
    host = re.search(r"^host: (.+)$", output("rustc", "-vV"), re.M).group(1)
    return FUZZ / "target" / host / "release" / target


def build(targets):
    for target in targets:
        subprocess.run(["cargo", "+nightly", "fuzz", "build", "-O", "--debug-assertions", target], cwd=ROOT, check=True)


def limits():
    return [f"-timeout={INPUT_TIMEOUT}", f"-rss_limit_mb={RSS_MB}", f"-malloc_limit_mb={MALLOC_MB}"]


def execute(cmd, log, wall):
    """Run one libFuzzer process. Returns (exit code or None if killed, end of the log)."""
    # Database files of file-based targets go to a private directory, in memory where possible.
    shm = "/dev/shm" if os.access("/dev/shm", os.W_OK) else None
    with tempfile.TemporaryDirectory(prefix="sqdb_campaign_", dir=shm) as tmp, open(log, "wb") as f:
        try:
            code = subprocess.run(
                cmd, cwd=ROOT, stdout=f, stderr=subprocess.STDOUT, timeout=wall, env={**os.environ, "TMPDIR": tmp}
            ).returncode
        except subprocess.TimeoutExpired:
            code = None
    with open(log, "rb") as f:
        f.seek(max(0, os.path.getsize(log) - LOG_TAIL))
        return code, f.read().decode("utf-8", "replace")


def classify(code, log):
    """Map a libFuzzer exit to (kind, reason)."""
    if code == 0:
        return OK, "time budget used"
    if code is None:
        return INFRA, "killed at the wall-clock limit"
    # A failed allocation aborts the process, so libFuzzer reports it as a crash.
    alloc = re.search(r"memory allocation of \d+ bytes failed|allocation-size-too-big|out-of-memory \(.*", log)
    if "ERROR: libFuzzer: out-of-memory" in log or alloc:
        return RESOURCE, alloc.group(0) if alloc else "out of memory"
    if "ERROR: libFuzzer: timeout" in log:
        return TIMEOUT, f"one input ran longer than {INPUT_TIMEOUT} s"
    panic = re.search(r"panicked at (.+?):?\n(.*)", log)
    if panic:
        return CORRECTNESS, f"panic at {panic.group(1)}, {panic.group(2).strip()}"
    summary = re.search(r"SUMMARY: (.+)", log)
    if summary and "fuzz target exited" not in summary.group(1):
        return CORRECTNESS, summary.group(1)
    return INFRA, f"exit status {code} without a libFuzzer report"


def last_int(pattern, log):
    found = re.findall(pattern, log, re.M)
    return int(found[-1]) if found else None


def merge_corpus(target, corpus, seed_dirs, logs):
    """Drop corpus files that add no coverage. Keep the old corpus if the merge fails."""
    merged = corpus.with_name(corpus.name + ".merged")
    shutil.rmtree(merged, ignore_errors=True)
    merged.mkdir()
    cmd = [str(binary(target)), "-merge=1", *limits(), str(merged), str(corpus), *map(str, seed_dirs)]
    code, _ = execute(cmd, logs / f"{target}.merge.log", MERGE_SECONDS)
    if code == 0 and any(merged.iterdir()):
        shutil.rmtree(corpus)
        merged.rename(corpus)
        return True
    shutil.rmtree(merged)
    return False


def fuzz(target, seconds, seed, corpus_root, out):
    exe = binary(target)
    corpus = corpus_root / target
    artifacts = out / "failures" / target
    logs = out / "logs"
    for d in (corpus, artifacts, logs):
        d.mkdir(parents=True, exist_ok=True)
    seed_dirs = [d for d in (FUZZ / "seeds" / target, ROOT / "tests" / "fuzz_regressions" / target) if d.is_dir()]
    resumed = sum(1 for _ in corpus.iterdir())

    cmd = [str(exe), *limits(), f"-max_total_time={seconds}", f"-seed={seed}", f"-max_len={MAX_LEN}"]
    if target.endswith("_sql"):
        cmd.append(f"-dict={FUZZ / 'sql.dict'}")
    cmd += ["-print_final_stats=1", f"-artifact_prefix={artifacts}/", str(corpus), *map(str, seed_dirs)]
    result = {"target": target, "seed": seed, "invocation": shlex.join(cmd), "resumed_inputs": resumed}

    start = time.monotonic()
    try:
        code, log = execute(cmd, logs / f"{target}.log", seconds + GRACE_SECONDS)
    except OSError as e:
        code, log = 127, str(e)
    result["elapsed_seconds"] = round(time.monotonic() - start, 1)
    result["result"], result["reason"] = classify(code, log)
    result["executions"] = (
        last_int(r"^stat::number_of_executed_units:\s*(\d+)", log) or last_int(r"^#(\d+)\s", log) or 0
    )
    result["edges_covered"] = last_int(r"\bcov: (\d+)", log)
    with open(logs / f"{target}.log", errors="replace") if (logs / f"{target}.log").exists() else open(os.devnull) as f:
        result["edges_total"] = last_int(r"\((\d+) inline 8-bit counters\)", f.read(65536))

    found = sorted((p for p in artifacts.iterdir() if p.is_file()), key=lambda p: p.stat().st_mtime)
    # libFuzzer also saves slow-unit files, which are not failures.
    found = [p for p in found if p.name.startswith(("crash-", "oom-", "timeout-", "leak-"))]
    if result["result"] not in (OK, INFRA) and found:
        result["input"] = str(found[-1].relative_to(out))
        minimized = found[-1].with_name("minimized-" + found[-1].name)
        # -minimize_crash only shrinks crashes. A slow or large input stays as found.
        if result["result"] == CORRECTNESS:
            cmd = [str(exe), *limits(), "-minimize_crash=1", f"-max_total_time={MINIMIZE_SECONDS}"]
            cmd += [f"-exact_artifact_path={minimized}", str(found[-1])]
            execute(cmd, logs / f"{target}.minimize.log", MINIMIZE_SECONDS + GRACE_SECONDS)
        if minimized.exists():
            # The minimizer accepts any crash, so check that this one is the same.
            again, log = execute([str(exe), *limits(), str(minimized)], logs / f"{target}.replay.log", GRACE_SECONDS)
            if classify(again, log) == (result["result"], result["reason"]):
                result["minimized"] = str(minimized.relative_to(out))
            else:
                minimized.unlink()
        shutil.rmtree(artifacts / "tmp", ignore_errors=True)
    if result["result"] == OK:
        result["corpus_merged"] = merge_corpus(target, corpus, seed_dirs, logs)
    result["corpus_inputs"] = sum(1 for _ in corpus.iterdir())
    return result


def summary(report):
    lines = [
        "# Fuzz campaign",
        "",
        f"Revision `{report['revision']}`, {report['rustc']}, {report['cargo_fuzz']}.",
        f"Budget per target: {report['seconds']} s, {RSS_MB} MiB resident, {MALLOC_MB} MiB per allocation, "
        f"{INPUT_TIMEOUT} s per input. {report['jobs']} targets at a time, one process each.",
        "",
        "| Target | Result | Reason | Elapsed | Executions | Edges covered | Corpus before | Corpus after |",
        "|---|---|---|---|---|---|---|---|",
    ]
    for r in report["targets"]:
        cov = "unknown"
        if r["edges_covered"] and r["edges_total"]:
            cov = f"{r['edges_covered']} of {r['edges_total']} ({100 * r['edges_covered'] / r['edges_total']:.1f}%)"
        reason = r["reason"].replace("|", "\\|")
        lines.append(
            f"| `{r['target']}` | {r['result']} | {reason} | {r['elapsed_seconds']} s | {r['executions']} "
            f"| {cov} | {r['resumed_inputs']} | {r['corpus_inputs']} |"
        )
    lines += [
        "",
        "Edge totals count every instrumented edge linked into that target, including dependencies and "
        "code the target cannot call. A completed run means no failure within the budget. It does not "
        "prove the target correct. See the coverage limits in `fuzz/README.md`.",
    ]
    for r in report["targets"]:
        if r["result"] == OK:
            continue
        lines += ["", f"## {r['target']}: {r['result']}", "", f"- Seed: {r['seed']}", f"- Invocation: `{r['invocation']}`"]
        for key in ("input", "minimized"):
            if key in r:
                lines.append(f"- {key.capitalize()}: `{r[key]}`")
        if "input" in r:
            best = r.get("minimized", r["input"])
            lines.append(f"- Replay: `python3 fuzz/campaign.py replay {r['target']} <artifact>/{best}`")
    return "\n".join(lines) + "\n"


def campaign(targets, seconds, jobs, seed, corpus_root, out):
    shutil.rmtree(out, ignore_errors=True)
    out.mkdir(parents=True)
    report = {
        "revision": output("git", "rev-parse", "HEAD"),
        "rustc": output("rustc", "+nightly", "--version"),
        "cargo_fuzz": output("cargo", "fuzz", "--version"),
        "seconds": seconds,
        "jobs": jobs,
    }
    with ThreadPoolExecutor(jobs) as pool:
        report["targets"] = list(pool.map(lambda t: fuzz(t, seconds, seed, corpus_root, out), targets))
    (out / "summary.json").write_text(json.dumps(report, indent=2) + "\n")
    (out / "summary.md").write_text(summary(report))
    return report


def cmd_run(args):
    targets = args.targets or TARGETS
    if not args.no_build:
        build(targets)
    seed = args.seed or int(time.time()) % 2**31
    report = campaign(targets, args.seconds, args.jobs, seed, CORPUS, OUT)
    print((OUT / "summary.md").read_text())
    kinds = {r["result"] for r in report["targets"]}
    return 1 if kinds & {CORRECTNESS, TIMEOUT, RESOURCE} else 2 if INFRA in kinds else 0


def cmd_replay(args):
    if not args.no_build:
        build([args.target])
    with tempfile.TemporaryDirectory() as tmp:
        code, log = execute(
            [str(binary(args.target)), *limits(), f"-artifact_prefix={tmp}/", args.input], Path(tmp) / "log", 120
        )
    kind, reason = classify(code, log)
    print(log)
    print("replay: no failure" if kind == OK else f"replay: {kind}, {reason}")
    return {OK: 0, INFRA: 2}.get(kind, 1)


def cmd_self_test(args):
    """Feed the `fixture` target inputs that fail in known ways and check the report."""
    if not args.no_build:
        build(["fixture"])
    global INPUT_TIMEOUT, MINIMIZE_SECONDS
    INPUT_TIMEOUT, MINIMIZE_SECONDS = 2, 5
    cases = {b"PANIC": CORRECTNESS, b"SLEEP": TIMEOUT, b"ALLOC": RESOURCE, b"EXIT!": INFRA}
    out = args.out
    for word, expected in cases.items():
        case_out = out / expected
        with tempfile.TemporaryDirectory() as tmp:
            corpus = Path(tmp)
            (corpus / "fixture").mkdir()
            (corpus / "fixture" / "input").write_bytes(b"padding " * 8 + word + b" padding" * 8)
            result = campaign(["fixture"], 5, 1, 1, corpus, case_out)["targets"][0]
        assert result["result"] == expected, result
        if expected == INFRA:
            continue
        saved = case_out / result.get("minimized", result["input"])
        assert word in saved.read_bytes(), result
        if expected == CORRECTNESS:
            assert len(saved.read_bytes()) < 20, "the input was not minimized"
        code = cmd_replay(argparse.Namespace(target="fixture", input=str(saved), no_build=True))
        assert code == 1, "the saved input did not fail again"
    print("self-test passed: " + ", ".join(cases.values()))
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    run = sub.add_parser("run", help="fuzz the targets")
    run.add_argument("targets", nargs="*", metavar="target", help="default: all seven")
    run.add_argument("--seconds", type=int, default=60, help="fuzzing time per target")
    run.add_argument("--jobs", type=int, default=2, help="targets that run at the same time")
    run.add_argument("--seed", type=int, help="libFuzzer seed, default: the clock")
    replay = sub.add_parser("replay", help="run one saved input")
    replay.add_argument("target")
    replay.add_argument("input")
    test = sub.add_parser("self-test", help="check failure reporting with the fixture target")
    test.add_argument("--out", type=Path, default=FUZZ / "artifacts" / "self-test")
    for p in (run, replay, test):
        p.add_argument("--no-build", action="store_true", help="use the binaries already built")
    args = parser.parse_args()
    if args.command == "run" and set(args.targets) - set(TARGETS):
        parser.error(f"unknown target, choose from {', '.join(TARGETS)}")
    commands = {"run": cmd_run, "replay": cmd_replay, "self-test": cmd_self_test}
    try:
        return commands[args.command](args)
    except (subprocess.CalledProcessError, OSError) as e:
        print(f"campaign failed: {e}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
