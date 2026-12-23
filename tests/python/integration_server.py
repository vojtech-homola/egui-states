# ruff: noqa: PLC0415
"""Python server implementation for the shared native-client scenarios."""

import threading
import time

import numpy as np
from egui_states_test_bindings import StatesServer  # ty: ignore[import-not-found]
from tests.preparation import run
from tests.python_test_helpers.network import free_port
from tests.python_test_helpers.waiting import wait_until


def edit_headers(states, number):
    """Commands 35 and 36: typed Data headers."""
    from egui_states_test_bindings.structs import HeaderMeta  # ty: ignore[import-not-found]

    h = states.headers
    if number == 35:  # noqa: PLR2004
        h.series.set(np.array([1.0, 2.0], dtype=np.float32), header=HeaderMeta(1.5, "series", [3]))
        h.series.add(np.array([3.0], dtype=np.float32))
        h.keyed[1].set(np.array([7], dtype=np.uint16), header=HeaderMeta(1.0, "first", [1]))
        h.keyed[2].set(np.array([8], dtype=np.uint16), header=HeaderMeta(2.0, "keyed", [1]))
        h.keyed[2].set_header(HeaderMeta(3.0, "renamed", []))
        h.take.set(np.array([5], dtype=np.uint8), cache=True, header=HeaderMeta(0.5, "take", [1]))
        h.keyed_take[4].set(np.array([6], dtype=np.uint8), header=HeaderMeta(0.25, "keyed take", []))
        h.transient.set(np.array([9], dtype=np.uint8), header=HeaderMeta(9.0, "transient", [1]))
        return
    h.series.clear()
    h.series.set_header(HeaderMeta(4.0, "cleared", [0]))
    h.keyed.remove_index(1)
    h.transient.reset()
    assert h.series.get_header() == HeaderMeta(4.0, "cleared", [0])
    assert h.keyed[2].get_header() == HeaderMeta(3.0, "renamed", [])
    assert h.transient.get_with_header() is None


def transfers(states, number, finished):
    """Commands 40 to 43: file transfers to the client."""
    import os
    import tempfile

    from egui_states import TransferError, TransferErrorKind, TransferStatus
    from egui_states_test_bindings.structs import TransferInfo  # ty: ignore[import-not-found]

    t = states.transfers
    if number == 40:  # noqa: PLR2004
        plain = t.files.send_bytes(b"hello", "hello.txt")
        typed = t.results.send_bytes(b"meta", "m.bin", meta=TransferInfo(42, "label"))
        plain.wait(10)
        typed.wait(10)
        assert typed.meta() == TransferInfo(42, "label")
    elif number == 41:  # noqa: PLR2004
        sent = t.files.send_bytes(b"x", "x.bin")
        try:
            t.files.send_bytes(b"y", "y.bin")
            raise AssertionError("a second send was not refused")
        except TransferError as error:
            assert error.kind is TransferErrorKind.Busy
        try:
            sent.wait(10)
            raise AssertionError("the offer was not rejected")
        except TransferError as error:
            assert error.kind is TransferErrorKind.Rejected
            assert str(error) == "rejected: nope", str(error)
    elif number == 42:  # noqa: PLR2004
        root = tempfile.mkdtemp()
        os.makedirs(os.path.join(root, "run", "sub"))
        files = {"run/a.txt": b"alpha", "run/sub/b.txt": b"beta", "run/empty": b""}
        for name, data in files.items():
            with open(os.path.join(root, *name.split("/")), "wb") as f:
                f.write(data)
        paths = [os.path.join(root, *name.split("/")) for name in files]
        t.files.send_files(paths, "run", root=root).wait(10)
    else:
        wait_until(lambda: len(finished) == 3)  # noqa: PLR2004
        reported = [(handle.name(), handle.status()) for handle in finished]
        assert reported == [
            ("hello.txt", TransferStatus.Done),
            ("x.bin", TransferStatus.Failed),
            ("run", TransferStatus.Done),
        ], reported


def all_commands():
    """Every variant shape of the enum with data, in the order the client sends them."""
    from egui_states_test_bindings.enums import TestCommand, TestEnum, TestStatus  # ty: ignore[import-not-found]
    from egui_states_test_bindings.structs import TestStruct2  # ty: ignore[import-not-found]

    return [
        TestCommand.Stop(),
        TestCommand.MoveTo(1.5, -2.5),
        TestCommand.SetGain(0.25),
        TestCommand.Pair(-3, "pair"),
        TestCommand.Choose(TestEnum.C),
        TestCommand.Load("a.tif", TestStruct2(True, 7, "seven")),
        TestCommand.Report(TestStatus.Busy(0.5)),
        TestCommand.None_(),
        TestCommand.Keyword(255),
    ]


def set_data_enums(states):
    """Command 38: enums with data in every state kind, header and download."""
    from egui_states_test_bindings.enums import TestCommand, TestEnum, TestStatus  # ty: ignore[import-not-found]
    from egui_states_test_bindings.structs import TestJob  # ty: ignore[import-not-found]

    e = states.data_enums
    e.command.set(TestCommand.Pair(-1, "server"))
    e.fixed.set(TestCommand.Report(TestStatus.Failed("fixed")))
    e.job.set(TestJob("server", TestStatus.Idle()))
    e.optional.set(None)
    e.list.set(all_commands())
    e.table.set({1: TestStatus.Busy(0.75)})
    e.data.set(np.array([1, 2], dtype=np.uint8), header=TestCommand.Load("data.bin", None))
    e.data_multi[3].set(np.array([4], dtype=np.uint8), header=TestCommand.Choose(TestEnum.B))
    e.image.set(np.array([[1], [2]], dtype=np.uint8), header=TestCommand.MoveTo(0.5, 1.5))
    e.images[2].set(np.array([[3]], dtype=np.uint8), header=TestCommand.None_())
    e.take.set(TestCommand.Keyword(9))
    e.data_take.set(np.array([5], dtype=np.uint8), header=TestCommand.Stop())
    e.data_multi_take[6].set(np.array([6], dtype=np.uint8), header=TestCommand.SetGain(6.0))
    meta = TestCommand.Report(TestStatus.Busy(1.0))
    sent = e.download.send_bytes(b"enum", "enum.bin", meta=meta)
    sent.wait(10)
    assert sent.meta() == meta


def check_data_enums(states, commands, uploads):
    """Command 39: the values, the queued commands in order, and the upload metadata."""
    from egui_states_test_bindings.enums import TestCommand, TestStatus  # ty: ignore[import-not-found]

    e = states.data_enums
    assert e.command.get() == TestCommand.Load("client", None)
    assert e.optional.get() == TestStatus.Busy(0.125)
    wait_until(lambda: len(commands) == len(all_commands()) and len(uploads) == 1)
    assert commands == all_commands()
    assert commands[0] == TestCommand.Stop()
    assert uploads == [TestCommand.Pair(2, "up")]


def check_uploads(uploaded):
    """Command 44: the uploads the client sent arrived with their metadata.

    They are the first upload and the one the receiver accepted before it
    raised.
    """
    from egui_states import TransferStatus
    from egui_states_test_bindings.structs import TransferInfo  # ty: ignore[import-not-found]

    wait_until(lambda: len(uploaded) >= 2)
    assert len(uploaded) == 2, uploaded
    named = {handle.name(): handle for handle in uploaded}
    handle = named["u.bin"]
    assert handle.status() is TransferStatus.Done
    assert handle.meta() == TransferInfo(7, "up")
    assert handle.take_data() == b"upload"
    handle = named["late.bin"]
    assert handle.status() is TransferStatus.Done
    assert handle.meta() == TransferInfo(14, "accept-then-fail")
    assert handle.take_data() == b"late"


def set_wire_values(states):
    """Command 30: non-default values of every shape for the client to check."""
    from egui_states_test_bindings.enums import TestEnum, TestEnum2  # ty: ignore[import-not-found]
    from egui_states_test_bindings.structs import TestStruct, TestStruct2  # ty: ignore[import-not-found]

    v, c, st, w = states.values, states.custom_values, states.statics, states.wire_types
    v.bool_value.set(True)
    v.count.set(-123_456)
    v.ratio.set(0.375)
    v.queued_progress.set(0.625)
    v.title.set("ünïcødé 🦀")
    v.optional_value.set(-5)
    v.fixed_numbers.set([1, 65535, 0])
    v.test_enum.set(TestEnum.C)
    v.nested.secondary_choice.set(TestEnum2.X)
    v.nested.selected_enum.set(TestEnum.B)
    c.point.set(TestStruct(-1.5, 2.25, "point"))
    c.optional_struct.set(TestStruct2(True, 7, "seven"))
    st.status_text.set("ready")
    st.summary.set(TestStruct2(False, 65535, "max"))
    st.pair.set([0.5, -0.25])
    st.nested.label.set("label")
    st.nested.enum_hint.set(TestEnum.C)
    w.small_unsigned.set(255)
    w.small_signed.set(-128)
    w.short.set(-32768)
    w.wide.set(2**64 - 1)
    w.single.set(-0.125)
    w.tuple.set((-7, "tuple", True))
    w.list.set([TestStruct2(True, 1, "a"), TestStruct2(False, 2, "b")])
    w.table.set({"pi": 3.5, "neg": -0.5})
    w.keyed_enum.set({TestEnum.A: 1, TestEnum.C: 3})
    w.optional_enum.set(TestEnum2.Z)
    w.bytes.set([0, 127, 255])


def check_client_values(states, signals):
    """Command 31: the values and signals the client sent after command 30."""
    from egui_states_test_bindings.enums import TestEnum, TestEnum2  # ty: ignore[import-not-found]
    from egui_states_test_bindings.structs import TestStruct  # ty: ignore[import-not-found]

    v, c, w = states.values, states.custom_values, states.wire_types
    expected = [
        ("v.bool_value", v.bool_value, False),
        ("v.count", v.count, 654_321),
        ("v.ratio", v.ratio, -0.75),
        ("v.queued_progress", v.queued_progress, 0.125),
        ("v.title", v.title, "client ✓"),
        ("v.optional_value", v.optional_value, None),
        ("v.fixed_numbers", v.fixed_numbers, [9, 8, 7]),
        ("v.test_enum", v.test_enum, TestEnum.A),
        ("v.nested.secondary_choice", v.nested.secondary_choice, TestEnum2.Y),
        ("v.nested.selected_enum", v.nested.selected_enum, None),
        ("c.point", c.point, TestStruct(0.5, -0.5, "client")),
        ("c.optional_struct", c.optional_struct, None),
        ("w.small_unsigned", w.small_unsigned, 1),
        ("w.small_signed", w.small_signed, 127),
        ("w.short", w.short, 32767),
        ("w.wide", w.wide, 0),
        ("w.single", w.single, 0.5),
        ("w.tuple", w.tuple, (0, "", False)),
        ("w.list", w.list, []),
        ("w.table", w.table, {}),
        ("w.keyed_enum", w.keyed_enum, {TestEnum.B: 2}),
        ("w.optional_enum", w.optional_enum, None),
    ]
    for name, handle, value in expected:
        actual = handle.get()
        assert actual == value, f"{name}: received {actual!r}, expected {value!r}"
    # Signals run on other workers; give them time to arrive.
    wait_until(lambda: sorted(signals) == ["empty", "enum:C", "number:-2.5", "pair:1.5:B"])


def edit_collections(states):
    """Command 32: server edits of both collections."""
    items = states.value_vec.items
    items.set([5, 6, 7])
    items.set_item(1, 60)
    items.add_item(8)
    items.remove_item(0)
    items.insert_item(1, 61)
    items.insert_item(0, 59)
    mapping = states.value_map.items
    mapping.set({1: 10, 2: 20})
    mapping.set_item(3, 30)
    mapping.set_item(1, 11)
    mapping.remove_item(2)


def edit_numeric(states):
    """Command 33: numeric edits and the limits of every element type."""
    d = states.data
    d.bytes.set(np.array([1, 2, 3, 4, 5], dtype=np.uint8))
    d.bytes.add(np.array([6], dtype=np.uint8))
    d.bytes.replace(np.array([20, 30], dtype=np.uint8), 1)
    d.bytes.remove(0, 1)
    d.samples.set(np.array([-1.5, 0.25], dtype=np.float32))
    d.nested.buffer.set(np.array([1, 2, 3], dtype=np.uint16))
    d.nested.buffer.clear()
    for name, info in [
        ("u8", np.iinfo(np.uint8)),
        ("i8", np.iinfo(np.int8)),
        ("u16", np.iinfo(np.uint16)),
        ("i16", np.iinfo(np.int16)),
        ("u32", np.iinfo(np.uint32)),
        ("i32", np.iinfo(np.int32)),
        ("u64", np.iinfo(np.uint64)),
        ("i64", np.iinfo(np.int64)),
        ("f32", np.finfo(np.float32)),
        ("f64", np.finfo(np.float64)),
    ]:
        limits = np.array([info.min, 0, info.max], dtype=info.dtype)
        getattr(states.numeric, f"{name}_data").set(limits)
    m = states.multi_data
    m.bytes[1].set(np.array([1, 2], dtype=np.uint8))
    m.bytes[1].add(np.array([3], dtype=np.uint8))
    m.bytes[2].set(np.array([9], dtype=np.uint8))
    m.bytes.remove_index(2)
    m.samples[7].set(np.array([0.5], dtype=np.float32))
    m.nested.buffer[3].set(np.array([4, 5], dtype=np.uint16))
    m.nested.buffer[3].replace(np.array([6], dtype=np.uint16), 1)


def edit_image_headers(states):
    """Command 37: typed image headers.

    The header alone waits for the split update before it, so the phase
    follows everything.
    """
    from egui_states_test_bindings.structs import HeaderMeta  # ty: ignore[import-not-found]

    image = states.image.framed
    image.set(np.array([[1], [2]], dtype=np.uint8), header=HeaderMeta(1.0, "frame 1", [2]))
    image.update(np.array([[3]], dtype=np.uint8), (0, 0))
    image.update(np.array([[4], [5]], dtype=np.uint8), (0, 0), max_lines=1, header=HeaderMeta(2.0, "frame 2", [2]))
    image.set_header(HeaderMeta(3.0, "frame 3", [2]))
    assert image.get_header() == HeaderMeta(3.0, "frame 3", [2])
    keys = states.image.framed_keys
    keys[4].set(np.array([[1]], dtype=np.uint8), header=HeaderMeta(4.0, "key 4", []))
    keys[5].set_all((1, 1), 5, header=HeaderMeta(5.0, "key 5", []))
    keys[5].set_header(HeaderMeta(5.5, "key 5 renamed", []))


def edit_images(states):
    """Command 34: a full image, partial updates, and sparse images.

    The first set returns once the client acknowledged it. The keys of the
    sparse images do not wait for each other, so the split update of key 7
    waits for its last part: the remove of key 2 follows it. The sparse images
    use the low-priority lane, so the phase can reach the client before the
    remove.
    """
    image = states.image.image
    image.set(np.arange(18, dtype=np.uint8).reshape(2, 3, 3), wait=True)
    image.update(np.array([[[200, 201, 202], [210, 211, 212]]], dtype=np.uint8), origin=(1, 1), force=True)
    images = states.image.images
    images[2].set(np.array([[9]], dtype=np.uint8))
    images[7].set_all((2, 2), (1, 2, 3))
    images[7].update(np.full((2, 2, 3), (4, 5, 6), dtype=np.uint8), (0, 0), max_lines=1, wait=True)
    images.remove_index(2)


def configure(states):  # noqa: PLR0915
    """Configure the test protocol; callback results are visible to the probe."""
    st = states.integration
    from egui_states_test_bindings.structs import WirePacket, TestStruct2  # ty: ignore[import-not-found]
    from egui_states_test_bindings.enums import TestEnum2  # ty: ignore[import-not-found]

    signals = []
    finished = []
    uploaded = []
    states.transfers.files.connect(finished.append)

    def receive_input(offer):
        # The uploads scenario checks how the client sees a receiver that fails,
        # or that answers and then fails.
        label = offer.meta().label
        if label == "fail":
            raise ValueError(f"the test receiver refuses run {offer.meta().run}")
        if label == "accept-then-fail":
            offer.accept_memory(1024)
            raise ValueError("the test receiver fails after the accept")
        if label == "reject-then-fail":
            offer.reject("refused first")
            raise ValueError("the test receiver fails after the rejection")
        if label == "unanswered":
            return
        if label == "surrogate":
            # A lone surrogate, as in a file name decoded with `surrogateescape`.
            raise ValueError("\ud800")
        if label == "long":
            raise ValueError("x" * 10_000)
        offer.accept_memory(1024)

    states.transfers.inputs.on_offer(receive_input)
    states.transfers.inputs.connect(uploaded.append)
    enum_commands = []
    enum_uploads = []
    states.data_enums.commands.connect(enum_commands.append)

    def accept_enum_upload(offer):
        enum_uploads.append(offer.meta())
        offer.accept_memory(1024)

    states.data_enums.upload.on_offer(accept_enum_upload)
    states.signals.empty_signal.connect(lambda: signals.append("empty"))
    states.signals.number_signal.connect(lambda value: signals.append(f"number:{value}"))
    states.signals.enum_signal.connect(lambda value: signals.append(f"enum:{value.name}"))
    states.wire_types.pair_signal.connect(lambda pair: signals.append(f"pair:{pair[0]}:{pair[1].name}"))

    st.wire.set(
        WirePacket(
            -(2**63),
            2**64 - 1,
            "žluťoučký 🦀",
            -(2**31),
            [0, 32768, 65535],
            TestStruct2(True, 65535, "中"),
            TestEnum2.Z,
        )
    )
    st.wire.connect(st.wire_echo.set)
    st.value.set(7)
    st.items.set([1, 2])
    st.cached.set(np.array([8, 9], dtype=np.uint8), cache=True)
    st.cached_multi[91].set(np.array([500, 600], dtype=np.uint16), cache=True)
    st.value.connect(st.callback_value.set)
    gate = configure_requests(st)
    queries = configure_queries(st)

    def command(number):  # noqa: PLR0915
        if number == 1:
            st.value.set(21)
        elif number == 2:
            st.items.add_item(st.value.get())
            st.map.set_item(9, 900)
        elif number == 3:
            states.data_take.take_samples.set(np.array([-1.25, 0, 2.5], dtype=np.float32))
            states.data_multi_take.samples[513].set(np.array([9.5, -2.25], dtype=np.float32))
            states.data_multi_take.nested.buffer[24].set(np.array([0, 65535], dtype=np.uint16))
            st.take.set("payload")
            st.empty.set()
            st.data.set(np.array([0, 1, 255], dtype=np.uint8))
            st.multi[7].set(np.array([100, 200], dtype=np.uint16))
            st.multi[42].set(np.array([], dtype=np.uint16))
        elif number == 4:
            st.take.set("")
            st.data.set(np.array([], dtype=np.uint8))
        elif number in {10, 11, 12, 13}:

            def send(second):
                if number == 10:
                    st.take.set("" if second else "first", blocking=True)
                elif number == 11:
                    st.empty.set(blocking=True)
                elif number == 12:
                    st.data.set(np.array([] if second else [1, 2], dtype=np.uint8), blocking=True)
                else:
                    st.multi[73].set(np.array([] if second else [100, 200], dtype=np.uint16), blocking=True)

            send(False)
            st.phase.set(1)
            send(True)
            st.phase.set(2)
        elif number == 20:
            st.cached.set(np.array([31, 32], dtype=np.uint8), cache=True)
            st.cached_multi.remove_index(91)
            st.cached_multi[513].set(np.array([17], dtype=np.uint16), cache=True)
            st.phase.set(20)
        elif number == 21:
            st.cached.set(np.array([41], dtype=np.uint8), cache=False)
            st.cached_multi.reset()
            st.phase.set(21)
        elif number == 22:
            st.multi[7].set(np.array([7], dtype=np.uint16))
            st.multi[900].set(np.array([9], dtype=np.uint16))
            st.multi.remove_index(7)
            st.phase.set(22)
        elif number == 23:
            st.multi.reset()
            st.phase.set(23)
        elif number in (24, 25):  # noqa: PLR6201
            st.multi[7].set(np.array([7], dtype=np.uint16), blocking=True)
            if number == 24:
                st.multi.remove_index(7)
            else:
                st.multi.reset()
            st.phase.set(24)
            st.multi[513].set(np.array([9], dtype=np.uint16), blocking=True)
            st.phase.set(25)
        elif number == 30:
            set_wire_values(states)
            st.phase.set(30)
        elif number == 31:
            try:
                check_client_values(states, signals)
            finally:
                st.phase.set(31)
        elif number in {32, 33, 34}:
            {32: edit_collections, 33: edit_numeric, 34: edit_images}[number](states)
            st.phase.set(number)
        elif number in {35, 36}:
            edit_headers(states, number)
            st.phase.set(number)
        elif number == 37:  # noqa: PLR2004
            edit_image_headers(states)
            st.phase.set(37)
        elif number == 38:  # noqa: PLR2004
            set_data_enums(states)
            st.phase.set(38)
        elif number == 39:  # noqa: PLR2004
            try:
                check_data_enums(states, enum_commands, enum_uploads)
            finally:
                st.phase.set(39)
        elif number in {40, 41, 42, 43}:
            transfers(states, number, finished)
            st.phase.set(number)
        elif number == 44:
            check_uploads(uploaded)
            st.phase.set(44)
        elif number in {50, 51}:
            if number == 50:
                gate.clear()
            else:
                gate.set()
            st.phase.set(number)
        elif 60 <= number <= 67:  # noqa: PLR2004
            queries(number)
            st.phase.set(number)
        elif number in {98, 99}:
            st.phase.set(number)
        else:
            raise AssertionError(f"unknown command: {number}")

    st.command.connect(command)


def configure_requests(st):
    """Set the request handlers; the returned gate holds the slow request.

    Args:
        st (Any): The integration states.

    Returns:
        threading.Event: The gate the slow handler waits for; commands 50
            and 51 close and open it.
    """
    from egui_states import RequestRejected

    gate = threading.Event()
    gate.set()

    def reject(reason):
        raise RequestRejected(reason)

    def fail(number):
        # A lone surrogate, as in a file name decoded with `surrogateescape`,
        # still reaches the client, with a replacement character.
        raise ValueError(f"bad {number} \udcff")

    def slow(number):
        st.request_started.set(number)
        gate.wait(10)
        return number

    st.echo.on_request(lambda text: f"echo {text}")
    st.ping.on_request(lambda: None)
    st.reject.on_request(reject)
    st.fail.on_request(fail)
    st.slow.on_request(slow)
    st.ordered.on_request(st.request_value.set)
    st.unsendable.on_request(lambda number: number if number == 0 else "x" * (2 << 20))
    return gate


def configure_queries(st):
    """Return the handler of commands 60 to 67, which put questions to the client.

    Args:
        st (Any): The integration states.

    Returns:
        Callable[[int], None]: Runs one command; long questions run on a
            thread of their own and write their result to ``query_result``.
    """
    from egui_states import QueryError

    def result_of(question, timeout=None):
        try:
            return st.question.ask(question, timeout)
        except QueryError as error:
            return error.kind.name
        except TimeoutError:
            return "Timeout"

    def ask_later(question, timeout=None):
        def ask():
            st.query_result.set(result_of(question, timeout))

        threading.Thread(target=ask, daemon=True).start()

    def wait_idle():
        deadline = time.monotonic() + 10
        while st.question.is_busy() and time.monotonic() < deadline:
            time.sleep(0.005)
        st.query_result.set("busy" if st.question.is_busy() else "not busy")

    def queries(number):  # noqa: PLR0912
        if number == 60:  # noqa: PLR2004
            st.query_marker.set(7)
            ask_later("q1")
        elif number == 61:  # noqa: PLR2004
            for notice in ("n1", "n2", "n3"):
                assert st.question.send(notice)
            threading.Thread(target=wait_idle, daemon=True).start()
        elif number == 62:  # noqa: PLR2004
            ask_later("timed", 0.5)
        elif number == 63:  # noqa: PLR2004
            ask_later("to cancel")
        elif number == 64:  # noqa: PLR2004
            st.question.cancel()
        elif number == 65:  # noqa: PLR2004
            sent = [st.confirm.send(), st.confirm.send()]
            st.query_result.set(f"[{str(sent[0]).lower()}, {str(sent[1]).lower()}]")
        elif number == 66:  # noqa: PLR2004
            ask_later("to disconnect")
        else:
            # Holds this worker while it waits; the answer needs none.
            st.query_result.set(result_of("in callback"))

    return queries


def run_scenario(probe, scenario):
    """Run the server and its potentially blocking callbacks in a disposable process."""
    from egui_states import ClientPolicy
    from tests.python_test_helpers.logs import server_logs

    errors, warnings = [], []
    with server_logs(errors, warnings):
        _run_scenario(probe, scenario, errors, warnings, ClientPolicy)


def _run_scenario(probe, scenario, errors, warnings, client_policy):
    policy, max_passive = {
        "busy-client": (client_policy.Reject, 0),
        "passive-clients": (client_policy.Replace, 2),
        "passive-policy": (client_policy.Passive, 1),
    }.get(scenario, (client_policy.Replace, 0))
    server = StatesServer(
        error_handler=errors.append,
        version=StatesServer.VERSION_HASH,
        client_policy=policy,
        max_passive_clients=max_passive,
    )
    configure(server.states)
    if scenario == "connect-request":
        asked = []

        def decide(request):
            # Refuses the first client and accepts every later one.
            from egui_states import Role

            assert request.is_pending()
            assert request.role is Role.Active
            assert not request.description
            asked.append(request.address)
            return len(asked) > 1

        server.on_connect_request(decide)
    port = free_port()
    try:
        server.start(port, (127, 0, 0, 1))
        run([probe, port, scenario], timeout=30)

    finally:
        server.stop()
        if scenario == "requests":
            # The failing handler reports its error once; a rejection does not.
            failed = [error for error in errors if getattr(error, "state", None) == "root.integration.fail"]
            assert len(failed) == 1, f"Expected one request error: {errors!r}"
            assert "ValueError: bad 3" in str(failed[0]), failed
            # Each answer that could not be sent is reported as well.
            unsendable = [error for error in errors if getattr(error, "state", None) == "root.integration.unsendable"]
            assert len(unsendable) == 2, f"Expected two unsendable answers: {errors!r}"
            errors = [error for error in errors if error not in failed and error not in unsendable]
        if scenario == "uploads":
            # Each receiver that raises is reported once, also after it answered.
            refused = [error for error in errors if getattr(error, "state", None) == "root.transfers.inputs"]
            assert len(refused) == 5, f"Expected five receiver errors: {errors!r}"
            assert any("ValueError: the test receiver refuses run 13" in str(error) for error in refused), refused
            errors = [error for error in errors if error not in refused]
        assert not errors, f"Unexpected callback errors: {errors!r}"
    expected = {"rejected-client": "wrong version", "busy-client": "another client is connected"}.get(scenario)
    if expected is not None:
        wait_until(lambda: any(expected in warning for warning in warnings))
