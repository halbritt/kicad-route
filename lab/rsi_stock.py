#!/usr/bin/env python3
"""Run a stock KRT reference cell on a campaign case, independent of the evolving incumbent."""
import argparse
from hashlib import sha256
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

from rsi_eval import grade


def digest(path):
    return sha256(path.read_bytes()).hexdigest()


def run(config, name, checkout, python, out, timeout):
    if timeout <= 0:
        raise ValueError("timeout must be positive")
    case = next((item for item in config["cases"] if item["name"] == name), None)
    if case is None:
        raise ValueError(f"unknown case {name}")
    if case.get("args", []) not in ([], ["--protect", "existing"]):
        raise ValueError("stock comparison needs a case using only the board's own rules and default search limits")
    board = Path(case["board"]).resolve(strict=True)
    driver = checkout / "py_router/autoroute.py"
    binding = checkout / "rust_router/grid_router.so"
    if not driver.is_file() or not binding.is_file():
        raise ValueError("stock checkout needs py_router/autoroute.py and its built rust_router/grid_router.so")
    if subprocess.check_output(["git", "-C", checkout, "status", "--porcelain"]).strip():
        raise ValueError("stock source checkout is dirty")
    revision = subprocess.check_output(["git", "-C", checkout, "rev-parse", "HEAD"], text=True).strip()
    out.mkdir(parents=True, exist_ok=False)
    staged = out / "input" / board.name
    staged.parent.mkdir()
    hashes = {}
    for suffix in (".kicad_pcb", ".kicad_pro", ".kicad_dru"):
        original = board.with_suffix(suffix)
        if original.exists() or suffix != ".kicad_dru":
            shutil.copyfile(original, staged.with_suffix(suffix))
            hashes[suffix] = digest(staged.with_suffix(suffix))
    table = board.with_name("fp-lib-table")
    if table.is_file():
        shutil.copyfile(table, staged.with_name(table.name))
        hashes[table.name] = digest(table)
    frozen = out / "source" / board.name
    shutil.copytree(staged.parent, frozen.parent)
    env = dict(os.environ, PATH=str(python.parent) + os.pathsep + os.environ["PATH"],
               OMP_NUM_THREADS="1", OPENBLAS_NUM_THREADS="1", RAYON_NUM_THREADS="2")
    sys.path.insert(0, str(Path(config["bench_dir"]).resolve(strict=True)))
    import bench
    target = out / "routed.kicad_pcb"
    cmd = [python, driver, staged, target, "--keep-placement", "--board-rules"]
    process = bench.run(cmd, out / "stock.log", cwd=out, env=env, timeout=timeout)
    record = dict(case=name, stock_commit=revision, binding_sha256=digest(binding),
                  input_hashes=hashes, process=process, status="failed")
    if process["timed_out"]:
        record["status"] = "timeout"
    elif process["exit_code"] == 0 and target.is_file():
        # Restore rules from the original source in the independent scoring directory.
        record["grade"] = grade(target, frozen, Path(config["bench_dir"]), out / "grade",
                                timeout_s=config.get("grade_timeout_s", 120))
        record["status"] = "scored"
    (out / "reference.json").write_text(json.dumps(record, indent=2) + "\n")
    return record


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ("config", "checkout", "python", "out"):
        parser.add_argument("--" + key, type=Path, required=True)
    parser.add_argument("--case", required=True)
    parser.add_argument("--timeout", type=int, default=900)
    args = parser.parse_args()
    # Preserve the venv interpreter path (resolving its symlink selects system Python).
    result = run(json.loads(args.config.read_text()), args.case, args.checkout.resolve(),
                 args.python.absolute(), args.out.resolve(), args.timeout)
    print(json.dumps(result, indent=2))
    return 0 if result["status"] == "scored" else 1


if __name__ == "__main__":
    sys.exit(main())
