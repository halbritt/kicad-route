"""Local footprint dependencies are part of each offline challenge input."""

import pytest

from lab import challenge, discovery


@pytest.fixture
def project(tmp_path):
    root = tmp_path / "project"
    root.mkdir()
    board = root / "example.kicad_pcb"
    board.write_text("layout")
    board.with_suffix(".kicad_pro").write_text("project")
    (root / "fp-lib-table").write_text(
        '(fp_lib_table\n'
        '  (lib (uri "${KIPRJMOD}/libs/Parts A.pretty"))\n'
        '  (lib (uri "$(KIPRJMOD)/libs/Parts A.pretty"))\n'
        '  (lib (uri "${KICAD10_FOOTPRINT_DIR}/standard.pretty")\n'
        '       (descr "(uri ${KIPRJMOD}/ignored.pretty)"))\n'
        '  # (uri "${KIPRJMOD}/ignored.pretty")\n)'
    )
    library = root / "libs/Parts A.pretty"
    library.mkdir(parents=True)
    (library / "test.kicad_mod").write_bytes(b"test footprint\n")
    (library / "notes").write_text("do not stage")
    return board, library


def test_stage_only_referenced_modules(project, tmp_path):
    board, library = project
    other = board.parent / "other.pretty"
    other.mkdir()
    (other / "unrelated.kicad_mod").touch()
    pins = challenge.files(board)
    name = "libs/Parts A.pretty/test.kicad_mod"
    assert set(pins) == {"board", ".kicad_pro", "fp-lib-table", "library:" + name}
    source, args, _, frozen, identity = discovery.stage(
        dict(name="a", board=str(board), files=pins), tmp_path)
    staged = source.parent / name
    assert staged.read_bytes() == (library / staged.name).read_bytes()
    assert not (staged.parent / "notes").exists() and not (source.parent / other.name).exists()
    assert frozen[staged] == pins["library:" + name]
    assert challenge.files(source) == pins == {k: v["sha256"] for k, v in identity["files"].items()}
    assert args[:2] == ["--protect", "existing"]


@pytest.mark.parametrize("change", ["add", "edit", "remove", "missing", "link", "parent_link", "table_link"])
def test_changes_and_links_fail_before_staging(project, tmp_path, change):
    board, library = project
    pins = challenge.files(board)
    module = library / "test.kicad_mod"
    if change == "add":
        (library / "extra.kicad_mod").touch()
    elif change == "edit":
        module.write_text("altered")
    elif change == "remove":
        module.unlink()
    elif change == "missing":
        library.rename(tmp_path / "other")
    else:
        path = {"link": module, "parent_link": library.parent,
                "table_link": board.parent / "fp-lib-table"}[change]
        path.symlink_to(path.rename(tmp_path / "outside"))
    with pytest.raises(ValueError):
        discovery.stage(dict(name="test", board=str(board), files=pins), tmp_path)
    assert not (tmp_path / "input").exists()


@pytest.mark.parametrize("suffix", ["../outside.pretty", "libs/../../outside.pretty",
                                     "/outside.pretty", "libs/../outside.pretty", "bad.lib"])
def test_reject_unsafe_local_library(project, suffix):
    board, _ = project
    (board.parent / "fp-lib-table").write_text('(fp_lib_table (lib (uri "${KIPRJMOD}/' + suffix + '")))')
    with pytest.raises(ValueError, match="unsafe|expected"):
        challenge.files(board)


def test_drift_during_staging(project, tmp_path, monkeypatch):
    board, library = project
    original = discovery.grade._stage_case

    def change(*args):
        staged = original(*args)
        (library / "test.kicad_mod").write_text("changed")
        return staged

    monkeypatch.setattr(discovery.grade, "_stage_case", change)
    with pytest.raises(ValueError, match="changed during staging"):
        discovery.stage(dict(name="a", board=str(board)), tmp_path)


def test_detect_added_footprint_after_native_run(project, tmp_path, monkeypatch):
    board, _ = project
    monkeypatch.setattr(discovery.grade, "_geometry", lambda path: {})
    monkeypatch.setattr(discovery.grade, "_drc", lambda *args: (
        None, tmp_path / "drc.json", {"unconnected_items": [{}], "violations": []}))

    def inject(config, tools, bench, out, source, args, options, frozen, row):
        (source.parent / "libs/Parts A.pretty/extra.kicad_mod").touch()

    monkeypatch.setattr(discovery, "route", inject)
    result = discovery.screen(dict(name="a", board=str(board)), {}, {}, None, tmp_path / "results")
    assert not result["admitted"]
    assert "staged footprint library changed" in result["error"]
