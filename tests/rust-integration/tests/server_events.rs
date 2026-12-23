//! Failures of the generated server's event callbacks.
//!
//! The failures are logged on purpose. The logger is shared by the whole test
//! process, so they would show up as errors in the fixtures of other tests
//! running at the same time; this file is its own test process.

use egui_states_test_process as process;
use egui_states_test_support::{fixture::Fixture, free_port};

/// The generated server's events take callbacks that return a `Result`, and
/// a failure names the application's call site, not the generated file.
#[test]
fn generated_server_events_report_failures_at_the_caller() {
    use egui_states::server::{self as s, ServerError};

    let port = free_port();
    let fixture = Fixture::new(port, "sync").unwrap();
    let server = &fixture.server;
    let connect_line = line!() + 1;
    let _connect = server.on_connect(|_| -> s::Result<()> { Err(ServerError::new("no greeting")) });
    let disconnect_line = line!() + 1;
    let _disconnect = server.on_disconnect(|_| Err(ServerError::new("no farewell")));
    let _message = server.on_client_message(|_, _| Ok(()));
    let _request = server.on_connect_request(|_| true);
    process::checked_output(
        std::process::Command::new(env!("CARGO_BIN_EXE_client-probe"))
            .arg(port.to_string())
            .arg("sync"),
        "server-events",
        30,
    );
    let at = |line: u32| format!("callback at {}:{line}:", file!());
    let connect = fixture.wait_for_log(log::Level::Error, "no greeting");
    assert!(
        connect.starts_with(&format!(
            "Callback error in server event on_connect: {}",
            at(connect_line)
        )),
        "{connect}"
    );
    let disconnect = fixture.wait_for_log(log::Level::Error, "no farewell");
    assert!(
        disconnect.starts_with(&format!(
            "Callback error in server event on_disconnect: {}",
            at(disconnect_line)
        )),
        "{disconnect}"
    );
    fixture.server.stop();
}
