"""The ``egui_states`` logger and the native server's diagnostics for it."""

import logging
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from egui_states.signals import SignalsManager

_LOGGING_ID = 0

#: The logger for everything the server reports: its diagnostics and the
#: errors of callbacks.
logger = logging.getLogger("egui_states")

# The native server's level ids, in its order: debug, info, warning, error.
_LEVELS = (logging.DEBUG, logging.INFO, logging.WARNING, logging.ERROR)


def _forward(message: tuple[int, str]) -> None:
    level, text = message
    logger.log(_LEVELS[level] if 0 <= level < len(_LEVELS) else logging.WARNING, text)


def forward_logs(signals_manager: "SignalsManager") -> None:
    """Send the server's diagnostics to the ``egui_states`` logger.

    They run on the callback workers, like any other callback, so a slow
    handler never holds up the connection.

    Args:
        signals_manager (SignalsManager): Callback dispatcher of the server.
    """
    signals_manager._name_state(_LOGGING_ID, "server event", "logging")
    signals_manager.add_callback(_LOGGING_ID, _forward)
