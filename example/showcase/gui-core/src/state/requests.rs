//! Requests: a value sent to one server handler, and its answer.
use egui_states::{Request, Static};

/// What the server says about a name.
#[egui_states::typed(rust_derive(Debug))]
#[derive(Clone, Default, PartialEq, egui_states::InitialValue)]
pub struct Validation {
    pub valid: bool,
    pub message: String,
}

#[derive(egui_states::State)]
pub struct RequestStates {
    /// Checks a name; the server rejects an empty one.
    pub validate: Request<String, Validation>,
    /// Waits the given seconds on the server before it answers, so the GUI
    /// can cancel it.
    pub slow: Request<u32, String>,
    /// How many slow requests the server finished, answered or not.
    pub slow_finished: Static<u32>,
}
