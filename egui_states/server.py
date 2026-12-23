# ruff: noqa: D107
"""Base classes used by generated Python state servers."""

import threading
from abc import ABC, abstractmethod
from collections.abc import Callable, Sequence
from enum import Enum
from os import PathLike
from pathlib import Path
from typing import Any

from egui_states._core import PyObjectType, StateServerCore, _ClientInfo, _ConnectRequest
from egui_states._log import forward_logs
from egui_states.signals import CallbackError, SignalsManager
from egui_states.structures import ISubStates, _CallbackBase, _StaticBase
from egui_states.transfer import TransferProfile

_ON_CONNECT_ID = 1
_ON_DISCONNECT_ID = 2
_CLIENT_MESSAGE_ID = 3
_ON_CONNECT_REQUEST_ID = 4


class ClientPolicy(Enum):
    """What the server does with a new active client while one is connected.

    The server serves one active client at a time.
    """

    #: The new client takes over the connection. The connected client is
    #: closed and learns that it was replaced.
    Replace = 0
    #: The connected client keeps the connection. The new client is refused
    #: and learns that the server is busy.
    Reject = 1
    #: The new client joins as a passive client, or is refused as full when
    #: the server admits no more. Needs ``max_passive_clients`` above 0.
    Passive = 2


class Role(Enum):
    """What a client may do on its connection.

    A client asks for a role when it connects, and the server grants one.
    """

    #: The client the server serves: it changes states, sends signals,
    #: requests and transfers, and its acknowledgements pace the server.
    Active = 0
    #: A client that only watches: it receives the states, and its writes
    #: change nothing.
    Passive = 1


class ClientInfo:
    """A client connection, as the server's callbacks and its client list see it.

    It is read-only. Two infos are equal when they describe the same
    connection: a client that connects again is a new connection with a new
    info, even from the same address, and a connection of one server never
    equals one of another server in the same process.
    """

    __slots__ = ("_info",)

    def __init__(self, info: _ClientInfo) -> None:
        self._info = info

    @property
    def address(self) -> str:
        """The client's address, as ``ip:port``."""
        return self._info.address()

    @property
    def role(self) -> Role:
        """The role the server granted the client."""
        return Role(self._info.role())

    @property
    def description(self) -> str:
        """The client's description of itself; empty when it gave none.

        It is a label the client chose, not an identity.
        """
        return self._info.description()

    def __eq__(self, other: object) -> bool:
        """Return whether ``other`` describes the same connection.

        Args:
            other (object): Object to compare with.

        Returns:
            bool: Whether both describe the same connection.
        """
        return isinstance(other, ClientInfo) and self._info.serial() == other._info.serial()

    def __hash__(self) -> int:
        """Return a hash of the connection.

        Returns:
            int: Hash of the connection's number.
        """
        return hash(self._info.serial())

    def __repr__(self) -> str:
        """Return the client's address, role and description.

        Returns:
            str: Readable description of the client.
        """
        return f"ClientInfo(address={self.address!r}, role={self.role}, description={self.description!r})"


class ConnectRequest:
    """A client that passed the handshake and asks to connect.

    The callback registered with :meth:`StateServerBase.on_connect_request`
    receives it and decides whether the client may connect.
    """

    __slots__ = ("_request",)

    def __init__(self, request: _ConnectRequest) -> None:
        self._request = request

    @property
    def address(self) -> str:
        """The client's address, as ``ip:port``."""
        return self._request.address()

    @property
    def role(self) -> Role:
        """The role the client asks for; accepting it accepts the client in this role."""
        return Role(self._request.role())

    @property
    def description(self) -> str:
        """The client's description of itself; empty when it gave none."""
        return self._request.description()

    def is_pending(self) -> bool:
        """Return whether the server still waits for the answer.

        It turns ``False`` once the request was answered, when the client
        closes its connection, when ``connect_request_timeout`` passes, or
        when the server stops. An answer given after that is ignored, so a
        callback that waits, for example for the user of the connected
        client, can check this to stop waiting early.

        Returns:
            bool: Whether the answer is still awaited.
        """
        return self._request.is_pending()

    def __repr__(self) -> str:
        """Return the request's address and whether it is pending.

        Returns:
            str: Readable description of the request.
        """
        return (
            f"ConnectRequest(address={self.address!r}, role={self.role}, "
            f"description={self.description!r}, pending={self.is_pending()})"
        )


def _initialize(
    obj: object,
    parent: str,
    server: StateServerCore,
    signals_manager: SignalsManager,
    types: list[PyObjectType],
) -> None:
    """Attach generated state handles recursively to their native server ids.

    Args:
        obj (object): Generated root state or nested state group to initialize.
        parent (str): Fully qualified path of the parent state.
        server (StateServerCore): Native server that owns the states.
        signals_manager (SignalsManager):
            Dispatches callbacks for signal states.
        types (list[PyObjectType]): Protocol types referenced by generated
            states.
    """
    # Generated code escapes Python keywords (`global_`); paths use the original names.
    wire_names: dict[str, str] = getattr(type(obj), "__egui_names__", {})
    for name, o in obj.__dict__.items():
        full_name = f"{parent}.{wire_names.get(name, name)}"
        if isinstance(o, _StaticBase):
            o._initialize_base(server)
            if isinstance(o, _CallbackBase):
                o._initialize_signal(signals_manager)
            o._initialize(full_name, types)
            if isinstance(o, _CallbackBase):
                signals_manager._name_state(o._value_id, type(o).__name__, full_name)
        elif isinstance(o, ISubStates):
            _initialize(o, full_name, server, signals_manager, types)


class StatesBase(ABC):
    """Generated root state tree owned by a Python server."""

    def __init__(self, server: "StateServerBase") -> None:
        self._server = server

    def get_server(self) -> "StateServerBase":
        """Return the state server that owns this tree.

        Returns:
            StateServerBase: The owning state server.
        """
        return self._server

    @staticmethod
    @abstractmethod
    def _get_obj_types() -> list[PyObjectType]:
        pass


class StateServerBase[T: StatesBase]:
    """Server that owns a generated state tree and its callback workers."""

    def __init__(
        self,
        state_class: type[T],
        signals_workers: int = 3,
        error_handler: Callable[[CallbackError], None] | None = None,
        version: int | None = None,
        heartbeat_timeout: float | None = 20.0,
        web_path: str | PathLike[str] | None = None,
        allowed_origins: Sequence[str] = (),
        transfer_profile: TransferProfile = TransferProfile.Balanced,
        client_policy: ClientPolicy = ClientPolicy.Replace,
        max_passive_clients: int = 0,
        connect_request_timeout: float = 5.0,
        tls: bool = False,
        tls_cert: str | PathLike[str] | None = None,
        tls_key: str | PathLike[str] | None = None,
    ) -> None:
        """Initialize the state server.

        Args:
            state_class (type[T]): Generated root-state class.
            signals_workers (int, optional): Number of worker threads that
                invoke callbacks.
            error_handler (Callable[[CallbackError], None] | None, optional):
                Handler for failed callbacks. It receives a
                :class:`CallbackError` that names the state and the call, with
                the raised exception as its cause. Without one the errors are
                logged, with the traceback, to the ``egui_states`` logger.
            version (int | None, optional): Application version required from
                the client.
            heartbeat_timeout (float | None, optional): Seconds either side
                may hear nothing from the other before it treats the
                connection as lost. The server pings the client every quarter
                of it and sends a keep-alive message when it has nothing else
                to send, so this detects a peer that disappeared without
                closing the connection. Keep it above the time the largest
                transfer takes over the slowest expected network; it must be
                at least 1 second. ``None`` disables the heartbeat on both
                sides, for example while debugging with breakpoints.
            web_path (str | PathLike[str] | None, optional): Directory of a
                static web page, such as a built WASM client, that
                :meth:`start_web` serves on the server port. A relative path
                is resolved against the current directory now; the directory
                is read only by :meth:`start_web`. ``None`` leaves the root
                directory unset. Other mounts can start independently.
            allowed_origins (Sequence[str], optional): Origins of other web
                pages that may connect, as ``scheme://host[:port]`` patterns.
                Browsers let any page open a WebSocket to the server but state
                the page's origin, which the page cannot change. By default
                only pages served by the server itself (with
                :meth:`start_web` or through a proxy that sets
                ``X-Forwarded-Host``, such as ``trunk serve``) on an IP
                address or local network name may connect: a name without a
                dot (``localhost``, ``pc-a``) or ending in ``.local``,
                ``.home.arpa``, ``.internal``, or ``.localhost``. ``*``
                matches any scheme, any part of the host
                (``https://*.example.com``), or any port
                (``http://myserver.corp.example:*``, which allows the page
                opened by that name). Without a port, the scheme's default
                port is meant. An entry of just ``*`` allows every page,
                including local files; any site open in the browser can then
                connect, so set a token as well. Native clients send no origin
                and are not affected.
            transfer_profile (TransferProfile, optional): How file transfers
                share the connection with state synchronization; the client
                uses the server's profile. ``Responsive`` keeps at most 64 KiB
                of file data ahead of a state change, for slow links (VPN,
                mobile, under about 20 Mbit/s), but moves at most 64 KiB per
                round trip. ``Balanced`` keeps at most 256 KiB ahead and is
                close to full speed from 100 Mbit/s up. ``Throughput`` gives
                the fastest transfers, for a client on the same machine or
                when transfers matter more than the UI; a state change may
                wait behind up to 1 MiB of file data.
            client_policy (ClientPolicy, optional): What the server does with
                a client that asks for the active role while an active client
                is connected: ``Replace`` lets the new client take over,
                ``Reject`` keeps the connected client and refuses the new one
                as busy, ``Passive`` admits the new one as a passive client. A
                callback registered with :meth:`on_connect_request` decides
                instead.
            max_passive_clients (int, optional): How many passive clients the
                server admits besides the active one. Passive clients are
                read-only and share a dedicated runtime. Even on a fast link
                a viewer can skip intermediate changes during a burst. Once
                writes stop, a viewer that keeps reading catches up to the
                latest stored state. Changes to different states can arrive
                out of order. Only the active client participates in ``wait``.
                Delivery of take events to viewers is best effort.
                The default, ``0``, refuses every passive client as full.
            connect_request_timeout (float, optional): Seconds the callback
                registered with :meth:`on_connect_request` may take to decide
                on a client, counted from the client's handshake. A client
                still waiting when it passes is refused, which is logged as
                an error. The client learns this time and waits as long.
            tls (bool, optional): Whether clients connect with TLS, which
                encrypts the connection. The server then speaks only TLS on
                its port: ``wss://`` WebSockets, and ``https://`` for the web
                page and browser downloads. A plain HTTP request from a
                browser is redirected to ``https://``; other plain
                connections, such as a native client without TLS, are refused.
                Without ``tls_cert``, the server generates a self-signed
                certificate now. It exists only in memory, so every new
                server presents a new one; stopping and starting the same
                server keeps it. Native clients pin it by its fingerprint
                (see :meth:`tls_fingerprint`) or accept any certificate;
                browsers show a warning before the page loads.
            tls_cert (str | PathLike[str] | None, optional): PEM file with the
                certificate to present instead of a generated one, followed by
                any intermediate certificates. Requires ``tls`` and
                ``tls_key``. Clients that trust the certificate, or the
                authority that issued it, connect without a warning, provided
                they reach the server under a name or address it lists.
            tls_key (str | PathLike[str] | None, optional): PEM file with the
                unencrypted private key of ``tls_cert``.

        Raises:
            ValueError: If ``heartbeat_timeout`` is below 1 second,
                ``web_path`` cannot be made absolute (for example because it
                is empty), an allowed origin is malformed,
                ``transfer_profile`` is not a :class:`TransferProfile`,
                ``client_policy`` is not a :class:`ClientPolicy`, it is
                ``Passive`` while ``max_passive_clients`` is 0,
                ``connect_request_timeout`` is not positive, only one of
                ``tls_cert`` and ``tls_key`` is given or either without
                ``tls``, a TLS file holds no valid PEM certificate or
                unencrypted key, or the key does not belong to the
                certificate.
            OSError: If ``tls_cert`` or ``tls_key`` cannot be read, such as
                ``FileNotFoundError`` for a missing file.
        """
        self._server = StateServerCore(
            version,
            heartbeat_timeout,
            web_path,
            list(allowed_origins),
            # The native core takes the profile's and the policy's numbers.
            TransferProfile(transfer_profile).value,
            ClientPolicy(client_policy).value,
            max_passive_clients,
            connect_request_timeout,
            tls=tls,
            tls_cert=tls_cert,
            tls_key=tls_key,
        )
        self._signals_manager = SignalsManager(self._server, signals_workers, error_handler)
        self._states: T = state_class(self)

        _initialize(self._states, "root", self._server, self._signals_manager, self._states._get_obj_types())
        self._server.finalize()
        forward_logs(self._signals_manager)
        for event_id, event in (
            (_ON_CONNECT_ID, "on_connect"),
            (_ON_DISCONNECT_ID, "on_disconnect"),
            (_CLIENT_MESSAGE_ID, "on_client_message"),
            (_ON_CONNECT_REQUEST_ID, "on_connect_request"),
        ):
            self._signals_manager._name_state(event_id, "server event", event)
        self._on_connect: Callable[[ClientInfo], Any] | None = None
        self._on_disconnect: Callable[[ClientInfo], Any] | None = None
        self._on_client_message: Callable[[ClientInfo, str], Any] | None = None
        self._on_connect_request: Callable[[ConnectRequest], bool] | None = None
        # Serializes the callback setters: a field change and its dispatcher's
        # registration are one step, so two threads replacing a callback
        # cannot leave the last one set but unregistered.
        self._callbacks_lock = threading.Lock()

    @property
    def states(self) -> T:
        """The generated root state object.

        Returns:
            T: The generated root state object.
        """
        return self._states

    def update(self, duration: float | None = None) -> None:
        """Request an egui repaint on the connected client.

        Args:
            duration (float | None, optional): Repaint delay in seconds, or
                ``None`` for an immediate repaint.
        """
        self._server.update(duration)

    def start(
        self,
        port: int,
        ip_addr: tuple[int, int, int, int] | None = None,
        token: str | None = None,
    ) -> None:
        """Start the state server.

        Calling this method while the server is running with the same settings
        succeeds without effect; port 0 also matches the port it was assigned
        (see :meth:`address`). To change the address or token, call
        :meth:`stop` first.

        Args:
            port (int): TCP port on which the WebSocket server listens.
            ip_addr (tuple[int, int, int, int] | None, optional): IPv4 address
                to bind, or ``None`` to bind only the loopback address
                ``127.0.0.1``. Pass ``(0, 0, 0, 0)`` to accept clients from
                other machines.
            token (str | None, optional): Authentication token required from
                the client.

        Raises:
            RuntimeError: If the server is already running with a different
                address or token, or the socket cannot be bound.
        """
        self._server.start(port, ip_addr, token)
        self._signals_manager.start_manager()

    def stop(self) -> None:
        """Stop listening and disconnect all clients, active and passive.

        Wait for outstanding file writes and temporary file cleanup.
        """
        self._server.stop()

    def disconnect_client(self, client: ClientInfo | None = None) -> None:
        """Disconnect a client while leaving the server running.

        Args:
            client (ClientInfo | None, optional): The client to disconnect,
                active or passive, if it is still connected, or ``None`` for
                the active client. A client that has left already, also one
                from before a :meth:`stop` or of another server, is ignored.
        """
        self._server.disconnect_client(None if client is None else client._info.serial())

    def clients(self) -> list[ClientInfo]:
        """Return the connected clients.

        Returns:
            list[ClientInfo]: The active client first, while
            :meth:`is_connected` is ``True``, then the passive clients in the
            order they joined.
        """
        return [ClientInfo(info) for info in self._server.clients()]

    def is_running(self) -> bool:
        """Return whether the server is listening.

        Returns:
            bool: Whether the server is listening.
        """
        return self._server.is_running()

    def is_connected(self) -> bool:
        """Return whether the active client is connected.

        Passive clients do not count: with only passive clients this is
        ``False``, and a set waits for nobody.

        Returns:
            bool: Whether the active client is connected.
        """
        return self._server.is_connected()

    def address(self) -> tuple[tuple[int, int, int, int], int] | None:
        """Return the address the server listens on.

        After starting on port 0, this reports the port the system assigned.

        Returns:
            tuple[tuple[int, int, int, int], int] | None: IPv4 address and
            port, or ``None`` when the server is not running.
        """
        return self._server.address()

    def tls_fingerprint(self) -> str | None:
        """Return the fingerprint of the server's TLS certificate.

        The fingerprint is the SHA-256 hash of the certificate, generated or
        supplied, and is known as soon as the server is created. Pass it to
        native clients (``Tls::Fingerprint`` in Rust, for example as a
        command-line argument) so they connect to this server only, and
        compare it with the SHA-256 fingerprint a browser shows for the
        certificate before accepting it.

        Returns:
            str | None: 64 lowercase hexadecimal digits, or ``None`` when TLS
            is off.
        """
        return self._server.tls_fingerprint()

    def start_web(
        self,
        path: str | PathLike[str] | None = None,
        *,
        mount: str = "/",
        max_size: int | None = None,
    ) -> None:
        """Start or reload one static website on the state server port.

        The most specific active mount handles each HTTP GET or HEAD request.
        For example, ``/docs`` redirects to ``/docs/``, and ``/docs/gui/`` serves
        ``gui/index.html`` from that mount. A missing file returns 404.
        WebSocket upgrades and ``/egui-states/transfer/`` take precedence.
        Static files are public to anyone who can reach the server port.

        Each call reads the directory into memory, skipping names starting
        with a dot and following symlinks except cycles. Changes on disk take
        effect on the next successful start. A failed call leaves the previous
        site, directory and limit intact. New connections see the new version,
        so a browser fetching multiple files during a reload may see both.

        May be called before :meth:`start`. Active mounts survive server
        restarts until stopped with :meth:`stop_web`.

        Args:
            path (str | PathLike[str] | None, optional): Directory to serve,
                resolved against the current directory now. Omit to reuse the
                configured path, initially ``web_path`` for the root mount.
            mount (str, optional): Absolute URL path, such as ``/docs/``.
                The trailing slash is optional. Empty segments, ``.``, ``..``,
                backslashes, whitespace, control characters, percent escapes,
                queries and fragments are invalid. Defaults to ``/``.
            max_size (int | None, optional): Maximum total file contents in
                bytes. Omit to reuse this mount's limit, initially 128 MiB.

        Raises:
            RuntimeError: If no directory was supplied or configured.
            OSError: If a directory or file cannot be read.
            ValueError: If the mount is invalid or reserved, the path is not a
                directory, the directory lacks a top-level ``index.html``, or the
                depth or size limit is exceeded.
            OverflowError: If the limit is outside the unsigned 64-bit range.
        """
        self._server.start_web(path, mount=mount, max_size=max_size)

    def stop_web(self, *, mount: str = "/") -> None:
        """Stop serving one website, remembering its directory and limit.

        Waits for a start or reload in progress on the same mount. Active
        requests may finish. An inactive mount is a no-op. Other
        mounts and the connected client are unaffected.

        Args:
            mount (str, optional): URL path of the mount. Defaults to ``/``.

        Raises:
            ValueError: If the mount is invalid or reserved.
        """
        self._server.stop_web(mount=mount)

    def is_web_running(self, *, mount: str = "/") -> bool:
        """Return whether this exact mount is active.

        Args:
            mount (str, optional): URL path of the mount. Defaults to ``/``.

        Returns:
            bool: True after a successful start until the mount is stopped,
            even while the server itself is stopped. False for unknown mounts.

        Raises:
            ValueError: If the mount is invalid or reserved.
        """
        return self._server.is_web_running(mount=mount)

    def web_path(self, *, mount: str = "/") -> Path | None:
        """Return the configured directory of one website, even while stopped.

        Args:
            mount (str, optional): URL path of the mount. Defaults to ``/``.

        Returns:
            Path | None: Absolute directory, or ``None`` for an unknown mount.

        Raises:
            ValueError: If the mount is invalid or reserved.
        """
        path = self._server.web_path(mount=mount)
        return None if path is None else Path(path)

    def set_error_handler(self, error_handler: Callable[[CallbackError], None] | None) -> None:
        """Set the handler for failed callbacks.

        The handler receives a :class:`CallbackError` that names the state and
        the call, with the raised exception as its cause. The default handler
        logs it with the cause's traceback to the ``egui_states`` logger,
        where the server's other diagnostics go. A handler that raises does
        not stop the worker: its exception is logged as an error instead.

        Args:
            error_handler (Callable[[CallbackError], None] | None): Handler to
                install, or ``None`` to restore the default.
        """
        self._signals_manager.set_error_handler(error_handler)

    def on_connect[F: Callable[[ClientInfo], Any] | None](self, func: F) -> F:
        """Replace the callback invoked when a client connects.

        The server queues this callback after queuing the active client's
        initial synchronization or as soon as it admits a passive client.
        A viewer's initial synchronization can start or even finish before
        a worker runs the callback. A viewer can miss an uncached take sent
        here if it has yet to synchronize that take state. Use stored state
        for information every new viewer needs.

        Connect and disconnect callbacks run one at a time in the order
        clients came and went. A client's :meth:`on_disconnect` callback
        starts only after its connect callback returns.

        One stream serves every client, so a callback that takes long holds
        up the connect and disconnect callbacks of all other clients: a slow
        connect callback of a passive client delays the disconnect callback
        of the active client, which is where an application stops work when
        the operator leaves. Keep these callbacks short, and hand long work
        to another thread.

        Events still queued when a callback is replaced go to ``func``;
        ``None`` drops them.

        Args:
            func (Callable[[ClientInfo], Any] | None): Callback receiving the
                client, or ``None`` to unregister the current callback.

        Returns:
            Callable[[ClientInfo], Any] | None: ``func``, so the method also
                works as a decorator.
        """
        with self._callbacks_lock:
            previous, self._on_connect = self._on_connect, func
            self._set_dispatcher(_ON_CONNECT_ID, previous, func, self._dispatch_connect)
        return func

    def on_disconnect[F: Callable[[ClientInfo], Any] | None](self, func: F) -> F:
        """Replace the callback invoked when a client disconnects.

        It runs for the active client and for passive ones, after the
        client's :meth:`on_connect` callback has returned and after every
        connect and disconnect callback of other clients queued before it,
        one at a time: a slow callback of any client delays it. Keep these
        callbacks short, and hand long work to another thread.

        Events still queued when a callback is replaced go to ``func``;
        ``None`` drops them.

        Args:
            func (Callable[[ClientInfo], Any] | None): Callback receiving the
                client, or ``None`` to unregister the current callback.

        Returns:
            Callable[[ClientInfo], Any] | None: ``func``, so the method also
                works as a decorator.
        """
        with self._callbacks_lock:
            previous, self._on_disconnect = self._on_disconnect, func
            self._set_dispatcher(_ON_DISCONNECT_ID, previous, func, self._dispatch_disconnect)
        return func

    def _set_dispatcher(
        self,
        event_id: int,
        previous: Callable[..., Any] | None,
        func: Callable[..., Any] | None,
        dispatcher: Callable[..., None],
    ) -> None:
        """Register ``dispatcher`` for a client event while a callback is set.

        The dispatcher stays registered while one callback replaces another:
        unregistering it would drop the events queued for it, and the new
        callback receives them.

        Args:
            event_id (int): Native id of the server event.
            previous (Callable[..., Any] | None): The callback replaced.
            func (Callable[..., Any] | None): The application's callback.
            dispatcher (Callable[..., None]): Calls the current callback with
                the client.
        """
        if func is None:
            self._signals_manager.clear_callbacks(event_id)
        elif previous is None:
            self._signals_manager.add_callback(event_id, dispatcher)

    def _dispatch_client_event(self, event_id: int, func: Callable[..., Any] | None, *args: Any) -> None:
        """Call ``func`` with the client of the event being delivered.

        Args:
            event_id (int): Native id of the server event.
            func (Callable[..., Any] | None): The application's callback.
            *args (Any): Arguments that follow the client.
        """
        info = self._server.client_event(event_id)
        if func is not None and info is not None:
            self._signals_manager._invoke(event_id, func, ClientInfo(info), *args)

    def _dispatch_connect(self) -> None:
        """Call the connect callback with the client that connected."""
        self._dispatch_client_event(_ON_CONNECT_ID, self._on_connect)

    def _dispatch_disconnect(self) -> None:
        """Call the disconnect callback with the client that disconnected."""
        self._dispatch_client_event(_ON_DISCONNECT_ID, self._on_disconnect)

    def _dispatch_client_message(self, message: str) -> None:
        """Call the client-message callback with the sender and the text.

        Args:
            message (str): The text the client reported.
        """
        self._dispatch_client_event(_CLIENT_MESSAGE_ID, self._on_client_message, message)

    def on_connect_request[F: Callable[[ConnectRequest], bool] | None](self, func: F) -> F:
        """Replace the callback that decides whether a client may connect.

        The server asks it for every client that passed the handshake,
        passive ones included and whether or not other clients are
        connected, instead of applying ``client_policy``;
        :attr:`ConnectRequest.role` is the role the client asks for.
        Returning ``True`` lets the client in, in that role: as the active
        client, replacing the active one, or as a passive client while
        ``max_passive_clients`` allows, otherwise it is refused as full.
        ``False`` refuses it, and the client learns that it was refused. A
        callback that raises refuses the client and reports the exception to
        the error handler.

        The callback runs on a callback worker and may block, for example to
        ask the user of the active client; it then occupies that worker, so
        keep ``signals_workers`` at two or more for the user's answer to
        arrive. Requests are decided one at a time; meanwhile the client waits
        and the connected clients are unaffected. A request not answered within
        ``connect_request_timeout`` is refused, which is logged as an error,
        and its answer ignored; check :meth:`ConnectRequest.is_pending` to
        stop waiting early. While the callback blocks, the requests behind it
        wait and may run out of time without being asked about.

        Args:
            func (Callable[[ConnectRequest], bool] | None): Callback receiving
                the request and returning whether to accept the client, or
                ``None`` to unregister it and return the decision to
                ``client_policy``.

        Returns:
            Callable[[ConnectRequest], bool] | None: ``func``, so the
                method also works as a decorator.
        """
        # The dispatcher stays registered while a callback is swapped: without
        # it, a client connecting in between would be decided by the policy.
        with self._callbacks_lock:
            # Keep the old callback alive until the lock is released. Its
            # finalizer may unregister another callback on this server.
            previous, self._on_connect_request = self._on_connect_request, func
            self._set_dispatcher(_ON_CONNECT_REQUEST_ID, previous, func, self._decide_connect_request)
        return func

    def _decide_connect_request(self) -> None:
        """Ask the connect-request callback about the pending request."""
        request = self._server.connect_request()
        func = self._on_connect_request
        # A request that ended while it waited for this worker, because its
        # client left or its time ran out, is not asked about.
        if request is None or not request.is_pending():
            return
        accept = False
        failure = None
        try:
            if func is not None:
                argument = ConnectRequest(request)
                try:
                    accept = bool(func(argument))
                except BaseException as e:
                    failure = self._signals_manager._callback_error(_ON_CONNECT_REQUEST_ID, func, (argument,), e)
        finally:
            # A callback that raises refuses the client at once; the error
            # handler, which may take its time, runs after that.
            request.answer(accept)
        if failure is not None:
            self._signals_manager._report(failure)

    def on_client_message[F: Callable[[ClientInfo, str], Any] | None](self, func: F) -> F:
        """Replace the callback for diagnostic messages from clients.

        A client reports its own errors this way, such as a value it could not
        send. Without a callback, the server logs each message as a warning
        that names the client's address and role, cut to 300 characters.
        At most 16 reports of one passive client, and 256 KiB of them, wait
        for the callback or the log, and at most 64 reports, and 1 MiB, of
        all passive clients together, including ones that left; later ones
        are dropped and counted. The active client's reports are not bounded.
        Reports still queued when a callback is replaced go to ``func``;
        ``None`` logs the later ones and drops the queued ones.

        Args:
            func (Callable[[ClientInfo, str], Any] | None): Callback receiving
                the client and the diagnostic message, or ``None`` to
                unregister the current callback.

        Returns:
            Callable[[ClientInfo, str], Any] | None: ``func``, so the method
                also works as a decorator.
        """
        with self._callbacks_lock:
            previous, self._on_client_message = self._on_client_message, func
            self._set_dispatcher(_CLIENT_MESSAGE_ID, previous, func, self._dispatch_client_message)
        return func
