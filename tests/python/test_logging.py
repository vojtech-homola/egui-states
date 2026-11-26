"""The server's diagnostics and callback errors in Python's logging.

That a native warning reaches the logger is checked by the rejected-client
integration scenario.
"""

import logging
from typing import Any

from egui_states import _log  # noqa: PLC2701 - the forwarder has no public name
from egui_states.signals import SignalsManager


class _NoServer:
    """Stands in for the native server of a manager that claims nothing."""

    def signals_close(self) -> None:
        """Close nothing."""


def _manager(error_handler=None) -> SignalsManager:
    server: Any = _NoServer()
    return SignalsManager(server, 1, error_handler)


def _broken() -> None:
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
    """Log the exception of a callback as an error when no handler takes it."""
    _manager()._invoke(_broken)
    (record,) = caplog.records
    assert (record.name, record.levelno) == ("egui_states", logging.ERROR)
    assert record.getMessage() == "Callback error: ValueError('bad')"
    assert "_broken" in caplog.text, "the traceback names the callback"


def test_a_failing_error_handler_is_logged_with_the_error_it_was_given(caplog):
    """Log a handler that raises instead of dropping both errors."""

    def failing(error):
        raise RuntimeError("handler failed")

    _manager(failing)._invoke(_broken)
    (record,) = caplog.records
    assert (record.name, record.levelno) == ("egui_states", logging.ERROR)
    assert record.getMessage() == "The error handler failed for ValueError('bad')"
    assert "handler failed" in caplog.text
