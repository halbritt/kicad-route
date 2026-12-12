import subprocess
import sys

import pytest

from lab import confirmation as q, lineage


def pads():
    return [("n", "A", "1", 1, 0, "F"), ("n", "B", "1", 4, 0, "F"),
            ("m", "C", "2", 9, 0, "B"), ("m", "D", "1", 1, 3, "F")]


def record(name, split="sealed", **extras):
    return dict({"project": name, "files": {"board": name}, "signatures": {"connectivity": name},
                 "split": split, "generators": [], "ancestors": [], "inspected": split != "sealed",
                 "block": "batch", "stratum": "mixed"}, **extras)


def test_duplicate_renamed_renumbered_and_unrelated_lookalike():
    original = pads()
    renamed = [(net.upper(), ref + "1", number + "9", x + 51, y - 6, layer)
               for net, ref, number, x, y, layer in reversed(original)]
    other = [(net, ref, num, x, y, layer) for net, (_, ref, num, x, y, layer) in zip("nmnm", original)]
    records = [record(str(i), signatures=lineage.signatures(p)) for i, p in enumerate((original, renamed, other))]
    records += [record("new", files={"board": "2"}), record("derived", ancestors=["NEW"])]
    assert lineage.families(records) == [0, 0, 2, 2, 2]


@pytest.mark.parametrize("change", [dict(block="other"), dict(split="visible"), dict(split="protected"),
                                     dict(inspected=True), dict(stratum="zone")])
def test_no_split_or_recycling_of_inspected_designs(change):
    with pytest.raises(ValueError):
        lineage.families([record("a", generators=["seed"]), record("b", generators=["seed"], **change)])


def test_transitive_lineage():
    with pytest.raises(ValueError, match="split conflict"):
        lineage.families([record("a", split="visible"), record("b", generators=["g"]),
                          record("c", ancestors=["a"], generators=["g"])])


def score(complete=True, vias=1):
    audit = dict(checkpoint=not complete, opens=0 if complete else 3, introduced_errors=0,
                 geometry_ok=True, vias=vias, track_length_mm=1)
    return dict(admitted=True, status="complete" if complete else "budget_exhausted",
                complete=complete, passes=complete, audit=audit, identity={"performance_repeats": 0},
                request_sha256="request", input_opens=10, work=100, expansions=30, wall_s=1,
                introduced_by_type={}, introduced_findings=[], **audit)


def test_no_partial_credit_or_comparison_with_request_drift():
    assert q.compare(score(False), score(True), "completion")[0] == "gain"
    assert q.compare(score(False), score(False), "completion")[0] == "tie"
    assert q.compare(score(True), score(False), "completion")[0] == "loss"
    assert q.compare(score(vias=3), score(), "quality")[0] == "gain"
    assert q.compare(score(vias=3), score(), "completion")[0] == "tie"
    assert q.compare(score(), dict(score(), request_sha256="changed"), "quality")[0] == "incomparable"
    assert q.compare(score(), {}, "quality")[0] == "attrition"


def test_equal_family_weights_attrition_and_veto():
    def row(family, verdict, split="sealed"):
        return dict(family=family, stratum="mixed", split=split, verdict=verdict)
    rows = [row(0, "tie", "protected"), row(1, "gain"), row(1, "gain")]
    assert not q.aggregate(rows)["transfer_threshold_met"]
    rows += [row(2, "gain"), row(2, "tie")]
    report = q.aggregate(rows)
    assert report["transfer_threshold_met"]
    assert report["family_mean"] == 0.75
    assert report["stratum_means"] == {"mixed": 0.75}
    assert report["leave_one_family_out"] == {1: 0.5, 2: 1.0}
    assert not q.aggregate(rows[1:])["transfer_threshold_met"]
    assert not q.aggregate(rows + [row(9, "loss", "protected")])["transfer_threshold_met"]
    bad = q.aggregate(rows + [row(3, "attrition")])
    assert not bad["transfer_threshold_met"] and bad["families"][3] is None


def setup_job(root, monkeypatch):
    root.chmod(0o700)
    job = dict(block="batch", endpoint="completion", milestone="release",
               comparator=dict(revision="a" * 40, engine_sha256="x"),
               finalist=dict(revision="b" * 40, engine_sha256="y"))
    inventory = dict(opened={}, membership=[0, 1, 2], records=[
        record("a", "protected"), record("b"), record("c")])
    q.write(root / "inventory.json", inventory)
    q.write(root / "job.json", job)
    monkeypatch.setattr(q.discovery, "identify", lambda cfg: dict(
        revision=cfg["revision"], sha256={"engine": {"a": "x", "b": "y"}[cfg["revision"][0]]}))
    return job


@pytest.mark.parametrize("crash", [False, True])
def test_block_retired_before_first_access_replay_audited_even_after_crash(tmp_path, monkeypatch, crash):
    setup_job(tmp_path, monkeypatch)
    calls = []

    def evaluate(record, arm, tools, out):
        assert "batch" in q.grade._json(tmp_path / "inventory.json")["opened"]
        assert (out.parent / "frozen.json").is_file()
        calls.append(record["project"])
        if crash:
            raise KeyboardInterrupt()
        if record["project"] == "c":
            raise ValueError("missing evidence")
        return score()

    monkeypatch.setattr(q, "evaluate", evaluate)
    if crash:
        with pytest.raises(KeyboardInterrupt):
            q.transact(tmp_path, "query")
    else:
        q.transact(tmp_path, "query")
        report = q.grade._json(next(tmp_path.glob("query-*/report.json")))
        assert report["counts"] == {"tie": 2, "attrition": 1}
        assert not report["transfer_threshold_met"]
    with pytest.raises(ValueError, match="retired block"):
        q.transact(tmp_path, "query")
    assert len(calls) == (1 if crash else 6)
    assert len(list(tmp_path.glob("query-*/started.json"))) == 2
    assert len(list(tmp_path.glob("query-*/refused.json"))) == 1


def test_engine_pin_refusal_does_not_open_block(tmp_path, monkeypatch):
    job = setup_job(tmp_path, monkeypatch)
    job["comparator"]["engine_sha256"] = "changed"
    q.write(tmp_path / "job.json", job)
    with pytest.raises(ValueError, match="engine pin"):
        q.transact(tmp_path, "query")
    assert not q.grade._json(tmp_path / "inventory.json")["opened"]


def test_sealed_cli_does_not_leak_data_or_errors(tmp_path):
    secret = "synthetic-sensitive-name"
    root = tmp_path / "vault"
    root.mkdir(mode=0o700)
    q.write(root / "job.json", dict(block=secret))
    q.write(root / "inventory.json", dict(opened={secret: "prior"}))
    proc = subprocess.run([sys.executable, "-B", "-m", "lab.confirmation", "query", root],
                          capture_output=True, timeout=20)
    assert proc.returncode == 1 and proc.stdout == proc.stderr == b""
    assert secret in next(root.glob("query-*/request.json")).read_text()
    assert not list(tmp_path.glob("*.json"))
    root.chmod(0o755)
    with pytest.raises(ValueError, match="private vault"):
        q.check_vault(root)
    root.chmod(0o700)
    (root / ".git").mkdir()
    with pytest.raises(ValueError, match="source control"):
        q.check_vault(root)


def test_visible_inventory_survives_later_hidden_duplicate(tmp_path, monkeypatch):
    tmp_path.chmod(0o700)
    board = tmp_path / "board.kicad_pcb"
    board.write_text("fixture")
    monkeypatch.setattr(q.lineage, "fingerprint", lambda path: {"connectivity": "same"})
    data = record("known", split="visible", board=str(board), files=q.challenge.files(board))
    q.write(tmp_path / "add.json", {"records": [data]})
    q.transact(tmp_path, "register")
    saved = (tmp_path / "inventory.json").read_bytes()
    hidden = dict(data, project="renamed", split="sealed", inspected=False, local_use_reviewed=True)
    q.write(tmp_path / "add.json", {"records": [hidden]})
    with pytest.raises(ValueError, match="split conflict"):
        q.transact(tmp_path, "register")
    assert (tmp_path / "inventory.json").read_bytes() == saved
