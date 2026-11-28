"""The server's diagnostics and callback errors in Python's logging.

That a native warning reaches the logger is checked by the rejected-client
integration scenario.
"""

import copy
import logging
import pickle
from typing import Any

from egui_states import _log  # noqa: PLC2701 - the forwarder has no public name
from egui_states.signals import CallbackError, SignalsManager


class _NoServer:
    """Stands in for the native server of a manager that claims nothing."""

    def signals_close(self) -> None:
        """Close nothing."""


def _manager(error_handler=None) -> SignalsManager:
    server: Any = _NoServer()
    return SignalsManager(server, 1, error_handler)


def _broken(*_args: Any) -> None:
    raise ValueError("bad")


def test_server_messages_reach_the_egui_states_logger_at_their_level(caplog):
    """Map each native level to its logging level on the ``egui_states`` logger."""
    caplog.set_level(logging.DEBUG, logger="egui_states")
    for level, text in enumerate(["debug", "info", "warning", "error"]):
        _log._forward((level, text))
    _log._forward((9, "unknown level"))
    records = [(r.name, r.levelno, r.getMessage()) for r in caplog.records]
    assert records == [
        ("egui_states", logging.DEBUG, "debug"),
        ("egui_states", logging.INFO, "info"),
        ("egui_states", logging.WARNING, "warning"),
        ("egui_states", logging.ERROR, "error"),
        ("egui_states", logging.WARNING, "unknown level"),
    ]


def test_a_callback_error_without_a_handler_is_logged_with_its_traceback(caplog):
    """Log the state, the call and the exception, with the callback's traceback."""
    manager = _manager()
    manager._name_state(7, "Value", "root.values.title")
    manager._invoke(7, _broken, "hello")
    (record,) = caplog.records
    assert (record.name, record.levelno) == ("egui_states", logging.ERROR)
    assert record.getMessage() == "Callback error in Value root.values.title: _broken('hello') raised ValueError: bad"
    assert "in _broken" in caplog.text, "the traceback is the callback's"
    assert "CallbackError" not in caplog.text, "only the cause's traceback is logged"


def test_the_handler_receives_the_state_the_callback_and_the_cause():
    """Give a handler what failed as attributes, with the original exception as cause."""
    errors: list[CallbackError] = []
    manager = _manager(errors.append)
    manager._name_state(7, "Value", "root.values.count")
    manager._invoke(7, _broken, 3, 2)
    (error,) = errors
    assert str(error) == "Callback error in Value root.values.count: _broken(3, 2) raised ValueError: bad"
    assert (error.state, error.callback) == ("root.values.count", _broken)
    assert isinstance(error.__cause__, ValueError)


def test_callback_arguments_are_shortened():
    """Keep long, nested and unrepresentable arguments out of the message."""

    class Opaque:
        pass

    class Broken:
        def __repr__(self) -> str:
            raise RuntimeError("no repr")

    errors: list[CallbackError] = []
    manager = _manager(errors.append)
    manager._invoke(9, _broken, "x" * 500, list(range(100)), {"a": [[[1]]]}, Opaque(), Broken())
    (error,) = errors
    message = str(error)
    assert message.startswith("Callback error in state with id 9: _broken('xxxxxxxxxxxxxxxxx...xxxxxxxxxxxxxxxxxx', ")
    assert "[0, 1, 2, 3, 4, 5, ...]" in message
    assert "{'a': [[...]]}" in message
    # A failing `repr` shows the type, and the error is still reported.
    assert "<Opaque>, <Broken instance at 0x" in message
    assert message.endswith(") raised ValueError: bad")
    assert len(message) < 300


def test_a_value_that_cannot_be_decoded_names_its_state():
    """Name the state of an event whose value the native server could not decode."""
    errors: list[CallbackError] = []
    manager = _manager(errors.append)
    manager._name_state(7, "Signal", "root.commands.run")
    decode = ValueError("expected an int")
    decode._egui_value_id = 7  # ty: ignore[missing-attribute]
    manager._report(manager._decode_error(decode))
    (error,) = errors
    assert str(error) == (
        "Callback error in Signal root.commands.run: its value could not be decoded: ValueError: expected an int"
    )
    assert (error.state, error.callback, error.__cause__) == ("root.commands.run", None, decode)


def test_a_failing_error_handler_is_logged_with_the_error_it_was_given(caplog):
    """Log a handler that raises instead of dropping both errors."""

    def failing(error):
        raise RuntimeError("handler failed")

    _manager(failing)._invoke(9, _broken)
    (record,) = caplog.records
    assert (record.name, record.levelno) == ("egui_states", logging.ERROR)
    assert record.getMessage() == (
        "The error handler failed for: Callback error in state with id 9: _broken() raised ValueError: bad"
    )
    assert "handler failed" in caplog.text


def test_a_callback_error_survives_copy_and_pickle():
    """Keep the message, the state and the callback when copied or unpickled."""
    errors: list[CallbackError] = []
    manager = _manager(errors.append)
    manager._name_state(7, "Value", "root.values.title")
    manager._invoke(7, _broken, "hello")
    (error,) = errors
    error.add_note("seen by the test")
    for restored in (copy.copy(error), pickle.loads(pickle.dumps(error))):
        assert type(restored) is CallbackError
        assert str(restored) == str(error)
        assert (restored.state, restored.callback) == ("root.values.title", _broken)
        assert restored.__notes__ == ["seen by the test"]
