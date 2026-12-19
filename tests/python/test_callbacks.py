# ruff: noqa: D103
"""Callback registration, delivery, and removal through generated state handles."""

import logging
import pickle
import sys
import threading
import time
from typing import Any, override
import weakref

import pytest
from egui_states import ClientInfo, Request, RequestEmpty, RequestRejected, signals

from egui_states_test_bindings import (  # ty: ignore[import-not-found]
    State,
    StatesServer,
)
from egui_states_test_bindings.enums import (  # ty: ignore[import-not-found]
    TestEnum as ExampleTestEnum,
)


from tests.python_test_helpers.network import free_port
from tests.python_test_helpers.logs import server_logs
from tests.python_test_helpers.waiting import wait_until, wait_event
from .callback_helpers import drain_callbacks


class _Handler:
    def __init__(self) -> None:
        self.plain: list[str] = []
        self.pairs: list[tuple[str, str]] = []

    def on_value(self, value: str) -> None:
        self.plain.append(value)

    def on_value_previous(self, value: str, previous: str) -> None:
        self.pairs.append((value, previous))


def test_value_callbacks_disconnect_and_signal_mode(
    server_bundle: tuple[StatesServer, State, list[Exception]],
) -> None:
    _server, states, _errors = server_bundle

    title_values: list[str] = []
    title_event = threading.Event()

    def on_title(value: str) -> None:
        title_values.append(value)
        if len(title_values) >= 2:
            title_event.set()

    states.values.title.connect(on_title)
    states.values.title.signal_set_to_queue()
    states.values.title.set("first", set_signal=True)
    states.values.title.set("second", set_signal=True)
    wait_event(title_event)
    drain_callbacks(states)
    assert title_values == ["first", "second"]

    states.values.title.disconnect(on_title)
    title_event.clear()
    states.values.title.set("third", set_signal=True)
    drain_callbacks(states)
    assert not title_event.is_set()

    ratio_values: list[float] = []
    ratio_event = threading.Event()

    def on_ratio(value: float) -> None:
        ratio_values.append(value)
        ratio_event.set()

    states.values.ratio.connect(on_ratio)
    states.values.ratio.signal_set_to_single()
    states.values.ratio.set(0.9, set_signal=True)
    wait_event(ratio_event)
    assert ratio_values[-1] == pytest.approx(0.9)

    states.values.ratio.disconnect_all()
    ratio_event.clear()
    states.values.ratio.set(0.1, set_signal=True)
    drain_callbacks(states)
    assert not ratio_event.is_set()


def test_value_connect_previous_receives_replaced_value(
    server_bundle: tuple[StatesServer, State, list[Exception]],
) -> None:
    _server, states, errors = server_bundle

    pairs: list[tuple[str, str]] = []
    event = threading.Event()

    def on_title(value: str, previous: str) -> None:
        pairs.append((value, previous))
        event.set()

    states.values.title.connect_previous(on_title)

    # Queue mode delivers every change, so the chain is contiguous. The initial
    # value seeds it, so even the first change already has a previous.
    states.values.title.signal_set_to_queue()
    states.values.title.set("first", set_signal=True)
    states.values.title.set("second", set_signal=True)
    wait_until(lambda: len(pairs) >= 2)
    drain_callbacks(states)
    assert pairs == [("first", ""), ("second", "first")]

    states.values.title.disconnect(on_title)
    event.clear()
    states.values.title.set("third", set_signal=True)
    drain_callbacks(states)
    assert not event.is_set()
    assert errors == []


def test_value_connect_previous_coalesces_to_last_delivered(
    server_bundle: tuple[StatesServer, State, list[Exception]],
) -> None:
    _server, states, errors = server_bundle

    pairs: list[tuple[float, float]] = []
    gate = threading.Event()
    released = threading.Event()

    def on_ratio(value: float, previous: float) -> None:
        pairs.append((value, previous))
        # Block inside the first callback so the changes behind it coalesce
        # instead of being delivered one at a time.
        if len(pairs) == 1:
            gate.set()
            assert released.wait(5.0), "coalescing gate was not released"

    states.values.ratio.connect_previous(on_ratio)
    states.values.ratio.signal_set_to_single()

    states.values.ratio.set(1.0, set_signal=True)
    # Always release the callback, including when waiting for entry fails.
    try:
        wait_event(gate, 5)
        states.values.ratio.set(2.0, set_signal=True)
        states.values.ratio.set(3.0, set_signal=True)
    finally:
        released.set()

    wait_until(lambda: len(pairs) >= 2)
    drain_callbacks(states)
    assert len(pairs) == 2
    assert pairs[0] == pytest.approx((1.0, 0.0))
    assert pairs[1] == pytest.approx((3.0, 1.0))
    assert errors == []


def test_value_disconnect_takes_either_variant(
    server_bundle: tuple[StatesServer, State, list[Exception]],
) -> None:
    _server, states, errors = server_bundle
    handler = _Handler()

    # Bound methods, so each `handler.on_value` is a fresh object and disconnecting
    # relies on them comparing equal rather than being identical.
    states.values.title.connect(handler.on_value)
    states.values.title.connect_previous(handler.on_value_previous)

    states.values.title.set("changed", set_signal=True)
    wait_until(lambda: bool(handler.plain) and bool(handler.pairs))

    assert handler.plain == ["changed"]
    assert handler.pairs == [("changed", "")]

    # One disconnect for both, without having to say which kind it was.
    states.values.title.disconnect(handler.on_value_previous)
    states.values.title.set("again", set_signal=True)
    wait_until(lambda: len(handler.plain) >= 2)
    drain_callbacks(states)
    assert handler.plain == ["changed", "again"]
    assert handler.pairs == [("changed", "")]

    states.values.title.disconnect(handler.on_value)
    states.values.title.set("third", set_signal=True)
    drain_callbacks(states)
    assert handler.plain == ["changed", "again"]

    # Disconnecting again, or disconnecting something never connected, is a no-op
    # rather than a KeyError or ValueError.
    states.values.title.disconnect(handler.on_value)
    states.values.title.disconnect(lambda value: None)
    assert errors == []


def test_value_connect_previous_treats_none_as_a_real_previous_value(
    server_bundle: tuple[StatesServer, State, list[Exception]],
) -> None:
    _server, states, errors = server_bundle

    pairs: list[tuple[int | None, int | None]] = []
    states.values.optional_value.connect_previous(lambda new, previous: pairs.append((new, previous)))
    states.values.optional_value.signal_set_to_queue()

    # An optional value deserializes a previous value of None, which must not be read
    # as "this change carries no previous". Its initial value is None, so the very
    # first change is the one that would be dropped.
    assert states.values.optional_value.get() is None
    states.values.optional_value.set(5, set_signal=True)
    states.values.optional_value.set(None, set_signal=True)
    states.values.optional_value.set(None, set_signal=True)

    wait_until(lambda: len(pairs) >= 3)
    drain_callbacks(states)
    assert pairs == [(5, None), (None, 5), (None, None)]
    assert errors == []


def test_value_plain_and_previous_callbacks_coexist(
    server_bundle: tuple[StatesServer, State, list[Exception]],
) -> None:
    _server, states, errors = server_bundle

    plain: list[str] = []
    pairs: list[tuple[str, str]] = []

    states.values.title.connect(plain.append)
    states.values.title.connect_previous(lambda value, previous: pairs.append((value, previous)))

    states.values.title.set("changed", set_signal=True)
    wait_until(lambda: bool(plain) and bool(pairs))

    assert plain == ["changed"]
    assert pairs == [("changed", "")]

    # disconnect_all has to clear both registries.
    states.values.title.disconnect_all()
    states.values.title.set("again", set_signal=True)
    drain_callbacks(states)
    assert plain == ["changed"]
    assert pairs == [("changed", "")]
    assert errors == []


def test_signal_callbacks_and_disconnect_all(
    server_bundle: tuple[StatesServer, State, list[Exception]],
) -> None:
    _server, states, _errors = server_bundle

    signal_events: list[str] = []
    empty_event = threading.Event()
    number_event = threading.Event()
    enum_event = threading.Event()

    def on_empty() -> None:
        signal_events.append("empty")
        empty_event.set()

    def on_number(value: float) -> None:
        signal_events.append(f"number:{value}")
        number_event.set()

    def on_enum(value: ExampleTestEnum) -> None:
        signal_events.append(f"enum:{value.name}")
        enum_event.set()

    states.signals.empty_signal.connect(on_empty)
    states.signals.number_signal.connect(on_number)
    states.signals.enum_signal.connect(on_enum)

    states.signals.empty_signal.signal_set_to_queue()
    states.signals.empty_signal.emit()
    states.signals.number_signal.emit(1.25)
    states.signals.enum_signal.emit(ExampleTestEnum.B)

    wait_event(empty_event)
    wait_event(number_event)
    wait_event(enum_event)
    drain_callbacks(states)
    assert signal_events == ["empty", "number:1.25", "enum:B"]

    states.signals.enum_signal.disconnect_all()
    enum_event.clear()
    states.signals.enum_signal.emit(ExampleTestEnum.C)
    drain_callbacks(states)
    assert not enum_event.is_set()


def test_callback_exception_does_not_stop_dispatch_or_later_events(server_bundle):
    server, states, unexpected = server_bundle
    first_errors, second_errors, received = [], [], []

    def broken(value):
        raise ValueError(f"bad {value}")

    server.set_error_handler(first_errors.append)
    states.values.title.signal_set_to_queue()
    states.values.title.connect(broken)
    states.values.title.connect(received.append)
    try:
        states.values.title.set("one", set_signal=True)
        drain_callbacks(states)
        server.set_error_handler(second_errors.append)
        states.values.title.set("two", set_signal=True)
        drain_callbacks(states)
        states.values.title.disconnect(broken)
        states.values.title.set("three", set_signal=True)
        drain_callbacks(states)
        assert received == ["one", "two", "three"]
        assert [str(e.__cause__) for e in first_errors] == ["bad one"]
        assert [str(e.__cause__) for e in second_errors] == ["bad two"]
        assert str(first_errors[0]) == (
            "Callback error in Value root.values.title: "
            "test_callback_exception_does_not_stop_dispatch_or_later_events.<locals>.broken('one') "
            "raised ValueError: bad one"
        )
    finally:
        server.set_error_handler(unexpected.append)


@pytest.fixture
def logged_errors():
    """Collect the errors the server logs, with the callback errors."""
    errors = []
    with server_logs(errors):
        yield errors


def test_two_workers_process_independent_states_while_one_is_blocked(logged_errors):
    errors, received = logged_errors, []
    server = StatesServer(signals_workers=2, error_handler=errors.append)
    entered, release, other_done, finished = (threading.Event() for _ in range(4))

    def blocked(value):
        entered.set()
        try:
            assert release.wait(5), "blocked callback was not released"
            received.append(("title", value))
        finally:
            finished.set()

    def independent(value):
        received.append(("count", value))
        other_done.set()

    server.states.values.title.connect(blocked)
    server.states.values.count.connect(independent)
    try:
        server.start(free_port(), (127, 0, 0, 1))
        server.states.values.title.set("held", set_signal=True)
        wait_event(entered, 5)
        server.states.values.count.set(73, set_signal=True)
        wait_event(other_done, 5)
        assert not finished.is_set()
    finally:
        release.set()
        if entered.is_set():
            wait_event(finished, 5)
        server.stop()
    assert received == [("count", 73), ("title", "held")]
    assert errors == []


def test_one_state_never_runs_callbacks_concurrently(logged_errors):
    """Several workers may serve different states, but one state's callbacks stay serial and ordered."""
    errors, received = logged_errors, []
    server = StatesServer(signals_workers=3, error_handler=errors.append)
    running = threading.Lock()
    overlapped = threading.Event()

    def record(value):
        if not running.acquire(blocking=False):
            overlapped.set()
            return
        try:
            time.sleep(0.002)
            received.append(value)
        finally:
            running.release()

    count = server.states.values.count
    count.connect(record)
    count.signal_set_to_queue()
    try:
        server.start(free_port(), (127, 0, 0, 1))
        for value in range(1, 31):
            count.set(value, set_signal=True)
        wait_until(lambda: len(received) == 30 or overlapped.is_set())
    finally:
        server.stop()
    assert not overlapped.is_set(), "callbacks for one state overlapped"
    assert received == list(range(1, 31))
    assert errors == []


def test_failing_error_handler_does_not_stop_dispatch(server_bundle):
    server, states, unexpected = server_bundle
    handled, received = [], []

    def failing_handler(error):
        handled.append(error)
        raise RuntimeError("error handler failed")

    def broken(value):
        raise ValueError(f"bad {value}")

    server.set_error_handler(failing_handler)
    states.values.title.signal_set_to_queue()
    states.values.title.connect(broken)
    states.values.title.connect(received.append)
    try:
        states.values.title.set("one", set_signal=True)
        states.values.title.set("two", set_signal=True)
        drain_callbacks(states)
        assert received == ["one", "two"]
        assert [str(error.__cause__) for error in handled] == ["bad one", "bad two"]
        # Neither error is lost: the failing handler is logged with the
        # error it was given.
        prefix = "The error handler failed for: Callback error in Value root.values.title: "
        assert [str(error).removeprefix(prefix).split("(")[1] for error in unexpected] == [
            "'one') raised ValueError: bad one",
            "'two') raised ValueError: bad two",
        ]
        unexpected.clear()
    finally:
        server.set_error_handler(unexpected.append)


def test_a_callback_calling_sys_exit_is_reported_and_dispatch_goes_on(server_bundle):
    """``SystemExit`` would end only the worker, stranding the state's claim."""
    server, states, unexpected = server_bundle
    handled, received = [], []

    def exiting(value):
        sys.exit(1)

    server.set_error_handler(handled.append)
    states.values.title.signal_set_to_queue()
    states.values.title.connect(exiting)
    states.values.title.connect(received.append)
    try:
        states.values.title.set("one", set_signal=True)
        states.values.title.set("two", set_signal=True)
        drain_callbacks(states)
    finally:
        server.set_error_handler(unexpected.append)
    assert received == ["one", "two"]
    assert [str(error) for error in handled] == [
        "Callback error in Value root.values.title: "
        f"test_a_callback_calling_sys_exit_is_reported_and_dispatch_goes_on.<locals>.exiting('{value}') "
        "raised SystemExit: 1"
        for value in ("one", "two")
    ]
    assert all(isinstance(error, signals.CallbackError) for error in handled)
    assert all(type(error.__cause__) is SystemExit for error in handled)


def test_an_error_handler_raising_system_exit_does_not_stop_dispatch(server_bundle):
    """A handler that raises something other than ``Exception`` is logged like any other."""
    server, states, unexpected = server_bundle
    handled, received = [], []

    def exiting_handler(error):
        handled.append(error)
        raise SystemExit(1)

    def broken(value):
        raise ValueError(f"bad {value}")

    server.set_error_handler(exiting_handler)
    states.values.title.signal_set_to_queue()
    states.values.title.connect(broken)
    states.values.title.connect(received.append)
    try:
        states.values.title.set("one", set_signal=True)
        states.values.title.set("two", set_signal=True)
        drain_callbacks(states)
    finally:
        server.set_error_handler(unexpected.append)
    assert received == ["one", "two"]
    assert [str(error.__cause__) for error in handled] == ["bad one", "bad two"]
    prefix = "The error handler failed for: Callback error in Value root.values.title: "
    assert [str(error).removeprefix(prefix).split("(")[1] for error in unexpected] == [
        "'one') raised ValueError: bad one",
        "'two') raised ValueError: bad two",
    ]
    unexpected.clear()


class _RaisingLogHandler(logging.Handler):
    @override
    def emit(self, record: logging.LogRecord) -> None:
        raise OSError("log storage is gone")


def test_failing_logging_does_not_stop_dispatch(server_bundle, capsys):
    """Logging does not catch what a handler raises; the worker must survive it."""
    server, states, unexpected = server_bundle
    received = []

    def broken(value):
        raise ValueError(f"bad {value}")

    # The default handler logs the error, and logging the error raises.
    server.set_error_handler(None)
    raising = _RaisingLogHandler()
    logger = logging.getLogger("egui_states")
    logger.addHandler(raising)
    states.values.title.signal_set_to_queue()
    states.values.title.connect(broken)
    states.values.title.connect(received.append)
    try:
        states.values.title.set("one", set_signal=True)
        states.values.title.set("two", set_signal=True)
        drain_callbacks(states)
        assert received == ["one", "two"]
    finally:
        logger.removeHandler(raising)
        server.set_error_handler(unexpected.append)
    errors = [
        "Callback error in Value root.values.title: "
        f"test_failing_logging_does_not_stop_dispatch.<locals>.broken('{value}') raised ValueError: bad {value}"
        for value in ("one", "two")
    ]
    # The fixture's log collector ran before the raising handler and got each
    # error once; no error handler failed.
    assert [str(error) for error in unexpected] == errors
    unexpected.clear()

    # The raising handler and those after it miss the errors, so they are
    # written to stderr as well, each once.
    assert capsys.readouterr().err == "".join(
        f"egui_states: {error}\n(not logged: logging raised OSError: log storage is gone)\n" for error in errors
    )

    # The worker and the state's claim are still alive.
    states.values.title.disconnect(broken)
    states.values.title.set("three", set_signal=True)
    drain_callbacks(states)
    assert received == ["one", "two", "three"]


def test_failing_error_handler_and_logging_are_written_to_stderr(server_bundle, capsys):
    """When a handler raises and logging that raises too, nothing of the three is lost."""
    server, states, unexpected = server_bundle

    def failing_handler(error):
        raise RuntimeError("error handler failed")

    def broken(value):
        raise ValueError(f"bad {value}")

    server.set_error_handler(failing_handler)
    raising = _RaisingLogHandler()
    logger = logging.getLogger("egui_states")
    logger.addHandler(raising)
    states.values.title.connect(broken)
    try:
        states.values.title.set("one", set_signal=True)
        drain_callbacks(states)
    finally:
        logger.removeHandler(raising)
        server.set_error_handler(unexpected.append)
    error = (
        "Callback error in Value root.values.title: "
        "test_failing_error_handler_and_logging_are_written_to_stderr.<locals>.broken('one') "
        "raised ValueError: bad one"
    )
    # The fixture's log collector ran before the raising handler.
    assert [str(record) for record in unexpected] == [f"The error handler failed for: {error}"]
    unexpected.clear()
    assert capsys.readouterr().err == (
        f"egui_states: {error}\n"
        "(the error handler raised RuntimeError: error handler failed)\n"
        "(not logged: logging raised OSError: log storage is gone)\n"
    )


class _Nameless:
    """A callback whose name cannot be looked up, with something else than ``AttributeError``."""

    def __init__(self) -> None:
        self.calls: list[str] = []

    def __call__(self, value: str) -> None:
        self.calls.append(value)
        raise ValueError(f"bad {value}")

    @override
    def __getattribute__(self, name: str) -> Any:
        if name == "__qualname__":
            raise RuntimeError("no name")
        return super().__getattribute__(name)


def test_a_callback_without_a_readable_name_is_reported_by_its_type(server_bundle):
    """Describing a failed callback never raises, so the worker survives it."""
    server, states, unexpected = server_bundle
    handled, received = [], []
    nameless = _Nameless()

    server.set_error_handler(handled.append)
    states.values.title.signal_set_to_queue()
    states.values.title.connect(nameless)
    states.values.title.connect(received.append)
    try:
        states.values.title.set("one", set_signal=True)
        states.values.title.set("two", set_signal=True)
        drain_callbacks(states)
    finally:
        server.set_error_handler(unexpected.append)
    assert received == ["one", "two"]
    assert [str(error) for error in handled] == [
        f"Callback error in Value root.values.title: _Nameless('{value}') raised ValueError: bad {value}"
        for value in ("one", "two")
    ]
    assert all(error.callback is nameless for error in handled)


def test_a_failure_while_dispatching_does_not_end_the_worker(capsys):
    """Whatever escapes dispatching an event is written to stderr, and the worker claims the next one."""

    class FakeServer:
        def __init__(self) -> None:
            self.calls: list[int | None] = []
            self.results: list[object] = [(5, "first", False, None), (6, "second", False, None), None]

        def signal_get(self, last_id):
            self.calls.append(last_id)
            return self.results.pop(0)

    class FakeManager:
        def __init__(self) -> None:
            self.dispatched: list[int] = []

        def _dispatch(self, value_id, arg, has_previous, previous):
            self.dispatched.append(value_id)
            if value_id == 5:
                raise RuntimeError("dispatch failed")

        _names: dict[int, tuple[str, str]] = {5: ("Value", "root.values.title")}
        _name = signals.SignalsManager._name

    server, manager = FakeServer(), FakeManager()
    signals._run(weakref.ref(manager), server)  # ty: ignore[invalid-argument-type]
    # The claim of 5 is passed back with the next claim.
    assert server.calls == [None, 5, 6]
    assert manager.dispatched == [5, 6]
    assert capsys.readouterr().err == (
        "egui_states: Callback error in Value root.values.title: "
        "dispatching its event raised RuntimeError: dispatch failed\n"
    )


def test_single_mode_signal_coalesces_while_its_callback_runs(server_bundle):
    _server, states, errors = server_bundle
    received = []
    entered, release = threading.Event(), threading.Event()

    def on_number(value):
        received.append(value)
        if len(received) == 1:
            entered.set()
            assert release.wait(5), "coalescing gate was not released"

    signal = states.signals.number_signal
    signal.signal_set_to_single()
    signal.connect(on_number)
    signal.emit(1.0)
    try:
        wait_event(entered)
        signal.emit(2.0)
        signal.emit(3.0)
    finally:
        release.set()
    wait_until(lambda: len(received) >= 2)
    drain_callbacks(states)
    assert received == [1.0, 3.0]
    assert errors == []


def test_worker_does_not_pass_back_a_released_claim_after_a_failed_get():
    """A failed ``signal_get`` has released its ids; passing one again could free another worker's claim."""

    class FakeServer:
        def __init__(self) -> None:
            self.calls: list[int | None] = []
            self.results: list[object] = [(5, "first", False, None), RuntimeError("decode failed"), None]

        def signal_get(self, last_id):
            self.calls.append(last_id)
            result = self.results.pop(0)
            if isinstance(result, Exception):
                raise result
            return result

    class FakeManager:
        def __init__(self) -> None:
            self.dispatched: list[int] = []
            self.errors: list[Exception] = []

        def _dispatch(self, value_id, arg, has_previous, previous):
            self.dispatched.append(value_id)

        def _report(self, error):
            self.errors.append(error)

        # How the real manager describes a failed decode.
        _names: dict[int, tuple[str, str]] = {}
        _name = signals.SignalsManager._name
        _decode_error = signals.SignalsManager._decode_error

    server, manager = FakeServer(), FakeManager()
    signals._run(weakref.ref(manager), server)  # ty: ignore[invalid-argument-type]
    assert server.calls == [None, 5, None]
    assert manager.dispatched == [5]
    assert [str(error) for error in manager.errors] == [
        "Callback error in state with an unknown id: its value could not be decoded: RuntimeError: decode failed"
    ]
    # The cause keeps the traceback of the failed decode for the log.
    assert [str(error.__cause__) for error in manager.errors] == ["decode failed"]


def test_registration_methods_work_as_decorators(
    server_bundle: tuple[StatesServer, State, list[Exception]],
) -> None:
    """Each registration returns its callback, so it decorates a function."""
    server, states, _errors = server_bundle
    received: list[str] = []
    event = threading.Event()

    @states.values.title.connect
    def on_title(value: str) -> None:
        received.append(value)
        event.set()

    states.values.title.set("decorated", set_signal=True)
    wait_event(event)
    assert received == ["decorated"]
    # The name still refers to the function, so it can be disconnected.
    states.values.title.disconnect(on_title)
    states.values.title.set("disconnected", set_signal=True)
    drain_callbacks(states)
    assert received == ["decorated"]

    @states.values.title.connect_previous
    def on_title_previous(value: str, previous: str) -> None:
        pass

    @states.signals.number_signal.connect
    def on_number(value: float) -> None:
        pass

    @states.signals.empty_signal.connect
    def on_empty() -> None:
        pass

    @server.on_connect
    def connected(client: ClientInfo) -> None:
        pass

    @server.on_disconnect
    def disconnected(client: ClientInfo) -> None:
        pass

    @server.on_client_message
    def client_message(client: ClientInfo, message: str) -> None:
        pass

    @server.on_connect_request
    def decide(request) -> bool:
        return True

    decorated = [on_title_previous, on_number, on_empty, connected, disconnected, client_message, decide]
    assert [f.__name__ for f in decorated] == [
        "on_title_previous",
        "on_number",
        "on_empty",
        "connected",
        "disconnected",
        "client_message",
        "decide",
    ]
    assert server.on_connect(None) is None
    assert server.on_connect_request(None) is None
    states.values.title.disconnect_all()
    states.signals.number_signal.disconnect_all()
    states.signals.empty_signal.disconnect_all()


def test_request_handlers_replace_each_other_and_can_be_removed(
    local_bundle: tuple[StatesServer, State, list[Exception]],
) -> None:
    _server, states, _errors = local_bundle
    echo = states.integration.echo
    ping = states.integration.ping
    assert isinstance(echo, Request)
    assert isinstance(ping, RequestEmpty)

    def first(text: str) -> str:
        return text

    def second(text: str) -> str:
        return text * 2

    # `on_request` returns the handler, so it works as a decorator.
    assert echo.on_request(first) is first
    assert echo._handler is first
    assert echo.on_request(second) is second
    assert echo._handler is second
    assert echo.on_request(None) is None
    assert echo._handler is None

    @ping.on_request
    def pong() -> None:
        return None

    assert ping._handler is pong


def test_request_rejected_carries_its_reason() -> None:
    rejection = RequestRejected("the folder is not empty")
    assert rejection.reason == "the folder is not empty"
    assert str(rejection) == "the folder is not empty"
    copy = pickle.loads(pickle.dumps(rejection))
    assert isinstance(copy, RequestRejected)
    assert copy.reason == rejection.reason


class _RequestServer:
    """Forwards to the native server and records the failures of requests.

    ``request_begin`` always says to run, so ``_serve`` can be called outside
    a delivery; the native ``request_fail`` then sends nothing but still
    converts its message.
    """

    def __init__(self, server: Any, fail_raises: int = 0) -> None:
        self._server = server
        self._fail_raises = fail_raises
        self.failures: list[tuple[int, str]] = []

    def __getattr__(self, name: str) -> Any:
        return getattr(self._server, name)

    @staticmethod
    def request_begin(_value_id: int) -> bool:
        return True

    def request_fail(self, value_id: int, kind: int, message: str) -> None:
        self.failures.append((kind, message))
        if self._fail_raises:
            self._fail_raises -= 1
            raise RuntimeError("the failure could not be queued")
        self._server.request_fail(value_id, kind, message)


def test_request_failures_with_unencodable_text_are_sent_and_reported(
    local_bundle: tuple[StatesServer, State, list[Exception]],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    _server, states, errors = local_bundle
    echo = states.integration.echo
    server = _RequestServer(echo._server)
    monkeypatch.setattr(echo, "_server", server)

    def bad_file(text: str) -> str:
        raise ValueError(f"bad filename: {text}")

    def refuse(text: str) -> str:
        raise RequestRejected(f"cannot open {text}")

    # A lone surrogate, as a file name decoded with `surrogateescape` has.
    name = b"\xff".decode(errors="surrogateescape")
    echo.on_request(bad_file)
    echo._serve((name,))
    assert server.failures == [(2, f"ValueError: bad filename: {name}")]
    assert len(errors) == 1
    cause = errors.pop().__cause__
    assert isinstance(cause, ValueError)
    assert cause.args == (f"bad filename: {name}",)

    server.failures.clear()
    echo.on_request(refuse)
    echo._serve((name,))
    assert server.failures == [(1, f"cannot open {name}")]
    assert not errors


def test_a_request_failure_that_cannot_be_sent_is_reported_and_replaced(
    local_bundle: tuple[StatesServer, State, list[Exception]],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    _server, states, errors = local_bundle
    echo = states.integration.echo
    server = _RequestServer(echo._server, fail_raises=1)
    monkeypatch.setattr(echo, "_server", server)

    def broken(_text: str) -> str:
        raise ValueError("broken")

    echo.on_request(broken)
    echo._serve(("x",))
    assert server.failures == [(2, "ValueError: broken"), (2, "the failure could not be sent")]
    causes = [type(error.__cause__) for error in errors]
    assert causes == [RuntimeError, ValueError]
    errors.clear()

    # A reason that cannot be read is a failure to send the rejection.
    class Unprintable:
        def __str__(self) -> str:
            raise TypeError("no text")

    def refuse(_text: str) -> str:
        raise RequestRejected(Unprintable())  # ty: ignore[invalid-argument-type]

    server.failures.clear()
    echo.on_request(refuse)
    echo._serve(("x",))
    assert server.failures == [(2, "the failure could not be sent")]
    assert [type(error.__cause__) for error in errors] == [TypeError]
    errors.clear()


def test_concurrent_request_handler_changes_leave_the_native_flag_in_step(
    local_bundle: tuple[StatesServer, State, list[Exception]],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    _server, states, _errors = local_bundle
    echo = states.integration.echo
    native = echo._server
    entered = threading.Event()
    resume = threading.Event()
    flags: list[bool] = []

    class Pausing:
        """Holds the first flag change until ``resume`` is set."""

        def __getattr__(self, name: str) -> Any:
            return getattr(native, name)

        @staticmethod
        def request_set_handler(value_id: int, has_handler: bool) -> None:
            if not entered.is_set():
                entered.set()
                assert resume.wait(5)
            flags.append(has_handler)
            native.request_set_handler(value_id, has_handler)

    monkeypatch.setattr(echo, "_server", Pausing())

    def handler(text: str) -> str:
        return text

    remover = threading.Thread(target=echo.on_request, args=(None,))
    remover.start()
    assert entered.wait(5)
    setter_started = threading.Event()

    def install() -> None:
        setter_started.set()
        echo.on_request(handler)

    setter = threading.Thread(target=install)
    setter.start()
    assert setter_started.wait(5)
    # The setter waits for the removal to finish instead of overtaking it.
    time.sleep(0.05)
    resume.set()
    remover.join(5)
    setter.join(5)
    assert echo._handler is handler
    assert flags == [False, True]
