"""Pin and copy project-local KiCad footprint libraries for offline screening."""
from __future__ import annotations

import hashlib
from pathlib import Path

from tools import rust_engine_kicad as bridge


def _directories(project: Path):
    table = project / "fp-lib-table"
    if table.is_symlink():
        raise ValueError("symlinked footprint table")
    if not table.exists():
        return
    text = bridge.read_bounded(table).decode("utf-8")
    seen = set()
    for _, uri, is_uri in bridge._table_tokens(text):
        if not is_uri or not uri.startswith(("${KIPRJMOD}", "$(KIPRJMOD)")):
            continue
        # Reject traversal before resolving or opening anything outside the project.
        _, _, suffix = uri.partition("/")
        if any(part in ("", ".", "..") for part in suffix.split("/")) or "\\" in suffix:
            raise ValueError("unsafe project footprint library path")
        directory = bridge._library_reference(uri, project)
        if directory.suffix != ".pretty":
            raise ValueError("expected a project-local .pretty library")
        if directory in seen:
            continue
        seen.add(directory)
        current = project
        for part in directory.relative_to(project).parts:
            current = current / part
            if current.is_symlink() or not current.is_dir():
                raise ValueError(f"missing or symlinked footprint library: {current}")
        yield directory


def inventory(project: Path, destination: Path | None = None):
    """Return per-module identities. Only referenced native footprints are staged."""
    files = {}
    for directory in _directories(project):
        modules = sorted(directory.glob("*.kicad_mod"))
        if not modules:
            raise ValueError(f"empty project footprint library: {directory}")
        for module in modules:
            if module.is_symlink() or not module.is_file():
                raise ValueError(f"invalid footprint module: {module}")
            data = bridge.read_bounded(module)
            name = module.relative_to(project).as_posix()
            files["library:" + name] = {"name": name, "sha256": hashlib.sha256(data).hexdigest()}
            if destination is not None:
                target = destination / name
                target.parent.mkdir(parents=True, exist_ok=True)
                with target.open("xb") as stream:
                    stream.write(data)
    return files
