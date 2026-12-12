from types import SimpleNamespace

import pytest

from lab import discovery as d


@pytest.mark.parametrize(("status", "message", "tag"), [
    ("unsupported", "unsupported .kicad_dru constraint text_thickness", "rule"),
    ("unsupported", "solder-mask text", "mask"),
    ("unsupported", "knockout text", "text"),
    ("unsupported", "unsupported pad clearance", "pad"),
    ("invalid", "zone outer polygon is invalid", "polygon"),
    ("invalid", "pad membership is invalid", "pad"),
    ("unsupported", "missing source library", "resource"),
    ("work_exhausted", None, "search"),
    ("unroutable", None, "search"),
    ("operation_timeout", None, "timeout"),
])
def test_reason_categories(status, message, tag):
    assert d.classify(status, message) == tag


def test_screen_accounts_for_every_input(tmp_path, monkeypatch):
    board = tmp_path / "part.kicad_pcb"
    board.write_text("source")
    project = board.with_suffix(".kicad_pro")
    project.write_text("unaltered")
    config = {"engine": "/engine", "bridge": "/bridge"}
    tools = {"sha256": {"engine": "engine-pin"}}
    case = {"name": "example", "board": str(board), "args": ["--max-expansions", "2"]}
    monkeypatch.setattr(d, "candidate_env", lambda argv, **kw: argv)
    monkeypatch.setattr(d.grade, "_geometry", lambda path: {})
    monkeypatch.setattr(d.grade, "_drc", lambda *a: (None, tmp_path / "report",
                                                    {"violations": [], "unconnected_items": [{}]}))
    calls = []

    def run(argv, log, cwd, timeout):
        calls.append(argv)
        assert "--protect" in argv and "100000" in argv and "2" not in argv
        status = cwd.parent.name
        code = {"complete": 0, "budget_exhausted": 4}.get(status, 2)
        if status != "missing":
            fields = dict(schema=d.grade.OP_SCHEMA, binary={"binary_sha256": "engine-pin"},
                          source={"source_sha256": d.grade._sha(board)}, phases=[], status=status,
                          exit_code=code, publication={"published": status == "complete"},
                          reason="polygon is invalid" if status == "invalid" else "pad type",
                          request={}, budgets={"wall_elapsed_ms": 0})
            d.grade._write(cwd / "operation.json", fields)
        return dict(exit_code=code, timed_out=status == "timeout", wall_s=0, log=str(log))

    bench = SimpleNamespace(run=run)
    rows = []
    for status in ("invalid", "unsupported", "timeout", "native_validation_failed", "missing"):
        rows.append(d.screen(case, config, tools, bench, tmp_path / status))
    assert "invalid" not in d.grade.NATIVE_EXIT
    assert "passes" not in rows[0]
    assert all(row["project_sha256"] == d.grade._sha(project) for row in rows)
    assert project.read_text() == "unaltered"
    assert board.read_text() == "source"

    def result(operation, proc, source, request, routed, *args):
        d.grade._write(request, dict(limits=d.grade.DEFAULT_LIMITS, max_expansions=100_000,
                                     routing_options={"protect_mode": "existing"}))
        return dict(complete=operation.parent.parent.name == "complete", request_sha256="request")

    monkeypatch.setattr(d.grade, "_native_result", result)
    monkeypatch.setattr(d.grade, "_grade_output", lambda *a: {"passes": True})
    for status in ("budget_exhausted", "complete"):
        rows.append(d.screen(case, config, tools, bench, tmp_path / status))
    monkeypatch.setattr(d.grade, "_geometry", lambda path: pytest.fail("should not stage absent input"))
    rows.append(d.screen({**case, "board": str(tmp_path / "gone.kicad_pcb")}, config, tools, bench,
                         tmp_path / "absent"))

    def refuse(path):
        raise ValueError("cannot parse")

    monkeypatch.setattr(d.grade, "_geometry", refuse)
    rows.append(d.screen(case, config, tools, bench, tmp_path / "bad"))
    assert len(calls) == 7
    assert d.summarize(rows) == {
        "total": 9,
        "admitted": [5, 6],
        "excluded": [0, 1, 2, 3, 4, 7, 8],
        "outcomes": {"invalid": 1, "unsupported": 1, "timeout": 1, "native_validation_failed": 1,
                     "missing_evidence": 2, "budget_exhausted": 1, "complete": 1, "parser_refusal": 1},
        "refusals": {"invalid/polygon": 1, "unsupported/pad": 1},
    }


def test_output_must_be_fresh_and_private(tmp_path):
    with pytest.raises(ValueError):
        d.start(d.TREE / "new-data", {})
    with pytest.raises(FileExistsError):
        d.start(tmp_path, {})
