//! Unit tests for pane process command planning and PTY lifecycle behavior.

use super::pane::{
    append_output_chunk_to_backlog, drain_output_backlog, foreground_process_group_id_from_raw,
    shell_input_acknowledgement_count,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::process_metadata::process_environment_for_pid;
#[cfg(target_os = "linux")]
use super::process_metadata::process_executable_path_for_pid;
use super::process_metadata::{
    parse_environment_bytes, parse_macos_environment_bytes, process_credentials_for_pid,
};
use super::{
    PTY_INPUT_WRITE_CHUNK_BYTES, PaneProcessEnvironment, PaneProcessLaunch, PaneProcessManager,
    ShellInputDelivery, pane_command_plan, shell_command_from_argv, spawn_pane_process,
    spawn_pane_process_with_start_directory,
};
use mez_terminal::TerminalSize as Size;
use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Runs the test shell operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn test_shell() -> PaneProcessLaunch {
    PaneProcessLaunch::new(PathBuf::from("/bin/sh"))
}

/// Runs the test environment operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn test_environment() -> PaneProcessEnvironment {
    PaneProcessEnvironment {
        mez: "/tmp/mez-1000/default.sock,$1,@1,%1,mez-pane".to_string(),
        session: "$1".to_string(),
        window: "@1".to_string(),
        pane: "%1".to_string(),
        term: "mez-pane".to_string(),
        pairing: String::new(),
    }
}

/// Verifies absent or invalid host foreground groups are not treated as PIDs.
///
/// Darwin can report zero from `tcgetpgrp` while a PTY temporarily has no
/// foreground owner. The PTY adapter must represent that lifecycle state as
/// unavailable instead of passing it to an API that requires a positive PID.
#[test]
fn foreground_process_group_conversion_rejects_non_positive_values() {
    assert_eq!(foreground_process_group_id_from_raw(-1), None);
    assert_eq!(foreground_process_group_id_from_raw(0), None);
    assert_eq!(foreground_process_group_id_from_raw(42), Some(42));
}

/// Runs the wait for manager output activity operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn wait_for_manager_output_activity(
    manager: &PaneProcessManager,
    pane_id: &str,
    activity_sequence: Option<u64>,
) {
    if let Some(activity_sequence) = activity_sequence {
        let _ = manager.wait_for_output_activity_after(
            pane_id,
            activity_sequence,
            Duration::from_millis(10),
        );
    }
}

/// Verifies command plan uses interactive shell without explicit command.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn command_plan_uses_interactive_shell_without_explicit_command() {
    let plan = pane_command_plan(&test_shell(), None).unwrap();

    assert_eq!(plan.program, "/bin/sh");
    assert_eq!(plan.args, vec!["-i"]);
}

/// Verifies command plan execs explicit command inside shell.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn command_plan_execs_explicit_command_inside_shell() {
    let plan = pane_command_plan(&test_shell(), Some("printf ok")).unwrap();

    assert_eq!(plan.args, vec!["-c", "exec printf ok"]);
}

/// Verifies argv shell command quotes each argument for exec semantics.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn argv_shell_command_quotes_each_argument_for_exec_semantics() {
    let command = shell_command_from_argv(&[
        "printf".to_string(),
        "%s\\n".to_string(),
        "hello world".to_string(),
    ])
    .unwrap();
    let plan = pane_command_plan(&test_shell(), Some(&command)).unwrap();

    assert_eq!(command, "printf \"%s\\\\n\" 'hello world'");
    assert_eq!(
        plan.args,
        vec!["-c", "exec printf \"%s\\\\n\" 'hello world'"]
    );
}

/// Verifies argv shell command rejects empty program.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn argv_shell_command_rejects_empty_program() {
    let error = shell_command_from_argv(&["".to_string()]).unwrap_err();

    assert_eq!(error.kind(), crate::MuxErrorKind::InvalidArgs);
}

/// Verifies explicit command must not be empty.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn explicit_command_must_not_be_empty() {
    let error = pane_command_plan(&test_shell(), Some(" ")).unwrap_err();

    assert_eq!(error.kind(), crate::MuxErrorKind::InvalidArgs);
}

/// Verifies that pane output backlog buffering refuses chunks that would exceed
/// its byte limit instead of growing without bound or dropping partial terminal
/// escape sequences. The caller can keep the returned chunk pending until later
/// polls free enough backlog capacity.
#[test]
fn output_backlog_keeps_over_limit_chunks_pending() {
    let mut backlog = VecDeque::from(vec![b'a', b'b', b'c']);

    let appended = append_output_chunk_to_backlog(&mut backlog, b"de", 4);

    assert!(!appended);
    assert_eq!(
        backlog.into_iter().collect::<Vec<_>>(),
        vec![b'a', b'b', b'c']
    );
}

/// Verifies bulk output draining preserves order across the two contiguous
/// slices of a wrapped deque and leaves the unread suffix buffered.
#[test]
fn output_backlog_bulk_drain_preserves_wraparound_order() {
    let mut backlog = VecDeque::with_capacity(5);
    backlog.extend(*b"abcd");
    assert_eq!(drain_output_backlog(&mut backlog, 3), b"abc");
    backlog.extend(*b"efg");

    assert_eq!(drain_output_backlog(&mut backlog, 3), b"def");
    assert_eq!(backlog.into_iter().collect::<Vec<_>>(), b"g");
}

/// Verifies incremental shell acknowledgement accounting observes only raw
/// receiver bytes in each new PTY chunk, independent of backlog wrap or drain.
#[test]
fn shell_input_acknowledgements_are_counted_per_new_chunk() {
    assert_eq!(shell_input_acknowledgement_count(b"visible"), 0);
    assert_eq!(
        shell_input_acknowledgement_count(&[
            b'a',
            super::SHELL_INPUT_RECORD_ACK_BYTE,
            b'b',
            super::SHELL_INPUT_RECORD_ACK_BYTE,
        ]),
        2
    );
}

/// Verifies typed shell deliveries reject an oversized newline-delimited
/// record before any pane owner can mistake a physical PTY chunk for a semantic
/// shell boundary. Diagnostics must identify the contract violation without
/// retaining or rendering the generated payload.
#[test]
fn shell_input_delivery_rejects_oversized_logical_records_without_payload() {
    let mut bytes = b"private-generated-source:".to_vec();
    bytes.resize(PTY_INPUT_WRITE_CHUNK_BYTES + 1, b'x');
    let delivery = ShellInputDelivery::generated_source_for_transaction(bytes, "delivery-1");

    let error = delivery.validate_logical_records().unwrap_err();

    assert_eq!(error.record_index(), 0);
    assert_eq!(error.record_len(), PTY_INPUT_WRITE_CHUNK_BYTES + 1);
    assert_eq!(error.max_record_len(), PTY_INPUT_WRITE_CHUNK_BYTES);
    assert_eq!(error.delivery_id(), Some("delivery-1"));
    assert!(!error.to_string().contains("private-generated-source"));
}

/// Verifies logical-record validation accepts multiple bounded records and a
/// final unterminated record. The final suffix is still one complete delivery
/// record even though it has no trailing interactive newline.
#[test]
fn shell_input_delivery_accepts_bounded_final_unterminated_record() {
    let mut bytes = vec![b'a'; PTY_INPUT_WRITE_CHUNK_BYTES - 1];
    bytes.push(b'\n');
    bytes.extend(std::iter::repeat_n(b'b', PTY_INPUT_WRITE_CHUNK_BYTES));
    let delivery = ShellInputDelivery::generated_source(bytes);

    delivery.validate_logical_records().unwrap();
}

/// Verifies a delayed acknowledgement from earlier generated work cannot be
/// attributed to the next Darwin shell-input record.
///
/// The stale byte is made readable before a three-record delivery starts. The
/// first two records each delay their own acknowledgement, and the second also
/// creates a file. Delivery may return only after that second acknowledgement,
/// so the file proves pacing did not advance one record ahead by consuming the
/// pre-existing byte.
#[cfg(target_os = "macos")]
#[test]
fn macos_shell_input_pacing_drains_stale_acknowledgement_before_record_boundary() {
    let root = std::env::temp_dir().join(format!(
        "mez-shell-ack-boundary-test-{}",
        std::process::id()
    ));
    let stale_acknowledgement_ready = root.join("stale-acknowledgement-ready");
    let side_effect = root.join("second-record-complete");
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let mut process = spawn_pane_process(
        &test_shell(),
        None,
        &test_environment(),
        Size::new(80, 24).unwrap(),
    )
    .unwrap();

    let startup_sequence = process.output_activity_sequence();
    assert!(process.wait_for_output_activity_after(startup_sequence, Duration::from_secs(2)));
    let _ = process.read_available_output(4096).unwrap();
    process
        .write_input(
            format!(
                "printf '\\036'; printf ready > '{}'\n",
                stale_acknowledgement_ready.display()
            )
            .as_bytes(),
        )
        .unwrap();
    let stale_deadline = Instant::now() + Duration::from_secs(2);
    while !stale_acknowledgement_ready.is_file() && Instant::now() < stale_deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        stale_acknowledgement_ready.is_file(),
        "shell did not publish the stale acknowledgement boundary"
    );

    let delivery = ShellInputDelivery::generated_source(
        format!(
            "sleep 0.2; printf '\\036'\nsleep 0.4; printf done > '{}'; printf '\\036'\n:\n",
            side_effect.display()
        )
        .into_bytes(),
    );
    process.write_shell_delivery(&delivery).unwrap();

    assert!(
        side_effect.is_file(),
        "delivery returned before the second record acknowledgement"
    );
    process.terminate(Duration::from_millis(100)).unwrap();
    let _ = fs::remove_dir_all(root);
}

/// Verifies spawns explicit command on pty.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn spawns_explicit_command_on_pty() {
    let mut process = spawn_pane_process(
        &test_shell(),
        Some("true"),
        &test_environment(),
        Size::new(80, 24).unwrap(),
    )
    .unwrap();

    let status = process.wait().unwrap();

    assert!(status.success());
    assert!(process.primary_pid() > 0);
}

/// Verifies spawns explicit command from start directory.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn spawns_explicit_command_from_start_directory() {
    let root = std::env::temp_dir().join(format!("mez-pwd-test-{}", std::process::id()));
    let cwd = root.join("cwd");
    let output = root.join("pwd.txt");
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&cwd).unwrap();
    let command = format!("pwd > {}", output.display());
    let mut process = spawn_pane_process_with_start_directory(
        &test_shell(),
        Some(&command),
        &test_environment(),
        Size::new(80, 24).unwrap(),
        Some(&cwd),
    )
    .unwrap();

    let status = process.wait().unwrap();
    let actual = fs::read_to_string(&output).unwrap();
    let canonical_cwd = fs::canonicalize(&cwd).unwrap();

    assert!(status.success());
    assert_eq!(actual.trim_end(), canonical_cwd.to_string_lossy());
    let _ = fs::remove_dir_all(root);
}

/// Verifies that live pane processes can expose the host-reported process name,
/// which feeds `pane.process_name` frame fields when the platform supports it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
/// Verifies pane process exposes host process name when available.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn pane_process_exposes_host_process_name_when_available() {
    let mut process = spawn_pane_process(
        &test_shell(),
        Some("sleep 2"),
        &test_environment(),
        Size::new(80, 24).unwrap(),
    )
    .unwrap();

    let mut process_name = None;
    for _ in 0..10_000 {
        process_name = process.process_name();
        if process_name.as_deref() == Some("sleep") {
            break;
        }
        std::thread::yield_now();
    }

    assert_eq!(process_name.as_deref(), Some("sleep"));
    let _status = process.terminate(Duration::from_millis(100)).unwrap();
}

/// Verifies that PTY foreground process-group metadata can identify the active
/// program even when the program does not emit output or OSC title sequences.
/// Runtime pane/window titles use this path for mux-like automatic title
/// updates while foreground jobs are running.
#[cfg(any(target_os = "linux", target_os = "macos"))]
/// Verifies pane process exposes foreground process name when available.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn pane_process_exposes_foreground_process_name_when_available() {
    let mut process = spawn_pane_process(
        &test_shell(),
        Some("sleep 2"),
        &test_environment(),
        Size::new(80, 24).unwrap(),
    )
    .unwrap();

    let mut foreground_name = None;
    for _ in 0..10_000 {
        foreground_name = process.foreground_process_name();
        if foreground_name.as_deref() == Some("sleep") {
            break;
        }
        std::thread::yield_now();
    }

    assert_eq!(foreground_name.as_deref(), Some("sleep"));
    let _status = process.terminate(Duration::from_millis(100)).unwrap();
}

/// Verifies pane process reads available pty output without blocking.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn pane_process_reads_available_pty_output_without_blocking() {
    let mut process = spawn_pane_process(
        &test_shell(),
        Some("printf pane-output"),
        &test_environment(),
        Size::new(80, 24).unwrap(),
    )
    .unwrap();

    let mut output = Vec::new();
    for _ in 0..50 {
        let activity_sequence = process.output_activity_sequence();
        output.extend(process.read_available_output(4096).unwrap());
        if output
            .windows("pane-output".len())
            .any(|window| window == b"pane-output")
        {
            break;
        }
        let _ =
            process.wait_for_output_activity_after(activity_sequence, Duration::from_millis(10));
    }

    let status = process.wait().unwrap();
    assert!(status.success());
    assert!(String::from_utf8_lossy(&output).contains("pane-output"));
}

/// Verifies pane process sets term from environment.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn pane_process_sets_term_from_environment() {
    let output = std::env::temp_dir().join(format!("mez-term-test-{}", std::process::id()));
    let _ = fs::remove_file(&output);
    let command = format!("printf %s \"$TERM\" > {}", output.display());
    let mut process = spawn_pane_process(
        &test_shell(),
        Some(&command),
        &test_environment(),
        Size::new(80, 24).unwrap(),
    )
    .unwrap();

    let status = process.wait().unwrap();
    let term = fs::read_to_string(&output).unwrap();

    assert!(status.success());
    assert_eq!(term, "mez-pane");
    let _ = fs::remove_file(output);
}

/// Verifies pane process manager owns process by pane id until exit.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn pane_process_manager_owns_process_by_pane_id_until_exit() {
    let mut manager = PaneProcessManager::new();
    let pane_id = "%1";

    let pid = manager
        .spawn_for_pane(
            pane_id,
            &test_shell(),
            Some("true"),
            &test_environment(),
            Size::new(80, 24).unwrap(),
        )
        .unwrap();

    assert_eq!(manager.primary_pid(pane_id), Some(pid));
    assert_eq!(manager.len(), 1);
    let status = manager.wait_and_remove(pane_id).unwrap();
    assert!(status.success());
    assert!(manager.is_empty());
}

/// Verifies pane process manager writes input to pane pty.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn pane_process_manager_writes_input_to_pane_pty() {
    let mut manager = PaneProcessManager::new();
    let pane_id = "%1";
    manager
        .spawn_for_pane(
            pane_id,
            &test_shell(),
            Some("cat >/dev/null"),
            &test_environment(),
            Size::new(80, 24).unwrap(),
        )
        .unwrap();

    manager.write_pane_input(pane_id, b"hello\n").unwrap();
    manager.write_pane_input(pane_id, b"\x04").unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let status = loop {
        let activity_sequence = manager.output_activity_sequence(pane_id);
        let _ = manager.read_available_output(4096).unwrap();
        if let Some(exited) = manager.poll_exited().unwrap().into_iter().next() {
            break exited.status;
        }
        assert!(
            Instant::now() < deadline,
            "pane process did not exit after receiving terminal EOF"
        );
        wait_for_manager_output_activity(&manager, pane_id, activity_sequence);
    };

    assert!(status.success());
    manager.remove_exited(pane_id).unwrap();
}

/// Verifies pane process manager polls exits without forgetting process.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn pane_process_manager_polls_exits_without_forgetting_process() {
    let mut manager = PaneProcessManager::new();
    let pane_id = "%1";
    let pid = manager
        .spawn_for_pane(
            pane_id,
            &test_shell(),
            Some("true"),
            &test_environment(),
            Size::new(80, 24).unwrap(),
        )
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(1);
    let mut exited = Vec::new();
    while Instant::now() < deadline {
        let activity_sequence = manager.output_activity_sequence(pane_id);
        exited = manager.poll_exited().unwrap();
        if !exited.is_empty() {
            break;
        }
        wait_for_manager_output_activity(&manager, pane_id, activity_sequence);
    }

    assert_eq!(exited.len(), 1);
    assert_eq!(exited[0].pane_id, pane_id);
    assert_eq!(exited[0].primary_pid, pid);
    assert!(exited[0].status.success);
    assert_eq!(manager.len(), 1);

    manager.remove_exited(pane_id).unwrap();
    assert!(manager.is_empty());
}

/// Verifies pane process manager rejects removing running process.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn pane_process_manager_rejects_removing_running_process() {
    let mut manager = PaneProcessManager::new();
    let pane_id = "%1";
    manager
        .spawn_for_pane(
            pane_id,
            &test_shell(),
            Some("sleep 30"),
            &test_environment(),
            Size::new(80, 24).unwrap(),
        )
        .unwrap();

    let error = manager.remove_exited(pane_id).unwrap_err();
    assert_eq!(error.kind(), crate::MuxErrorKind::InvalidState);

    let terminated = manager
        .terminate_pane_with_grace(pane_id, Duration::from_millis(10))
        .unwrap();
    assert!(terminated.is_some());
    assert!(manager.is_empty());
}

/// Verifies that live pane processes can be removed from manager ownership and
/// restored without changing their process identity. Async pane tasks need this
/// handoff boundary before production can stop polling PTYs through the
/// synchronous manager.
#[test]
fn pane_process_manager_can_handoff_running_process() {
    let mut manager = PaneProcessManager::new();
    let pane_id = "%1";
    let pid = manager
        .spawn_for_pane(
            pane_id,
            &test_shell(),
            Some("sleep 30"),
            &test_environment(),
            Size::new(80, 24).unwrap(),
        )
        .unwrap();

    let process = manager.take_running_pane_process(pane_id).unwrap();

    assert!(manager.is_empty());
    assert_eq!(
        manager
            .insert_running_pane_process(pane_id, process)
            .unwrap(),
        pid
    );
    assert_eq!(manager.primary_pid(pane_id), Some(pid));
    let terminated = manager
        .terminate_pane_with_grace(pane_id, Duration::from_millis(50))
        .unwrap()
        .unwrap();
    assert_eq!(terminated.primary_pid, pid);
}

/// Verifies that exited processes cannot be handed to an async owner through
/// the running-process handoff path. Exited processes must keep using the
/// lifecycle settlement path so exit records are not silently skipped.
#[test]
fn pane_process_manager_rejects_async_handoff_after_exit() {
    let mut manager = PaneProcessManager::new();
    let pane_id = "%1";
    manager
        .spawn_for_pane(
            pane_id,
            &test_shell(),
            Some("true"),
            &test_environment(),
            Size::new(80, 24).unwrap(),
        )
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(1);
    let mut exited = Vec::new();
    while Instant::now() < deadline {
        let activity_sequence = manager.output_activity_sequence(pane_id);
        exited = manager.poll_exited().unwrap();
        if !exited.is_empty() {
            break;
        }
        wait_for_manager_output_activity(&manager, pane_id, activity_sequence);
    }

    assert_eq!(exited.len(), 1);
    let error = manager.take_running_pane_process(pane_id).unwrap_err();

    assert_eq!(error.kind(), crate::MuxErrorKind::InvalidState);
    manager.remove_exited(pane_id).unwrap();
}

/// Verifies pane process manager terminates tracked pane.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn pane_process_manager_terminates_tracked_pane() {
    let mut manager = PaneProcessManager::new();
    let pane_id = "%1";
    let pid = manager
        .spawn_for_pane(
            pane_id,
            &test_shell(),
            Some("sleep 30"),
            &test_environment(),
            Size::new(80, 24).unwrap(),
        )
        .unwrap();

    let terminated = manager
        .terminate_pane_with_grace(pane_id, Duration::from_millis(50))
        .unwrap()
        .unwrap();

    assert_eq!(terminated.pane_id, pane_id);
    assert_eq!(terminated.primary_pid, pid);
    assert!(manager.is_empty());
}

/// Public foreground metadata must not authorize another root's cleanup.
/// Both masters stay open through exact root reap and a fresh child-generated
/// sibling reply. Independent fixture cleanup precedes the isolation assertions.
#[test]
fn pane_termination_kills_owned_root_when_cached_group_differs() {
    let mut root = spawn_pane_process(
        &test_shell(),
        Some("cat"),
        &test_environment(),
        Size::new(80, 24).unwrap(),
    )
    .unwrap();
    let mut other = super::spawn_argv_pty_process(
        std::path::Path::new("/bin/sh"),
        &[
            "-c".into(),
            "while IFS= read -r line; do printf 'child-reply:%s\\n' \"$line\"; done".into(),
        ],
        &[],
        Size::new(80, 24).unwrap(),
        None,
    )
    .unwrap();
    let held_root = root.duplicate_master_fd().unwrap();
    let held_other = other.duplicate_master_fd().unwrap();
    root.process_group_leader = Some(other.primary_pid as i32);
    let result = root.terminate(Duration::from_millis(10));
    let root_reaped = matches!(root.poll_exit(), Ok(Some(_)));
    let pid = rustix::process::Pid::from_raw(i32::try_from(root.primary_pid).unwrap()).unwrap();
    let root_absent = rustix::process::test_kill_process(pid) == Err(rustix::io::Errno::SRCH);
    let other_live = matches!(other.poll_exit(), Ok(None));
    let input_ok = other.write_input(b"public-metadata-probe\n").is_ok();
    let mut output = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(500);
    while input_ok && Instant::now() < deadline {
        let Ok(bytes) = other.read_available_output(4096) else {
            break;
        };
        output.extend(bytes);
        if String::from_utf8_lossy(&output).contains("child-reply:public-metadata-probe") {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let responded = String::from_utf8_lossy(&output).contains("child-reply:public-metadata-probe");
    let root_cleanup = root.terminate(Duration::from_millis(10));
    let other_cleanup = other.terminate(Duration::from_millis(10));
    drop((held_root, held_other));
    assert!(
        root_cleanup.is_ok() && other_cleanup.is_ok(),
        "fixture cleanup failed"
    );
    assert!(
        root_reaped && root_absent,
        "root did not reap before sibling probe"
    );
    assert!(
        other_live && responded,
        "public metadata authorized sibling signaling"
    );
    assert!(
        !result.unwrap().success(),
        "the owned root exited naturally instead of being terminated"
    );
}

/// Verifies pane process manager terminate all removes every tracked process.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn pane_process_manager_terminate_all_removes_every_tracked_process() {
    let mut manager = PaneProcessManager::new();
    for pane_id in ["%1", "%2"] {
        manager
            .spawn_for_pane(
                pane_id,
                &test_shell(),
                Some("sleep 30"),
                &test_environment(),
                Size::new(80, 24).unwrap(),
            )
            .unwrap();
    }

    let terminated = manager.terminate_all().unwrap();

    assert_eq!(terminated.len(), 2);
    assert!(manager.is_empty());
}

/// Verifies raw environment parsing handles the procfs NUL-separated format.
///
/// The parser must keep non-UTF-8 value bytes intact, preserve empty values,
/// and drop malformed segments instead of fabricating entries.
#[test]
fn environment_parsing_preserves_non_utf8_values_and_drops_malformed() {
    let bytes = b"PATH=/usr/bin\0LANG=en_US.UTF-8\0BROKEN_SEGMENT\0ODD=\xFF\xFE\0=EMPTY_KEY\0EMPTY_VALUE=\0\0";
    let entries = parse_environment_bytes(bytes);
    assert_eq!(entries.len(), 4);
    assert_eq!(entries[0].key, b"PATH");
    assert_eq!(entries[0].value, b"/usr/bin");
    assert_eq!(entries[1].key, b"LANG");
    assert_eq!(entries[1].value, b"en_US.UTF-8");
    assert_eq!(entries[2].key, b"ODD");
    assert_eq!(entries[2].value, b"\xFF\xFE");
    assert_eq!(entries[3].key, b"EMPTY_VALUE");
    assert!(entries[3].value.is_empty());
}

/// Verifies the macOS parser follows the real `KERN_PROCARGS2` layout.
///
/// The parser must skip the leading argc field, the separately stored
/// executable path and its padding, then exactly argc argv strings before
/// returning the environment region.
#[test]
fn macos_environment_parser_skips_executable_padding_and_argv() {
    let mut buffer = 3_i32.to_ne_bytes().to_vec();
    buffer.extend_from_slice(b"/bin/zsh\0");
    buffer.extend_from_slice(&[0; 7]);
    buffer.extend_from_slice(b"/bin/zsh\0-l\0-c\0");
    buffer.extend_from_slice(b"PATH=/usr/bin\0HOME=/home/neil\0\0");

    let region = parse_macos_environment_bytes(&buffer).expect("real layout parses");
    assert_eq!(region, b"PATH=/usr/bin\0HOME=/home/neil\0\0");

    let mut truncated = 2_i32.to_ne_bytes().to_vec();
    truncated.extend_from_slice(b"/bin/zsh\0\0/bin/zsh\0");
    assert_eq!(parse_macos_environment_bytes(&truncated), None);
}

/// Verifies the Linux environment reader reports the test process's own
/// exec-time environment.
#[cfg(target_os = "linux")]
#[test]
fn linux_environment_reader_reports_own_process_environment() {
    let entries =
        process_environment_for_pid(std::process::id()).expect("own environ readable on Linux");
    assert!(
        !entries.is_empty(),
        "test process always has an environment"
    );
    assert!(entries.iter().all(|entry| !entry.key.is_empty()));
}

/// Verifies the Darwin environment reader handles the live kernel layout.
#[cfg(target_os = "macos")]
#[test]
fn macos_environment_reader_reports_own_process_environment() {
    let entries =
        process_environment_for_pid(std::process::id()).expect("own environ readable on macOS");
    assert!(
        !entries.is_empty(),
        "the test process always has an environment"
    );
    assert!(entries.iter().all(|entry| !entry.key.is_empty()));
}

/// Verifies the Linux executable reader reports a real absolute path for the
/// test process itself.
#[cfg(target_os = "linux")]
#[test]
fn linux_executable_reader_reports_own_process_path() {
    let path = process_executable_path_for_pid(std::process::id())
        .expect("own executable readable on Linux");
    assert!(path.is_absolute());
}

/// Verifies the native credential reader reports the current process identity.
///
/// Native Bubblewrap dispatch derives the pane root process's effective UID
/// and primary GID through this boundary. Reading the test process provides a
/// portable live-kernel regression for both the procfs and Darwin libproc
/// implementations without relying on an external process's visibility.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn native_credential_reader_reports_own_process_identity() {
    let credentials = process_credentials_for_pid(std::process::id())
        .expect("own process credentials are readable on supported hosts");

    assert_eq!(credentials.user_id, unsafe { libc::geteuid() });
    assert_eq!(credentials.primary_group_id, unsafe { libc::getegid() });
    assert!(
        !credentials
            .supplementary_group_ids
            .contains(&credentials.primary_group_id),
        "the primary group must not be duplicated among supplementary groups"
    );
}

/// Verifies a cleared pane launch base applies only harness-owned values and
/// explicit overrides, never the ambient daemon environment.
///
/// `with_cleared_environment` must discard the inherited daemon environment
/// before the mux applies `MEZ*`, `TERM`, `GIT_OPTIONAL_LOCKS`, and any explicit
/// override, so a daemon-only credential cannot become pane evidence.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn cleared_environment_applies_harness_values_and_overrides_only() {
    // The cleared base carries no `HOME`, so give the child an explicit start
    // directory instead of relying on the host passwd home, which is not
    // guaranteed to be a usable directory.
    let start_directory =
        std::env::temp_dir().join(format!("mez-cleared-launch-{}", std::process::id()));
    let environment_output = start_directory.join("environment.txt");
    let _ = fs::remove_dir_all(&start_directory);
    fs::create_dir_all(&start_directory).unwrap();

    let launch = test_shell()
        .with_cleared_environment()
        .with_environment_variable(
            "MEZ_TEST_ENVIRONMENT_OUTPUT",
            environment_output.to_string_lossy().into_owned(),
        )
        .with_environment_variable("MEZ_TEST_OVERRIDE", "override-value");
    let mut process = spawn_pane_process_with_start_directory(
        &launch,
        Some(
            "sh -c 'temporary=\"${MEZ_TEST_ENVIRONMENT_OUTPUT}.tmp\"; env > \"$temporary\"; mv \"$temporary\" \"$MEZ_TEST_ENVIRONMENT_OUTPUT\"; exec sleep 30'",
        ),
        &test_environment(),
        Size::new(80, 24).unwrap(),
        Some(&start_directory),
    )
    .unwrap();

    let mut environment = None;
    for _ in 0..200 {
        if let Ok(contents) = fs::read_to_string(&environment_output) {
            environment = Some(contents);
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let environment = environment.expect("the spawned pane process did not write its environment");
    let value_for = |key: &str| {
        environment.lines().find_map(|entry| {
            let (entry_key, value) = entry.split_once('=')?;
            (entry_key == key).then_some(value)
        })
    };
    let forwards = |key: &str| value_for(key).is_some();

    assert!(forwards("MEZ"));
    assert!(forwards("MEZ_SESSION"));
    assert!(forwards("MEZ_WINDOW"));
    assert!(forwards("MEZ_PANE"));
    assert!(forwards("TERM"));
    assert!(forwards("GIT_OPTIONAL_LOCKS"));
    assert_eq!(value_for("MEZ_TEST_OVERRIDE"), Some("override-value"));

    #[cfg(target_os = "macos")]
    {
        // Point the best-effort kernel reader at this test process, whose
        // ambient environment differs from the cleared child. The pane must
        // still prefer its code-owned launch contract, including portable-pty's
        // injected `SHELL`, over potentially stale or misattributed metadata.
        process.primary_pid = std::process::id();
        let observed = process
            .environment()
            .expect("the macOS pane must retain its launch environment");
        for entry in observed {
            let key = String::from_utf8(entry.key).expect("test launch keys are UTF-8");
            let value = String::from_utf8(entry.value).expect("test launch values are UTF-8");
            assert_eq!(
                value_for(&key),
                Some(value.as_str()),
                "launch contract {key} diverged"
            );
        }
        assert!(forwards("SHELL"));
    }

    assert!(
        !forwards("PATH"),
        "a cleared base must not inherit the daemon PATH"
    );
    assert!(
        !forwards("HOME"),
        "a cleared base must not inherit the daemon HOME"
    );

    const HARNESS_KEYS: &[&str] = &[
        "MEZ",
        "MEZ_SESSION",
        "MEZ_WINDOW",
        "MEZ_PANE",
        "TERM",
        "GIT_OPTIONAL_LOCKS",
        "MEZ_TEST_OVERRIDE",
    ];
    // A POSIX shell injects a few names of its own at exec, so a cleared base
    // can still expose those; every other daemon key must be gone. Checking
    // every non-harness key avoids depending on ambient environment ordering.
    // `portable-pty` also sets `SHELL` from the host process in its own
    // `CommandBuilder::as_command`, after its internal `env_clear`, so that one
    // name survives at the mux layer no matter what; Mezzanine's agent-owned
    // pane path overrides it with the resolved launch shell.
    const SHELL_INJECTED_KEYS: &[&str] = &["PWD", "SHLVL", "OLDPWD", "_", "SHELL"];
    for (key, _) in std::env::vars_os() {
        let key = key.to_string_lossy();
        let key: &str = key.as_ref();
        if HARNESS_KEYS.contains(&key) || SHELL_INJECTED_KEYS.contains(&key) {
            continue;
        }
        assert!(
            !forwards(key),
            "daemon-only {key} must not survive a cleared pane launch"
        );
    }

    let _status = process.terminate(Duration::from_millis(100)).unwrap();
    let _ = fs::remove_dir_all(&start_directory);
}
