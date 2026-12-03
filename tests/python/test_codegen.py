"""Import and exercise Python bindings emitted by the Rust generator."""

from collections.abc import Callable, Sequence
import dataclasses
import importlib
import importlib.util
from importlib.abc import Loader
from importlib.machinery import ModuleSpec
import json
import math
from os import PathLike
from pathlib import Path
import sys
import typing
from typing import cast

import pytest
from tests.preparation import ROOT, run

from egui_states import CallbackError, ClientPolicy, TransferProfile
from egui_states.server import StatesBase, StateServerBase
from egui_states.structures import ISubStates

MANIFEST = ROOT / "tests/generated-code-consumer/Cargo.toml"


@pytest.fixture(scope="module")
def codegen_probe():
    """Build the code-generation probe and locate its executable."""
    metadata = json.loads(run(["cargo", "metadata", "--no-deps", "--format-version=1", "--locked"]))
    # Share the user's configured target directory; this Cargo invocation runs
    # from pytest, after preparation has released Cargo's build lock.
    command = [
        "cargo",
        "build",
        "--manifest-path",
        MANIFEST,
        "--target-dir",
        metadata["target_directory"],
        "--bin",
        "codegen-probe",
        "--message-format=json-render-diagnostics",
    ]
    output = run(command)
    artifacts = []
    for line in output.splitlines():
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            print(line)
            continue
        if message.get("reason") == "compiler-artifact" and message["target"]["name"] == "codegen-probe":
            artifacts.append(message["executable"])
        elif message.get("reason") == "compiler-message":
            print(message["message"].get("rendered", ""))
    assert len(artifacts) == 1, output
    return Path(artifacts[0]), metadata["target_directory"]


def import_bindings(name, package):
    """Import the generated Python package in `package` under a unique module name."""
    spec = cast(
        ModuleSpec,
        importlib.util.spec_from_file_location(
            name, package / "__init__.py", submodule_search_locations=[str(package)]
        ),
    )
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    cast(Loader, spec.loader).exec_module(module)
    return module


def test_generated_python_is_usable(codegen_probe, tmp_path):
    """Exercise values and collections from generated Python bindings."""
    probe, _ = codegen_probe
    run([probe, tmp_path], timeout=15)
    module = import_bindings("compiled_test_bindings", tmp_path / "python")
    server = module.StatesServer(signals_workers=1)
    payload = server.states.payload.get()
    assert payload.title == "hello 🦀"
    assert payload.fixed == [0, 17, 65535]
    assert payload.nested.enabled is True
    assert payload.choice.value == 71
    assert server.states.mapping.get() == {1: 10, 3: 30, 20: 200}
    # Values given with `#[state(init = ...)]` on a derived state.
    initials = server.states.initials
    assert initials.gain.get() == 0.5
    assert initials.status.get() == "ready"
    assert initials.choice.get().value == 71
    assert initials.inner.get().enabled is True
    assert initials.counter.get() == 7
    assert initials.flag.get() is True
    assert initials.plain.get() == 0
    # Requests take their handler through the generated classes.
    assert initials.lookup.on_request(lambda choice: None) is not None
    assert initials.ping.on_request(lambda: None) is not None
    assert initials.ping.on_request(None) is None
    # Queries take their questions through the generated classes.
    for query in (initials.confirm, initials.notice):
        assert callable(query.ask) and callable(query.send)
        assert callable(query.is_busy) and callable(query.cancel)
    assert type(initials.confirm).__name__ == "Query"
    assert type(initials.notice).__name__ == "QueryEmpty"
    assert not server.is_running()
    server.stop()


ESCAPED = 'quote " backslash \\ tab \t newline \n control \x01 delete \x7f'


@pytest.fixture(scope="module")
def awkward_bindings(codegen_probe, tmp_path_factory):
    """Generate the awkward schemas from tests/generated-code-consumer/awkward.rs."""
    probe, _ = codegen_probe
    directory = tmp_path_factory.mktemp("awkward")
    run([probe, directory, "awkward"], timeout=15)
    return directory


def awkward_server(directory, kind):
    """Create a generated server and resolve its escaped state names."""
    module = import_bindings(f"awkward_{kind}_bindings", directory / kind)
    server = module.StatesServer(signals_workers=1)
    states = vars(server.states)

    def state(prefix):
        # Escaping may rename a keyword (for example to `global_`); accept any such spelling.
        matches = [value for name, value in states.items() if name.rstrip("_") == prefix]
        assert len(matches) == 1, f"no single state for {prefix!r}: {sorted(states)}"
        return matches[0]

    return module, server, state


def test_python_keywords_as_generated_names(awkward_bindings):
    """Round-trip enum, struct, and state names that contain Python keywords."""
    module, server, state = awkward_server(awkward_bindings, "keywords")
    keyword = importlib.import_module(f"{module.__name__}.enums").Keyword
    assert [member.value for member in keyword] == [0, 1, 2]
    assert state("keyword").get() == keyword(1)
    reserved = state("reserved").get()
    assert dataclasses.astuple(reserved) == (3, True)
    assert state("global").get() == 1
    state("keyword").set(keyword(0))
    state("reserved").set(type(reserved)(7, False))
    assert state("keyword").get() == keyword(0)
    assert dataclasses.astuple(state("reserved").get()) == (7, False)
    server.stop()


def test_special_literals_as_generated_initial_values(awkward_bindings):
    """Preserve escaped strings and non-finite initial numeric values."""
    _, server, state = awkward_server(awkward_bindings, "literals")
    assert state("escaped").get() == ESCAPED
    assert math.isnan(state("not_a_number").get())
    assert state("positive_infinity").get() == math.inf
    assert state("negative_infinity").get() == -math.inf
    assert math.isnan(state("single_not_a_number").get())
    state("escaped").set(ESCAPED[::-1])
    assert state("escaped").get() == ESCAPED[::-1]
    server.stop()


def test_unit_struct_values(awkward_bindings):
    """Round-trip generated unit struct values."""
    _, server, state = awkward_server(awkward_bindings, "unit")
    marker = state("marker").get()
    assert dataclasses.astuple(marker) == ()
    state("marker").set(marker)
    assert state("marker").get() == marker
    server.stop()


def test_state_groups_named_like_the_imports_of_the_bindings(awkward_bindings):
    """Keep the imports of the bindings apart from state groups of their names."""
    module, server, state = awkward_server(awkward_bindings, "shadows")
    names = ["Sequence", "Callable", "PathLike", "ClientPolicy", "StatesBase"]
    names += ["StateServerBase", "TransferProfile", "ISubStates"]
    for index, name in enumerate(names):
        group = state(f"group_{index}")
        assert type(group) is getattr(module, name)
        assert isinstance(group, ISubStates)
        assert group.value.get() == index
    # The annotations of the server still name the imported types.
    hints = typing.get_type_hints(module.StatesServer.__init__)
    assert hints["allowed_origins"] == Sequence[str]
    assert hints["transfer_profile"] is TransferProfile
    assert hints["client_policy"] is ClientPolicy
    assert hints["max_passive_clients"] is int
    assert hints["error_handler"] == Callable[[CallbackError], None] | None
    assert hints["web_path"] == str | PathLike[str] | None
    assert isinstance(server, StateServerBase)
    assert isinstance(server.states, StatesBase)
    server.stop()
