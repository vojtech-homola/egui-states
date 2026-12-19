"""Low-level native extension used by generated Python server bindings.

Applications normally use :mod:`egui_states.structures` and a generated
``StatesServer`` instead of constructing these objects directly.
"""

from collections.abc import Buffer, Sequence
from enum import IntEnum
from os import PathLike
from pathlib import Path
from typing import Any

from egui_states.structures import _CustomEnum, _CustomStruct

__version__: str
"""Package version, taken from the workspace version in Cargo.toml at compile time."""

class PyObjectType:
    """Opaque protocol type descriptor consumed by generated bindings."""

# Primitive protocol type descriptors.
u8: PyObjectType
u16: PyObjectType
u32: PyObjectType
u64: PyObjectType
i8: PyObjectType
i16: PyObjectType
i32: PyObjectType
i64: PyObjectType
f32: PyObjectType
f64: PyObjectType
bo: PyObjectType
st: PyObjectType
emp: PyObjectType

def opt(pytype: PyObjectType) -> PyObjectType: ...
def tu(elements: list[PyObjectType]) -> PyObjectType: ...
def cl(elements: list[PyObjectType], class_type: type[_CustomStruct]) -> PyObjectType: ...
def li(element_type: PyObjectType, size: int) -> PyObjectType: ...
def vec(element_type: PyObjectType) -> PyObjectType: ...
def map(key_type: PyObjectType, value_type: PyObjectType) -> PyObjectType: ...
def enu(enum_type: type[IntEnum]) -> PyObjectType: ...

class PyVariant:
    """A variant of an enum with data, for :func:`denu`."""

def vunit(name: str, class_type: type) -> PyVariant: ...
def vnamed(name: str, elements: list[PyObjectType], class_type: type) -> PyVariant: ...
def vtuple(name: str, elements: list[PyObjectType], class_type: type) -> PyVariant: ...
def denu(enum_type: type[_CustomEnum], variants: list[PyVariant]) -> PyObjectType: ...

class _ConnectRequest:
    """Native state of a connect request; see :class:`egui_states.ConnectRequest`."""

    def address(self) -> str: ...
    def role(self) -> int: ...
    def description(self) -> str: ...
    def is_pending(self) -> bool: ...
    def answer(self, accept: bool) -> None: ...

class _ClientInfo:
    """Native state of a client connection; see :class:`egui_states.ClientInfo`."""

    def serial(self) -> int: ...
    def address(self) -> str: ...
    def role(self) -> int: ...
    def description(self) -> str: ...

class _TransferHandle:
    """Native state of one file transfer; see :class:`egui_states.TransferHandle`."""

    def name(self) -> str: ...
    def status(self) -> int: ...
    def error(self) -> tuple[int, str] | None: ...
    def progress(self) -> tuple[int, int | None, int, int]: ...
    def is_finished(self) -> bool: ...
    def wait(self, timeout: float | None = None) -> bool: ...
    def cancel(self, reason: str | None = None) -> None: ...
    def path(self) -> Path | None: ...
    def take_data(self) -> bytes | None: ...
    def meta(self) -> Any: ...

class _TransferOffer:
    """Native state of one offer; see :class:`egui_states.TransferOffer`."""

    def name(self) -> str: ...
    def files(self) -> list[tuple[str, int, float | None]]: ...
    def total_size(self) -> int: ...
    def meta(self) -> Any: ...
    def accept_file(self, path: str) -> _TransferHandle: ...
    def accept_dir(self, dir: str) -> _TransferHandle: ...  # noqa: A002
    def accept_memory(self, limit: int) -> _TransferHandle: ...
    def reject(self, reason: str) -> None: ...
    def close(self, kind: int, reason: str) -> bool: ...

class StateServerCore:
    """Low-level native WebSocket server and synchronized-state registry."""

    def __init__(
        self,
        version: int | None = None,
        heartbeat_timeout: float | None = 20.0,
        web_path: str | PathLike[str] | None = None,
        allowed_origins: Sequence[str] = (),
        transfer_profile: int = 1,
        client_policy: int = 0,
        max_passive_clients: int = 0,
        connect_request_timeout: float = 5.0,
        tls: bool = False,
        tls_cert: str | PathLike[str] | None = None,
        tls_key: str | PathLike[str] | None = None,
    ) -> None: ...
    def start(
        self,
        port: int,
        ip_addr: tuple[int, int, int, int] | None = None,
        token: str | None = None,
    ) -> None: ...
    def stop(self) -> None: ...
    def is_running(self) -> bool: ...
    def is_connected(self) -> bool: ...
    def address(self) -> tuple[tuple[int, int, int, int], int] | None: ...
    def disconnect_client(self, serial: int | None = None) -> None: ...
    def clients(self) -> list[_ClientInfo]: ...
    def start_web(
        self,
        path: str | PathLike[str] | None = None,
        *,
        mount: str = "/",
        max_size: int | None = None,
    ) -> None: ...
    def stop_web(self, *, mount: str = "/") -> None: ...
    def is_web_running(self, *, mount: str = "/") -> bool: ...
    def web_path(self, *, mount: str = "/") -> Path | None: ...
    def tls_fingerprint(self) -> str | None: ...
    def update(self, duration: float | None) -> None: ...
    def id_to_name(self, value_id: int) -> str:
        """Return the registered state path for a protocol id.

        Args:
            value_id (int): Protocol id of the state.

        Returns:
            str: Fully qualified state path.
        """

    # values ----------------------------------------------------------------------
    def value_set(self, value_id: int, value: object, set_signal: bool) -> None: ...
    def value_get(self, value_id: int) -> Any: ...

    # values take -----------------------------------------------------------------
    def value_take_set(self, value_id: int, value: object, blocking: bool) -> None: ...

    # static ----------------------------------------------------------------------
    def static_set(self, value_id: int, value: object) -> None: ...
    def static_get(self, value_id: int) -> Any: ...

    # signals ---------------------------------------------------------------------
    def signal_set(self, value_id: int, value: object) -> None: ...
    def signal_register(self, value_id: int, register: bool, with_previous: bool) -> None:
        """Configure callbacks and previous-value tracking for a state.

        Args:
            value_id (int): Protocol id of the state.
            register (bool): Whether the state should emit callback events.
            with_previous (bool): Whether events should retain the previous
                value.
        """
    def signal_get(self, last_id: int | None) -> tuple[int, Any, bool, Any] | None:
        """Wait for and claim the next callback event.

        Args:
            last_id (int | None): Id of the event claimed by the preceding call,
                which this call releases, or ``None`` on the first call.

        Returns:
            tuple[int, Any, bool, Any] | None: ``(value_id, value, has_previous,
                previous)`` for the claimed event, or ``None`` after
                ``signals_close``.
        """
    def signals_close(self) -> None:
        """Make every current and future ``signal_get`` return ``None``."""
    def signal_set_to_queue(self, value_id: int) -> None: ...
    def signal_set_to_single(self, value_id: int) -> None: ...

    # requests --------------------------------------------------------------------
    def request_set_handler(self, value_id: int, has_handler: bool) -> None:
        """Record whether a Python handler answers the requests of a state.

        Args:
            value_id (int): Protocol id of the request.
            has_handler (bool): Whether a handler is set; without one the
                requests are answered with "no handler" at once.
        """
    def request_begin(self, value_id: int) -> bool:
        """Return whether to run the handler for the request being delivered.

        Args:
            value_id (int): Protocol id of the request.

        Returns:
            bool: ``False`` once the client cancelled the request or
                disconnected.
        """
    def request_answer(self, value_id: int, value: object) -> None:
        """Send the answer to the request being delivered.

        An answer that does not encode as the answer type, or is too large,
        fails the request with a handler error, and the call raises.

        Args:
            value_id (int): Protocol id of the request.
            value (object): The answer.
        """
    def request_fail(self, value_id: int, kind: int, message: str) -> None:
        """End the request being delivered without an answer.

        Args:
            value_id (int): Protocol id of the request.
            kind (int): 0 for no handler, 1 for a rejection, 2 for a handler
                error and 3 for a request that could not be decoded.
            message (str): The reason or the error message. Text that is not
                valid Unicode, such as a lone surrogate, is sent with
                replacement characters.
        """

    # queries ---------------------------------------------------------------------
    def query_ask(self, value_id: int, question: object, timeout: float | None) -> tuple[int, Any]:
        """Ask the client a question and wait for the answer.

        The wait releases the GIL and checks for signals every 100 ms; an
        exception a signal handler raises, such as ``KeyboardInterrupt``,
        withdraws the question and propagates.

        Args:
            value_id (int): Protocol id of the query.
            question (object): The question.
            timeout (float | None): Seconds to wait at most, or ``None`` to
                wait until the question ends.

        Returns:
            tuple[int, Any]: ``(0, answer)``, or ``(kind, message)`` without
                an answer: 1 to 5 is the ``QueryErrorKind`` plus one, and 6 a
                timeout.

        Raises:
            TypeError: If ``question`` does not match the question type.
            ValueError: If ``timeout`` is not a finite number >= 0.
        """
    def query_send(self, value_id: int, question: object) -> bool:
        """Put a question to the client without waiting for an answer.

        Args:
            value_id (int): Protocol id of the query.
            question (object): The question.

        Returns:
            bool: ``False`` when no client is connected, the question is too
                large, or the stored questions fill the capacity.

        Raises:
            TypeError: If ``question`` does not match the question type.
        """
    def query_is_busy(self, value_id: int) -> bool:
        """Return whether a question is shown or waits for its turn.

        Args:
            value_id (int): Protocol id of the query.

        Returns:
            bool: Whether the query holds a question.
        """
    def query_cancel(self, value_id: int) -> None:
        """Withdraw every question of the query.

        Args:
            value_id (int): Protocol id of the query.
        """

    # lists -----------------------------------------------------------------------
    def list_set(self, value_id: int, py_list: list[Any]) -> None: ...
    def list_get(self, value_id: int) -> list[Any]: ...
    def list_set_item(self, value_id: int, index: int, item: object) -> None: ...
    def list_get_item(self, value_id: int, index: int) -> Any: ...
    def list_del_item(self, value_id: int, index: int) -> Any: ...
    def list_insert_item(self, value_id: int, index: int, item: object) -> None: ...
    def list_append_item(self, value_id: int, item: object) -> None: ...
    def list_len(self, value_id: int) -> int: ...

    # map ------------------------------------------------------------------------
    def map_set(self, value_id: int, py_dict: dict[Any, Any]) -> None: ...
    def map_get(self, value_id: int) -> dict[Any, Any]: ...
    def map_set_item(self, value_id: int, key: object, value: object) -> None: ...
    def map_get_item(self, value_id: int, key: object) -> Any: ...
    def map_del_item(self, value_id: int, key: object) -> Any: ...
    def map_contains(self, value_id: int, key: object) -> bool: ...
    def map_len(self, value_id: int) -> int: ...

    # image -----------------------------------------------------------------------
    # Image methods take a new header as ``(header,)``; ``None`` keeps the current one.
    def image_is_idle(self, value_id: int) -> bool: ...
    def image_set(
        self,
        value_id: int,
        image: Buffer,
        header: tuple[object] | None = None,
        wait: bool = False,
    ) -> None: ...
    def image_set_all(
        self,
        value_id: int,
        shape: list[int] | tuple[int, int],
        color: int | tuple[int, int] | tuple[int, int, int] | tuple[int, int, int, int],
        header: tuple[object] | None = None,
        wait: bool = False,
    ) -> None: ...
    def image_update(
        self,
        value_id: int,
        image: Buffer,
        origin: list[int] | tuple[int, int],
        header: tuple[object] | None = None,
        force: bool = False,
        max_lines: int | None = None,
        wait: bool = False,
    ) -> None: ...
    def image_set_header(self, value_id: int, header: object) -> None: ...
    def image_get(self, value_id: int) -> tuple[bytearray, tuple[int, int], int] | None: ...
    def image_get_header(self, value_id: int) -> Any: ...
    def image_get_with_header(self, value_id: int) -> tuple[tuple[bytearray, tuple[int, int], int], Any] | None: ...
    def image_size(self, value_id: int) -> tuple[int, int]: ...

    # image multi -----------------------------------------------------------------
    def image_multi_is_idle(self, value_id: int, index: int | None = None) -> bool: ...
    def image_multi_set(
        self,
        value_id: int,
        index: int,
        image: Buffer,
        header: tuple[object] | None = None,
        wait: bool = False,
    ) -> None: ...
    def image_multi_set_all(
        self,
        value_id: int,
        index: int,
        shape: list[int] | tuple[int, int],
        color: int | tuple[int, int] | tuple[int, int, int] | tuple[int, int, int, int],
        header: tuple[object] | None = None,
        wait: bool = False,
    ) -> None: ...
    def image_multi_update(
        self,
        value_id: int,
        index: int,
        image: Buffer,
        origin: list[int] | tuple[int, int],
        header: tuple[object] | None = None,
        force: bool = False,
        max_lines: int | None = None,
        wait: bool = False,
    ) -> None: ...
    def image_multi_set_header(self, value_id: int, index: int, header: object) -> None: ...
    def image_multi_get(self, value_id: int, index: int) -> tuple[bytearray, tuple[int, int], int]: ...
    def image_multi_get_header(self, value_id: int, index: int) -> Any: ...
    def image_multi_get_with_header(
        self, value_id: int, index: int
    ) -> tuple[tuple[bytearray, tuple[int, int], int], Any]: ...
    def image_multi_size(self, value_id: int, index: int) -> tuple[int, int]: ...
    def image_multi_remove_index(self, value_id: int, index: int) -> None: ...
    def image_multi_reset(self, value_id: int) -> None: ...
    def image_multi_len(self, value_id: int) -> int: ...
    def image_multi_contains(self, value_id: int, index: int) -> bool: ...
    def image_multi_indices(self, value_id: int) -> list[int]: ...

    # data ------------------------------------------------------------------------
    # A data method takes its new header as ``(header,)``, or ``None`` to keep
    # the current one, so an optional header type can still send ``None``.
    # ``wait`` returns only once the client acknowledged the change.
    def data_get(self, value_id: int) -> bytearray | None: ...
    def data_get_header(self, value_id: int) -> Any: ...
    def data_get_with_header(self, value_id: int) -> tuple[bytearray, Any] | None: ...
    def data_is_idle(self, value_id: int) -> bool: ...
    def data_set(self, value_id: int, data: Buffer, header: tuple[object] | None, wait: bool) -> None: ...
    def data_add(self, value_id: int, data: Buffer, header: tuple[object] | None, wait: bool) -> None: ...
    def data_replace(
        self, value_id: int, data: Buffer, index: int, header: tuple[object] | None, wait: bool
    ) -> None: ...
    def data_remove(self, value_id: int, index: int, count: int, header: tuple[object] | None, wait: bool) -> None: ...
    def data_clear(self, value_id: int, header: tuple[object] | None) -> None: ...
    def data_set_header(self, value_id: int, header: object) -> None: ...
    def data_reset(self, value_id: int) -> None: ...

    # data take -------------------------------------------------------------------
    def data_take_set(
        self,
        value_id: int,
        data: Buffer,
        blocking: bool,
        cache: bool,
        header: tuple[object] | None,
        wait: bool,
    ) -> None:
        """Send a one-shot buffer to the client.

        Args:
            value_id (int): Protocol id of the data state.
            data (Buffer): Buffer-protocol object to send.
            blocking (bool): Whether the client acknowledges the data only
                once the UI takes it.
            cache (bool): Whether to retain the data for a newly initialized
                client.
            header (tuple[object] | None): The header sent with the data as
                ``(header,)``; ``None`` only for a state without a header
                type.
            wait (bool): Whether to return only once the client has
                acknowledged the data.
        """
    def data_take_is_idle(self, value_id: int) -> bool: ...

    # data multi --------------------------------------------------------------------
    def data_multi_get(self, value_id: int, index: int) -> bytearray: ...
    def data_multi_get_header(self, value_id: int, index: int) -> Any: ...
    def data_multi_get_with_header(self, value_id: int, index: int) -> tuple[bytearray, Any]: ...
    def data_multi_is_idle(self, value_id: int, index: int | None = None) -> bool: ...
    def data_multi_set(
        self, value_id: int, index: int, data: Buffer, header: tuple[object] | None, wait: bool
    ) -> None: ...
    def data_multi_add(
        self, value_id: int, index: int, data: Buffer, header: tuple[object] | None, wait: bool
    ) -> None: ...
    def data_multi_replace(
        self,
        value_id: int,
        index: int,
        data: Buffer,
        data_index: int,
        header: tuple[object] | None,
        wait: bool,
    ) -> None: ...
    def data_multi_remove(
        self,
        value_id: int,
        index: int,
        data_index: int,
        count: int,
        header: tuple[object] | None,
        wait: bool,
    ) -> None: ...
    def data_multi_clear(self, value_id: int, index: int, header: tuple[object] | None) -> None: ...
    def data_multi_set_header(self, value_id: int, index: int, header: object) -> None: ...
    def data_multi_remove_index(self, value_id: int, index: int) -> None: ...
    def data_multi_reset(self, value_id: int) -> None: ...
    def data_multi_len(self, value_id: int) -> int: ...
    def data_multi_contains(self, value_id: int, index: int) -> bool: ...
    def data_multi_indices(self, value_id: int) -> list[int]: ...

    # data multi take ---------------------------------------------------------------
    def data_multi_take_set(
        self,
        value_id: int,
        index: int,
        data: Buffer,
        blocking: bool,
        cache: bool,
        header: tuple[object] | None,
        wait: bool,
    ) -> None:
        """Send one keyed, one-shot buffer to the client.

        Args:
            value_id (int): Protocol id of the data state.
            index (int): Non-negative buffer index.
            data (Buffer): Buffer-protocol object to send.
            blocking (bool): Whether the client acknowledges the data only
                once the UI takes it.
            cache (bool): Whether to retain the data for a newly initialized
                client.
            header (tuple[object] | None): The header sent with the data as
                ``(header,)``; ``None`` only for a state without a header
                type.
            wait (bool): Whether to return only once the client has
                acknowledged the data.
        """
    def data_multi_take_is_idle(self, value_id: int, index: int | None = None) -> bool: ...
    def data_multi_take_remove_index(self, value_id: int, index: int) -> None: ...
    def data_multi_take_reset(self, value_id: int) -> None: ...

    # add states ------------------------------------------------------------------
    def add_value(self, name: str, object_type: PyObjectType, initial_value: object, queue: bool) -> int: ...
    def add_value_take(self, name: str, object_type: PyObjectType) -> int: ...
    def add_static(self, name: str, object_type: PyObjectType, initial_value: object) -> int: ...
    def add_signal(self, name: str, object_type: PyObjectType, queue: bool) -> int: ...
    def add_request(self, name: str, request_type: PyObjectType, answer_type: PyObjectType) -> int: ...
    def add_query(self, name: str, question_type: PyObjectType, answer_type: PyObjectType, capacity: int) -> int: ...
    def add_vec(self, name: str, object_type: PyObjectType) -> int: ...
    def add_map(self, name: str, key_type: PyObjectType, value_type: PyObjectType) -> int: ...
    # ``low_priority`` puts the state's transfers in the low-priority lane.
    def add_image(self, name: str, header: PyObjectType | None, low_priority: bool) -> int: ...
    def add_image_multi(self, name: str, header: PyObjectType | None, low_priority: bool) -> int: ...
    def add_data(self, name: str, data_type: int, header: PyObjectType | None, low_priority: bool) -> int: ...
    def add_data_take(self, name: str, data_type: int, header: PyObjectType | None, low_priority: bool) -> int: ...
    def add_data_multi(self, name: str, data_type: int, header: PyObjectType | None, low_priority: bool) -> int: ...
    def add_data_multi_take(
        self, name: str, data_type: int, header: PyObjectType | None, low_priority: bool
    ) -> int: ...
    def add_download(self, name: str, meta: PyObjectType | None) -> int: ...
    def transfer_send_file(
        self,
        value_id: int,
        path: str,
        name: str | None,
        meta: tuple[Any] | None,
        wait: bool,
        timeout: float | None,
    ) -> _TransferHandle: ...
    def transfer_send_files(
        self,
        value_id: int,
        paths: list[str],
        name: str,
        root: str | None,
        meta: tuple[Any] | None,
        wait: bool,
        timeout: float | None,
    ) -> _TransferHandle: ...
    def transfer_send_bytes(
        self,
        value_id: int,
        data: Buffer,
        name: str,
        meta: tuple[Any] | None,
        wait: bool,
        timeout: float | None,
    ) -> _TransferHandle: ...
    def transfer_last(self, value_id: int, download: bool) -> _TransferHandle | None: ...
    def transfer_take_offer(self, value_id: int) -> _TransferOffer | None: ...
    def transfer_set_receiver(self, value_id: int, present: bool) -> None: ...
    def client_event(self, id: int) -> _ClientInfo | None: ...
    def connect_request(self) -> _ConnectRequest | None: ...
    def transfer_finished(self, value_id: int, download: bool) -> _TransferHandle | None: ...
    def add_upload(self, name: str, meta: PyObjectType | None) -> int: ...
    def finalize(self) -> None:
        """Freeze state registration and prepare the handshake layout."""

__all__ = [
    "u8",
    "u16",
    "u32",
    "u64",
    "i8",
    "i16",
    "i32",
    "i64",
    "f32",
    "f64",
    "bo",
    "st",
    "emp",
    "opt",
    "tu",
    "cl",
    "li",
    "vec",
    "map",
    "enu",
    "PyVariant",
    "vunit",
    "vnamed",
    "vtuple",
    "denu",
]
