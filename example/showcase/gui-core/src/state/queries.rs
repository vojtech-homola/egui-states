//! Queries: a question from the server, answered by the UI.
use egui_states::{Query, Signal, Static};

/// A dialog the server shows: with `confirm` it has OK and Cancel, without
/// it only OK.
#[egui_states::typed(rust_derive(Debug))]
#[derive(Clone, PartialEq)]
pub struct Dialog {
    pub title: String,
    pub text: String,
    pub confirm: bool,
}

#[derive(egui_states::State)]
pub struct QueryStates {
    /// Up to `QUERY_QUEUE` notices of `send()` are stored while one is shown.
    #[state(queue)]
    pub dialog: Query<Dialog, bool>,
    /// The server asks for a confirmation; the result goes to `last_answer`.
    pub ask_confirm: Signal<()>,
    /// The server sends three notices, which queue up.
    pub send_notices: Signal<()>,
    pub last_answer: Static<String>,
}
