"""Interrupt a ``Query.ask`` blocked on the main thread, outside pytest.

The worker starts a Python server and ``client-probe hold-query``, which
shows the question and never answers it. Another thread interrupts the main
thread once the question is shown; ``ask()`` must raise ``KeyboardInterrupt``
within about a second and withdraw the question, which frees the turn.
"""

import _thread  # noqa: PLC2701
import os
from pathlib import Path
import subprocess
import sys
import threading
import time

# Append the project for importing test helpers while keeping the staged package
# first on PYTHONPATH. The script directory itself is tests/, not the repo root.
sys.path.append(str(Path(__file__).resolve().parents[1]))
from egui_states_test_bindings import StatesServer  # ty: ignore[import-not-found]
import egui_states._core as core  # noqa: PLC2701
from tests.python_test_helpers.network import free_port

#: Exit code of a worker whose probe never showed the question.
NOT_SHOWN = 3


def main(probe: str) -> None:
    """Run the interrupt check against the probe at ``probe``.

    Args:
        probe (str): Path of the ``client-probe`` executable.
    """
    assert "runtime-" in str(core.__file__), "the worker loaded an unstaged extension"
    errors: list[Exception] = []
    server = StatesServer(signals_workers=1, error_handler=errors.append)
    port = free_port()
    server.start(port, (127, 0, 0, 1))
    question = server.states.integration.question
    client = subprocess.Popen(
        [probe, "hold-query", str(port)], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True
    )
    shown = threading.Event()
    output: list[str] = []

    def read() -> None:
        assert client.stdout is not None
        for line in client.stdout:
            output.append(line)
            if line.strip() == "holding":
                shown.set()

    interrupted: list[float] = []

    def interrupt() -> None:
        if not shown.wait(10):
            print("the probe never showed the question", "".join(output), flush=True)
            os._exit(NOT_SHOWN)
        while not question.is_busy():
            time.sleep(0.01)
        interrupted.append(time.monotonic())
        _thread.interrupt_main()

    deadline = time.monotonic() + 10
    while not server.is_connected():
        assert time.monotonic() < deadline, "the probe did not connect"
        time.sleep(0.01)
    threading.Thread(target=read, daemon=True).start()
    threading.Thread(target=interrupt, daemon=True).start()
    try:
        question.ask("hold")
    except KeyboardInterrupt:
        raised = time.monotonic()
    else:
        raise AssertionError("ask() returned without an interrupt")
    try:
        assert raised - interrupted[0] < 1.0, f"the interrupt took {raised - interrupted[0]:.2f}s"
        assert not question.is_busy(), "the interrupted question was not withdrawn"
        # The turn is free again: the probe shows this question and exits.
        assert question.send("after")
        assert client.wait(timeout=10) == 0, "".join(output)
    finally:
        server.stop()
    assert not errors, errors
    print("interrupt withdrew the question", flush=True)


if __name__ == "__main__":
    main(sys.argv[1])
