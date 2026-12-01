fn main() {
    let mut args: Vec<_> = std::env::args().collect();
    // `--description TEXT` and `--role active|passive` before the other
    // arguments describe the clients of the run and the role they ask for.
    loop {
        match args.get(1).map(String::as_str) {
            Some("--description") => {
                assert!(args.len() > 2, "--description needs a text");
                egui_states_test_support::scenarios::set_description(args.remove(2));
                args.remove(1);
            }
            Some("--role") => {
                assert!(args.len() > 2, "--role needs active or passive");
                let role = match args.remove(2).as_str() {
                    "active" => egui_states::Role::Active,
                    "passive" => egui_states::Role::Passive,
                    other => panic!("unknown role {other}"),
                };
                egui_states_test_support::scenarios::set_role(role);
                args.remove(1);
            }
            _ => break,
        }
    }
    if args.len() == 2 && args[1] == "--list-scenarios" {
        for scenario in egui_states_test_support::scenarios::SCENARIOS {
            println!("{scenario}");
        }
        return;
    }
    assert_eq!(
        args.len(),
        3,
        "Usage: client-probe [--description TEXT] [--role active|passive] PORT SCENARIO | hold-query PORT | answer-notice PORT | connect-once PORT | report PORT | --list-scenarios"
    );
    // Also bounds the executable when invoked directly by Cargo integration tests.
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(25));
        eprintln!("client-probe exceeded its hard timeout");
        std::process::exit(124);
    });
    match args[1].as_str() {
        "hold-query" => {
            egui_states_test_support::scenarios::hold_query(args[2].parse().unwrap());
            return;
        }
        "answer-notice" => {
            egui_states_test_support::scenarios::answer_notice(args[2].parse().unwrap());
            return;
        }
        "connect-once" => {
            egui_states_test_support::scenarios::connect_once(args[2].parse().unwrap());
            return;
        }
        "report" => {
            egui_states_test_support::scenarios::report(args[2].parse().unwrap());
            return;
        }
        _ => {}
    }
    egui_states_test_support::scenarios::run(args[1].parse().unwrap(), &args[2]);
    println!("scenario {} passed", args[2]);
}
