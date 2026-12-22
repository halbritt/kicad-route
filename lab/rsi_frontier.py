"""Replay a failed development request and measure copper at the last route-unit boundary."""
import fcntl
import hashlib
import importlib.util
import json
from pathlib import Path
import shutil
import subprocess
import tempfile

if __package__:
    from .rsi_isolate import candidate_env
else:
    from rsi_isolate import candidate_env


# Older campaign commits predate checkpoint diagnostics. Insert only an observer
# into a separate build. A changed negotiation loop must explicitly support the
# new observation point before its snapshots can be compared.
BOUNDARY = "    while let Some(&u) = remaining_units.peek() {\n"
OBSERVER = '''        {
            let checkpoint = serde_json::json!({
                "tracks": tx.engine.copper.generated().collect::<Vec<_>>(),
                "vias": tx.engine.copper.generated_vias().collect::<Vec<_>>(),
            });
            std::fs::write("frontier.json", checkpoint.to_string())
                .expect("could not record diagnostic copper");
        }
'''


def build(tree, out, cache, bench, timeout):
    with tempfile.TemporaryDirectory(prefix="observer-", dir=cache) as tmp:
        diagnostic = Path(tmp)
        # route-native embeds the candidate revision's stock KiCad bridge at build time.
        tracked = subprocess.check_output(
            ["git", "-C", tree, "ls-files", "-z", "--", "rust-engine", "tools/rust_engine_kicad.py"],
            timeout=30,
        ).decode().split("\0")
        for name in filter(None, tracked):
            target = diagnostic / name
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(tree / name, target)
        loop = diagnostic / "rust-engine/src/negotiate.rs"
        source = loop.read_text()
        if source.count(BOUNDARY) != 1:
            return None
        loop.write_text(source.replace(BOUNDARY, BOUNDARY + OBSERVER))
        target = cache / "rsi-frontier-build"
        work = out / "frontier-build"
        work.mkdir()
        # The shared Cargo target can serve multiple evaluator invocations. Copy
        # the binary while holding the same lab lock across the build and copy.
        with (cache / "rsi-frontier-build.lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            argv = candidate_env(["cargo", "build", "--release", "--locked", "--offline",
                                  "--manifest-path", diagnostic / "rust-engine/Cargo.toml", "--target-dir", target],
                                 tree=diagnostic, workdir=work, cache=target)
            proc = bench.run(argv, work / "cargo.log", cwd=work, timeout=timeout)
            if proc["exit_code"] or proc["timed_out"]:
                return None
            return Path(shutil.copy2(target / "release/kicad-route-engine", work / "observer"))


def replay(tree, binary, case_dir, metrics, timeout, bench):
    """Return a diagnostic board only when replay matches the ordinary engine run."""
    import pcbnew
    out = case_dir / "frontier"
    out.mkdir()
    native = case_dir / "native"
    source = next((native / "input").glob("*.kicad_pcb"))
    req = out / "request.json"
    shutil.copyfile(native / "request.json", req)
    result = out / "result.json"
    argv = candidate_env([binary, req, result], tree=tree, workdir=out, executable=binary)
    proc = bench.run(argv, out / "replay.log", cwd=out, timeout=timeout)
    if (proc["timed_out"] or result.is_symlink() or not result.is_file()
            or result.stat().st_size > 16 * 1024 * 1024):
        return None, "diagnostic replay did not finish"
    record = json.loads(result.read_bytes())
    expect = (metrics["status"], metrics["request_sha256"], metrics["work"], metrics["expansions"])
    actual = tuple(record.get(k) for k in ("status", "request_sha256", "work_used", "expanded_states"))
    if actual != expect or proc["exit_code"] != {"work_exhausted": 5, "budget_exhausted": 4}[metrics["status"]]:
        return None, "diagnostic replay diverged from the whole-board measurement"
    snap = out / "frontier.json"
    if not snap.is_file() or snap.is_symlink() or snap.stat().st_size > 16 * 1024 * 1024:
        return None, "no supported route-unit snapshot"
    snapshot = json.loads(snap.read_bytes())
    # Materialize with the controller's trusted KiCad adapter. The candidate's
    # bridge and Python files never execute in this process.
    bridge_path = Path(__file__).resolve().parents[1] / "tools/rust_engine_kicad.py"
    spec = importlib.util.spec_from_file_location("rsi_checkpoint_kicad", bridge_path)
    bridge = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(bridge)
    original = (native / "request.json").read_bytes()
    if hashlib.sha256(original).hexdigest() != metrics["request_sha256"]:
        raise ValueError("frontier source request changed")
    if hashlib.sha256(source.read_bytes()).hexdigest() != record.get("source_id"):
        raise ValueError("frontier source board differs from replay result")
    request = json.loads(original)
    saved = out / source.name
    # Only expose a checkpoint whose serialized copper still matches the
    # replay. An invalid diagnostic must never become a repair input.
    try:
        board, *_, expected_nets = bridge._load_copper_edits(
            source, request, {}, snapshot["tracks"], snapshot["vias"])
        with tempfile.TemporaryDirectory(dir=out) as tmp:
            staged = Path(tmp) / source.name
            if not pcbnew.SaveBoard(str(staged), board):
                raise OSError("KiCad failed to save diagnostic copper")
            reloaded = pcbnew.LoadBoard(str(staged))
            if reloaded is None:
                return None, "KiCad failed to reload diagnostic copper"
            bridge._verify_saved_copper_nets(reloaded, expected_nets)
            staged.replace(saved)
    except bridge.NativeValidationError as exc:
        return None, str(exc)
    return saved, None
