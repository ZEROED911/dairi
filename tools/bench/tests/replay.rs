#[test]
fn replay_in_own_process_with_isolated_heap_counters() {
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_dairi-replay"))
        .arg("--check")
        .status()
        .unwrap();
    assert!(status.success());
}
