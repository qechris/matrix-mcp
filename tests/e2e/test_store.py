"""Encryption at rest and file permissions of the session file and store."""
import json
import os
import stat

import pytest

from mcp_client import MCPError

MARKER = "matrix-mcp-store.json"


def mode(path):
    return stat.S_IMODE(os.stat(path).st_mode)


def login(server, user):
    return server.call_tool("login", {"username": user.username, "password": user.password})


def test_session_file_and_store_are_owner_only(mcp, register_user, tmp_path):
    user = register_user("alice")
    workdir = tmp_path / "perms"
    login(mcp("alice", workdir=workdir), user)

    assert mode(workdir / "session.json") == 0o600
    assert mode(workdir / "store") == 0o700
    assert not (workdir / "session.json.tmp").exists()


def test_readable_session_file_is_tightened_on_start(mcp, register_user, tmp_path):
    user = register_user("alice")
    workdir = tmp_path / "legacy-perms"
    first = mcp("alice-1", workdir=workdir)
    login(first, user)
    first.close()
    os.chmod(workdir / "session.json", 0o644)
    os.chmod(workdir / "store", 0o755)

    second = mcp("alice-2", workdir=workdir)
    assert second.call_tool("whoami")["logged_in"] is True
    assert mode(workdir / "session.json") == 0o600
    assert mode(workdir / "store") == 0o700


def test_encrypted_store_restores_across_restart(mcp, register_user, tmp_path):
    user = register_user("alice")
    workdir = tmp_path / "encrypted"
    env = {"MATRIX_STORE_PASSPHRASE": "correct horse battery staple"}

    first = mcp("alice-1", workdir=workdir, env=env)
    device_id = login(first, user)["device_id"]
    first.close()

    marker = json.loads((workdir / "store" / MARKER).read_text())
    assert marker["passphrase_check"], "an encrypted store must record a passphrase check"

    second = mcp("alice-2", workdir=workdir, env=env)
    who = second.call_tool("whoami")
    assert who["logged_in"] is True
    assert who["device_id"] == device_id


def test_unencrypted_store_records_no_passphrase_check(mcp, register_user, tmp_path):
    user = register_user("alice")
    workdir = tmp_path / "plain"
    login(mcp("alice", workdir=workdir), user)
    marker = json.loads((workdir / "store" / MARKER).read_text())
    assert marker["passphrase_check"] is None


def test_passphrase_file_with_trailing_newline(mcp, register_user, tmp_path):
    user = register_user("alice")
    workdir = tmp_path / "from-file"
    secret = tmp_path / "secret"
    secret.write_text("s3cret-passphrase\n")

    first = mcp("alice-1", workdir=workdir, env={"MATRIX_STORE_PASSPHRASE_FILE": str(secret)})
    device_id = login(first, user)["device_id"]
    first.close()

    # The same passphrase given inline opens it, so the newline was dropped.
    second = mcp("alice-2", workdir=workdir, env={"MATRIX_STORE_PASSPHRASE": "s3cret-passphrase"})
    assert second.call_tool("whoami")["device_id"] == device_id


def test_wrong_passphrase_keeps_store_and_refuses_login(mcp, register_user, tmp_path):
    user = register_user("alice")
    workdir = tmp_path / "wrong"

    first = mcp("alice-1", workdir=workdir, env={"MATRIX_STORE_PASSPHRASE": "right"})
    device_id = login(first, user)["device_id"]
    first.close()

    wrong = mcp("alice-2", workdir=workdir, env={"MATRIX_STORE_PASSPHRASE": "wrong"})
    assert wrong.call_tool("whoami")["logged_in"] is False
    # A login would discard the store for a new device: refused instead.
    with pytest.raises(MCPError, match="does not unlock"):
        login(wrong, user)
    wrong.close()

    right = mcp("alice-3", workdir=workdir, env={"MATRIX_STORE_PASSPHRASE": "right"})
    who = right.call_tool("whoami")
    assert who["logged_in"] is True
    assert who["device_id"] == device_id


def test_passphrase_on_unencrypted_store_is_refused(mcp, register_user, tmp_path):
    user = register_user("alice")
    workdir = tmp_path / "plain-then-pass"

    first = mcp("alice-1", workdir=workdir)
    device_id = login(first, user)["device_id"]
    first.close()

    second = mcp("alice-2", workdir=workdir, env={"MATRIX_STORE_PASSPHRASE": "late"})
    assert second.call_tool("whoami")["logged_in"] is False
    with pytest.raises(MCPError, match="created without a passphrase"):
        login(second, user)
    second.close()

    # Nothing was lost: without the passphrase the old device is still there.
    third = mcp("alice-3", workdir=workdir)
    assert third.call_tool("whoami")["device_id"] == device_id


def test_encrypted_store_without_passphrase_is_refused(mcp, register_user, tmp_path):
    user = register_user("alice")
    workdir = tmp_path / "pass-then-none"

    first = mcp("alice-1", workdir=workdir, env={"MATRIX_STORE_PASSPHRASE": "pw"})
    login(first, user)
    first.close()

    second = mcp("alice-2", workdir=workdir)
    assert second.call_tool("whoami")["logged_in"] is False
    with pytest.raises(MCPError, match="is encrypted"):
        login(second, user)


def test_switch_to_encrypted_store_after_logout(mcp, register_user, tmp_path):
    """The documented route: log out without the passphrase, then log in with it."""
    user = register_user("alice")
    workdir = tmp_path / "migrate"

    first = mcp("alice-1", workdir=workdir)
    login(first, user)
    first.call_tool("logout")
    first.close()
    assert not (workdir / "store" / MARKER).exists()

    env = {"MATRIX_STORE_PASSPHRASE": "now-encrypted"}
    second = mcp("alice-2", workdir=workdir, env=env)
    device_id = login(second, user)["device_id"]
    second.close()

    third = mcp("alice-3", workdir=workdir, env=env)
    assert third.call_tool("whoami")["device_id"] == device_id
