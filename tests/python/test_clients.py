"""The clients of the Python server: their callbacks, list and disconnection."""

import subprocess
import threading
from types import SimpleNamespace

import pytest
from egui_states import ClientInfo, Role
from egui_states_test_bindings import (  # ty: ignore[import-not-found]
    State,
    StatesServer,
)
from tests.python_test_helpers.network import free_port
from tests.python_test_helpers.waiting import wait_until


def _port(server: StatesServer) -> int:
    address = server.address()
    assert address is not None
    return address[1]


def _hold(request: pytest.FixtureRequest, server: StatesServer, description: str) -> subprocess.Popen[str]:
    """Start a ``client-probe`` that stays connected and describes itself.

    Returns:
        subprocess.Popen[str]: The probe; the caller ends it.
    """
    return subprocess.Popen(
        [
            request.config._client_probe,  # ty: ignore[missing-attribute]
            "--description",
            description,
            "hold-query",
            str(_port(server)),
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        text=True,
    )


def test_callbacks_and_the_client_list_describe_the_connected_client(
    request: pytest.FixtureRequest, server_bundle: tuple[StatesServer, State, list[Exception]]
) -> None:
    """``on_connect``, ``clients`` and ``on_disconnect`` see the same client."""
    server, _states, errors = server_bundle
    events: list[tuple[str, ClientInfo]] = []
    arrived = threading.Condition()

    def record(kind: str):
        def callback(client: ClientInfo) -> None:
            with arrived:
                events.append((kind, client))
                arrived.notify_all()

        return callback

    server.on_connect(record("connect"))
    server.on_disconnect(record("disconnect"))
    assert server.clients() == []
    # Without a client, neither form of disconnecting does anything.
    server.disconnect_client()

    probe = _hold(request, server, "python test")
    try:
        with arrived:
            assert arrived.wait_for(lambda: len(events) == 1, timeout=10), "the client did not connect"
        kind, client = events[0]
        assert kind == "connect"
        assert client.role is Role.Active
        assert client.description == "python test"
        assert client.address.startswith("127.0.0.1:")
        assert server.clients() == [client]
        assert hash(server.clients()[0]) == hash(client)
        assert "python test" in repr(client)

        server.disconnect_client(client)
        with arrived:
            assert arrived.wait_for(lambda: len(events) == 2, timeout=10), "the client did not leave"
        assert events[1] == ("disconnect", client)
        wait_until(lambda: not server.is_connected())
        assert server.clients() == []
        # The client has left: its info disconnects nothing any more.
        server.disconnect_client(client)
    finally:
        probe.kill()
        probe.wait()
    assert not errors


def test_the_client_message_dispatcher_wraps_the_sender(
    local_bundle: tuple[StatesServer, State, list[Exception]],
) -> None:
    """The dispatcher hands a callback the sender as a ``ClientInfo`` and the text.

    A unit test of the dispatcher: the server core is replaced by a stub.
    """
    server, _states, _errors = local_bundle
    received: list[tuple[ClientInfo, str]] = []
    server.on_client_message(lambda client, text: received.append((client, text)))

    info = SimpleNamespace(serial=lambda: 3, address=lambda: "127.0.0.1:4000", role=lambda: 0, description=lambda: "")
    core = server._server
    try:
        server._server = SimpleNamespace(client_event=lambda event_id: info)
        server._dispatch_client_message("diagnostic")
    finally:
        server._server = core
    assert len(received) == 1
    client, text = received[0]
    assert text == "diagnostic"
    assert client.address == "127.0.0.1:4000"
    assert client.role is Role.Active
    assert not client.description


@pytest.mark.parametrize("role", [Role.Active, Role.Passive])
def test_a_client_report_reaches_its_callback_with_the_sender(request: pytest.FixtureRequest, role: Role) -> None:
    """A real client's error report reaches ``on_client_message`` with its sender.

    The probe knows none of the server's states, so it reports each state
    the server synchronizes, as an active or as a passive client.
    """
    server = StatesServer(max_passive_clients=1)
    received: list[tuple[ClientInfo, str]] = []
    arrived = threading.Condition()

    def record(client: ClientInfo, text: str) -> None:
        with arrived:
            received.append((client, text))
            arrived.notify_all()

    server.on_client_message(record)
    port = free_port()
    server.start(port, (127, 0, 0, 1))
    try:
        subprocess.run(
            [
                request.config._client_probe,  # ty: ignore[missing-attribute]
                "--description",
                "reporter",
                "--role",
                role.name.lower(),
                "report",
                str(port),
            ],
            capture_output=True,
            text=True,
            timeout=30,
            check=True,
        )
        with arrived:
            assert arrived.wait_for(lambda: received, timeout=10), "no report arrived"
        client, text = received[0]
        assert client.role is role
        assert client.description == "reporter"
        assert client.address.startswith("127.0.0.1:")
        assert "not found" in text, text
    finally:
        server.stop()
