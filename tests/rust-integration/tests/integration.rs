use egui_states_test_process as process;
use egui_states_test_support::{fixture::Fixture, free_port};

fn scenario(scenario: &str) {
    let port = free_port();
    let fixture = Fixture::new(port, scenario).unwrap();
    process::checked_output(
        std::process::Command::new(env!("CARGO_BIN_EXE_client-probe"))
            .arg(port.to_string())
            .arg(scenario),
        scenario,
        30,
    );
    fixture.server.stop();
    fixture.assert_no_errors();
    match scenario {
        "rejected-client" => fixture.assert_warning("wrong version"),
        "busy-client" => fixture.assert_warning("another client is connected"),
        _ => {}
    }
}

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
    let _disconnect = server.on_disconnect(|| Err(ServerError::new("no farewell")));
    let _message = server.on_client_message(|_| Ok(()));
    let _request = server.on_connect_request(|_| true);
    process::checked_output(
        std::process::Command::new(env!("CARGO_BIN_EXE_client-probe"))
            .arg(port.to_string())
            .arg("sync"),
        "sync",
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

macro_rules! scenarios {
    ($($name:ident => $scenario:literal),* $(,)?) => {$(
        #[test]
        fn $name() { scenario($scenario); }
    )*};
}

egui_states_test_support::for_each_scenario!(scenarios);

#[test]
fn probe_lists_registered_scenarios_for_python() {
    let output = process::checked_output(
        std::process::Command::new(env!("CARGO_BIN_EXE_client-probe")).arg("--list-scenarios"),
        "list-scenarios",
        5,
    );
    let names: Vec<_> = output.lines().collect();
    assert_eq!(names, egui_states_test_support::scenarios::SCENARIOS);
    assert!(!names.is_empty());
    assert_eq!(
        names.iter().collect::<std::collections::HashSet<_>>().len(),
        names.len(),
        "scenario names must be unique"
    );
}
