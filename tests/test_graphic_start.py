"""Native regression for a filled same-net shape attached to a pad."""
import json
from pathlib import Path
import subprocess

from lab.contact_witness import control
from tests.e2e_rust_router.drivers import ensure_engine_binary
from tests.e2e_rust_router.kicad_verify import BoardBuilder, run_native_drc_refilled


def test_filled_polygon_start_preserves_connectivity_without_a_dangling_stub(tmp_path):
    root = Path(__file__).resolve().parents[1]
    engine = ensure_engine_binary(root)
    template = BoardBuilder().set_project_rules().save(tmp_path / "rules")
    board = control(tmp_path / "input", template.pro_path, 6_000_000, 0, True, 50_800)
    before = run_native_drc_refilled(board).raw
    assert len(before["unconnected_items"]) == 1 and not before["violations"]
    output = tmp_path / "output" / board.name
    output.parent.mkdir()
    proc = subprocess.run(
        [engine.binary_path, "route-native", board, output, "--protect", "existing",
         "--max-expansions", "100000", "--native-bridge", root / "tools/rust_engine_kicad.py"],
        timeout=90, capture_output=True, text=True,
    )
    operation = json.loads(proc.stdout)
    assert proc.returncode == 0 and operation["status"] == "complete", operation.get("reason")
    assert operation["publication"]["published"]
    assert board.with_suffix(".kicad_pro").read_bytes() == template.pro_path.read_bytes()
    after = run_native_drc_refilled(output, sidecar_source=board).raw
    assert not after["unconnected_items"] and not after["violations"]
