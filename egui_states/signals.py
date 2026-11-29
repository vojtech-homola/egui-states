"""Internal callback dispatch used by generated Python state servers."""

import reprlib
import sys
import threading
import weakref
from collections.abc import Callable
from typing import Any

from egui_states._core import StateServerCore
from egui_states._log import logger


class CallbackError(Exception):
    """A callback of the server failed, with the exception it raised as cause.

    The message names the state and the call that failed, for example
    ``Callback error in Value root.values.title: on_title('hi') raised
    ValueError: bad title``.

    Attributes:
        state (str): Path of the state the callback is registered for, such
            as ``"root.values.title"``, or the name of a server event, such as
            ``"on_connect"``.
        callback (Callable[..., Any] | None): The callback that raised, or
            ``None`` when the value for it could not be decoded.
    """

    def __init__(self, message: str, state: str, callback: Callable[..., Any] | None) -> None:
        """Initialize the error.

        Args:
            message (str): Description of the failure.
            state (str): Path of the state or name of the server event.
            callback (Callable[..., Any] | None): The callback that raised.
        """
        super().__init__(message)
        self.state = state
        self.callback = callback

    def __reduce__(self) -> tuple[Any, ...]:
        """Rebuild the error with its state and callback when copied or unpickled.

        Returns:
            tuple[Any, ...]: The class, the arguments of ``__init__`` and the
                attributes, such as notes, to restore.
        """
        message = self.args[0] if self.args else ""
        return (type(self), (message, self.state, self.callback), self.__dict__)


# Arguments are shown short: a long value would bury the error, and the log
# should not carry whole lists or texts.
_ARGUMENTS = reprlib.Repr(
    maxlevel=2,
    maxtuple=6,
    maxlist=6,
    maxarray=6,
    maxdict=4,
    maxset=6,
    maxfrozenset=6,
    maxdeque=6,
    maxstring=40,
    maxlong=40,
    maxother=40,
)
_MAX_ARGUMENT = 100


def _argument(value: Any) -> str:
    """Return a short representation of a callback argument.

    Args:
        value (Any): The argument.

    Returns:
        str: Its shortened ``repr``, or its type for objects without a
            ``repr`` of their own.
    """
    try:
        if type(value).__repr__ is object.__repr__:
            return f"<{type(value).__name__}>"
        text = _ARGUMENTS.repr(value)
    except BaseException:
        return "<unrepresentable>"
    return text if len(text) <= _MAX_ARGUMENT else text[: _MAX_ARGUMENT - 3] + "..."


def _exception(error: BaseException) -> str:
    """Return the type and the message of an exception.

    Args:
        error (BaseException): The exception.

    Returns:
        str: ``Type: message``, or only the type without a message.
    """
    try:
        message = str(error)
    except BaseException:
        message = ""
    return f"{type(error).__name__}: {message}" if message else type(error).__name__


def _callable_name(callback: Callable[..., Any]) -> str:
    """Return the name of a callback for the message of its failure.

    Args:
        callback (Callable[..., Any]): The callback.

    Returns:
        str: Its qualified name, or the name of its type when it has no usable
            one; looking the name up never raises.
    """
    try:
        name = getattr(callback, "__qualname__", None)
        if isinstance(name, str) and name:
            return name
    except BaseException:
        pass
    return type(callback).__name__


def _write_stderr(error: object, *notes: str) -> None:
    """Write an error that could not be logged to stderr, without raising.

    Args:
        error (object): The error, written after ``egui_states:``.
        *notes (str): Why it could not be logged, each written on a line of
            its own in parentheses.
    """
    try:
        stream = sys.stderr
        if stream is not None:
            stream.write("".join([f"egui_states: {error}\n", *(f"({note})\n" for note in notes)]))
            stream.flush()
    except BaseException:
        # Nowhere is left to report it; the worker must go on.
        pass


def _not_logged(logging_error: BaseException) -> str:
    return f"not logged: logging raised {_exception(logging_error)}"


def _run(manager_ref: "weakref.ref[SignalsManager]", server: StateServerCore) -> None:
    """Claim native signal events and dispatch their callbacks.

    A worker holds its manager only weakly while it waits, so releasing the
    server releases the manager; its finalizer then closes the native signals
    and the worker exits.

    Args:
        manager_ref (weakref.ref[SignalsManager]): The manager that owns the
            callbacks.
        server (StateServerCore): Native server from which events are claimed.
    """
    last_id: int | None = None
    while True:
        try:
            event = server.signal_get(last_id)
        except BaseException as e:
            # `signal_get` released `last_id` before it failed, and the id of
            # the failed event as well. Passing either again would release a
            # claim another worker may hold by now.
            last_id = None
            manager = manager_ref()
            if manager is None:
                return
            try:
                manager._report(manager._decode_error(e))
            except BaseException as failure:
                _write_stderr(e, f"not reported: reporting it raised {_exception(failure)}")
            del manager
            continue
        if event is None:
            return
        manager = manager_ref()
        if manager is None:
            return
        last_id, arg, has_previous, previous = event
        # Nothing may end the worker before its next claim releases this
        # one: the state's later callbacks would never run.
        try:
            manager._dispatch(last_id, arg, has_previous, previous)
        except BaseException as e:
            kind, path = manager._name(last_id)
            _write_stderr(f"Callback error in {kind} {path}: dispatching its event raised {_exception(e)}")
        del manager, event, arg, previous


class SignalsManager:
    """Dispatch native signal events to callbacks on background workers."""

    def __init__(
        self,
        server: StateServerCore,
        workers: int,
        error_handler: Callable[[CallbackError], None] | None,
    ) -> None:
        """Initialize the signal manager.

        Args:
            server (StateServerCore): Native server from which events are
                claimed.
            workers (int): Number of callback worker threads.
            error_handler (Callable[[CallbackError], None] | None): Handler for
                the :class:`CallbackError` of a failed callback, or ``None``
                to log them as errors to the ``egui_states`` logger.
        """
        self._callbacks: dict[int, list[Callable[..., Any]]] = {}
        # The request states, each with what serves its requests.
        self._requests: dict[int, Callable[[tuple[Any, ...]], None]] = {}
        self._callbacks_previous: dict[int, list[Callable[..., Any]]] = {}
        self._server: StateServerCore = server

        self._workers_count: int = workers
        self._workers: list[threading.Thread] = []
        # Kind and path of each state with callbacks, for error messages.
        self._names: dict[int, tuple[str, str]] = {}
        # `None` logs the errors.
        self._error_handler: Callable[[CallbackError], None] | None = error_handler
        # Only the native server is referenced, so the finalizer does not keep the manager alive.
        weakref.finalize(self, server.signals_close)

    def start_manager(self) -> None:
        """Start callback worker threads unless they are already running."""
        if self._workers:
            return

        for i in range(self._workers_count):
            worker = threading.Thread(
                target=_run, args=(weakref.ref(self), self._server), daemon=True, name=f"signals_worker_{i}"
            )
            self._workers.append(worker)
            worker.start()

    def _name_state(self, value_id: int, kind: str, path: str) -> None:
        """Record what a state is, for the messages of its callbacks' errors.

        Args:
            value_id (int): Native protocol id of the state.
            kind (str): Kind of the state, such as ``"Value"``.
            path (str): Full path of the state, or the name of a server event.
        """
        self._names[value_id] = (kind, path)

    def _name(self, value_id: int | None) -> tuple[str, str]:
        if value_id is None or value_id not in self._names:
            return ("state", "with an unknown id" if value_id is None else f"with id {value_id}")
        return self._names[value_id]

    def _invoke(self, value_id: int, callback: Callable[..., Any], *args: Any) -> Any:
        """Invoke one callback without allowing it to stop the worker.

        Args:
            value_id (int): Native protocol id of the state the callback is
                registered for.
            callback (Callable[..., Any]): Callback to invoke.
            *args (Any): Positional arguments forwarded to the callback.

        Returns:
            Any: What the callback returned, or ``None`` when it raised.
        """
        try:
            return callback(*args)
        except BaseException as e:
            self._report(self._callback_error(value_id, callback, args, e))
            return None

    def _callback_error(
        self, value_id: int, callback: Callable[..., Any], args: tuple[Any, ...], error: BaseException
    ) -> CallbackError:
        """Describe a failed callback call.

        Args:
            value_id (int): Native protocol id of the state.
            callback (Callable[..., Any]): The callback that raised.
            args (tuple[Any, ...]): The arguments it was called with.
            error (BaseException): What it raised.

        Returns:
            CallbackError: The error, with ``error`` as its cause. Describing
                the call never raises; should it fail, the message names only
                the state and the type of ``error``.
        """
        kind, path = self._name(value_id)
        try:
            call = f"{_callable_name(callback)}({', '.join(_argument(arg) for arg in args)})"
            message = f"Callback error in {kind} {path}: {call} raised {_exception(error)}"
        except BaseException:
            message = f"Callback error in {kind} {path}: a callback raised {type(error).__name__}"
        callback_error = CallbackError(message, path, callback)
        callback_error.__cause__ = error
        return callback_error

    def _decode_error(self, error: BaseException) -> CallbackError:
        """Describe an event whose value could not be decoded for its callbacks.

        Args:
            error (BaseException): What decoding raised; the native server tags it
                with the id of the state.

        Returns:
            CallbackError: The error, with ``error`` as its cause.
        """
        value_id = getattr(error, "_egui_value_id", None)
        kind, path = self._name(value_id)
        message = f"Callback error in {kind} {path}: its value could not be decoded: {_exception(error)}"
        decode_error = CallbackError(message, path, None)
        decode_error.__cause__ = error
        return decode_error

    def _report(self, error: CallbackError) -> None:
        """Pass an error to the error handler without allowing it to stop the worker.

        Without a handler the error is logged. A handler that raises is
        logged as an error with the error it was given, so neither of the two
        is lost. Logging does not catch what a logging handler raises, so
        when logging fails, what it was to log is written to stderr instead:
        the error, the exception of a failed handler, and the logging failure.

        Args:
            error (CallbackError): The failed callback.
        """
        handler = self._error_handler
        if handler is None:
            try:
                self._default_error_handler(error)
            except BaseException as logging_error:
                _write_stderr(error, _not_logged(logging_error))
            return
        try:
            handler(error)
        except BaseException as handler_error:
            try:
                logger.exception("The error handler failed for: %s", error)
            except BaseException as logging_error:
                _write_stderr(
                    error, f"the error handler raised {_exception(handler_error)}", _not_logged(logging_error)
                )

    def _dispatch(self, value_id: int, arg: Any, has_previous: bool, previous: Any) -> None:
        """Invoke the callbacks registered for one claimed event.

        Args:
            value_id (int): Native protocol id of the state.
            arg (Any): Decoded value, or ``()`` for an empty signal.
            has_previous (bool): Whether ``previous`` carries a replaced value.
            previous (Any): Replaced value, when ``has_previous`` is true.
        """
        args = () if arg == () else (arg,)
        serve = self._requests.get(value_id)
        if serve is not None:
            serve(args)
            return
        for callback in self._callbacks.get(value_id) or ():
            self._invoke(value_id, callback, *args)

        if has_previous:
            for callback in self._callbacks_previous.get(value_id) or ():
                self._invoke(value_id, callback, arg, previous)

    def _add_request(self, value_id: int, serve: Callable[[tuple[Any, ...]], None]) -> None:
        """Hand the events of a request state to its request.

        The native server keeps the state registered for its whole life, so a
        request is never dropped unanswered.

        Args:
            value_id (int): Native protocol id of the request.
            serve (Callable[[tuple[Any, ...]], None]): Runs the handler for one
                request, given the decoded request as the handler's arguments.
        """
        self._requests[value_id] = serve

    @staticmethod
    def _describe_exception(error: BaseException) -> str:
        """Return the type and the message of an exception, for the client.

        Args:
            error (BaseException): The exception.

        Returns:
            str: ``Type: message``, or only the type without a message.
        """
        return _exception(error)

    @staticmethod
    def _default_error_handler(error: CallbackError) -> None:
        # The message describes the call; the traceback is the one of what
        # the callback raised.
        logger.error("%s", error, exc_info=error.__cause__ or error)

    def set_error_handler(self, error_handler: Callable[[CallbackError], None] | None) -> None:
        """Set the callback and worker error handler.

        Args:
            error_handler (Callable[[CallbackError], None] | None): Handler to use,
                or ``None`` to log the errors again.
        """
        self._error_handler = error_handler

    def _register(self, value_id: int) -> None:
        """Update native registration for the callbacks on one state.

        Args:
            value_id (int): Native protocol id of the state.
        """
        has_previous = bool(self._callbacks_previous.get(value_id))
        has_any = has_previous or bool(self._callbacks.get(value_id))
        self._server.signal_register(value_id, has_any, has_previous)

    def add_callback(self, value_id: int, callback: Callable[..., Any]) -> None:
        """Add a callback to a signal.

        Args:
            value_id (int): Native protocol id of the signal.
            callback (Callable[..., Any]): Callback to register.
        """
        if value_id in self._callbacks:
            self._callbacks[value_id].append(callback)
        else:
            self._callbacks[value_id] = [callback]
        self._register(value_id)

    def add_callback_previous(self, value_id: int, callback: Callable[..., Any]) -> None:
        """Add a callback which also receives the previous value.

        Args:
            value_id (int): Native protocol id of the value.
            callback (Callable[..., Any]): Callback to register.
        """
        if value_id in self._callbacks_previous:
            self._callbacks_previous[value_id].append(callback)
        else:
            self._callbacks_previous[value_id] = [callback]
        self._register(value_id)

    def remove_callback(self, value_id: int, callback: Callable[..., Any]) -> None:
        """Remove a callback from a signal.

        Args:
            value_id (int): Native protocol id of the signal.
            callback (Callable[..., Any]): Callback to remove.
        """
        if value_id in self._callbacks:
            if callback in self._callbacks[value_id]:
                self._callbacks[value_id].remove(callback)
                self._register(value_id)

    def remove_callback_previous(self, value_id: int, callback: Callable[..., Any]) -> None:
        """Remove a previous-value callback from a value.

        Args:
            value_id (int): Native protocol id of the value.
            callback (Callable[..., Any]): Callback to remove.
        """
        if value_id in self._callbacks_previous:
            if callback in self._callbacks_previous[value_id]:
                self._callbacks_previous[value_id].remove(callback)
                self._register(value_id)

    def clear_callbacks(self, value_id: int) -> None:
        """Clear all callbacks from a signal.

        Args:
            value_id (int): Native protocol id of the signal.
        """
        if value_id in self._callbacks:
            self._callbacks[value_id].clear()
        if value_id in self._callbacks_previous:
            self._callbacks_previous[value_id].clear()
        self._register(value_id)
