from pathlib import Path

import pytest

import mountkeeper


def test_discover_returns_list():
    mounts = mountkeeper.discover()
    assert isinstance(mounts, list)
    for m in mounts:
        assert isinstance(m.mount_point, Path)
        assert isinstance(m.read_only, bool)


def test_scan_local_tree(tmp_path: Path):
    (tmp_path / "sub").mkdir()
    (tmp_path / "sub" / "f.bin").write_bytes(b"x" * 5000)
    report = mountkeeper.scan(tmp_path, timeout=30)
    assert report.status == "complete"
    assert report.total_alloc >= 5000
    assert report.root.path == tmp_path
    names = [c.name for c in report.root.children]
    assert "sub" in names


def test_plan_move_dry_warnings_and_apply(tmp_path: Path):
    src = tmp_path / "data"
    src.mkdir()
    (src / "f.txt").write_text("payload")
    ws = tmp_path / "ws"
    ws.mkdir()
    # XDG dirs for the journal live under tmp so the test is hermetic
    import os

    os.environ["XDG_CACHE_HOME"] = str(tmp_path / "cache")
    os.environ["XDG_STATE_HOME"] = str(tmp_path / "state")
    plan = mountkeeper.plan_move([src], ws)
    assert plan.warnings
    assert src.exists(), "planning must not move"
    plan.apply()
    assert not src.exists()
    assert (ws / "data" / "f.txt").read_text() == "payload"


def test_error_code_attribute(tmp_path: Path):
    with pytest.raises(mountkeeper.MountkeeperError) as exc:
        mountkeeper.plan_link([tmp_path / "does-not-exist"], tmp_path / "ws")
    assert exc.value.code
