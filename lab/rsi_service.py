#!/usr/bin/env python3
"""Install or stop a single-user timer that runs one RSI iteration at a time."""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile


def quote(value):
    text = str(value)
    if any(ord(ch) < 32 for ch in text):
        raise ValueError("control character in a unit setting")
    return '"' + text.replace('\\', '\\\\').replace('"', '\\"').replace('%', '%%').replace('$', '$$') + '"'


def unit_name(config):
    campaign = config.get("campaign", Path(config["state_dir"]).name)
    if not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9_-]{0,60}", campaign):
        raise ValueError("campaign name must use letters, digits, hyphens or underscores")
    return "kicad-route-rsi-" + campaign


def make_units(config_path, interval_minutes):
    if not 1 <= interval_minutes <= 10080:
        raise ValueError("interval must be from 1 to 10080 minutes")
    config = json.loads(config_path.read_text())
    name = unit_name(config)
    driver = Path(__file__).resolve().with_name("rsi.py")
    if not driver.is_file():
        raise ValueError(f"missing iteration driver: {driver}")
    admit = shutil.which("native-admit")
    if not admit:
        raise ValueError("this user timer requires native-admit on PATH; the once command can run directly")
    cmd = [admit, "run", "--weight", "1", "--max-wait", "600", "--label", name, "--",
           sys.executable, driver, "--config", config_path, "once"]
    # User managers often have only /usr/bin even when Cargo is installed by rustup.
    proposer = "cairn" if "cairn_committee" in config else "codex"
    tools = [shutil.which(exe) for exe in ("cargo", proposer, "git", "kicad-cli")]
    if not all(tools):
        raise ValueError(f"cargo, {proposer}, git and kicad-cli must be available to start the timer")
    path = os.pathsep.join(dict.fromkeys([str(Path(exe).parent) for exe in [admit, *tools]] +
                                        ["/usr/local/bin", "/usr/bin", "/bin"]))
    # A cycle can remeasure both the incumbent and a candidate. Allow every configured
    # case its own routing and two native DRC deadlines on each measurement.
    repeats = max(1, int(config.get("performance_repeats", 0)) + 1)
    per_case = int(config.get("route_timeout_ms", 120000)) / 1000 + 2 * int(config.get("grade_timeout_s", 120)) + 60
    per_arm = int(config.get("build_timeout_s", 600)) + len(config["cases"]) * repeats * per_case
    seconds = int(2 * per_arm + int(config.get("proposal_timeout_seconds", 900 if proposer == "cairn" else 300)) + 2700)
    if config.get("continue_layouts"):
        # Compare two measured engines. Each pair gets up to three more route
        # slices and their checkpoint replays. Then continue each winning layout.
        seconds += int(len(config["cases"]) * 16 * per_case)
    service = f"""[Unit]
Description=PCB router RSI iteration ({name})

[Service]
Type=oneshot
Environment={quote("PATH=" + path)}
Environment=OPENBLAS_NUM_THREADS=1 OMP_NUM_THREADS=1 RAYON_NUM_THREADS=2 CARGO_BUILD_JOBS=2
ExecStart={' '.join(map(quote, cmd))}
UMask=0077
Nice=10
TimeoutStartSec={seconds}s
TimeoutStopSec=30s
KillMode=control-group
"""
    timer = f"""[Unit]
Description=Periodic PCB router RSI ({name})

[Timer]
OnStartupSec=2s
OnUnitInactiveSec={interval_minutes}min
AccuracySec=5s
Unit={name}.service

[Install]
WantedBy=timers.target
"""
    return {f"{name}.service": service, f"{name}.timer": timer}


def save(path, contents):
    if path.is_file() and path.read_text() == contents:
        return
    with tempfile.NamedTemporaryFile(mode="w", dir=path.parent, delete=False) as f:
        f.write(contents)
        temp = Path(f.name)
    try:
        temp.replace(path)
    finally:
        temp.unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", type=Path, required=True)
    commands = parser.add_subparsers(dest="action", required=True)
    start = commands.add_parser("start")
    start.add_argument("--interval-minutes", type=int, default=60)
    commands.add_parser("stop")
    commands.add_parser("status")
    args = parser.parse_args()
    config_path = args.config.resolve(strict=True)
    name = unit_name(json.loads(config_path.read_text()))
    ctl = ["systemctl", "--user"]
    if args.action == "start":
        units = make_units(config_path, args.interval_minutes)
        unit_dir = Path(os.environ.get("XDG_CONFIG_HOME", Path.home() / ".config")) / "systemd/user"
        unit_dir.mkdir(parents=True, exist_ok=True)
        for unit, contents in units.items():
            save(unit_dir / unit, contents)
        subprocess.run([*ctl, "daemon-reload"], check=True)
        subprocess.run([*ctl, "enable", "--now", name + ".timer"], check=True)
        print(f"{name}.timer enabled. Initial deadline is 2s after user manager startup. "
              f"Subsequent cycles wait {args.interval_minutes} minutes after completion.")
    elif args.action == "stop":
        subprocess.run([*ctl, "disable", "--now", name + ".timer"], check=True)
        subprocess.run([*ctl, "stop", name + ".service"], check=True)
    else:
        subprocess.run([*ctl, "show", name + ".timer", "-p", "ActiveState", "-p", "NextElapseUSecMonotonic"], check=True)
        subprocess.run([*ctl, "show", name + ".service", "-p", "ActiveState", "-p", "Result", "-p", "ExecMainStatus"], check=True)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.CalledProcessError) as exc:
        sys.exit(str(exc))
