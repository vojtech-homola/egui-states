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
    if scenario == "requests" {
        // The panicking handler is logged once, and each answer that could
        // not be sent; a rejection is not logged.
        let (failures, unsendable): (Vec<_>, Vec<_>) = fixture
            .assert_no_errors_but("Request root.integration.")
            .into_iter()
            .partition(|error| error.contains("Request root.integration.fail:"));
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(
            failures[0].contains("panicked") && failures[0].contains("bad 3"),
            "{failures:?}"
        );
        assert_eq!(unsendable.len(), 2, "{unsendable:?}");
        assert!(
            unsendable.iter().all(
                |error| error.contains("Request root.integration.unsendable:")
                    && error.contains("the answer could not be sent")
            ),
            "{unsendable:?}"
        );
    } else if scenario == "uploads" {
        // Each receiver that panics is logged once, also after it answered.
        let refused = fixture.assert_no_errors_but("Upload root.transfers.inputs:");
        assert_eq!(refused.len(), 5, "{refused:?}");
        assert!(
            refused.iter().all(|error| error.contains("panicked")),
            "{refused:?}"
        );
        assert!(
            refused
                .iter()
                .any(|error| error.contains("the test receiver refuses run 13")),
            "{refused:?}"
        );
    } else {
        fixture.assert_no_errors();
    }
    match scenario {
        "rejected-client" => fixture.assert_warning("wrong version"),
        "busy-client" => fixture.assert_warning("another client is connected"),
        _ => {}
    }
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
