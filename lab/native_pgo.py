"""Build a host-specific Rust engine from explicit development requests.

Run python3 -m lab.native_pgo --help from the repository root. Nothing is
installed and the ordinary Cargo target directory stays untouched.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess

from .rsi_eval import NATIVE_EXIT, _sha

ROOT = Path(__file__).resolve().parents[1]
CRATE = ROOT / "rust-engine"
ENGINE = "kicad-route-engine"
BRIDGE = ROOT / "tools/rust_engine_kicad.py"


def source_digest():
    h = hashlib.sha256()
    for path in [BRIDGE, CRATE / "Cargo.lock", CRATE / "Cargo.toml", CRATE / "build.rs",
                 *sorted(p for p in (CRATE / "src").rglob("*") if p.is_file())]:
        h.update(str(path.relative_to(ROOT)).encode() + b"\0" + _sha(path).encode())
    return h.hexdigest()


def toolchain(profdata):
    compiler = subprocess.check_output(["rustc", "-vV"], text=True)
    host = re.search(r"^host: (\S+)", compiler, re.M)[1]
    sysroot = Path(subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip())
    tool = (profdata or sysroot / "lib/rustlib" / host / "bin/llvm-profdata").resolve()
    if not tool.is_file():
        raise ValueError("install the matching llvm-tools-preview or pass --llvm-profdata PATH")
    env = os.environ.copy()
    search = [str(sysroot / "lib"), env.get("LD_LIBRARY_PATH")]
    env["LD_LIBRARY_PATH"] = os.pathsep.join(filter(None, search))
    version = subprocess.check_output([tool, "--version"], text=True, env=env)
    llvm = re.search(r"^LLVM version: (\S+)", compiler, re.M)[1]
    if not re.search(r"LLVM version " + re.escape(llvm) + r"(?:-|\s|$)", version):
        raise ValueError(f"expected llvm-profdata for LLVM {llvm}, got {version.strip()}")
    return host, compiler, tool, version, env


def build(directory, host, phase, profile, cuda, fat_lto=False):
    target = directory / "cargo"
    flags = ["-Ctarget-cpu=native", f"-Cprofile-{phase}={profile}"]
    cmd = ["cargo", "build", "--release", "--target", host, "--offline", "--locked",
           "--manifest-path", str(CRATE / "Cargo.toml"), "--bin", ENGINE]
    if cuda:
        cmd += ["--features", "cuda"]
    env = {**os.environ, "CARGO_TARGET_DIR": str(target),
           "CARGO_ENCODED_RUSTFLAGS": "\x1f".join(flags)}
    if fat_lto:
        env.update(CARGO_PROFILE_RELEASE_LTO="fat", CARGO_PROFILE_RELEASE_CODEGEN_UNITS="1")
    keys = ("CARGO_PROFILE_RELEASE_LTO", "CARGO_PROFILE_RELEASE_CODEGEN_UNITS")
    settings = {key: env[key] for key in keys if key in env}
    subprocess.run(cmd, cwd=ROOT, env=env, check=True)
    binary = directory / ("instrumented" if phase == "generate" else ENGINE)
    shutil.copy2(target / host / "release" / ENGINE, binary)
    return binary, dict(command=cmd, rustflags=flags, release_env=settings, sha256=_sha(binary))


def replay(binary, request, destination, threads, raw):
    env = os.environ.copy()
    if raw:
        env["LLVM_PROFILE_FILE"] = str(raw / "%m-%p.profraw")
    code = subprocess.run([binary, "--threads", str(threads), request, destination],
                          env=env, cwd=destination.parent).returncode
    if not destination.is_file():
        raise ValueError(f"{binary.name} failed with exit {code} for {request}")
    result = json.loads(destination.read_bytes())
    status = result["status"]
    if (status not in {"complete", "unroutable", "budget_exhausted", "work_exhausted"}
            or code != NATIVE_EXIT[status] or result["request_sha256"] != _sha(request)):
        raise ValueError(f"ineligible training result in {destination}")
    return dict(threads=threads, status=status, sha256=_sha(destination),
                states=result["expanded_states"], work=result["work_used"])


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", required=True, type=Path, help="new build directory")
    parser.add_argument("--llvm-profdata", type=Path)
    parser.add_argument("--cuda", action="store_true", help="build both phases with nvcc")
    parser.add_argument("--fat-lto", action="store_true",
                        help="use fat link-time optimization and one code generation unit in both builds")
    parser.add_argument("requests", nargs="+", type=Path, help="saved development JSON requests")
    args = parser.parse_args(argv)
    host, compiler, tool, version, env = toolchain(args.llvm_profdata)
    directory = args.output.resolve()
    directory.mkdir(parents=True, exist_ok=False)
    raw = directory / "raw"
    raw.mkdir()
    profile = directory / "engine.profdata"
    source = source_digest()
    report = dict(source_sha256=source, rustc=compiler, llvm_profdata=version,
                  bridge_sha256=_sha(BRIDGE), training=[])
    for i, source_file in enumerate(args.requests):
        request = directory / f"request-{i}.json"
        shutil.copyfile(source_file, request)
        report["training"].append(dict(name=request.name, source=str(source_file.resolve()),
                                       sha256=_sha(request), runs=[]))
    instrumented, report["generate"] = build(directory, host, "generate", raw, args.cuda, args.fat_lto)
    for i, entry in enumerate(report["training"]):
        for threads in (1, 8):
            result = replay(instrumented, directory / entry["name"],
                            directory / f"train-{i}-{threads}.json", threads, raw)
            entry["runs"].append(result)
    subprocess.run([tool, "merge", "-o", profile, raw], env=env, check=True)
    report["profile_sha256"] = _sha(profile)
    candidate, report["use"] = build(directory, host, "use", profile, args.cuda, args.fat_lto)
    for i, entry in enumerate(report["training"]):
        request = directory / entry["name"]
        for run in entry["runs"]:
            threads = run["threads"]
            verified = replay(candidate, request, directory / f"check-{i}-{threads}.json", threads, None)
            if run != verified or _sha(request) != entry["sha256"]:
                raise ValueError(f"PGO replay differs for {request} with {threads} threads")
    bridge = directory / BRIDGE.name
    shutil.copyfile(BRIDGE, bridge)
    if source_digest() != source or _sha(bridge) != report["bridge_sha256"]:
        raise ValueError("source changed during the build")
    manifest = directory / "build.json.tmp"
    manifest.write_text(json.dumps(report, indent=2) + "\n")
    manifest.replace(directory / "build.json")
    print(f"Verified {candidate}")


if __name__ == "__main__":
    main()
