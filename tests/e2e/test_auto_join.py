"""Invite and space tools, and the allowlist gates on auto_join."""
import pytest

from conftest import create_room, hs_http
from mcp_client import MCPError


def _create(token, body):
    status, resp = hs_http("POST", "/_matrix/client/v3/createRoom", token=token, body=body)
    assert status == 200, f"createRoom failed: {resp}"
    return resp["room_id"]


def create_dm(token, invitee):
    return _create(
        token, {"is_direct": True, "invite": [invitee], "preset": "trusted_private_chat"}
    )


def create_space(token, name, children):
    space = _create(
        token,
        {"name": name, "preset": "public_chat", "creation_content": {"type": "m.space"}},
    )
    for child in children:
        status, resp = hs_http(
            "PUT",
            f"/_matrix/client/v3/rooms/{space}/state/m.space.child/{child}",
            token=token,
            body={"via": ["localhost"]},
        )
        assert status == 200, f"adding space child failed: {resp}"
    return space


def test_auto_join_refuses_without_lists(logged_in):
    alice = logged_in("alice")
    with pytest.raises(MCPError, match="auto-join is off"):
        alice.call_tool("auto_join")


def test_invites_only_from_allowlisted_users(logged_in, register_user):
    bob = register_user("bob")
    carol = register_user("carol")
    alice = logged_in("alice", env={"MATRIX_AUTO_JOIN_INVITERS": bob.user_id})

    from_bob = create_room(bob.token, "Bob's Room", invite=[alice.user.user_id])
    from_carol = create_room(carol.token, "Carol's Room", invite=[alice.user.user_id])
    dm_from_bob = create_dm(bob.token, alice.user.user_id)

    invites = alice.call_tool("list_invites")
    by_id = {i["room_id"]: i for i in invites["invites"]}
    assert by_id[from_carol]["inviter"] == carol.user_id
    assert by_id[dm_from_bob]["is_direct"] is True
    assert by_id[from_bob]["is_direct"] is False

    report = alice.call_tool("auto_join")
    assert report["joined"] == [from_bob]
    assert report["rate_limited"] is False

    left = {i["room_id"] for i in alice.call_tool("list_invites")["invites"]}
    assert left == {from_carol, dm_from_bob}


def test_walks_only_listed_spaces(logged_in, register_user):
    bob = register_user("bob")
    rooms = [
        create_room(bob.token, f"Room {i}", public=True) for i in range(3)
    ]
    listed = create_space(bob.token, "Listed", rooms[:2])
    unlisted = create_space(bob.token, "Unlisted", rooms[2:])
    alice = logged_in("alice", env={"MATRIX_AUTO_JOIN_SPACES": listed})

    children = alice.call_tool("get_space_children", {"space_id": listed})
    assert [r["room_id"] for r in children["rooms"]][0] == listed
    assert {r["room_id"] for r in children["rooms"]} == {listed, *rooms[:2]}
    assert not any(r["joined"] for r in children["rooms"])
    assert children["truncated"] is False

    report = alice.call_tool("auto_join")
    assert set(report["joined"]) == {listed, *rooms[:2]}

    joined = {r["room_id"] for r in alice.call_tool("list_rooms")["rooms"]}
    assert {listed, *rooms[:2]} <= joined
    assert unlisted not in joined and rooms[2] not in joined

    # Nothing left to do on a second run.
    assert alice.call_tool("auto_join")["joined"] == []
