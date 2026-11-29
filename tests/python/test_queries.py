"""Server-to-client questions of the Python server."""

import subprocess
import sys
import threading
import time

import pytest
from egui_states import Query, QueryEmpty, QueryError, QueryErrorKind
from egui_states_test_bindings import (  # ty: ignore[import-not-found]
    State,
    StatesServer,
)
from tests.preparation import ROOT, run
from tests.python_test_helpers.waiting import wait_until


def test_without_a_client_nothing_is_asked(local_bundle: tuple[StatesServer, State, list[Exception]]) -> None:
    """Ask, send, and their argument checks without a connected client."""
    _, states, _ = local_bundle
    question = states.integration.question
    assert isinstance(question, Query)
    with pytest.raises(QueryError) as error:
        question.ask("anyone?")
    assert error.value.kind is QueryErrorKind.NotConnected
    assert isinstance(error.value.kind, QueryErrorKind)
    assert not question.send("notice")
    assert not question.is_busy()
    question.cancel()

    # Too large fails before the connection is checked.
    large = "x" * (2 << 20)
    with pytest.raises(QueryError) as error:
        question.ask(large)
    assert error.value.kind is QueryErrorKind.TooLarge
    assert not question.send(large)

    # A question of the wrong type raises from both.
    with pytest.raises(TypeError):
        question.ask(5)
    with pytest.raises(TypeError):
        question.send(5)
    for timeout in (-1, float("nan"), float("inf")):
        with pytest.raises(ValueError, match="timeout"):
            question.ask("x", timeout)
    # A timeout too long for the clock is no timeout, not a panic.
    with pytest.raises(QueryError) as error:
        question.ask("x", 1e19)
    assert error.value.kind is QueryErrorKind.NotConnected

    confirm = states.integration.confirm
    assert isinstance(confirm, QueryEmpty)
    with pytest.raises(QueryError) as error:
        confirm.ask(timeout=1)
    assert error.value.kind is QueryErrorKind.NotConnected
    assert not confirm.send()


def test_query_error_takes_its_kind_as_an_int() -> None:
    """The kind is converted to the enum, as for ``TransferError``."""
    error = QueryError("message", 2)
    assert error.kind is QueryErrorKind.Cancelled
    assert str(error) == "message"


def _port(server: StatesServer) -> int:
    address = server.address()
    assert address is not None
    return address[1]


def _hold(request: pytest.FixtureRequest, server: StatesServer) -> subprocess.Popen[str]:
    """Start ``client-probe hold-query``.

    The probe shows the next question until it is withdrawn.
    """
    return subprocess.Popen(
        [request.config._client_probe, "hold-query", str(_port(server))],  # ty: ignore[missing-attribute]
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )


def test_cancel_ends_a_blocked_ask_while_other_threads_run(
    request: pytest.FixtureRequest, server_bundle: tuple[StatesServer, State, list[Exception]]
) -> None:
    """Another thread runs while ``ask`` waits, and its ``cancel`` ends it."""
    server, states, _ = server_bundle
    question = states.integration.question
    client = _hold(request, server)
    ticks = 0

    def cancel_once_shown() -> None:
        nonlocal ticks
        assert client.stdout is not None
        assert client.stdout.readline().strip() == "holding"
        wait_until(question.is_busy)
        # The asking thread holds no GIL while it waits.
        deadline = time.monotonic() + 0.2
        while time.monotonic() < deadline:
            ticks += 1
        question.cancel()

    wait_until(server.is_connected)
    canceller = threading.Thread(target=cancel_once_shown)
    canceller.start()
    try:
        with pytest.raises(QueryError) as error:
            question.ask("hold", timeout=10)
        assert error.value.kind is QueryErrorKind.Cancelled
    finally:
        canceller.join(10)
    assert ticks > 0
    assert not question.is_busy()
    # The turn is free again: the probe shows this question and exits.
    assert question.send("after")
    assert client.wait(timeout=10) == 0


@pytest.mark.parametrize("timeout", [10, 1e19])
def test_a_unit_answer_is_none(
    request: pytest.FixtureRequest,
    server_bundle: tuple[StatesServer, State, list[Exception]],
    timeout: float,
) -> None:
    """A ``QueryEmpty`` with a ``()`` answer returns ``None``.

    A timeout too long for the clock waits like no timeout.
    """
    server, states, _ = server_bundle
    notice = states.integration.notice
    assert isinstance(notice, QueryEmpty)
    client = subprocess.Popen(
        [request.config._client_probe, "answer-notice", str(_port(server))],  # ty: ignore[missing-attribute]
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    wait_until(server.is_connected)
    assert notice.ask(timeout=timeout) is None
    assert client.wait(timeout=10) == 0


def test_keyboard_interrupt_withdraws_the_question(request: pytest.FixtureRequest) -> None:
    """Ctrl+C on the main thread withdraws a blocked question and propagates."""
    output = run(
        [
            sys.executable,
            ROOT / "tests/query_interrupt_worker.py",
            request.config._client_probe,  # ty: ignore[missing-attribute]
        ],
        timeout=30,
    )
    assert "interrupt withdrew the question" in output, output
