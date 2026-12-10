//! The server builds schedules in `rovapi build-worker`; these check the
//! worker's side of that contract: its arguments, its input and its exit
//! status.

use std::{
    io::Write,
    path::PathBuf,
    process::{Command, ExitStatus, Stdio},
};

use rovapi::{refresh::BUILD_WORKER_COMMAND, sources::pipeline::Inputs};

struct TempDirectory(PathBuf);

impl TempDirectory {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("rovapi-build-worker-{name}-{}", std::process::id()));
        std::fs::create_dir_all(path.join("schedules")).unwrap();
        Self(path)
    }
}

impl Drop for TempDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run_worker(data: &TempDirectory, input: &[u8]) -> ExitStatus {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rovapi"))
        .args([BUILD_WORKER_COMMAND.as_ref(), data.0.as_os_str()])
        .arg("ndov-v16-test")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait().unwrap()
}

/// Everything left in the schedules directory.
fn schedules(data: &TempDirectory) -> Vec<String> {
    std::fs::read_dir(data.0.join("schedules"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn unreadable_input_fails_retryably() {
    let data = TempDirectory::new("input");
    let status = run_worker(&data, b"{}");
    assert_eq!(status.code(), Some(1));
    assert!(schedules(&data).is_empty());
}

#[test]
fn missing_sources_fail_retryably_and_leave_nothing_behind() {
    let data = TempDirectory::new("missing");
    let missing = data.0.join("missing.xml.gz");
    let inputs = Inputs {
        stop_register: missing.clone(),
        stop_assignments: missing,
        rail: None,
        netex: Vec::new(),
        rail_network: None,
        fingerprint: "test".to_owned(),
    };
    let status = run_worker(&data, &serde_json::to_vec(&inputs).unwrap());
    // A missing file is not invalid data (exit status 3): it may appear.
    assert_eq!(status.code(), Some(1));
    assert!(schedules(&data).is_empty(), "{:?}", schedules(&data));
}
