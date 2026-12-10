"""Cross-signing: automatic on password login, and the bootstrap_cross_signing tool."""
import time


AUTO = {"MATRIX_AUTO_CROSS_SIGNING": "1"}


def _wait_verified(server, tries=30):
    for _ in range(tries):
        server.call_tool("sync")
        if server.call_tool("whoami").get("device_verified"):
            return True
        time.sleep(1)
    return False


def test_login_leaves_cross_signing_alone_by_default(logged_in):
    alice = logged_in("alice")
    alice.call_tool("sync")
    assert alice.call_tool("whoami")["device_verified"] is False


def test_password_login_sets_up_cross_signing_when_enabled(logged_in):
    alice = logged_in("alice", env=AUTO)
    assert _wait_verified(alice), "password login should create and sign an identity"


def test_bootstrap_for_token_session(mcp, register_user):
    user = register_user("tok")
    server = mcp("tok")
    server.call_tool(
        "login_with_token",
        {"user_id": user.user_id, "device_id": user.device_id, "access_token": user.token},
    )

    # Synapse lets an account upload its first cross-signing keys without a
    # password (MSC3967), so this may succeed without one.
    first = server.call_tool("bootstrap_cross_signing", {"password": user.password})
    assert first["identity_created"] is True
    assert first["cross_signing_complete"] is True
    assert first["device_verified"] is True
    assert user.password not in str(first)

    # A second call leaves the existing identity alone.
    again = server.call_tool("bootstrap_cross_signing", {"password": user.password})
    assert again["identity_created"] is False
    assert again["stored_in_secret_storage"] is False


def test_bootstrap_never_replaces_existing_identity(mcp, logged_in):
    alice = logged_in("alice", env=AUTO)
    assert _wait_verified(alice)
    before = alice.call_tool("whoami")

    # A second device for the same account: the identity exists on the
    # server, so this must not create a new one even with a password and a
    # (bogus) recovery key.
    other = mcp("alice-2")
    other.call_tool(
        "login", {"username": alice.user.username, "password": alice.user.password}
    )
    result = other.call_tool(
        "bootstrap_cross_signing",
        {"password": alice.user.password, "recovery_key": "EsT0 not a real key"},
    )
    assert result["identity_created"] is False
    assert result["stored_in_secret_storage"] is False
    # The first device is still cross-signed by the original identity.
    assert alice.call_tool("whoami")["device_verified"] == before["device_verified"]
