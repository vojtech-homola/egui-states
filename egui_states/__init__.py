"""Python server primitives for synchronizing state with an egui client.

State classes are normally imported by generated server bindings. The public
types exported here represent values, signals, collections, numeric buffers,
and images that can be controlled from Python.
"""

from egui_states import version
from egui_states.server import ClientPolicy, ConnectRequest
from egui_states.signals import CallbackError
from egui_states.structures import (
    UNSET,
    Data,
    DataMulti,
    DataMultiTake,
    DataMultiTakeWithHeader,
    DataMultiWithHeader,
    DataTake,
    DataTakeWithHeader,
    DataWithHeader,
    Download,
    DownloadWithMeta,
    Image,
    ImageColor,
    ImageMulti,
    ImageMultiWithHeader,
    ImageWithHeader,
    Map,
    Signal,
    SignalEmpty,
    Static,
    Upload,
    UploadWithMeta,
    Value,
    Vec,
)
from egui_states.transfer import (
    OfferedFile,
    TransferError,
    TransferErrorKind,
    TransferHandle,
    TransferOffer,
    TransferProfile,
    TransferProgress,
    TransferStatus,
)
from egui_states.version import __version__

__all__ = [
    "version",
    "__version__",
    "CallbackError",
    "Signal",
    "SignalEmpty",
    "Value",
    "Map",
    "Image",
    "ImageColor",
    "ImageMulti",
    "ImageWithHeader",
    "ImageMultiWithHeader",
    "Vec",
    "Static",
    "Data",
    "DataTake",
    "DataMulti",
    "DataMultiTake",
    "DataWithHeader",
    "DataTakeWithHeader",
    "DataMultiWithHeader",
    "DataMultiTakeWithHeader",
    "Download",
    "DownloadWithMeta",
    "Upload",
    "UploadWithMeta",
    "UNSET",
    "ClientPolicy",
    "ConnectRequest",
    "OfferedFile",
    "TransferError",
    "TransferErrorKind",
    "TransferHandle",
    "TransferOffer",
    "TransferProfile",
    "TransferProgress",
    "TransferStatus",
]
