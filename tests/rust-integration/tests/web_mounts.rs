//! Static site lifecycle through generated Rust forwarding methods.

use egui_states_test_support::bindings::StatesServer;

#[test]
fn generated_server_supports_independent_mounts() {
    let dir = std::env::temp_dir().join(format!("egui-mounts-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("index.html"), "docs").unwrap();
    let server = StatesServer::new().unwrap();
    server
        .start_web_at_with_limit("/docs/", Some(&dir), 4)
        .unwrap();
    assert!(server.is_web_running_at("/docs").unwrap());
    assert!(!server.is_web_running());
    server.stop_web_at("/docs").unwrap();
    assert_eq!(server.web_path_at("/docs/").unwrap(), Some(dir.clone()));
    std::fs::write(dir.join("index.html"), "longer").unwrap();
    assert!(server.start_web_at("/docs", None).is_err());
    server.start_web_at_with_limit("/docs", None, 6).unwrap();
    assert!(server.is_web_running_at("/docs").unwrap());
    std::fs::remove_dir_all(dir).unwrap();
}
