//! A test protocol independent of the examples, with observable callback results.
use egui_states::{
    DataMultiTake, DataTake, MapState, Query, Request, Signal, Static, Value, ValueTake, VecState,
};

#[derive(egui_states::State)]
pub struct IntegrationState {
    pub value: Value<i32>,
    #[state(queue)]
    pub wire: Value<crate::sections::WirePacket>,
    pub wire_echo: Static<crate::sections::WirePacket>,
    pub callback_value: Static<i32>,
    pub phase: Static<u32>,
    #[state(queue)]
    pub command: Signal<u32>,
    pub items: VecState<i32>,
    pub map: MapState<u16, u32>,
    pub take: ValueTake<String>,
    pub empty: ValueTake<()>,
    pub data: DataTake<u8>,
    pub multi: DataMultiTake<u16>,
    pub cached: DataTake<u8>,
    pub cached_multi: DataMultiTake<u16>,
    /// Answers `echo {text}`.
    pub echo: Request<String, String>,
    /// Answers `()`.
    pub ping: Request<()>,
    /// Rejects every request, with the request as the reason.
    pub reject: Request<String, u32>,
    /// Fails every request: Python raises, Rust panics.
    pub fail: Request<u32>,
    /// Has no handler.
    pub missing: Request<u8, u8>,
    /// Sets `request_started`, waits while commands 50 and 51 close and open
    /// its gate, then answers the request.
    pub slow: Request<u32, u32>,
    pub request_started: Static<u32>,
    /// Sets `request_value` before it answers.
    pub ordered: Request<i32>,
    /// Answers with what cannot be sent: a string over the value size
    /// limit, or in Python for 0 a number.
    pub unsendable: Request<u32, String>,
    pub request_value: Static<i32>,
    /// The questions of commands 60 to 64, 66 and 67, whose results the
    /// server writes to `query_result`.
    #[state(queue)]
    pub question: Query<String, String>,
    /// Command 65 sends it twice; it stores one question.
    pub confirm: Query<(), bool>,
    /// The answer, or the name of the error kind, of the last question.
    pub query_result: Static<String>,
    /// Set by command 60 before its question.
    pub query_marker: Static<u32>,
    /// Answered with `()` by `client-probe answer-notice`.
    pub notice: Query<()>,
}
