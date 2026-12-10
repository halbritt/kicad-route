use kicad_route_engine::identity::MAX_REQUEST_BYTES;
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

struct Workspace {
    dir: PathBuf,
}

impl Workspace {
    fn new(name: &str) -> Self {
        let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "kicad-orch-int-{}-{}-{id}",
            std::process::id(),
            name
        ));
        fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.join(rel)
    }

    fn write(&self, rel: &str, bytes: &[u8]) -> PathBuf {
        let p = self.path(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, bytes).unwrap();
        p
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn engine_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_kicad-route-engine"))
}

fn write_stub_bridge(ws: &Workspace, name: &str, body: &str) -> PathBuf {
    let p = ws.write(name, body.as_bytes());
    let mut perms = fs::metadata(&p).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&p, perms).unwrap();
    p
}

fn standard_stub_script(extra_export: &str, extra_apply: &str) -> String {
    format!(
        r#"#!/usr/bin/env python3
import hashlib, json, os, pathlib, sys
cmd = sys.argv[1]
if cmd == "export":
    board = pathlib.Path(sys.argv[2])
    out = pathlib.Path(sys.argv[3])
    max_exp = int(sys.argv[sys.argv.index("--max-expansions") + 1])
    limits = None
    if "--limits" in sys.argv:
        limits = json.loads(pathlib.Path(sys.argv[sys.argv.index("--limits") + 1]).read_text())
{extra_export}
    source_id = hashlib.sha256(board.read_bytes()).hexdigest()
    req = {{
        "version": 1,
        "source_id": source_id,
        "layer": "F.Cu",
        "bounds": {{"min": [0, 0], "max": [60, 60]}},
        "rules": {{"width_nm": 2, "clearance_nm": 1, "grid_nm": 10, "edge_clearance_nm": 0}},
        "nets": [{{"id": 1, "name": "A"}}],
        "pads": [
            {{"id": "10000000-0000-4000-8000-000000000001", "net": 1, "at": [10, 10], "shape": {{"kind": "circle", "radius_nm": 1}}}},
            {{"id": "10000000-0000-4000-8000-000000000002", "net": 1, "at": [50, 10], "shape": {{"kind": "circle", "radius_nm": 1}}}}
        ],
        "tracks": [],
        "max_expansions": max_exp
    }}
    if limits is not None:
        req["limits"] = limits
    out.write_text(json.dumps(req, separators=(",", ":")))
elif cmd == "apply":
    board = pathlib.Path(sys.argv[2])
    plan_p = pathlib.Path(sys.argv[3])
    out = pathlib.Path(sys.argv[4])
    req_bytes = pathlib.Path(sys.argv[sys.argv.index("--request") + 1]).read_bytes()
    rep_p = pathlib.Path(sys.argv[sys.argv.index("--validation-report") + 1])
    plan = json.loads(plan_p.read_text())
{extra_apply}
    cand = board.read_bytes() + b"\n; routed"
    out.write_bytes(cand)
    report = {{
        "schema": "kicad-route/native-apply-report/1",
        "version": 1,
        "source_id": hashlib.sha256(board.read_bytes()).hexdigest(),
        "request_sha256": hashlib.sha256(req_bytes).hexdigest(),
        "candidate_sha256": hashlib.sha256(cand).hexdigest(),
        "candidate_bytes": len(cand),
        "before_unconnected_count": 1,
        "after_unconnected_count": 0,
        "before_violation_count": 0,
        "after_violation_count": 0,
        "introduced_violation_count": 0,
        "added_track_count": len(plan["added_tracks"]),
        "kicad_version": "stub"
    }}
    rep_p.write_text(json.dumps(report))
"#
    )
}

fn parse_stdout_json(out: &[u8]) -> Value {
    serde_json::from_slice(out).expect("stdout must be valid native-operation JSON")
}

fn find_phase<'a>(op: &'a Value, phase: &str) -> &'a Value {
    op["phases"]
        .as_array()
        .expect("phases must be an array")
        .iter()
        .find(|p| p["phase"] == phase)
        .unwrap_or_else(|| panic!("missing phase {phase:?} in {}", op["phases"]))
}

fn wait_for_proc_exit(pid: i64, timeout: Duration) {
    let proc_path = format!("/proc/{pid}");
    let start = Instant::now();
    while Path::new(&proc_path).exists() && start.elapsed() < timeout {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!Path::new(&proc_path).exists(), "process {pid} survived");
}

#[test]
fn unique_staging_permissions_and_residue_isolation() {
    let ws = Workspace::new("staging-iso");
    let source = ws.write("board.kicad_pcb", b"(kicad_pcb)");
    let rules = ws.write("rules.json", b"{}");
    let out_dir = ws.path("out");
    fs::create_dir_all(&out_dir).unwrap();
    let foreign_file = out_dir.join(".unrelated-foreign.tmp");
    fs::write(&foreign_file, b"keep me").unwrap();
    let foreign_tmp_dir = ws.path("tmp");
    fs::create_dir_all(&foreign_tmp_dir).unwrap();
    let foreign_pid_dir = foreign_tmp_dir.join(format!("kicad-route-op-{}", std::process::id()));
    fs::create_dir_all(&foreign_pid_dir).unwrap();
    let foreign_pid_marker = foreign_pid_dir.join("marker.txt");
    fs::write(&foreign_pid_marker, b"foreign pid residue").unwrap();

    let mode_file = ws.path("staging_mode.txt");
    let check_mode = format!(
        "    st = os.stat(str(board.parent)).st_mode & 0o777\n    pathlib.Path({:?}).write_text(str(st))\n",
        mode_file
    );
    let bridge = write_stub_bridge(&ws, "bridge.py", &standard_stub_script(&check_mode, ""));
    let output = out_dir.join("routed.kicad_pcb");
    let op_result_file = out_dir.join("op_result.json");
    let save_req_file = out_dir.join("saved_req.json");

    let run = Command::new(engine_bin())
        .env("TMPDIR", &foreign_tmp_dir)
        .arg("route-native")
        .arg(&source)
        .arg(&output)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&bridge)
        .arg("--operation-result")
        .arg(&op_result_file)
        .arg("--save-request")
        .arg(&save_req_file)
        .output()
        .unwrap();
    assert_eq!(
        run.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(fs::read_to_string(&mode_file).unwrap(), "448"); // 0o700 == 448
    let op = parse_stdout_json(&run.stdout);
    assert_eq!(op["schema"], "kicad-route/native-operation/1");
    assert_eq!(op["status"], "complete");
    assert_eq!(op["exit_code"], 0);
    assert!(op["binary"]["binary_sha256"].as_str().is_some());
    assert!(op["staging"]["cleaned_up"].as_bool().unwrap());
    assert!(!Path::new(op["staging"]["dir"].as_str().unwrap()).exists());
    assert_eq!(op["publication"]["commit_point_reached"], true);
    assert_eq!(op["publication"]["published"], true);
    assert_eq!(op["publication"]["ambiguous_termination"], false);
    assert!(op_result_file.exists() && save_req_file.exists() && output.exists());
    assert_eq!(fs::read(&foreign_file).unwrap(), b"keep me");
    assert_eq!(
        fs::read(&foreign_pid_marker).unwrap(),
        b"foreign pid residue"
    );
}

#[test]
fn bounded_source_read_exact_16_mib_vs_16_mib_plus_1_before_python() {
    let ws = Workspace::new("bounded-read");
    let rules = ws.write("rules.json", b"{}");
    let poison_marker = ws.path("poison_called");
    let poison_bridge = write_stub_bridge(
        &ws,
        "poison.py",
        &format!(
            "import pathlib, sys\npathlib.Path({:?}).write_text('called')\nsys.exit(99)\n",
            poison_marker
        ),
    );
    let too_big = ws.write("big.kicad_pcb", &vec![b' '; MAX_REQUEST_BYTES + 1]);
    let out_big = ws.path("big_out.kicad_pcb");
    let res_big = Command::new(engine_bin())
        .arg("route-native")
        .arg(&too_big)
        .arg(&out_big)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&poison_bridge)
        .output()
        .unwrap();
    assert_eq!(res_big.status.code(), Some(6));
    assert!(
        !poison_marker.exists(),
        "Python must not be spawned on oversized source"
    );
    assert!(!out_big.exists());
    let op_big = parse_stdout_json(&res_big.stdout);
    assert_eq!(op_big["status"], "admission_exceeded");
    assert!(op_big["source"]["source_sha256"].is_null());

    // Exact 16 MiB is admitted and passes through to bridge.
    let exact_bytes = vec![b' '; MAX_REQUEST_BYTES];
    let exact_src = ws.write("exact.kicad_pcb", &exact_bytes);
    let ok_bridge = write_stub_bridge(&ws, "ok.py", &standard_stub_script("", ""));
    let out_exact = ws.path("exact_out.kicad_pcb");
    let res_exact = Command::new(engine_bin())
        .arg("route-native")
        .arg(&exact_src)
        .arg(&out_exact)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&ok_bridge)
        .output()
        .unwrap();
    assert_eq!(res_exact.status.code(), Some(0));
    assert!(out_exact.exists());
}

#[test]
fn non_regular_source_refused_without_hanging_or_spawning_python() {
    let ws = Workspace::new("non-reg");
    let rules = ws.write("rules.json", b"{}");
    let poison_marker = ws.path("poison_called");
    let poison_bridge = write_stub_bridge(
        &ws,
        "poison.py",
        &format!(
            "import pathlib, sys\npathlib.Path({:?}).write_text('called')\nsys.exit(99)\n",
            poison_marker
        ),
    );
    let dir_src = ws.path("dir.kicad_pcb");
    fs::create_dir_all(&dir_src).unwrap();
    let broken_src = ws.path("broken.kicad_pcb");
    std::os::unix::fs::symlink(ws.path("missing_target.kicad_pcb"), &broken_src).unwrap();
    let fifo_src = ws.path("fifo.kicad_pcb");
    let mkfifo_status = Command::new("mkfifo").arg(&fifo_src).status().unwrap();
    assert!(mkfifo_status.success());

    for (idx, src) in [&dir_src, &broken_src, &fifo_src].iter().enumerate() {
        let out = ws.path(&format!("out-{idx}.kicad_pcb"));
        let res = Command::new(engine_bin())
            .arg("route-native")
            .arg(src)
            .arg(&out)
            .arg("--rules")
            .arg(&rules)
            .arg("--native-bridge")
            .arg(&poison_bridge)
            .arg("--timeout-ms")
            .arg("2000")
            .output()
            .unwrap();
        assert_eq!(res.status.code(), Some(2));
        assert!(!poison_marker.exists());
        assert!(!out.exists());
        let op = parse_stdout_json(&res.stdout);
        assert_eq!(op["status"], "invalid");
    }
}

#[test]
fn sidecar_refusal_on_original_canonical_and_dangling_symlink_before_child_launch() {
    let ws = Workspace::new("sidecars");
    let rules = ws.write("rules.json", b"{}");
    let poison_marker = ws.path("poison_called");
    let poison_bridge = write_stub_bridge(
        &ws,
        "poison.py",
        &format!(
            "import pathlib, sys\npathlib.Path({:?}).write_text('called')\nsys.exit(99)\n",
            poison_marker
        ),
    );

    // Case 1: dangling .kicad_pro symlink beside source
    let src1 = ws.write("c1/board.kicad_pcb", b"(kicad_pcb)");
    std::os::unix::fs::symlink(ws.path("nonexistent.pro"), src1.with_extension("kicad_pro"))
        .unwrap();
    let out1 = ws.path("out1.kicad_pcb");
    let r1 = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&src1)
        .arg(&out1)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&poison_bridge)
        .output()
        .unwrap();
    assert_eq!(r1.status.code(), Some(2));
    assert!(!poison_marker.exists());
    let op1 = parse_stdout_json(&r1.stdout);
    assert_eq!(op1["status"], "invalid");
    assert_eq!(op1["source"]["sidecar_check"]["kicad_pro_present"], true);
    assert_eq!(op1["source"]["sidecar_check"]["passed"], false);

    // Case 2: symlinked source pointing into project dir containing unsupported .kicad_dru
    let real_src = ws.write("proj/real.kicad_pcb", b"(kicad_pcb)");
    ws.write("proj/real.kicad_dru", b"(version 99)");
    let link_src = ws.path("clean/alias.kicad_pcb");
    fs::create_dir_all(link_src.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&real_src, &link_src).unwrap();
    let out2 = ws.path("out2.kicad_pcb");
    let r2 = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&link_src)
        .arg(&out2)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&poison_bridge)
        .output()
        .unwrap();
    assert_eq!(r2.status.code(), Some(2));
    assert!(!poison_marker.exists());
    let op2 = parse_stdout_json(&r2.stdout);
    assert_eq!(op2["status"], "unsupported");
    assert_eq!(
        op2["source"]["sidecar_check"]["checked_canonical_path"],
        true
    );
    assert_eq!(op2["source"]["sidecar_check"]["kicad_dru_present"], true);

    // Case 3: valid canonical .kicad_pro + (version 1) .kicad_dru beside symlinked target are admitted & staged
    let ok_bridge = write_stub_bridge(
        &ws,
        "ok_sidecars.py",
        &standard_stub_script(
            "    assert (board.with_suffix('.kicad_pro')).is_file()\n    assert (board.with_suffix('.kicad_dru')).is_file()\n",
            "",
        ),
    );
    ws.write(
        "proj/real.kicad_pro",
        br#"{"meta":{"version":3},"board":{"design_settings":{"rules":{"min_track_width":0.2}}}}"#,
    );
    ws.write(
        "proj/real.kicad_dru",
        b"(version 1)\n(rule \"min\" (constraint clearance (min 0.2mm)))",
    );
    let out3 = ws.path("out3.kicad_pcb");
    let r3 = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&link_src)
        .arg(&out3)
        .arg("--native-bridge")
        .arg(&ok_bridge)
        .output()
        .unwrap();
    assert_eq!(
        r3.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&r3.stderr)
    );
    let op3 = parse_stdout_json(&r3.stdout);
    assert_eq!(op3["status"], "complete");
    assert_eq!(
        op3["source"]["sidecar_check"]["checked_canonical_path"],
        true
    );
    assert_eq!(op3["source"]["sidecar_check"]["kicad_pro_present"], true);
    assert_eq!(op3["source"]["sidecar_check"]["kicad_dru_present"], true);
    assert_eq!(op3["source"]["sidecar_check"]["passed"], true);
}

#[test]
fn source_mutation_mid_run_pins_single_t0_snapshot() {
    let ws = Workspace::new("snapshot-pin");
    let original_bytes = b"(kicad_pcb (version t0))";
    let mutated_bytes = b"(kicad_pcb (version t1_mutated))";
    let source = ws.write("board.kicad_pcb", original_bytes);
    let rules = ws.write("rules.json", b"{}");
    let extra_export = format!(
        "    pathlib.Path({:?}).write_bytes({:?}.encode('utf-8'))\n",
        source,
        String::from_utf8_lossy(mutated_bytes).as_ref()
    );
    let bridge = write_stub_bridge(&ws, "bridge.py", &standard_stub_script(&extra_export, ""));
    let output = ws.path("out.kicad_pcb");

    let run = Command::new(engine_bin())
        .arg("route-native")
        .arg(&source)
        .arg(&output)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&bridge)
        .output()
        .unwrap();
    assert_eq!(run.status.code(), Some(0));
    assert_eq!(fs::read(&source).unwrap(), mutated_bytes);
    assert_eq!(
        fs::read(&output).unwrap(),
        b"(kicad_pcb (version t0))\n; routed"
    );
}

#[test]
fn destination_exists_dangling_symlink_same_file_and_concurrent_hard_link_race() {
    let ws = Workspace::new("dest-race");
    let source = ws.write("board.kicad_pcb", b"(kicad_pcb)");
    let rules = ws.write("rules.json", b"{}");
    let bridge = write_stub_bridge(&ws, "bridge.py", &standard_stub_script("", ""));

    // Existing file destination refused before Python
    let existing = ws.write("existing.kicad_pcb", b"incumbent");
    let r_ex = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&source)
        .arg(&existing)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&bridge)
        .output()
        .unwrap();
    assert_eq!(r_ex.status.code(), Some(8));
    assert_eq!(fs::read(&existing).unwrap(), b"incumbent");
    let op_ex = parse_stdout_json(&r_ex.stdout);
    assert_eq!(op_ex["status"], "destination_exists");
    assert_eq!(op_ex["publication"]["commit_point_reached"], false);
    assert_eq!(op_ex["publication"]["published"], false);

    // Dangling symlink destination refused
    let dangling = ws.path("dangling.kicad_pcb");
    std::os::unix::fs::symlink(ws.path("absent"), &dangling).unwrap();
    let r_dang = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&source)
        .arg(&dangling)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&bridge)
        .output()
        .unwrap();
    assert_eq!(r_dang.status.code(), Some(8));
    assert!(fs::symlink_metadata(&dangling).is_ok());

    // Same-file alias refused
    let alias = ws.path("alias.kicad_pcb");
    std::os::unix::fs::symlink(&source, &alias).unwrap();
    let r_alias = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&source)
        .arg(&alias)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&bridge)
        .output()
        .unwrap();
    assert_eq!(r_alias.status.code(), Some(8));
    assert_eq!(
        parse_stdout_json(&r_alias.stdout)["status"],
        "usage_refused"
    );

    // Concurrent writer race during apply before hard_link
    let race_out = ws.path("raced.kicad_pcb");
    let race_hook = format!(
        "    pathlib.Path({:?}).write_bytes(b'concurrent winner')\n",
        race_out
    );
    let race_bridge =
        write_stub_bridge(&ws, "race_bridge.py", &standard_stub_script("", &race_hook));
    let r_race = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&source)
        .arg(&race_out)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&race_bridge)
        .output()
        .unwrap();
    assert_eq!(r_race.status.code(), Some(8));
    assert_eq!(fs::read(&race_out).unwrap(), b"concurrent winner");
    let op_race = parse_stdout_json(&r_race.stdout);
    assert_eq!(op_race["status"], "destination_exists");
    assert_eq!(op_race["publication"]["commit_point_reached"], false);
    assert_eq!(op_race["publication"]["published"], false);
    assert!(op_race["staging"]["cleaned_up"].as_bool().unwrap());
    assert!(!fs::read_dir(&ws.dir).unwrap().any(|e| e
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".kicad-route-pub-")));
}

#[test]
fn forged_stdout_missing_artifacts_and_mismatched_hashes_are_refused() {
    let ws = Workspace::new("forged-controls");
    let source = ws.write("board.kicad_pcb", b"(kicad_pcb)");
    let rules = ws.write("rules.json", b"{}");

    // 1) apply prints fake complete JSON on stdout and exits 2
    let fake_stdout = write_stub_bridge(
        &ws,
        "fake_stdout.py",
        &standard_stub_script(
            "",
            "    print('{\"status\":\"complete\"}')\n    sys.exit(2)\n",
        ),
    );
    let out1 = ws.path("out1.kicad_pcb");
    let r1 = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&source)
        .arg(&out1)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&fake_stdout)
        .output()
        .unwrap();
    assert_eq!(r1.status.code(), Some(7));
    assert!(!out1.exists());

    // 2) apply exits 0 without writing candidate.kicad_pcb
    let no_cand = write_stub_bridge(
        &ws,
        "no_cand.py",
        &standard_stub_script(
            "",
            "    print('{\"status\":\"complete\"}')\n    sys.exit(0)\n",
        ),
    );
    let out2 = ws.path("out2.kicad_pcb");
    let r2 = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&source)
        .arg(&out2)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&no_cand)
        .output()
        .unwrap();
    assert_eq!(r2.status.code(), Some(7));
    assert!(!out2.exists());

    // 3) apply exits 0 with apply-report claiming unconnected items > 0
    let bad_report = write_stub_bridge(
        &ws,
        "bad_report.py",
        &standard_stub_script(
            "",
            r#"    cand = board.read_bytes() + b"\n; routed"
    out.write_bytes(cand)
    rep_p.write_text(json.dumps({
        "schema": "kicad-route/native-apply-report/1",
        "version": 1,
        "source_id": hashlib.sha256(board.read_bytes()).hexdigest(),
        "request_sha256": hashlib.sha256(req_bytes).hexdigest(),
        "candidate_sha256": hashlib.sha256(cand).hexdigest(),
        "candidate_bytes": len(cand),
        "after_unconnected_count": 1,
        "introduced_violation_count": 0,
        "added_track_count": len(plan["added_tracks"])
    }))
    sys.exit(0)
"#,
        ),
    );
    let out3 = ws.path("out3.kicad_pcb");
    let r3 = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&source)
        .arg(&out3)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&bad_report)
        .output()
        .unwrap();
    assert_eq!(r3.status.code(), Some(2));
    assert_eq!(
        parse_stdout_json(&r3.stdout)["status"],
        "native_validation_failed"
    );
    assert!(!out3.exists());

    // 4) export emits wrong source_id
    let wrong_src = write_stub_bridge(
        &ws,
        "wrong_src.py",
        &standard_stub_script("", "").replace(
            "source_id = hashlib.sha256(board.read_bytes()).hexdigest()",
            "source_id = '0' * 64",
        ),
    );
    let out4 = ws.path("out4.kicad_pcb");
    let r4 = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&source)
        .arg(&out4)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&wrong_src)
        .output()
        .unwrap();
    assert_eq!(r4.status.code(), Some(7));
    assert!(!out4.exists());
}

#[test]
fn missing_python_binary_and_killed_child_sigkill_clean_staging() {
    let ws = Workspace::new("missing-kill");
    let source = ws.write("board.kicad_pcb", b"(kicad_pcb)");
    let rules = ws.write("rules.json", b"{}");
    let bridge = write_stub_bridge(&ws, "bridge.py", &standard_stub_script("", ""));

    let out1 = ws.path("out1.kicad_pcb");
    let r1 = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&source)
        .arg(&out1)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&bridge)
        .arg("--python")
        .arg(ws.path("nonexistent-python"))
        .output()
        .unwrap();
    assert_eq!(r1.status.code(), Some(7));
    let op1 = parse_stdout_json(&r1.stdout);
    assert_eq!(op1["status"], "child_process_error");
    assert!(op1["staging"]["cleaned_up"].as_bool().unwrap());
    assert!(!out1.exists());

    let sigkill_bridge = write_stub_bridge(
        &ws,
        "sigkill.py",
        &standard_stub_script(
            "    import signal\n    os.kill(os.getpid(), signal.SIGKILL)\n",
            "",
        ),
    );
    let out2 = ws.path("out2.kicad_pcb");
    let r2 = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&source)
        .arg(&out2)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&sigkill_bridge)
        .output()
        .unwrap();
    assert_eq!(r2.status.code(), Some(7));
    let op2 = parse_stdout_json(&r2.stdout);
    assert_eq!(op2["status"], "child_process_error");
    assert_eq!(find_phase(&op2, "native_export")["child"]["signal"], 9);
    assert!(op2["staging"]["cleaned_up"].as_bool().unwrap());
    assert!(!out2.exists());
}

#[test]
fn wall_clock_timeout_kills_stubborn_child_and_grandchild_pgid() {
    let ws = Workspace::new("timeout-pgid");
    let source = ws.write("board.kicad_pcb", b"(kicad_pcb)");
    let rules = ws.write("rules.json", b"{}");
    let pids_tmp = ws.path("pids.json.tmp");
    let pids_file = ws.path("pids.json");
    let stubborn_script = format!(
        r#"import json, os, pathlib, signal, subprocess, sys, time
signal.signal(signal.SIGTERM, signal.SIG_IGN)
child = subprocess.Popen([
    sys.executable, "-c",
    "import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(60)"
])
tmp_p = pathlib.Path({:?})
tmp_p.write_text(json.dumps({{"leader": os.getpid(), "grandchild": child.pid}}))
os.replace(tmp_p, {:?})
time.sleep(60)
"#,
        pids_tmp, pids_file
    );
    let bridge = write_stub_bridge(&ws, "stubborn.py", &stubborn_script);
    let out = ws.path("out.kicad_pcb");
    let t0 = Instant::now();
    let res = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&source)
        .arg(&out)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&bridge)
        .arg("--timeout-ms")
        .arg("2000")
        .output()
        .unwrap();
    let elapsed = t0.elapsed();
    assert_eq!(res.status.code(), Some(6));
    assert!(elapsed < Duration::from_secs(10), "took {elapsed:?}");
    let op = parse_stdout_json(&res.stdout);
    assert_eq!(op["status"], "operation_timeout");
    assert_eq!(find_phase(&op, "native_export")["child"]["timed_out"], true);
    assert!(op["staging"]["cleaned_up"].as_bool().unwrap());
    assert!(!out.exists());

    let pids: Value = serde_json::from_slice(&fs::read(&pids_file).unwrap()).unwrap();
    let leader = pids["leader"].as_i64().unwrap();
    let grandchild = pids["grandchild"].as_i64().unwrap();
    wait_for_proc_exit(leader, Duration::from_secs(1));
    wait_for_proc_exit(grandchild, Duration::from_secs(1));
}

#[test]
fn bounded_stdout_and_stderr_overflow_kill_child_promptly() {
    let ws = Workspace::new("output-overflow");
    let source = ws.write("board.kicad_pcb", b"(kicad_pcb)");
    let rules = ws.write("rules.json", b"{}");

    for stream in ["stdout", "stderr"] {
        let flood = format!(
            r#"import sys, time
target = sys.{stream}.buffer
chunk = b"X" * 65536
for _ in range(1024):
    try:
        target.write(chunk)
        target.flush()
    except BrokenPipeError:
        break
time.sleep(60)
"#
        );
        let bridge = write_stub_bridge(&ws, &format!("flood_{stream}.py"), &flood);
        let out = ws.path(&format!("out_{stream}.kicad_pcb"));
        let t0 = Instant::now();
        let res = Command::new(engine_bin())
            .args(["route-native"])
            .arg(&source)
            .arg(&out)
            .arg("--rules")
            .arg(&rules)
            .arg("--native-bridge")
            .arg(&bridge)
            .arg("--max-child-output-bytes")
            .arg("4096")
            .arg("--timeout-ms")
            .arg("30000")
            .output()
            .unwrap();
        let elapsed = t0.elapsed();
        assert_eq!(res.status.code(), Some(6));
        assert!(elapsed < Duration::from_secs(10), "took {elapsed:?}");
        let op = parse_stdout_json(&res.stdout);
        assert_eq!(op["status"], "child_output_exceeded");
        let field = format!("{stream}_truncated");
        assert_eq!(find_phase(&op, "native_export")["child"][&field], true);
        assert!(op["staging"]["cleaned_up"].as_bool().unwrap());
        assert!(!out.exists());
    }
}

#[test]
fn malformed_non_utf8_child_stderr_does_not_panic() {
    let ws = Workspace::new("non-utf8");
    let source = ws.write("board.kicad_pcb", b"(kicad_pcb)");
    let rules = ws.write("rules.json", b"{}");
    let bridge = write_stub_bridge(
        &ws,
        "non_utf8.py",
        r#"import sys
sys.stderr.buffer.write(b'{"status":\xff\xfe\x00broken')
sys.stderr.buffer.flush()
sys.exit(2)
"#,
    );
    let out = ws.path("out.kicad_pcb");
    let res = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&source)
        .arg(&out)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&bridge)
        .output()
        .unwrap();
    assert_eq!(res.status.code(), Some(7));
    let op = parse_stdout_json(&res.stdout);
    assert_eq!(op["status"], "child_process_error");
    assert!(find_phase(&op, "native_export")["child"]["stderr_tail"]
        .as_str()
        .is_some());
    assert!(op["staging"]["cleaned_up"].as_bool().unwrap());
    assert!(!out.exists());
}

#[test]
fn sigterm_and_sigint_cancel_child_pgid_and_clean_staging() {
    let ws = Workspace::new("parent-signals");
    let source = ws.write("board.kicad_pcb", b"(kicad_pcb)");
    let rules = ws.write("rules.json", b"{}");

    for (idx, sig) in ["15", "2"].iter().enumerate() {
        let ready_tmp = ws.path(&format!("ready_{idx}.json.tmp"));
        let ready = ws.path(&format!("ready_{idx}.json"));
        let bridge_script = format!(
            r#"import json, os, pathlib, signal, subprocess, sys, time
grand = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
tmp_r = pathlib.Path({:?})
tmp_r.write_text(json.dumps({{"leader": os.getpid(), "grandchild": grand.pid}}))
os.replace(tmp_r, {:?})
time.sleep(60)
"#,
            ready_tmp, ready
        );
        let bridge = write_stub_bridge(&ws, &format!("slow_{idx}.py"), &bridge_script);
        let out = ws.path(&format!("out_{idx}.kicad_pcb"));
        let child = Command::new(engine_bin())
            .args(["route-native"])
            .arg(&source)
            .arg(&out)
            .arg("--rules")
            .arg(&rules)
            .arg("--native-bridge")
            .arg(&bridge)
            .arg("--timeout-ms")
            .arg("30000")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        let wait_start = Instant::now();
        while !ready.exists() && wait_start.elapsed() < Duration::from_secs(15) {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(ready.exists(), "stub child never became ready");
        let pids: Value = serde_json::from_slice(&fs::read(&ready).unwrap()).unwrap();
        let leader = pids["leader"].as_i64().unwrap();
        let grandchild = pids["grandchild"].as_i64().unwrap();

        let kill_st = Command::new("kill")
            .arg(format!("-{sig}"))
            .arg(child.id().to_string())
            .status()
            .unwrap();
        assert!(kill_st.success());

        let finished = child.wait_with_output().unwrap();
        assert_eq!(finished.status.code(), Some(6));
        let op = parse_stdout_json(&finished.stdout);
        assert_eq!(op["status"], "cancelled");
        assert_eq!(find_phase(&op, "native_export")["child"]["cancelled"], true);
        assert!(op["staging"]["cleaned_up"].as_bool().unwrap());
        assert!(!Path::new(op["staging"]["dir"].as_str().unwrap()).exists());
        assert!(!out.exists());

        wait_for_proc_exit(leader, Duration::from_secs(1));
        wait_for_proc_exit(grandchild, Duration::from_secs(1));
    }
}

#[test]
fn work_budget_and_wall_clock_separation_and_legacy_cli_compat() {
    let ws = Workspace::new("budget-sep");
    let source = ws.write("board.kicad_pcb", b"(kicad_pcb)");
    let rules = ws.write("rules.json", b"{}");
    let limits_zero = ws.write("limits_zero.json", b"{\"max_work\": 0}");
    let bridge = write_stub_bridge(&ws, "bridge.py", &standard_stub_script("", ""));

    // 1) --max-expansions 1 -> exit 4 budget_exhausted
    let out_exp = ws.path("out_exp.kicad_pcb");
    let r_exp = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&source)
        .arg(&out_exp)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&bridge)
        .arg("--max-expansions")
        .arg("1")
        .output()
        .unwrap();
    assert_eq!(r_exp.status.code(), Some(4));
    assert_eq!(
        parse_stdout_json(&r_exp.stdout)["status"],
        "budget_exhausted"
    );
    assert!(!out_exp.exists());

    // 2) --limits max_work 0 -> exit 5 work_exhausted
    let out_work = ws.path("out_work.kicad_pcb");
    let r_work = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&source)
        .arg(&out_work)
        .arg("--rules")
        .arg(&rules)
        .arg("--limits")
        .arg(&limits_zero)
        .arg("--native-bridge")
        .arg(&bridge)
        .output()
        .unwrap();
    assert_eq!(r_work.status.code(), Some(5));
    assert_eq!(
        parse_stdout_json(&r_work.stdout)["status"],
        "work_exhausted"
    );
    assert!(!out_work.exists());

    // 3) Different wall-clock timeouts produce identical deterministic routing summary
    let out_a = ws.path("out_a.kicad_pcb");
    let out_b = ws.path("out_b.kicad_pcb");
    let r_a = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&source)
        .arg(&out_a)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&bridge)
        .arg("--timeout-ms")
        .arg("15000")
        .output()
        .unwrap();
    let r_b = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&source)
        .arg(&out_b)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&bridge)
        .arg("--timeout-ms")
        .arg("60000")
        .output()
        .unwrap();
    assert_eq!(r_a.status.code(), Some(0));
    assert_eq!(r_b.status.code(), Some(0));
    let op_a = parse_stdout_json(&r_a.stdout);
    let op_b = parse_stdout_json(&r_b.stdout);
    assert_ne!(op_a["operation_id"], op_b["operation_id"]);
    assert_eq!(op_a["routing"], op_b["routing"]);
    assert_eq!(
        op_a["publication"]["output_sha256"],
        op_b["publication"]["output_sha256"]
    );

    // 4) Pre-existing --operation-result refused without overwriting
    let existing_op = ws.write("existing_op.json", b"preserve-op");
    let out_c = ws.path("out_c.kicad_pcb");
    let r_c = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&source)
        .arg(&out_c)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&bridge)
        .arg("--operation-result")
        .arg(&existing_op)
        .output()
        .unwrap();
    assert_eq!(r_c.status.code(), Some(8));
    assert_eq!(fs::read(&existing_op).unwrap(), b"preserve-op");
    assert!(!out_c.exists());

    // 5) Legacy 2-arg INPUT.json OUTPUT.json still overwrites existing OUTPUT.json
    let req = json!({
        "version": 1,
        "source_id": "a".repeat(64),
        "layer": "F.Cu",
        "bounds": {"min": [0, 0], "max": [60, 60]},
        "rules": {"width_nm": 2, "clearance_nm": 1, "grid_nm": 10, "edge_clearance_nm": 0},
        "nets": [{"id": 1, "name": "A"}],
        "pads": [
            {"id": "10000000-0000-4000-8000-000000000001", "net": 1, "at": [10, 10], "shape": {"kind": "circle", "radius_nm": 1}},
            {"id": "10000000-0000-4000-8000-000000000002", "net": 1, "at": [50, 10], "shape": {"kind": "circle", "radius_nm": 1}}
        ],
        "tracks": [],
        "max_expansions": 1000
    });
    let leg_in = ws.write("leg_in.json", serde_json::to_vec(&req).unwrap().as_slice());
    let leg_out = ws.write("leg_out.json", b"old-result");
    let leg_run = Command::new(engine_bin())
        .arg(&leg_in)
        .arg(&leg_out)
        .output()
        .unwrap();
    assert_eq!(leg_run.status.code(), Some(0));
    let leg_val: Value = serde_json::from_slice(&fs::read(&leg_out).unwrap()).unwrap();
    assert_eq!(leg_val["version"], 3);
    assert_eq!(leg_val["status"], "complete");
}

#[test]
fn mid_run_operation_result_collision_preserves_incumbent_and_reports_error() {
    let ws = Workspace::new("op-result-race");
    let source = ws.write("board.kicad_pcb", b"(kicad_pcb)");
    let rules = ws.write("rules.json", b"{}");

    // 1) Post-publish (published == true) concurrent --operation-result creation
    let op_result = ws.path("op_result.json");
    let out = ws.path("routed.kicad_pcb");
    let extra_apply = format!(
        "    tmp = pathlib.Path({:?}).with_name('.concurrent.tmp')\n    tmp.write_bytes(b'{{\"preexisting\":true}}\\n')\n    os.replace(tmp, {:?})\n",
        op_result, op_result
    );
    let bridge = write_stub_bridge(
        &ws,
        "bridge_post.py",
        &standard_stub_script("", &extra_apply),
    );
    let res = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&source)
        .arg(&out)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&bridge)
        .arg("--operation-result")
        .arg(&op_result)
        .output()
        .unwrap();
    assert_eq!(res.status.code(), Some(8));
    assert_eq!(fs::read(&op_result).unwrap(), b"{\"preexisting\":true}\n");
    assert!(out.exists());
    let op = parse_stdout_json(&res.stdout);
    assert_eq!(op["status"], "ambiguous_termination");
    assert_eq!(op["exit_code"], 8);
    assert_eq!(op["publication"]["commit_point_reached"], true);
    assert_eq!(op["publication"]["published"], true);
    assert_eq!(op["publication"]["ambiguous_termination"], true);
    assert!(op["publication"]["reconciliation_note"]
        .as_str()
        .unwrap()
        .contains("operation-result"));
    assert_eq!(op["staging"]["cleaned_up"], true);
    assert!(!fs::read_dir(&ws.dir).unwrap().any(|e| e
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".kicad-route-pub-")));

    // 2) Pre-publish (published == false) concurrent --operation-result creation
    let limits_zero = ws.write("limits_zero.json", b"{\"max_work\": 0}");
    let op_result_2 = ws.path("op_result_2.json");
    let out_2 = ws.path("routed_2.kicad_pcb");
    let extra_export = format!(
        "    tmp = pathlib.Path({:?}).with_name('.concurrent2.tmp')\n    tmp.write_bytes(b'{{\"concurrent\":\"pre_pub\"}}\\n')\n    os.replace(tmp, {:?})\n",
        op_result_2, op_result_2
    );
    let bridge_2 = write_stub_bridge(
        &ws,
        "bridge_pre.py",
        &standard_stub_script(&extra_export, ""),
    );
    let res2 = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&source)
        .arg(&out_2)
        .arg("--rules")
        .arg(&rules)
        .arg("--limits")
        .arg(&limits_zero)
        .arg("--native-bridge")
        .arg(&bridge_2)
        .arg("--operation-result")
        .arg(&op_result_2)
        .output()
        .unwrap();
    assert_eq!(res2.status.code(), Some(8));
    assert_eq!(
        fs::read(&op_result_2).unwrap(),
        b"{\"concurrent\":\"pre_pub\"}\n"
    );
    assert!(!out_2.exists());
    let op2 = parse_stdout_json(&res2.stdout);
    assert_eq!(op2["status"], "destination_exists");
    assert_eq!(op2["exit_code"], 8);
    assert_eq!(op2["publication"]["commit_point_reached"], false);
    assert_eq!(op2["publication"]["published"], false);
    assert_eq!(op2["publication"]["ambiguous_termination"], false);
    assert_eq!(op2["staging"]["cleaned_up"], true);
}

#[test]
fn chained_symlink_intermediate_sidecars_refused_before_child_launch() {
    let ws = Workspace::new("chained-sidecars");
    let rules = ws.write("rules.json", b"{}");
    let poison_marker = ws.path("poison_called");
    let poison_bridge = write_stub_bridge(
        &ws,
        "poison.py",
        &format!(
            "import pathlib, sys\npathlib.Path({:?}).write_text('called')\nsys.exit(99)\n",
            poison_marker
        ),
    );
    let ok_bridge = write_stub_bridge(&ws, "ok.py", &standard_stub_script("", ""));

    // Case 1: d1/top -> ../d2/mid -> ../d3/real with d2/mid.kicad_pro
    let real_1 = ws.write("c1/d3/real.kicad_pcb", b"(kicad_pcb)");
    fs::create_dir_all(ws.path("c1/d2")).unwrap();
    fs::create_dir_all(ws.path("c1/d1")).unwrap();
    let mid_1 = ws.path("c1/d2/mid.kicad_pcb");
    std::os::unix::fs::symlink(Path::new("../d3/real.kicad_pcb"), &mid_1).unwrap();
    ws.write("c1/d2/mid.kicad_pro", b"{}");
    let top_1 = ws.path("c1/d1/top.kicad_pcb");
    std::os::unix::fs::symlink(Path::new("../d2/mid.kicad_pcb"), &top_1).unwrap();
    let _ = real_1;

    let out1 = ws.path("out1.kicad_pcb");
    let r1 = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&top_1)
        .arg(&out1)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&poison_bridge)
        .output()
        .unwrap();
    assert_eq!(r1.status.code(), Some(2));
    assert!(!poison_marker.exists());
    let op1 = parse_stdout_json(&r1.stdout);
    assert_eq!(op1["status"], "unsupported");
    assert_eq!(op1["source"]["sidecar_check"]["kicad_pro_present"], true);
    assert_eq!(op1["source"]["sidecar_check"]["passed"], false);
    assert!(op1["staging"]["dir"].is_null());

    // Case 2: d2/mid.kicad_dru (dangling symlink)
    ws.write("c2/d3/real.kicad_pcb", b"(kicad_pcb)");
    fs::create_dir_all(ws.path("c2/d2")).unwrap();
    fs::create_dir_all(ws.path("c2/d1")).unwrap();
    let mid_2 = ws.path("c2/d2/mid.kicad_pcb");
    std::os::unix::fs::symlink(Path::new("../d3/real.kicad_pcb"), &mid_2).unwrap();
    std::os::unix::fs::symlink(ws.path("absent.dru"), ws.path("c2/d2/mid.kicad_dru")).unwrap();
    let top_2 = ws.path("c2/d1/top.kicad_pcb");
    std::os::unix::fs::symlink(Path::new("../d2/mid.kicad_pcb"), &top_2).unwrap();

    let out2 = ws.path("out2.kicad_pcb");
    let r2 = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&top_2)
        .arg(&out2)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&poison_bridge)
        .output()
        .unwrap();
    assert_eq!(r2.status.code(), Some(2));
    assert!(!poison_marker.exists());
    let op2 = parse_stdout_json(&r2.stdout);
    assert_eq!(op2["status"], "unsupported");
    assert_eq!(op2["source"]["sidecar_check"]["kicad_dru_present"], true);

    // Case 3: symlinked parent directory (d1/link_d2 -> ../d2_real) with d2_real/mid.kicad_pro
    ws.write("c3/d3/real.kicad_pcb", b"(kicad_pcb)");
    fs::create_dir_all(ws.path("c3/d2_real")).unwrap();
    fs::create_dir_all(ws.path("c3/d1")).unwrap();
    std::os::unix::fs::symlink(Path::new("../d2_real"), ws.path("c3/d1/link_d2")).unwrap();
    std::os::unix::fs::symlink(
        Path::new("../d3/real.kicad_pcb"),
        ws.path("c3/d2_real/mid.kicad_pcb"),
    )
    .unwrap();
    ws.write("c3/d2_real/mid.kicad_pro", b"{}");
    let top_3 = ws.path("c3/d1/top_rel.kicad_pcb");
    std::os::unix::fs::symlink(Path::new("link_d2/mid.kicad_pcb"), &top_3).unwrap();

    let out3 = ws.path("out3.kicad_pcb");
    let r3 = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&top_3)
        .arg(&out3)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&poison_bridge)
        .output()
        .unwrap();
    assert_eq!(r3.status.code(), Some(2));
    assert!(!poison_marker.exists());
    let op3 = parse_stdout_json(&r3.stdout);
    assert_eq!(op3["status"], "unsupported");
    assert_eq!(op3["source"]["sidecar_check"]["kicad_pro_present"], true);

    // Positive control: clean 2-hop symlink chain succeeds
    ws.write("clean/d3/real.kicad_pcb", b"(kicad_pcb)");
    fs::create_dir_all(ws.path("clean/d2")).unwrap();
    fs::create_dir_all(ws.path("clean/d1")).unwrap();
    std::os::unix::fs::symlink(
        Path::new("../d3/real.kicad_pcb"),
        ws.path("clean/d2/mid.kicad_pcb"),
    )
    .unwrap();
    let clean_top = ws.path("clean/d1/top.kicad_pcb");
    std::os::unix::fs::symlink(Path::new("../d2/mid.kicad_pcb"), &clean_top).unwrap();
    let out_ok = ws.path("out_ok.kicad_pcb");
    let r_ok = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&clean_top)
        .arg(&out_ok)
        .arg("--rules")
        .arg(&rules)
        .arg("--native-bridge")
        .arg(&ok_bridge)
        .output()
        .unwrap();
    assert_eq!(r_ok.status.code(), Some(0));
    let op_ok = parse_stdout_json(&r_ok.stdout);
    assert_eq!(op_ok["status"], "complete");
    assert_eq!(op_ok["source"]["sidecar_check"]["passed"], true);
}

#[test]
fn m3_2_cli_help_optional_rules_project_mismatch_and_stderr_json() {
    let ws = Workspace::new("m3-2-cli");
    let top_help = Command::new(engine_bin()).arg("--help").output().unwrap();
    assert_eq!(top_help.status.code(), Some(0));
    let top_txt = String::from_utf8_lossy(&top_help.stdout);
    assert!(top_txt.contains("INPUT.json") && top_txt.contains("route-native"));

    let sub_help = Command::new(engine_bin())
        .args(["route-native", "--help"])
        .output()
        .unwrap();
    assert_eq!(sub_help.status.code(), Some(0));
    let sub_txt = String::from_utf8_lossy(&sub_help.stdout);
    assert!(sub_txt.contains("[--rules") && sub_txt.contains("[--project"));
    assert!(top_txt.contains(sub_txt.trim()));

    let source = ws.write("board.kicad_pcb", b"(kicad_pcb)");
    let other_proj = ws.write("other.kicad_pro", br#"{"meta":{"version":3}}"#);
    let poison_marker = ws.path("poison_called");
    let poison_bridge = write_stub_bridge(
        &ws,
        "poison.py",
        &format!(
            "import pathlib, sys\npathlib.Path({:?}).write_text('called')\nsys.exit(99)\n",
            poison_marker
        ),
    );
    let out1 = ws.path("out1.kicad_pcb");
    let r_mismatch = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&source)
        .arg(&out1)
        .arg("--project")
        .arg(&other_proj)
        .arg("--native-bridge")
        .arg(&poison_bridge)
        .output()
        .unwrap();
    assert_eq!(r_mismatch.status.code(), Some(2));
    assert!(!poison_marker.exists());
    let stderr_str = String::from_utf8_lossy(&r_mismatch.stderr);
    let last_line = stderr_str.lines().last().unwrap();
    let parsed: serde_json::Value = serde_json::from_str(last_line).unwrap();
    assert_eq!(parsed["exit_code"], 2);
    assert_eq!(parsed["status"], "invalid");

    // Optional --rules succeeds when valid .kicad_pro exists beside source.
    ws.write(
        "board.kicad_pro",
        br#"{"meta":{"version":3},"board":{"design_settings":{"rules":{"min_track_width":0.2}}}}"#,
    );
    let ok_bridge = write_stub_bridge(&ws, "ok.py", &standard_stub_script("", ""));
    let out2 = ws.path("out2.kicad_pcb");
    let r_ok = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&source)
        .arg(&out2)
        .arg("--native-bridge")
        .arg(&ok_bridge)
        .output()
        .unwrap();
    assert_eq!(
        r_ok.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&r_ok.stderr)
    );

    // Stem-changing source symlink must not bypass --project canonical stem validation.
    let real_stem = ws.write("stem_real/real_name.kicad_pcb", b"(kicad_pcb)");
    fs::create_dir_all(ws.path("stem_link")).unwrap();
    let symlink_stem = ws.path("stem_link/alias_name.kicad_pcb");
    std::os::unix::fs::symlink(&real_stem, &symlink_stem).unwrap();
    let alias_proj = ws.write(
        "stem_real/alias_name.kicad_pro",
        br#"{"meta":{"version":3}}"#,
    );
    let out3 = ws.path("out3.kicad_pcb");
    let r_symlink_stem = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&symlink_stem)
        .arg(&out3)
        .arg("--project")
        .arg(&alias_proj)
        .arg("--native-bridge")
        .arg(&poison_bridge)
        .output()
        .unwrap();
    assert_eq!(r_symlink_stem.status.code(), Some(2));
    assert!(!poison_marker.exists());
    let op_sym = parse_stdout_json(&r_symlink_stem.stdout);
    assert_eq!(op_sym["status"], "invalid");
}

#[test]
fn cli_refuses_sub_nm_ac_flags_and_short_ac_chain_with_exit_8() {
    let ws = Workspace::new("ac-cli-refusal");
    let source = ws.write("board.kicad_pcb", b"(kicad_pcb)");
    let poison_marker = ws.path("poison_called");
    let poison_bridge = write_stub_bridge(
        &ws,
        "poison.py",
        &format!(
            "import pathlib, sys\npathlib.Path({:?}).write_text('called')\nsys.exit(99)\n",
            poison_marker
        ),
    );
    for (idx, extra) in [
        vec!["--ac-match-tolerance", "1e-7"],
        vec!["--ac-meander-amplitude", "1e-7"],
        vec!["--meander-amplitude", "1e-7"],
        vec!["--group-meander-amplitude", "1e-7"],
        vec!["--length-match-tolerance", "1e-7"],
        vec!["--group-match-tolerance", "1e-7"],
        vec!["--group-delay-tolerance", "1e-7"],
        vec!["--impedance-uncoupled", "1e-7"],
        vec!["--ac-couple-chain-json", "[]"],
        vec!["--ac-couple-chain-json", "[\"C1\"]"],
        vec!["--ac-couple-chain-json", "[\"C1\",\"\"]"],
        vec!["--length-match-group-json", "[\"N1\"]"],
        vec!["--length-match-group-json", "[\"\"]"],
        vec!["--length-match-group-json", "[\"N1\",\"\"]"],
        vec!["--length-match-group-json", "{\"members\":[\"N1\"]}"],
        vec!["--length-match-group-json", "{\"members\":[\"N1\",\"\"]}"],
        vec![
            "--length-match-group-json",
            "{\"from_to\":[[\"U1-1\",\"U2-1\"]]}",
        ],
        vec![
            "--length-match-group-json",
            "{\"from_to\":[[\"U1-1\",\"\"],[\"U1-2\",\"U2-2\"]]}",
        ],
        vec![
            "--length-match-group-json",
            "{\"members\":[\"N1\",\"N2\"],\"tolerance_nm\":-1}",
        ],
        vec![
            "--length-match-group-json",
            "{\"members\":[\"N1\",\"N2\"],\"delay_tolerance_as\":-1}",
        ],
        vec![
            "--length-match-group-json",
            "{\"members\":[\"N1\",\"N2\"],\"tolerance_nm\":1000,\"delay_tolerance_as\":1000}",
        ],
        vec![
            "--length-match-group-json",
            "{\"members\":[\"N1\",\"N2\"],\"meander_amplitude_nm\":0}",
        ],
        vec![
            "--length-match-group-json",
            "{\"members\":[\"N1\",\"N2\"],\"meander_spacing_widths\":0.5}",
        ],
    ]
    .into_iter()
    .enumerate()
    {
        let out = ws.path(&format!("out_{idx}.kicad_pcb"));
        let res = Command::new(engine_bin())
            .args(["route-native"])
            .arg(&source)
            .arg(&out)
            .arg("--native-bridge")
            .arg(&poison_bridge)
            .args(&extra)
            .output()
            .unwrap();
        assert_eq!(
            res.status.code(),
            Some(8),
            "case {extra:?} expected exit 8, got {:?}: {}",
            res.status.code(),
            String::from_utf8_lossy(&res.stderr)
        );
        assert!(!poison_marker.exists());
    }

    // Zero tolerance and valid from_to JSON remain legal (reach the bridge)
    for (idx, extra) in [
        vec!["--length-match-tolerance", "0"],
        vec![
            "--length-match-group-json",
            "{\"from_to\":[[\"U1-1\",\"U2-1\"],[\"U1-2\",\"U2-2\"]],\"tolerance_nm\":0,\"meander_amplitude_nm\":100000,\"meander_spacing_widths\":1.0}",
        ],
    ]
    .into_iter()
    .enumerate()
    {
        let _ = fs::remove_file(&poison_marker);
        let out_ok = ws.path(&format!("out_ok_{idx}.kicad_pcb"));
        let res_ok = Command::new(engine_bin())
            .args(["route-native"])
            .arg(&source)
            .arg(&out_ok)
            .arg("--native-bridge")
            .arg(&poison_bridge)
            .args(&extra)
            .output()
            .unwrap();
        assert_eq!(res_ok.status.code(), Some(7));
        assert!(poison_marker.exists());
    }
}

#[test]
fn route_native_variadic_then_single_flag_preserves_source_and_output_order() {
    use kicad_route_engine::orchestration::parse_cli_args;
    use std::ffi::OsString;

    let to_os = |v: &[&str]| -> Vec<OsString> { v.iter().map(OsString::from).collect() };

    let cfg1 = parse_cli_args(&to_os(&[
        "--pair-layers",
        "F.Cu",
        "B.Cu",
        "src.kicad_pcb",
        "--rules",
        "rules.json",
        "out.kicad_pcb",
    ]))
    .unwrap();
    assert_eq!(cfg1.source, PathBuf::from("src.kicad_pcb"));
    assert_eq!(cfg1.output, PathBuf::from("out.kicad_pcb"));
    assert_eq!(cfg1.routing_options.pair_layers, vec!["F.Cu", "B.Cu"]);
    assert_eq!(cfg1.rules, Some(PathBuf::from("rules.json")));

    let cfg2 = parse_cli_args(&to_os(&[
        "--nets",
        "SIG_A",
        "in.kicad_pcb",
        "out.kicad_pcb",
        "--rules",
        "rules.json",
        "--native-bridge",
        "br.py",
    ]))
    .unwrap();
    assert_eq!(cfg2.source, PathBuf::from("in.kicad_pcb"));
    assert_eq!(cfg2.output, PathBuf::from("out.kicad_pcb"));
    assert_eq!(cfg2.routing_options.net_filters, vec!["SIG_A"]);

    let cfg3 = parse_cli_args(&to_os(&[
        "in.kicad_pcb",
        "--nets",
        "SIG_A",
        "out.kicad_pcb",
        "--timeout-ms",
        "15000",
        "--native-bridge",
        "br.py",
    ]))
    .unwrap();
    assert_eq!(cfg3.source, PathBuf::from("in.kicad_pcb"));
    assert_eq!(cfg3.output, PathBuf::from("out.kicad_pcb"));
    assert_eq!(cfg3.routing_options.net_filters, vec!["SIG_A"]);
    assert_eq!(cfg3.timeout_ms, 15000);

    let cfg4 = parse_cli_args(&to_os(&[
        "--length-match-group",
        "N1",
        "N2",
        "src.kicad_pcb",
        "--protect",
        "human",
        "out.kicad_pcb",
    ]))
    .unwrap();
    assert_eq!(cfg4.source, PathBuf::from("src.kicad_pcb"));
    assert_eq!(cfg4.output, PathBuf::from("out.kicad_pcb"));
    assert_eq!(
        cfg4.routing_options.length_match_groups[0].members,
        vec!["N1", "N2"]
    );

    assert!(parse_cli_args(&to_os(&[
        "--pair-layers",
        "src.kicad_pcb",
        "--rules",
        "rules.json",
        "out.kicad_pcb",
    ]))
    .is_err());

    // Real binary check: operation-result records exact source/destination order without swapping
    let ws = Workspace::new("variadic-order-cli");
    let source = ws.write("src.kicad_pcb", b"(kicad_pcb)");
    let rules = ws.write(
        "rules.json",
        br#"{"width_nm":200000,"clearance_nm":200000,"grid_nm":200000,"edge_clearance_nm":200000}"#,
    );
    let out_pcb = ws.path("out.kicad_pcb");
    let op_json = ws.path("op.json");
    let poison_bridge = write_stub_bridge(
        &ws,
        "poison.py",
        "import sys\nsys.stderr.write('BRIDGE_CALLED\\n')\nsys.exit(99)\n",
    );
    let res = Command::new(engine_bin())
        .args(["route-native", "--pair-layers", "F.Cu", "B.Cu"])
        .arg(&source)
        .arg("--rules")
        .arg(&rules)
        .arg(&out_pcb)
        .arg("--native-bridge")
        .arg(&poison_bridge)
        .arg("--operation-result")
        .arg(&op_json)
        .output()
        .unwrap();
    assert_eq!(res.status.code(), Some(7));
    let op: Value = serde_json::from_slice(&fs::read(&op_json).unwrap()).unwrap();
    assert_eq!(
        op["source"]["original_path"].as_str().unwrap(),
        source.to_str().unwrap()
    );
    assert_eq!(
        op["publication"]["destination_path"].as_str().unwrap(),
        out_pcb.to_str().unwrap()
    );
}

#[test]
fn route_native_compact_request_opts_near_16mib_succeeds() {
    let ws = Workspace::new("near-16mib-opts");
    let source = ws.write("board.kicad_pcb", b"(kicad_pcb)");
    let out_pcb = ws.path("out.kicad_pcb");
    // Export a request near MAX_REQUEST_BYTES (~15.2 MiB compact JSON, which pretty-printed would
    // exceed 16 MiB and trigger ChildProcessError/AdmissionExceeded if to_vec_pretty were used).
    let near_16mib_bridge = write_stub_bridge(
        &ws,
        "large_bridge.py",
        r#"#!/usr/bin/env python3
import hashlib, json, pathlib, sys
cmd = sys.argv[1]
if cmd == "export":
    board = pathlib.Path(sys.argv[2])
    out = pathlib.Path(sys.argv[3])
    max_exp = int(sys.argv[sys.argv.index("--max-expansions") + 1])
    source_id = hashlib.sha256(board.read_bytes()).hexdigest()
    # ~14.2 MiB of compact graphic polygons (<100k items; pretty-printed >45 MiB >> 16 MiB)
    outer = [[0, 0], [3, 0], [3, 1], [2, 1], [2, 2], [1, 2], [1, 1], [0, 1]]
    graphics = [
        {"id": f"20000000-0000-4000-8000-{i:012x}", "net": 0, "layer": "F.Cu",
         "shape": {"kind": "polygon", "outer": outer, "holes": [], "width_nm": 0}}
        for i in range(85000)
    ]
    req = {
        "version": 1,
        "source_id": source_id,
        "layer": "F.Cu",
        "bounds": {"min": [0, 0], "max": [60, 60]},
        "rules": {"width_nm": 2, "clearance_nm": 1, "grid_nm": 10, "edge_clearance_nm": 0},
        "nets": [{"id": 1, "name": "A"}],
        "pads": [
            {"id": "10000000-0000-4000-8000-000000000001", "net": 1, "at": [10, 10], "shape": {"kind": "circle", "radius_nm": 1}},
            {"id": "10000000-0000-4000-8000-000000000002", "net": 1, "at": [50, 10], "shape": {"kind": "circle", "radius_nm": 1}}
        ],
        "tracks": [],
        "graphics": graphics,
        "max_expansions": max_exp,
    }
    body = json.dumps(req, separators=(",", ":")).encode("utf-8")
    assert 13_000_000 < len(body) < 16 * 1024 * 1024, f"unexpected size {len(body)}"
    out.write_bytes(body)
elif cmd == "apply":
    board = pathlib.Path(sys.argv[2])
    plan_p = pathlib.Path(sys.argv[3])
    out = pathlib.Path(sys.argv[4])
    req_bytes = pathlib.Path(sys.argv[sys.argv.index("--request") + 1]).read_bytes()
    rep_p = pathlib.Path(sys.argv[sys.argv.index("--validation-report") + 1])
    plan = json.loads(plan_p.read_text())
    cand = board.read_bytes() + b"\n; routed"
    out.write_bytes(cand)
    report = {
        "schema": "kicad-route/native-apply-report/1",
        "version": 1,
        "source_id": hashlib.sha256(board.read_bytes()).hexdigest(),
        "request_sha256": hashlib.sha256(req_bytes).hexdigest(),
        "candidate_sha256": hashlib.sha256(cand).hexdigest(),
        "candidate_bytes": len(cand),
        "before_unconnected_count": 1,
        "after_unconnected_count": 0,
        "before_violation_count": 0,
        "after_violation_count": 0,
        "introduced_violation_count": 0,
        "added_track_count": len(plan["added_tracks"]),
        "kicad_version": "stub",
    }
    rep_p.write_text(json.dumps(report))
"#,
    );
    let res = Command::new(engine_bin())
        .args(["route-native"])
        .arg(&source)
        .arg(&out_pcb)
        .args(["--protect", "existing", "--timeout-ms", "60000"])
        .arg("--native-bridge")
        .arg(&near_16mib_bridge)
        .output()
        .unwrap();
    assert_eq!(
        res.status.code(),
        Some(0),
        "expected exit 0 for compact near-16 MiB request-opts.json, got {:?}: {}",
        res.status.code(),
        String::from_utf8_lossy(&res.stderr)
    );
    assert!(out_pcb.exists());
    assert!(MAX_REQUEST_BYTES == 16 * 1024 * 1024);
}

#[cfg(target_os = "linux")]
#[test]
fn killing_standalone_router_reaps_native_family_and_its_stage_only() {
    let ws = Workspace::new("parent-death");
    let source = ws.write("board.kicad_pcb", b"(kicad_pcb)");
    let tmp = ws.path("temp");
    let marker = ws.write("temp/foreign/marker", b"keep");
    let pids = ws.path("pids");
    let bridge = write_stub_bridge(
        &ws,
        "finite_bridge.py",
        &format!(
            r#"import os, pathlib, subprocess, sys, time
child=subprocess.Popen([sys.executable, "-c", "import time; time.sleep(5)"])
p=pathlib.Path({pids:?})
pending=p.with_suffix(".tmp")
pending.write_text(str(os.getpid())+" "+str(child.pid))
os.replace(pending,p)
time.sleep(5)
"#
        ),
    );
    let destination = ws.path("candidate.kicad_pcb");
    let result = ws.path("operation.json");
    let mut parent = Command::new(engine_bin())
        .arg("route-native")
        .arg(source)
        .arg(&destination)
        .arg("--native-bridge")
        .arg(bridge)
        .arg("--operation-result")
        .arg(&result)
        .env("TMPDIR", &tmp)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !pids.exists() && start.elapsed() < Duration::from_secs(3) {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(pids.exists(), "native child and grandchild failed to start");
    assert!(
        fs::read_dir(&tmp).unwrap().count() > 1,
        "expected a private stage"
    );
    parent.kill().unwrap();
    assert!(!parent.wait().unwrap().success());
    for pid in fs::read_to_string(&pids).unwrap().split_whitespace() {
        wait_for_proc_exit(pid.parse().unwrap(), Duration::from_secs(2));
    }
    let cleanup = Instant::now();
    while fs::read_dir(&tmp).unwrap().count() != 1 && cleanup.elapsed() < Duration::from_secs(2) {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(fs::read_dir(&tmp).unwrap().count(), 1);
    assert_eq!(fs::read(marker).unwrap(), b"keep");
    assert!(!destination.exists() && !result.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn staging_owner_leaves_replacement_directory_and_its_contents() {
    use std::io::{BufRead, BufReader};
    let ws = Workspace::new("stage-replaced");
    let mut owner = Command::new(engine_bin())
        .arg("--internal-native-stage-owner")
        .arg(&ws.dir)
        .arg("kicad-route-op-")
        .arg("test-identity")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(owner.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let stage = ws.path(line.split_whitespace().next().unwrap());
    fs::rename(&stage, ws.path("moved")).unwrap();
    fs::create_dir(&stage).unwrap();
    fs::write(stage.join("other-job"), b"preserve").unwrap();
    drop(owner.stdin.take());
    assert!(owner.wait().unwrap().success());
    assert_eq!(fs::read(stage.join("other-job")).unwrap(), b"preserve");
}

/// Runs route-native with the read end of the chosen output pipes already closed.
fn run_with_closed_outputs(
    ws: &Workspace,
    tag: &str,
    close_stdout: bool,
    close_stderr: bool,
    operation_result: bool,
) -> (Option<i32>, PathBuf, PathBuf, Vec<u8>) {
    let source = ws.write(&format!("{tag}/src/board.kicad_pcb"), b"(kicad_pcb)");
    let bridge = write_stub_bridge(
        ws,
        &format!("{tag}/bridge.py"),
        &standard_stub_script("", ""),
    );
    let out_dir = ws.path(&format!("{tag}/out"));
    fs::create_dir_all(&out_dir).unwrap();
    let output = out_dir.join("routed.kicad_pcb");
    let report = out_dir.join("op_result.json");
    let mut command = Command::new(engine_bin());
    command
        .arg("route-native")
        .arg(&source)
        .arg(&output)
        .arg("--native-bridge")
        .arg(&bridge)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if operation_result {
        command.arg("--operation-result").arg(&report);
    }
    let mut child = command.spawn().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    if close_stdout {
        drop(stdout);
    } else {
        thread::spawn(move || std::io::copy(&mut { stdout }, &mut std::io::sink()));
    }
    let mut diagnostics = Vec::new();
    if close_stderr {
        drop(stderr);
    } else {
        std::io::Read::read_to_end(&mut { stderr }, &mut diagnostics).unwrap();
    }
    let status = child.wait().unwrap();
    (status.code(), output, report, diagnostics)
}

#[test]
fn closed_stdout_or_stderr_after_publication_keeps_a_documented_exit_status() {
    let ws = Workspace::new("closed-outputs");

    // No saved report: the published board is left for the caller to reconcile.
    let (code, output, _, diagnostics) = run_with_closed_outputs(&ws, "stdout", true, false, false);
    let diagnostics = String::from_utf8_lossy(&diagnostics);
    assert_eq!(code, Some(8), "stderr: {diagnostics}");
    assert!(output.exists(), "board must stay published");
    assert!(
        diagnostics.contains("destination board was published")
            && diagnostics.contains("standard output"),
        "stderr: {diagnostics}"
    );
    assert!(!diagnostics.contains("panicked"), "stderr: {diagnostics}");

    // The saved report carries the result, so its status stands.
    let (code, output, report, diagnostics) =
        run_with_closed_outputs(&ws, "stdout-report", true, false, true);
    assert_eq!(
        code,
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&diagnostics)
    );
    assert!(output.exists());
    let saved: Value = serde_json::from_slice(&fs::read(&report).unwrap()).unwrap();
    assert_eq!(saved["status"], "complete");
    assert_eq!(saved["exit_code"], 0);

    // Both streams closed: still no crash status.
    let (code, output, _, _) = run_with_closed_outputs(&ws, "both", true, true, false);
    assert_eq!(code, Some(8));
    assert!(output.exists());

    // Closed stderr alone does not disturb a successful run.
    let (code, output, _, _) = run_with_closed_outputs(&ws, "stderr", false, true, false);
    assert_eq!(code, Some(0));
    assert!(output.exists());

    // A refusal with closed streams keeps its own status (usage error, exit 2 family).
    let mut child = Command::new(engine_bin())
        .args(["route-native", "--no-such-flag"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    drop(child.stderr.take());
    let refused = child.wait().unwrap().code();
    let reference = Command::new(engine_bin())
        .args(["route-native", "--no-such-flag"])
        .output()
        .unwrap()
        .status
        .code();
    assert_eq!(refused, reference);
    assert_ne!(refused, Some(101));
}

#[test]
fn route_native_cli_threads_env_bridge_mode_and_stock_hash_detection() {
    let ws = Workspace::new("m3-cli-contract");
    let source = ws.write("board.kicad_pcb", b"(kicad_pcb)");
    let stub = write_stub_bridge(&ws, "stub.py", &standard_stub_script("", ""));

    // Invalid --threads / --bridge-mode / AGENT_EE_ROUTER_THREADS -> exit 8
    for (args, env_val) in [
        (vec!["--threads", "0"], None),
        (vec!["--threads", "nope"], None),
        (vec!["--bridge-mode", "unknown"], None),
        (vec![], Some("0")),
        (vec![], Some("abc")),
    ] {
        let out_path = ws.path(&format!(
            "bad_{}.kicad_pcb",
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let mut cmd = Command::new(engine_bin());
        cmd.arg("route-native")
            .arg(&source)
            .arg(&out_path)
            .arg("--native-bridge")
            .arg(&stub)
            .args(&args);
        if let Some(v) = env_val {
            cmd.env("AGENT_EE_ROUTER_THREADS", v);
        } else {
            cmd.env_remove("AGENT_EE_ROUTER_THREADS");
        }
        let status = cmd.output().unwrap();
        assert_eq!(
            status.status.code(),
            Some(8),
            "args={args:?} env={env_val:?}"
        );
    }

    // Modified stub (non-stock content) runs through Python even with --bridge-mode auto
    let out_stub = ws.path("stub_out.kicad_pcb");
    let op_stub = ws.path("stub_op.json");
    let run_stub = Command::new(engine_bin())
        .args([
            "route-native",
            source.to_str().unwrap(),
            out_stub.to_str().unwrap(),
            "--native-bridge",
            stub.to_str().unwrap(),
            "--operation-result",
            op_stub.to_str().unwrap(),
            "--threads",
            "2",
        ])
        .env("AGENT_EE_ROUTER_THREADS", "5")
        .output()
        .unwrap();
    assert_eq!(
        run_stub.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&run_stub.stderr)
    );
    let op_doc: Value = serde_json::from_slice(&fs::read(&op_stub).unwrap()).unwrap();
    assert_eq!(op_doc["export_backend"], "python");
    assert_eq!(op_doc["apply_backend"], "python");
    assert_eq!(op_doc["threads_used"], 2);
    assert!(op_doc["winning_arm"].as_str().is_some());

    // AGENT_EE_ROUTER_THREADS applies when --threads is omitted
    let out_env = ws.path("env_out.kicad_pcb");
    let op_env = ws.path("env_op.json");
    let run_env = Command::new(engine_bin())
        .args([
            "route-native",
            source.to_str().unwrap(),
            out_env.to_str().unwrap(),
            "--native-bridge",
            stub.to_str().unwrap(),
            "--operation-result",
            op_env.to_str().unwrap(),
        ])
        .env("AGENT_EE_ROUTER_THREADS", "3")
        .output()
        .unwrap();
    assert_eq!(run_env.status.code(), Some(0));
    let op_env_doc: Value = serde_json::from_slice(&fs::read(&op_env).unwrap()).unwrap();
    assert_eq!(op_env_doc["threads_used"], 3);

    // Exact copy of stock tools/rust_engine_kicad.py triggers Rust bridge detection;
    // --bridge-mode rust refuses a copper-text board with exit 2 without executing Python.
    let stock_src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("tools/rust_engine_kicad.py");
    let stock_copy = ws.path("copied_stock_bridge.py");
    fs::copy(&stock_src, &stock_copy).unwrap();
    let copper_text_board = ws.write(
        "copper_text.kicad_pcb",
        b"(kicad_pcb (version 20240108) (generator pcbnew) (layers (0 \"F.Cu\" signal) (31 \"B.Cu\" signal)) (gr_text \"HI\" (at 0 0) (layer \"F.Cu\")))",
    );
    let out_rust_refused = ws.path("rust_refused.kicad_pcb");
    let op_rust_refused = ws.path("rust_refused_op.json");
    let run_refused = Command::new(engine_bin())
        .args([
            "route-native",
            copper_text_board.to_str().unwrap(),
            out_rust_refused.to_str().unwrap(),
            "--native-bridge",
            stock_copy.to_str().unwrap(),
            "--bridge-mode",
            "rust",
            "--operation-result",
            op_rust_refused.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(run_refused.status.code(), Some(2));
    let op_ref_doc: Value = serde_json::from_slice(&fs::read(&op_rust_refused).unwrap()).unwrap();
    assert_eq!(op_ref_doc["status"], "unsupported");
}

#[test]
fn concurrent_kicad_cli_drc_invocations_isolate_env_on_cold_home() {
    if Command::new("kicad-cli").arg("--version").output().is_err() {
        return;
    }
    let ws = Workspace::new("concurrent-kicad-cli-env");
    let stock_src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("tools/rust_engine_kicad.py");
    let stock_copy = ws.path("stock_bridge.py");
    fs::copy(&stock_src, &stock_copy).unwrap();
    let pcb = r#"(kicad_pcb
  (version 20240108)
  (generator "pcbnew")
  (generator_version "8.0")
  (general (thickness 1.6) (legacy_teardrops no))
  (paper "A4")
  (layers
    (0 "F.Cu" signal)
    (31 "B.Cu" signal)
    (44 "Edge.Cuts" user)
  )
  (setup (pad_to_mask_clearance 0))
  (net 0 "")
  (net 1 "SIG")
  (gr_line (start 0 0) (end 20 0) (stroke (width 0.1) (type default)) (layer "Edge.Cuts") (uuid "11111111-1111-4111-8111-111111111101"))
  (gr_line (start 20 0) (end 20 10) (stroke (width 0.1) (type default)) (layer "Edge.Cuts") (uuid "11111111-1111-4111-8111-111111111102"))
  (gr_line (start 20 10) (end 0 10) (stroke (width 0.1) (type default)) (layer "Edge.Cuts") (uuid "11111111-1111-4111-8111-111111111103"))
  (gr_line (start 0 10) (end 0 0) (stroke (width 0.1) (type default)) (layer "Edge.Cuts") (uuid "11111111-1111-4111-8111-111111111104"))
  (footprint "Test:Pad"
    (layer "F.Cu")
    (uuid "22222222-2222-4222-8222-222222222201")
    (at 4 5)
    (property "Reference" "J1" (at 0 -2) (layer "F.SilkS") (uuid "22222222-2222-4222-8222-222222222202"))
    (pad "1" smd circle (at 0 0) (size 1 1) (layers "F.Cu" "F.Mask") (net 1 "SIG") (uuid "22222222-2222-4222-8222-222222222203"))
  )
  (footprint "Test:Pad"
    (layer "F.Cu")
    (uuid "33333333-3333-4333-8333-333333333301")
    (at 16 5)
    (property "Reference" "J2" (at 0 -2) (layer "F.SilkS") (uuid "33333333-3333-4333-8333-333333333302"))
    (pad "1" smd circle (at 0 0) (size 1 1) (layers "F.Cu" "F.Mask") (net 1 "SIG") (uuid "33333333-3333-4333-8333-333333333303"))
  )
)
"#;
    let source = ws.write("board.kicad_pcb", pcb.as_bytes());
    let _dru = ws.write(
        "board.kicad_dru",
        b"(version 1)\n(rule min_w (constraint track_width (min 0.2mm)))\n",
    );
    let rules = ws.write(
        "rules.json",
        br#"{"width_nm":250000,"clearance_nm":200000,"grid_nm":250000,"edge_clearance_nm":500000}"#,
    );
    let cold_home = ws.path("cold_home");
    let cold_tmp = ws.path("cold_tmp");
    let cold_data = ws.path("cold_xdg_data");
    let cold_cfg = ws.path("cold_xdg_cfg");
    let cold_cache = ws.path("cold_xdg_cache");
    let cold_runtime = ws.path("cold_xdg_runtime");
    for d in [
        &cold_home,
        &cold_tmp,
        &cold_data,
        &cold_cfg,
        &cold_cache,
        &cold_runtime,
    ] {
        fs::create_dir_all(d).unwrap();
    }

    let handles: Vec<_> = (0..3)
        .map(|idx| {
            let bin = engine_bin();
            let src = source.clone();
            let rules = rules.clone();
            let bridge = stock_copy.clone();
            let out = ws.path(&format!("out_{idx}.kicad_pcb"));
            let op_res = ws.path(&format!("op_{idx}.json"));
            let env_dirs = [
                ("HOME", cold_home.clone()),
                ("TMPDIR", cold_tmp.clone()),
                ("XDG_DATA_HOME", cold_data.clone()),
                ("XDG_CONFIG_HOME", cold_cfg.clone()),
                ("XDG_CACHE_HOME", cold_cache.clone()),
                ("XDG_RUNTIME_DIR", cold_runtime.clone()),
            ];
            thread::spawn(move || {
                let mut cmd = Command::new(bin);
                cmd.args([
                    "route-native",
                    src.to_str().unwrap(),
                    out.to_str().unwrap(),
                    "--rules",
                    rules.to_str().unwrap(),
                    "--native-bridge",
                    bridge.to_str().unwrap(),
                    "--threads",
                    "4",
                    "--bridge-mode",
                    "auto",
                    "--operation-result",
                    op_res.to_str().unwrap(),
                ])
                .env_remove("KICAD_CONFIG_HOME");
                for (k, v) in env_dirs {
                    cmd.env(k, v);
                }
                let output = cmd.output().unwrap();
                (output, op_res, out)
            })
        })
        .collect();

    for h in handles {
        let (output, op_res, out) = h.join().unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(out.exists());
        let doc: Value = serde_json::from_slice(&fs::read(&op_res).unwrap()).unwrap();
        assert_eq!(doc["export_backend"], "rust");
        assert_eq!(doc["apply_backend"], "rust");
        assert_eq!(doc["threads_used"], 4);
    }
}

#[test]
fn route_native_rejects_dru_comment_text_var_and_non_stock_rust_bridge_mode() {
    let ws = Workspace::new("gate2-dru-and-bridge-mode");
    let stock_src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("tools/rust_engine_kicad.py");
    let stock_copy = ws.path("stock_bridge.py");
    fs::copy(&stock_src, &stock_copy).unwrap();
    let stub = write_stub_bridge(&ws, "stub.py", &standard_stub_script("", ""));

    let source = ws.write(
        "board.kicad_pcb",
        b"(kicad_pcb (version 20240108) (generator pcbnew) (layers (0 \"F.Cu\" signal) (31 \"B.Cu\" signal)))",
    );
    let _dru = ws.write(
        "board.kicad_dru",
        b"(version 1)\n# ${PROJECTNAME}\n(rule w (constraint track_width (min 0.2mm)))\n",
    );
    for mode in ["auto", "rust"] {
        let out = ws.path(&format!("out_dru_{mode}.kicad_pcb"));
        let op_path = ws.path(&format!("op_dru_{mode}.json"));
        let res = Command::new(engine_bin())
            .args([
                "route-native",
                source.to_str().unwrap(),
                out.to_str().unwrap(),
                "--native-bridge",
                stock_copy.to_str().unwrap(),
                "--bridge-mode",
                mode,
                "--operation-result",
                op_path.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert_eq!(
            res.status.code(),
            Some(2),
            "mode={mode} stderr: {}",
            String::from_utf8_lossy(&res.stderr)
        );
        let op: Value = serde_json::from_slice(&fs::read(&op_path).unwrap()).unwrap();
        assert_eq!(op["status"], "unsupported");
    }

    let clean_source = ws.write(
        "clean.kicad_pcb",
        b"(kicad_pcb (version 20240108) (generator pcbnew) (layers (0 \"F.Cu\" signal) (31 \"B.Cu\" signal)))",
    );
    let out_non_stock = ws.path("out_non_stock.kicad_pcb");
    let op_non_stock = ws.path("op_non_stock.json");
    let refused = Command::new(engine_bin())
        .args([
            "route-native",
            clean_source.to_str().unwrap(),
            out_non_stock.to_str().unwrap(),
            "--native-bridge",
            stub.to_str().unwrap(),
            "--bridge-mode",
            "rust",
            "--operation-result",
            op_non_stock.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(8));
    let op_doc: Value = serde_json::from_slice(&fs::read(&op_non_stock).unwrap()).unwrap();
    assert_eq!(op_doc["status"], "usage_refused");
}
