"""Construct the offline Linux execution environment for candidate builds and runs."""
import os
from pathlib import Path
import shutil
import subprocess


def candidate_env(argv, *, tree, workdir, cache=None, executable=None, bridge=None):
    """Mount only the toolchain, committed source, scratch, and optional Cargo target."""
    tree = Path(tree).resolve(strict=True)
    workdir = Path(workdir).resolve(strict=True)
    cache = Path(cache).resolve() if cache else None
    for writable in (workdir, cache):
        if writable and (tree.is_relative_to(writable) or writable.is_relative_to(tree)):
            raise ValueError("candidate writable directories must be outside the source tree")
    bwrap = shutil.which("bwrap")
    if not bwrap:
        raise RuntimeError("candidate execution requires bubblewrap")
    cmd = [bwrap, "--die-with-parent", "--unshare-all", "--new-session", "--clearenv",
           "--ro-bind", "/usr", "/usr", "--ro-bind", "/etc", "/etc",
           "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp", "--dir", "/tmp/home"]
    for name in ("/bin", "/sbin", "/lib", "/lib64"):
        path = Path(name)
        if path.is_symlink():
            cmd.extend(["--symlink", os.readlink(path), name])
        elif path.exists():
            cmd.extend(["--ro-bind", name, name])
    exe = str(executable or argv[0])
    path = "/usr/bin:/bin"
    if cache is not None:
        cache.mkdir(parents=True, exist_ok=True)
        rustup = shutil.which("rustup")
        if rustup:
            binary = subprocess.check_output([rustup, "which", "rustc"], text=True,
                                             cwd=tree, timeout=15).strip()
            toolchain = Path(binary).resolve(strict=True).parent.parent
            cmd.extend(["--ro-bind", str(toolchain), str(toolchain)])
            path = f"{toolchain}/bin:{path}"
        cargo_home = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo"))
        cmd.extend(["--dir", "/tmp/cargo"])
        for component in ("registry", "git"):
            location = cargo_home / component
            if location.is_dir():
                cmd.extend(["--ro-bind", str(location), f"/tmp/cargo/{component}"])
        cmd.extend(["--bind", str(cache), str(cache), "--setenv", "CARGO_HOME", "/tmp/cargo",
                    "--setenv", "CARGO_TARGET_DIR", str(cache), "--setenv", "CARGO_NET_OFFLINE", "true",
                    "--setenv", "CARGO_BUILD_JOBS", os.environ.get("CARGO_BUILD_JOBS", "2")])
    elif Path(exe).is_absolute() and not Path(exe).is_relative_to(tree) and not Path(exe).is_relative_to("/usr"):
        cmd.extend(["--ro-bind", exe, exe])
    if bridge is not None:
        cmd.extend(["--ro-bind", str(bridge), str(bridge)])
    cmd.extend(["--ro-bind", str(tree), str(tree), "--bind", str(workdir), str(workdir),
                "--chdir", str(workdir), "--setenv", "HOME", "/tmp/home", "--setenv", "PATH", path,
                "--setenv", "LC_ALL", "C.UTF-8", "--setenv", "TZ", "UTC",
                "--setenv", "PYTHONDONTWRITEBYTECODE", "1", "--setenv", "RAYON_NUM_THREADS", "2",
                "--setenv", "OPENBLAS_NUM_THREADS", "1", "--setenv", "OMP_NUM_THREADS", "1",
                "--", *map(str, argv)])
    return cmd
