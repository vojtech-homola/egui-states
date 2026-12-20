# ruff: noqa: PLC0415
"""Native worker regressions run outside pytest so leaked threads cannot accumulate."""

import gc
import sys
import weakref
from typing import Any, cast

import pytest

from tests.preparation import ROOT, run


def test_disposal_releases_workers(tmp_path):
    """Release callback workers when their owning servers are disposed."""
    # A different cwd ensures subprocess imports honor the staged PYTHONPATH.
    run([sys.executable, ROOT / "tests/lifecycle_worker.py"], cwd=tmp_path, timeout=15)


def test_heartbeat_settings_are_validated():
    """Accept valid or disabled heartbeat settings and reject invalid ones."""
    import pytest
    from egui_states_test_bindings import StatesServer  # ty: ignore[import-not-found]

    StatesServer(signals_workers=1, heartbeat_timeout=1.0)
    StatesServer(signals_workers=1, heartbeat_timeout=None)
    for timeout in [0.0, 0.5, -1.0, float("nan"), float("inf")]:
        with pytest.raises(ValueError, match="heartbeat"):
            StatesServer(signals_workers=1, heartbeat_timeout=timeout)


def test_transfer_profiles_are_validated():
    """Accept every transfer profile and reject anything else."""
    import pytest
    from egui_states import TransferProfile
    from egui_states_test_bindings import StatesServer  # ty: ignore[import-not-found]

    for profile in TransferProfile:
        StatesServer(signals_workers=1, transfer_profile=profile)
    # Values an untyped caller might pass.
    for profile in ["balanced", "Balanced", 3, -1]:
        with pytest.raises(ValueError, match="TransferProfile"):
            StatesServer(signals_workers=1, transfer_profile=cast(Any, profile))


def test_client_policies_are_validated():
    """Accept every client policy and reject anything else."""
    import pytest
    from egui_states import ClientPolicy
    from egui_states_test_bindings import StatesServer  # ty: ignore[import-not-found]

    for policy in ClientPolicy:
        StatesServer(signals_workers=1, client_policy=policy, max_passive_clients=1)
    # Admitting new active clients as passive ones needs room for them.
    with pytest.raises(ValueError, match="max_passive_clients"):
        StatesServer(signals_workers=1, client_policy=ClientPolicy.Passive)
    # Values an untyped caller might pass.
    for policy in ["reject", "Reject", 3, -1]:
        with pytest.raises(ValueError, match="ClientPolicy"):
            StatesServer(signals_workers=1, client_policy=cast(Any, policy))


def test_connect_request_timeouts_are_validated():
    """Accept a positive connect request timeout and reject anything else."""
    import pytest
    from egui_states_test_bindings import StatesServer  # ty: ignore[import-not-found]

    StatesServer(signals_workers=1, connect_request_timeout=0.5)
    for timeout in [0.0, -1.0, float("nan"), float("inf")]:
        with pytest.raises(ValueError, match="connect request timeout"):
            StatesServer(signals_workers=1, connect_request_timeout=timeout)


def test_replacing_the_connect_request_callback_keeps_it_registered(monkeypatch):
    """Swap the connect-request callback without a moment where none decides."""
    from egui_states_test_bindings import StatesServer  # ty: ignore[import-not-found]

    server = StatesServer(signals_workers=1)
    manager = server._signals_manager
    cleared = []
    clear = manager.clear_callbacks
    monkeypatch.setattr(manager, "clear_callbacks", lambda value_id: (cleared.append(value_id), clear(value_id)))
    request_id = 4

    server.on_connect_request(lambda request: True)
    server.on_connect_request(lambda request: False)
    # Unregistering in between would let the client policy decide.
    assert cleared == []
    assert len(manager._callbacks[request_id]) == 1

    server.on_connect_request(None)
    assert cleared == [request_id]
    assert manager._callbacks[request_id] == []
    server.on_connect_request(lambda request: True)
    assert len(manager._callbacks[request_id]) == 1


@pytest.mark.parametrize("unregister", [True, False])
def test_connect_request_releases_the_old_callback_outside_the_lock(unregister):
    """A callback owner can unregister another callback during finalization."""
    from egui_states_test_bindings import StatesServer  # ty: ignore[import-not-found]

    class Listener:
        def __call__(self, _request):
            return True

    server = StatesServer(signals_workers=1)
    locked = []

    def cleanup():
        # Record the regression without deadlocking the test runner.
        locked.append(server._callbacks_lock.locked())
        if not locked[-1]:
            server.on_disconnect(None)

    listener = Listener()
    weakref.finalize(listener, cleanup)
    server.on_connect_request(listener)
    del listener
    server.on_connect_request(None if unregister else lambda _request: False)
    gc.collect()
    assert locked == [False]


def test_connect_request_callback_is_not_asked_about_an_ended_request():
    """Skip a request that ended, and answer a pending one with the result."""
    from types import SimpleNamespace

    from egui_states_test_bindings import StatesServer  # ty: ignore[import-not-found]

    class Request:
        def __init__(self, pending, address):
            self.pending = pending
            self.name = address
            self.asked_role = 1
            self.label = "a viewer"
            self.answers = []

        def address(self):
            return self.name

        def role(self):
            return self.asked_role

        def description(self):
            return self.label

        def is_pending(self):
            return self.pending

        def answer(self, accept):
            self.answers.append(accept)

    server = StatesServer(signals_workers=1)
    asked = []

    def decide(request):
        from egui_states import Role

        assert request.role is Role.Passive
        assert request.description == "a viewer"
        asked.append(request.address)
        return True

    server.on_connect_request(decide)
    core = server._server
    try:
        ended, pending = Request(False, "ended"), Request(True, "pending")
        for request in (ended, pending):
            server._server = SimpleNamespace(connect_request=lambda request=request: request)
            server._decide_connect_request()
        assert ended.answers == []
        assert pending.answers == [True]
        assert asked == ["pending"]
    finally:
        server._server = core


@pytest.mark.parametrize(
    ("raised", "described"),
    [(ValueError("cannot decide"), "ValueError: cannot decide"), (SystemExit(1), "SystemExit: 1")],
    ids=["exception", "system-exit"],
)
def test_a_failing_connect_request_callback_refuses_before_the_error_is_reported(request, raised, described):
    """Refuse the client at once; a slow error handler must not leave it waiting."""
    import time

    from egui_states_test_bindings import StatesServer  # ty: ignore[import-not-found]
    from tests.python.integration_server import configure
    from tests.python_test_helpers.logs import server_logs
    from tests.python_test_helpers.network import free_port

    errors, handled, asked = [], [], []

    def decide(connect_request):
        # Fails for the first client and accepts the next one.
        asked.append(connect_request)
        if len(asked) == 1:
            raise raised
        return True

    def slow_handler(error):
        # Slow for as long as the failed request is pending, past its timeout.
        handled.append((error, asked[0].is_pending()))
        deadline = time.monotonic() + 2
        while asked[0].is_pending() and time.monotonic() < deadline:
            time.sleep(0.01)

    server = StatesServer(signals_workers=2, connect_request_timeout=0.5, error_handler=slow_handler)
    # What the probe's scenario expects of the states.
    configure(server.states)
    server.on_connect_request(decide)
    with server_logs(errors):
        port = free_port()
        try:
            server.start(port, (127, 0, 0, 1))
            run([request.config._client_probe, port, "connect-request"], timeout=30)
        finally:
            server.stop()
    ((error, pending),) = handled
    assert not pending, "the request was still pending while its error was reported"
    message = str(error)
    assert message.startswith("Callback error in server event on_connect_request: "), message
    assert message.endswith(f" raised {described}"), message
    assert error.__cause__ is raised
    assert len(asked) == 2
    assert not errors, errors


def test_server_restarts_on_a_different_port():
    """Restart a server with a new port and release the previous listener."""
    import socket
    import pytest
    from egui_states_test_bindings import StatesServer  # ty: ignore[import-not-found]
    from tests.python_test_helpers.logs import server_logs

    # Hold both reservations together so the ports are guaranteed distinct.
    with socket.socket() as first, socket.socket() as second:
        first.bind(("127.0.0.1", 0))
        second.bind(("127.0.0.1", 0))
        first_port, second_port = first.getsockname()[1], second.getsockname()[1]
    errors = []
    server = StatesServer(signals_workers=1, error_handler=errors.append)
    with server_logs(errors):
        try:
            server.start(first_port, (127, 0, 0, 1), "first-token")
            assert server.is_running()
            server.stop()
            server.start(second_port, (127, 0, 0, 1), "second-token")
            assert server.is_running()
            with socket.socket() as probe:
                with pytest.raises(OSError):
                    probe.bind(("127.0.0.1", second_port))
            with socket.socket() as probe:
                probe.bind(("127.0.0.1", first_port))
        finally:
            server.stop()
    assert not errors, errors


def test_server_start_while_running_requires_the_active_settings():
    """Accept a repeated start only with the address and token in use."""
    import pytest
    from egui_states_test_bindings import StatesServer  # ty: ignore[import-not-found]

    server = StatesServer(signals_workers=1)
    try:
        assert server.address() is None
        server.start(0, (127, 0, 0, 1), "token")
        address = server.address()
        assert address is not None
        ip_addr, port = address
        assert ip_addr == (127, 0, 0, 1)
        assert port != 0

        server.start(0, (127, 0, 0, 1), "token")
        server.start(port, (127, 0, 0, 1), "token")
        # No address means loopback, which is the address in use.
        server.start(port, None, "token")
        with pytest.raises(RuntimeError, match="already running on 127.0.0.1"):
            server.start(port, (0, 0, 0, 0), "token")
        with pytest.raises(RuntimeError, match="different token"):
            server.start(port, (127, 0, 0, 1), "other")
        assert server.address() == address
    finally:
        server.stop()
    assert server.address() is None


def test_tls_servers_report_their_fingerprint_and_speak_tls13(tmp_path):
    """Present a generated certificate whose fingerprint the server reports."""
    import hashlib
    import socket
    import ssl
    import pytest
    from egui_states_test_bindings import StatesServer  # ty: ignore[import-not-found]
    from tests.python_test_helpers.network import free_port

    assert StatesServer(signals_workers=1).tls_fingerprint() is None

    def read_all(connection: socket.socket) -> bytes:
        response = b""
        while chunk := connection.recv(4096):
            response += chunk
        return response

    port = free_port()
    server = StatesServer(signals_workers=1, tls=True)
    fingerprint = server.tls_fingerprint()
    assert fingerprint is not None
    assert len(fingerprint) == 64
    assert fingerprint == fingerprint.lower()
    int(fingerprint, 16)
    try:
        server.start(port, (127, 0, 0, 1))
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        context.check_hostname = False
        context.verify_mode = ssl.CERT_NONE
        with (
            socket.create_connection(("127.0.0.1", port), timeout=5) as raw,
            context.wrap_socket(raw, server_hostname="localhost") as connection,
        ):
            assert connection.version() == "TLSv1.3"
            certificate = connection.getpeercert(binary_form=True)
            assert certificate is not None
            assert hashlib.sha256(certificate).hexdigest() == fingerprint

        # A browser that opens the http:// address is sent to https://.
        with socket.create_connection(("127.0.0.1", port), timeout=5) as plain:
            plain.sendall(f"GET /page?x=1 HTTP/1.1\r\nHost: localhost:{port}\r\n\r\n".encode())
            response = read_all(plain)
        assert response.startswith(b"HTTP/1.1 307"), response
        assert f"\r\nLocation: https://localhost:{port}/page?x=1\r\n".encode() in response

        # The certificate stays the same across a restart.
        server.stop()
        server.start(port, (127, 0, 0, 1))
        assert server.tls_fingerprint() == fingerprint
    finally:
        server.stop()

    garbage = tmp_path / "garbage.pem"
    garbage.write_text("not a certificate")
    with pytest.raises(ValueError, match="together"):
        StatesServer(signals_workers=1, tls=True, tls_cert=garbage)
    with pytest.raises(ValueError, match="require tls"):
        StatesServer(signals_workers=1, tls_cert=garbage, tls_key=garbage)
    with pytest.raises(ValueError, match="no PEM certificate"):
        StatesServer(signals_workers=1, tls=True, tls_cert=garbage, tls_key=garbage)
    with pytest.raises(FileNotFoundError, match="missing.pem"):
        StatesServer(signals_workers=1, tls=True, tls_cert=tmp_path / "missing.pem", tls_key=garbage)


def test_tls_servers_present_a_supplied_certificate(tmp_path):
    """Report the fingerprint of a certificate created with OpenSSL."""
    import hashlib
    import shutil
    import ssl
    import subprocess
    import pytest
    from egui_states_test_bindings import StatesServer  # ty: ignore[import-not-found]

    openssl = shutil.which("openssl")
    if openssl is None:
        pytest.skip("openssl is not installed")
    cert, key = tmp_path / "cert.pem", tmp_path / "key.pem"
    subprocess.run(
        [openssl, "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1"]
        + ["-nodes", "-keyout", key, "-out", cert, "-days", "1", "-subj", "/CN=localhost"],
        check=True,
        capture_output=True,
    )
    server = StatesServer(signals_workers=1, tls=True, tls_cert=cert, tls_key=str(key))
    expected = hashlib.sha256(ssl.PEM_cert_to_DER_cert(cert.read_text())).hexdigest()
    assert server.tls_fingerprint() == expected


def test_browser_pages_from_other_origins_cannot_connect():
    """Refuse WebSocket upgrades from foreign pages and validate the allow lists."""
    import socket
    import pytest
    from egui_states_test_bindings import StatesServer  # ty: ignore[import-not-found]
    from tests.python_test_helpers.network import free_port

    with pytest.raises(ValueError, match="allowed origin"):
        StatesServer(signals_workers=1, allowed_origins=["localhost:8090"])

    def upgrade_status(origin: str) -> str:
        request = (
            f"GET /ws HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\n"
            "Connection: Upgrade\r\nSec-WebSocket-Version: 13\r\n"
            f"Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nOrigin: {origin}\r\n\r\n"
        )
        with socket.create_connection(("127.0.0.1", port), timeout=5) as connection:
            connection.sendall(request.encode())
            response = b""
            while b"\r\n" not in response:
                chunk = connection.recv(1024)
                if not chunk:
                    break
                response += chunk
        return response.split(b"\r\n", 1)[0].decode()

    port = free_port()
    server = StatesServer(signals_workers=1, allowed_origins=("http://localhost:*",))
    try:
        server.start(port, (127, 0, 0, 1))
        assert upgrade_status("https://news.example").startswith("HTTP/1.1 403")
        assert upgrade_status(f"http://127.0.0.1:{port}").startswith("HTTP/1.1 101")
        assert upgrade_status("http://localhost:8090").startswith("HTTP/1.1 101")
    finally:
        server.stop()


def test_server_serves_web_page_on_its_port(tmp_path):
    """Serve the configured web page on the server port and reload or stop it."""
    import urllib.request
    import pytest
    from egui_states_test_bindings import StatesServer  # ty: ignore[import-not-found]
    from tests.python_test_helpers.network import free_port

    without_page = StatesServer(signals_workers=1)
    assert without_page.web_path() is None
    with pytest.raises(RuntimeError, match="web_path"):
        without_page.start_web()
    assert not without_page.is_web_running()

    # File system failures raise OSError subclasses; unservable pages ValueError.
    missing = StatesServer(signals_workers=1, web_path=tmp_path / "missing")
    with pytest.raises(FileNotFoundError, match="missing"):
        missing.start_web()
    not_directory = tmp_path / "file.txt"
    not_directory.write_text("x")
    with pytest.raises(ValueError, match="not a directory"):
        StatesServer(signals_workers=1, web_path=not_directory).start_web()

    page = tmp_path / "page"
    page.mkdir()
    index = page / "index.html"
    index.write_text("first")
    port = free_port()

    def read(path: str) -> bytes:
        with urllib.request.urlopen(f"http://127.0.0.1:{port}{path}", timeout=5) as response:
            assert response.status == 200
            return response.read()

    server = StatesServer(signals_workers=1, web_path=page)
    try:
        assert server.web_path() == page.absolute()
        assert not server.is_web_running()
        server.start_web()
        assert server.is_web_running()
        server.start(port, (127, 0, 0, 1))
        assert read("/") == b"first"

        index.write_text("second")
        server.start_web()
        assert read("/index.html") == b"second"

        index.unlink()
        with pytest.raises(ValueError, match="index.html"):
            server.start_web()
        assert read("/") == b"second"

        index.write_text("third")
        server.stop_web()
        assert not server.is_web_running()
        assert server.web_path() == page.absolute()
        server.start_web()
        assert read("/") == b"third"
    finally:
        server.stop()


def test_web_mounts_have_independent_directories_and_limits(tmp_path, server_bundle):
    """Use the generated Python server to replace, reload and stop individual sites."""
    import urllib.request

    server, _, _ = server_bundle
    address = server.address()
    assert address is not None

    def read(path):
        with urllib.request.urlopen(f"http://127.0.0.1:{address[1]}{path}", timeout=5) as response:
            return response.read()

    gui, docs, other = (tmp_path / name for name in ("gui", "docs", "other"))
    for site in (gui, docs, other):
        site.mkdir()
        (site / "index.html").write_text(site.name)

    server.stop_web(mount="/docs")
    assert server.web_path(mount="/docs/") is None
    with pytest.raises(RuntimeError, match="/docs/.*path"):
        server.start_web(mount="/docs/")
    with pytest.raises(ValueError, match="limit"):
        server.start_web(docs, mount="/docs/", max_size=3)
    assert server.web_path(mount="/docs/") is None

    server.start_web(path=docs, mount="/docs", max_size=4)
    assert server.web_path(mount="/docs/") == docs
    assert server.is_web_running(mount="/docs/")
    assert not server.is_web_running()
    assert server.web_path() is None
    assert read("/docs") == b"docs"
    server.start_web(docs, mount="/příručka/")
    assert read("/p%C5%99%C3%ADru%C4%8Dka/") == b"docs"
    server.stop_web(mount="/příručka")

    server.start_web(gui)
    assert read("/") == b"gui"
    with pytest.raises(ValueError, match="limit"):
        server.start_web(other, mount="/docs/", max_size=1)
    with pytest.raises(FileNotFoundError):
        server.start_web(tmp_path / "missing", mount="/docs/", max_size=10)
    assert server.web_path(mount="/docs/") == docs
    assert read("/docs/") == b"docs"
    server.start_web(mount="/docs/")
    server.stop_web(mount="/docs")
    assert not server.is_web_running(mount="/docs/")
    assert server.web_path(mount="/docs/") == docs
    assert read("/") == b"gui"

    (docs / "index.html").write_text("longer")
    with pytest.raises(ValueError, match="limit"):
        server.start_web(mount="/docs/")
    server.start_web(mount="/docs/", max_size=512 * 1024**2)
    assert read("/docs/") == b"longer"
    server.stop_web()
    server.start_web(str(other), mount="/docs")
    assert server.web_path(mount="/docs") == other
    assert read("/docs/") == b"other"
    server.start_web()
    assert read("/") == b"gui"


def test_web_mount_errors(tmp_path, local_bundle):
    """Reject ambiguous mounts, reserved URLs and out-of-range byte limits."""
    server, _, _ = local_bundle
    (tmp_path / "index.html").write_text("site")
    for mount in (
        "",
        "docs",
        "//",
        "/./",
        "/a/..",
        "/a//b",
        "/a%2fb",
        "/x?",
        "/x#",
        "/a\\b",
        "/a b",
        "/a\x00b",
        "/egui-states/transfer/",
    ):
        for method in (server.start_web, server.stop_web, server.is_web_running, server.web_path):
            with pytest.raises(ValueError, match="mount"):
                method(mount=mount)
    for limit in (-1, 2**64):
        with pytest.raises(OverflowError):
            server.start_web(tmp_path, max_size=limit)
    assert not server.is_web_running()
