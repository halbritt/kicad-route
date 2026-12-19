"""Generate public development panels for lab.native_speed. Requires pcbnew."""
import argparse
from pathlib import Path

from . import rsi_eval
from .native_speed import write

FIXTURES = Path(__file__).resolve().parents[1] / "fixtures"
MM = 1_000_000


def power_board(directory, side, pours):
    """A plated power array and four signals, with optional ground planes."""
    from tests.e2e_rust_router.kicad_verify import BoardBuilder

    builder = BoardBuilder(copper_layers=10, seed=61827)
    pn = builder.pn
    span = (26 + 2 * side) * MM
    center = span // 2
    builder.set_rect_outline(0, 0, span, span)
    builder.set_design_settings(
        min_track_width=200_000, min_clearance=200_000,
        min_copper_edge_clearance=500_000, min_via_diameter=500_000,
        min_via_annular_width=100_000,
    )
    array = builder.add_footprint("J1", (center, center))
    array.Reference().SetVisible(False)
    for y in range(side):
        for x in range(side):
            pos = ((14 + 2 * x) * MM, (14 + 2 * y) * MM)
            builder.add_pad(
                array, str(y * side + x + 1), "VCC", pos, attrib=pn.PAD_ATTRIB_PTH,
                size_nm=(MM, MM), drill_size_nm=(500_000, 500_000),
            )
    for ref, x in (("J2", 5 * MM), ("J3", span - 5 * MM)):
        header = builder.add_footprint(ref, (x, center))
        header.Reference().SetVisible(False)
        builder.add_pad(
            header, "1", "GND", (x, center), attrib=pn.PAD_ATTRIB_PTH,
            size_nm=(1_500_000, 1_500_000), drill_size_nm=(700_000, 700_000),
        )
        for i in range(4):
            builder.add_pad(header, str(i + 2), f"SIG_{i}", (x, center + (2 * i - 10) * MM),
                            size_nm=(700_000, 700_000))
    if pours:
        hi = span - MM
        builder.add_zone("GND", [pn.In1_Cu, pn.In8_Cu],
                         [(MM, MM), (hi, MM), (hi, hi), (MM, hi)])
    builder.set_project_rules()
    return builder.save(directory).pcb_path


def generate(directory):
    from tests.e2e_rust_router.tier4_scenarios import _build_t4_04_board

    root = directory.resolve()
    root.mkdir(parents=True)
    limits = root / "limits.json"
    write(limits, dict(rsi_eval.DEFAULT_LIMITS, max_work=250_000_000))
    stress = ["--limits", str(limits), "--max-expansions", "1000000"]

    def case(name, board, args):
        return dict(name=name, role="development", board=str(board), args=args)

    congested = _build_t4_04_board(root / "congested")
    write(root / "standard.json", dict(cases=[
        case("congested", congested.pcb_path, stress),
        case("route_demo", FIXTURES / "route_demo/route_demo.kicad_pcb", []),
        case("bus_routing", FIXTURES / "bus_routing/bus.kicad_pcb",
             ["--bus", "--bus-detection-radius", "20", "--bus-min-nets", "3"]),
        case("ac_matching", FIXTURES / "ac_matching/chain.kicad_pcb",
             ["--diff-pairs", "auto", "--pair-layers", "F.Cu",
              "--ac-couple-chain-json", '["C1","C2"]',
              "--ac-match-tolerance", "0.1", "--ac-meander-amplitude", "3"]),
    ]))
    for panel, pours in (("power", True), ("array", False)):
        cases = []
        for side in (32, 64):
            name = f"{panel}-{side}"
            cases.append(case(name, power_board(root / name, side, pours), stress))
        write(root / f"{panel}.json", dict(cases=cases))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, help="new output directory")
    generate(parser.parse_args().directory)


if __name__ == "__main__":
    main()
