"""An active client and passive clients of the Python server."""

import subprocess
import threading
import time

import pytest
from egui_states import ClientInfo, ClientPolicy, Role
from egui_states_test_bindings import StatesServer  # ty: ignore[import-not-found]
from tests.python_test_helpers.network import free_port
from tests.python_test_helpers.waiting import wait_until


def _probe(request: pytest.FixtureRequest, port: int, role: str, description: str) -> subprocess.Popen[str]:
    """Start a ``client-probe`` that stays connected in ``role``.

    Returns:
        subprocess.Popen[str]: The probe; the caller ends it.
    """
    return subprocess.Popen(
        [
            request.config._client_probe,  # ty: ignore[missing-attribute]
            "--description",
            description,
            "--role",
            role,
            "hold-query",
            str(port),
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        text=True,
    )


class Events:
    """The connect and disconnect callbacks of a server, recorded."""

    def __init__(self, server: StatesServer) -> None:
        """Record the callbacks of ``server`` from now on.

        Args:
            server (StatesServer): The server whose callbacks are recorded.
        """
        self.events: list[tuple[str, ClientInfo]] = []
        self.arrived = threading.Condition()
        server.on_connect(lambda client: self._record("connect", client))
        server.on_disconnect(lambda client: self._record("disconnect", client))

    def _record(self, kind: str, client: ClientInfo) -> None:
        with self.arrived:
            self.events.append((kind, client))
            self.arrived.notify_all()

    def wait(self, count: int) -> list[tuple[str, ClientInfo]]:
        """Wait until ``count`` events arrived.

        Returns:
            list[tuple[str, ClientInfo]]: The events so far.
        """
        with self.arrived:
            assert self.arrived.wait_for(lambda: len(self.events) >= count, timeout=10), self.events
            return list(self.events)


def test_the_passive_policy_needs_room_for_passive_clients() -> None:
    """``ClientPolicy.Passive`` without passive clients cannot work."""
    with pytest.raises(ValueError, match="max_passive_clients"):
        StatesServer(signals_workers=1, client_policy=ClientPolicy.Passive)


def test_passive_clients_are_listed_called_back_and_disconnected(request: pytest.FixtureRequest) -> None:
    """The active client first, then the passive ones in the order they joined."""
    server = StatesServer(signals_workers=1, max_passive_clients=2)
    events = Events(server)
    port = free_port()
    server.start(port, (127, 0, 0, 1))
    probes = []
    try:
        probes.append(_probe(request, port, "active", "operator"))
        events.wait(1)
        probes.append(_probe(request, port, "passive", "viewer 1"))
        events.wait(2)
        probes.append(_probe(request, port, "passive", "viewer 2"))
        events.wait(3)
        clients = server.clients()
        assert [(client.role, client.description) for client in clients] == [
            (Role.Active, "operator"),
            (Role.Passive, "viewer 1"),
            (Role.Passive, "viewer 2"),
        ]
        assert [client for _, client in events.wait(3)] == clients
        assert server.is_connected()

        # A third passive client finds the server full.
        refused = subprocess.run(
            [
                request.config._client_probe,  # ty: ignore[missing-attribute]
                "--description",
                "viewer 3",
                "--role",
                "passive",
                "connect-once",
                str(port),
            ],
            capture_output=True,
            text=True,
            timeout=30,
            check=True,
        )
        assert refused.stdout.strip() == "refused Some(Full)", refused
        assert len(server.clients()) == 3

        # Disconnecting a passive client leaves the others.
        viewer = clients[1]
        server.disconnect_client(viewer)
        assert events.wait(4)[3] == ("disconnect", viewer)
        wait_until(lambda: viewer not in server.clients())
        assert server.clients() == [clients[0], clients[2]]
        assert server.is_connected()

        # Stopping the server ends every connection; each passive client's
        # disconnect is reported before stop returns.
        started = time.monotonic()
        server.stop()
        assert time.monotonic() - started < 8
        left = [client for kind, client in events.wait(6)[4:] if kind == "disconnect"]
        assert sorted(left, key=lambda client: client.description) == [clients[0], clients[2]]
        assert server.clients() == []
    finally:
        server.stop()
        for probe in probes:
            probe.kill()
            probe.wait()


def test_a_replaced_on_connect_keeps_the_queued_connects(request: pytest.FixtureRequest) -> None:
    """A connect queued behind a held callback reaches the one replacing it."""
    server = StatesServer(max_passive_clients=2)
    first: list[str] = []
    second: list[str] = []
    entered = threading.Event()
    release = threading.Event()

    def held(client: ClientInfo) -> None:
        first.append(client.description)
        entered.set()
        release.wait(10)

    server.on_connect(held)
    port = free_port()
    server.start(port, (127, 0, 0, 1))
    probes = []
    try:
        probes.append(_probe(request, port, "passive", "one"))
        assert entered.wait(10)
        probes.append(_probe(request, port, "passive", "two"))
        wait_until(lambda: len(server.clients()) == 2, timeout=10)
        server.on_connect(lambda client: second.append(client.description))
        release.set()
        wait_until(lambda: second == ["two"], timeout=10)
        assert first == ["one"]
    finally:
        release.set()
        server.stop()
        for probe in probes:
            probe.kill()
            probe.wait()


@pytest.mark.parametrize(
    ("setter", "event_id"),
    [("on_connect", 1), ("on_disconnect", 2), ("on_client_message", 3), ("on_connect_request", 4)],
)
def test_two_threads_replacing_a_callback_leave_the_last_one_registered(
    monkeypatch: pytest.MonkeyPatch, setter: str, event_id: int
) -> None:
    """A removal and a replacement racing each other are two whole steps.

    The thread removing the callback stops inside the unregistration, long
    enough for the other thread to set and register a new callback if it
    could; the new callback must end up set and registered once.
    """
    server = StatesServer(max_passive_clients=1)
    manager = server._signals_manager
    clearing = threading.Event()
    added = threading.Event()
    clear, add = manager.clear_callbacks, manager.add_callback

    def held_clear(value_id: int) -> None:
        clearing.set()
        added.wait(0.5)
        clear(value_id)

    def marked_add(value_id: int, callback: object) -> None:
        add(value_id, callback)
        added.set()

    monkeypatch.setattr(manager, "clear_callbacks", held_clear)
    monkeypatch.setattr(manager, "add_callback", marked_add)
    set_callback = getattr(server, setter)
    set_callback(lambda *args: None)
    added.clear()

    def last(*args: object) -> None:
        return None

    removing = threading.Thread(target=set_callback, args=(None,))
    removing.start()
    assert clearing.wait(10)
    replacing = threading.Thread(target=set_callback, args=(last,))
    replacing.start()
    removing.join(10)
    replacing.join(10)
    assert getattr(server, f"_{setter}") is last
    assert len(manager._callbacks[event_id]) == 1


def test_a_callback_set_by_racing_threads_runs_once_per_event(
    request: pytest.FixtureRequest, monkeypatch: pytest.MonkeyPatch
) -> None:
    """After a removal and a replacement race, the replacement runs once per connect."""
    server = StatesServer(max_passive_clients=1)
    manager = server._signals_manager
    clearing = threading.Event()
    clear = manager.clear_callbacks

    def held_clear(value_id: int) -> None:
        clearing.set()
        time.sleep(0.3)
        clear(value_id)

    monkeypatch.setattr(manager, "clear_callbacks", held_clear)
    first: list[str] = []
    last: list[str] = []
    server.on_connect(lambda client: first.append(client.description))
    removing = threading.Thread(target=server.on_connect, args=(None,))
    removing.start()
    assert clearing.wait(10)
    server.on_connect(lambda client: last.append(client.description))
    removing.join(10)

    port = free_port()
    server.start(port, (127, 0, 0, 1))
    probe = _probe(request, port, "passive", "viewer")
    try:
        wait_until(lambda: last == ["viewer"], timeout=10)
        time.sleep(0.2)
        assert last == ["viewer"]
        assert first == []
    finally:
        server.stop()
        probe.kill()
        probe.wait()


def test_every_on_connect_returns_before_the_matching_on_disconnect(request: pytest.FixtureRequest) -> None:
    """A disconnect callback waits for the connect callbacks queued before it.

    The server runs three callback workers; a client that leaves while its
    own connect callback, or another client's, still runs gets its disconnect
    callback only after them.
    """
    server = StatesServer(max_passive_clients=2)
    log: list[tuple[str, str]] = []
    gates = {"one": threading.Event(), "two": threading.Event()}

    def on_connect(client: ClientInfo) -> None:
        log.append(("connect", client.description))
        gate = gates.get(client.description)
        if gate is not None:
            gate.wait(10)
        log.append(("connected", client.description))

    server.on_connect(on_connect)
    server.on_disconnect(lambda client: log.append(("disconnect", client.description)))
    port = free_port()
    server.start(port, (127, 0, 0, 1))
    probes = {}
    try:
        # One client, gone while its connect callback runs.
        probes["one"] = _probe(request, port, "passive", "one")
        wait_until(lambda: ("connect", "one") in log, timeout=10)
        probes["one"].kill()
        wait_until(lambda: server.clients() == [], timeout=10)
        time.sleep(0.2)
        assert ("disconnect", "one") not in log
        gates["one"].set()
        wait_until(lambda: ("disconnect", "one") in log, timeout=10)

        # Two clients: the second comes and goes while the first one's
        # connect callback runs.
        probes["two"] = _probe(request, port, "passive", "two")
        wait_until(lambda: ("connect", "two") in log, timeout=10)
        probes["three"] = _probe(request, port, "passive", "three")
        wait_until(lambda: len(server.clients()) == 2, timeout=10)
        probes["three"].kill()
        wait_until(lambda: len(server.clients()) == 1, timeout=10)
        time.sleep(0.2)
        assert ("disconnect", "three") not in log
        gates["two"].set()
        probes["two"].kill()
        wait_until(lambda: ("disconnect", "two") in log, timeout=10)
        assert log == [
            ("connect", "one"),
            ("connected", "one"),
            ("disconnect", "one"),
            ("connect", "two"),
            ("connected", "two"),
            ("connect", "three"),
            ("connected", "three"),
            ("disconnect", "three"),
            ("disconnect", "two"),
        ]
    finally:
        for gate in gates.values():
            gate.set()
        server.stop()
        for probe in probes.values():
            probe.kill()
            probe.wait()
