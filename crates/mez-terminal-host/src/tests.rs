//! Native terminal-host witnesses without desktop clipboard or client routing.

use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use mez_mux::attached_client::{
    attached_terminal_enhanced_keyboard_reporting_frame,
    attached_terminal_enter_presentation_frame, attached_terminal_restore_presentation_frame,
};
use rustix::fs::{OFlags, fcntl_getfl};
use rustix::termios::{LocalModes, OptionalActions, Winsize, tcgetattr, tcsetattr, tcsetwinsize};

use crate::async_fd::{AsyncTerminalFds, TerminalReady};
use crate::fd::{NonblockingTerminalFds, TerminalRawModeGuard, terminal_dimensions};
use crate::presentation::TerminalPresentation;

#[test]
fn restores_real_pty_termios_on_explicit_restore_and_drop() {
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty writes two fresh descriptors on success; no name or
    // initial termios buffer is needed. Both descriptors then have one owner.
    let status = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(status, 0, "openpty: {}", std::io::Error::last_os_error());
    let (_master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    tcsetwinsize(
        &slave,
        Winsize {
            ws_row: 31,
            ws_col: 97,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )
    .unwrap();
    let mut original = tcgetattr(&slave).unwrap();
    original
        .local_modes
        .insert(LocalModes::ICANON | LocalModes::ECHO);
    tcsetattr(&slave, OptionalActions::Now, &original).unwrap();
    assert_eq!(terminal_dimensions(slave.as_fd()).unwrap(), Some((97, 31)));

    for explicit in [true, false] {
        let mut raw = TerminalRawModeGuard::enable(slave.as_fd()).unwrap();
        let active = tcgetattr(&slave).unwrap();
        assert!(
            !active
                .local_modes
                .intersects(LocalModes::ICANON | LocalModes::ECHO)
        );
        if explicit {
            raw.restore().unwrap();
            raw.restore().unwrap();
        }
        drop(raw);
        let restored = tcgetattr(&slave).unwrap();
        assert_eq!(restored.local_modes, original.local_modes);
        assert_eq!(restored.input_modes, original.input_modes);
        assert_eq!(restored.output_modes, original.output_modes);
    }
}

/// On Linux epoll refuses regular files. Registration fails after flags were
/// applied, so both descriptors must recover their pre-call flags.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn failed_output_registration_rolls_back_flags() {
    let (input, _peer) = UnixStream::pair().unwrap();
    let output = std::fs::File::open("/dev/null").unwrap();
    let input_flags = fcntl_getfl(&input).unwrap();
    let output_flags = fcntl_getfl(&output).unwrap();
    let error = AsyncTerminalFds::new(input.as_fd(), output.as_fd(), None).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EPERM));
    assert_eq!(fcntl_getfl(&input).unwrap(), input_flags);
    assert_eq!(fcntl_getfl(&output).unwrap(), output_flags);
}

#[test]
fn restores_nonblocking_flags_when_descriptors_alias() {
    let (stream, _peer) = UnixStream::pair().unwrap();
    let alias = stream.try_clone().unwrap();
    let original = fcntl_getfl(stream.as_fd()).unwrap();
    assert!(!original.contains(OFlags::NONBLOCK));
    {
        let mut flags = NonblockingTerminalFds::default();
        flags.enable(stream.as_fd()).unwrap();
        flags.enable(alias.as_fd()).unwrap();
        flags.enable(stream.as_fd()).unwrap();
        assert!(
            fcntl_getfl(alias.as_fd())
                .unwrap()
                .contains(OFlags::NONBLOCK)
        );
    }
    assert_eq!(fcntl_getfl(alias.as_fd()).unwrap(), original);
    assert_eq!(terminal_dimensions(stream.as_fd()).unwrap(), None);
}

#[tokio::test]
async fn driver_reads_input_and_resets_modes_before_restoring_flags() {
    let (input, mut writer) = UnixStream::pair().unwrap();
    let (output, mut reader) = UnixStream::pair().unwrap();
    let original = fcntl_getfl(output.as_fd()).unwrap();
    let mut terminal = TerminalPresentation::new(
        AsyncTerminalFds::new(input.as_fd(), output.as_fd(), None).unwrap(),
    );

    writer.write_all(b"in").unwrap();
    let fd = terminal.fds();
    assert_eq!(
        fd.ready(false).await.unwrap(),
        TerminalReady::Input(input.as_raw_fd())
    );
    assert_eq!(fd.read_input(2).await.unwrap(), b"in");

    terminal.enter().await.unwrap();
    terminal.enter().await.unwrap();
    let keyboard_push = attached_terminal_enhanced_keyboard_reporting_frame(true);
    terminal.fds().write_all(keyboard_push).await.unwrap();
    terminal.record_keyboard_transition(true);
    terminal.restore().await.unwrap();
    terminal.restore().await.unwrap();
    drop(terminal);
    assert_eq!(fcntl_getfl(output.as_fd()).unwrap(), original);
    drop(output);

    reader
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).unwrap();
    assert_eq!(
        bytes,
        [
            attached_terminal_enter_presentation_frame(),
            keyboard_push,
            attached_terminal_enhanced_keyboard_reporting_frame(false),
            attached_terminal_restore_presentation_frame(),
        ]
        .concat()
    );
}
