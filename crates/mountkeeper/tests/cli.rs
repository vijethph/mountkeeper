use std::path::Path;
use std::process::Command as StdCommand;

fn run(args: &[&str], cache: &Path, state: &Path) -> std::process::Output {
    StdCommand::new(env!("CARGO_BIN_EXE_mountkeeper"))
        .args(args)
        .env("XDG_CACHE_HOME", cache)
        .env("XDG_STATE_HOME", state)
        .env("NO_COLOR", "1")
        .output()
        .expect("run mountkeeper")
}

fn stdout(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}
fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn mounts_json_has_schema_version() {
    let td = tempfile::tempdir().unwrap();
    let out = run(&["mounts", "--json"], td.path(), td.path());
    assert!(out.status.success(), "{}", stderr(&out));
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["schema_version"], 1);
    assert!(v["mounts"].is_array());
}

#[test]
fn scan_json_totals_and_exit_codes() {
    let td = tempfile::tempdir().unwrap();
    let tree = td.path().join("tree");
    std::fs::create_dir_all(tree.join("sub")).unwrap();
    std::fs::write(tree.join("sub/f"), vec![0u8; 4096]).unwrap();
    let cache = td.path().join("cache");
    let state = td.path().join("state");
    let out = run(&["scan", tree.to_str().unwrap(), "--json"], &cache, &state);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["schema_version"], 1);
    assert_eq!(v["status"], "complete");
    assert!(v["total_alloc"].as_u64().unwrap() >= 4096);
    // exit 5: scan-only cannot link
    let out = run(
        &[
            "--scan-only",
            "link",
            tree.join("sub/f").to_str().unwrap(),
            "--to",
            td.path().join("ws").to_str().unwrap(),
        ],
        &cache,
        &state,
    );
    assert_eq!(
        out.status.code(),
        Some(5),
        "stdout={} stderr={}",
        stdout(&out),
        stderr(&out)
    );
}

#[test]
fn move_dry_run_then_apply_then_history() {
    if libc_getuid() == 0 {
        return;
    }
    let td = tempfile::tempdir().unwrap();
    let tree = td.path().join("tree");
    std::fs::create_dir_all(tree.join("data")).unwrap();
    std::fs::write(tree.join("data/f.txt"), b"payload").unwrap();
    let ws = td.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let cache = td.path().join("cache");
    let state = td.path().join("state");
    let src = tree.join("data");

    let out = run(
        &[
            "move",
            src.to_str().unwrap(),
            "--to",
            ws.to_str().unwrap(),
            "--dry-run",
        ],
        &cache,
        &state,
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(src.join("f.txt").exists(), "dry-run must not move");

    let out = run(
        &[
            "move",
            src.to_str().unwrap(),
            "--to",
            ws.to_str().unwrap(),
            "--yes",
        ],
        &cache,
        &state,
    );
    assert!(out.status.success(), "{} {}", stdout(&out), stderr(&out));
    assert!(!src.exists());
    // destination: workspace/<basename> for non-NFS source
    let dst = ws.join("data/f.txt");
    assert_eq!(std::fs::read(&dst).unwrap(), b"payload");

    let out = run(&["history"], &cache, &state);
    assert!(stdout(&out).contains("[done]"), "{}", stdout(&out));
}

#[test]
fn scan_resume_does_not_poison_cache() {
    let td = tempfile::tempdir().unwrap();
    let tree = td.path().join("tree");
    for i in 0..120 {
        let d = tree.join(format!("d{i}"));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("f"), vec![0u8; 2048]).unwrap();
    }
    let cache = td.path().join("cache");
    let state = td.path().join("state");
    // interrupted first run (tiny budget), then resume to completion
    let out = run(
        &[
            "--concurrency",
            "1",
            "scan",
            tree.to_str().unwrap(),
            "--timeout",
            "1ms",
            "--json",
        ],
        &cache,
        &state,
    );
    let v1: serde_json::Value =
        serde_json::from_str(&stdout(&out)).unwrap_or(serde_json::json!({}));
    let resumed_already = v1.get("status").and_then(|s| s.as_str()) == Some("complete");

    let out = run(
        &[
            "--concurrency",
            "2",
            "scan",
            tree.to_str().unwrap(),
            "--timeout",
            "30s",
            "--json",
            "--resume",
        ],
        &cache,
        &state,
    );
    assert!(out.status.success(), "{} {}", stdout(&out), stderr(&out));
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["status"], "complete");
    let total = v["total_alloc"].as_u64().unwrap();
    assert!(total > 0);

    // The persisted cache must agree: resuming into a NEW scan row used to
    // store an empty "complete" tree. Open the cache DB directly.
    let store = mountkeeper_core::store::Store::open_or_rebuild(
        &cache.join("mountkeeper").join("cache.db"),
    )
    .unwrap();
    let snap = store.latest_scan(&tree).unwrap().expect("cached scan");
    assert_eq!(snap.status, mountkeeper_core::scan::ScanStatus::Complete);
    let _ = resumed_already;
    assert_eq!(
        snap.root.total_alloc, total,
        "cached totals must match the resumed scan"
    );
    assert!(!snap.root.children.is_empty());
}

#[test]
fn completions_smoke() {
    let td = tempfile::tempdir().unwrap();
    let out = run(&["completions", "bash"], td.path(), td.path());
    assert!(out.status.success());
    assert!(stdout(&out).contains("mountkeeper"));
}

fn libc_getuid() -> u32 {
    // test-only: avoid a libc dep by reading /proc self status
    let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            return rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(1000);
        }
    }
    1000
}
