//! Runtime and session fixtures for tests.

use std::path::PathBuf;

use crate::config::{ConfigFormat, ConfigLayer, ConfigScope};
use crate::host::shell::{ResolvedShell, ShellSource};
use crate::host::terminal::HostClipboard;
use crate::runtime::RuntimeSessionService;
use mez_core::ids::ClientId;
use mez_mux::layout::Size;
use mez_mux::session::Session;

/// Builds sessions with the fallback POSIX shell used by most tests.
#[derive(Debug, Clone)]
pub(crate) struct SessionFixture {
    size: Size,
}

impl SessionFixture {
    /// Creates a default 80x24 session fixture.
    pub(crate) fn new() -> Self {
        Self {
            size: Size::new(80, 24).unwrap(),
        }
    }

    /// Overrides the session size.
    pub(crate) fn size(mut self, size: Size) -> Self {
        self.size = size;
        self
    }

    /// Builds the session.
    pub(crate) fn build(self) -> Session {
        Session::new_default(
            ResolvedShell::new(PathBuf::from("/bin/sh"), ShellSource::FallbackBinSh),
            self.size,
        )
        .unwrap()
    }

    /// Builds the session and attaches a primary client.
    pub(crate) fn build_with_primary(self) -> (Session, ClientId) {
        let mut session = self.build();
        let primary = session.attach_primary("primary", true).unwrap();
        (session, primary)
    }
}

impl Default for SessionFixture {
    fn default() -> Self {
        Self::new()
    }
}

/// Builds runtime services with stable defaults for unit tests.
#[derive(Debug, Clone)]
pub(crate) struct RuntimeServiceFixture {
    size: Size,
    control_socket: PathBuf,
    created_at_unix_seconds: u64,
    max_events: usize,
    max_payload_bytes: usize,
}

impl RuntimeServiceFixture {
    /// Creates a runtime service fixture with the existing test defaults.
    pub(crate) fn new() -> Self {
        Self {
            size: Size::new(80, 24).unwrap(),
            control_socket: PathBuf::from("/tmp/mez-1000/default.sock"),
            created_at_unix_seconds: 100,
            max_events: 10,
            max_payload_bytes: 1024,
        }
    }

    /// Overrides the terminal size for the initial session.
    pub(crate) fn size(mut self, size: Size) -> Self {
        self.size = size;
        self
    }

    /// Sets the lifecycle event payload limit for failure-boundary tests.
    pub(crate) fn max_payload_bytes(mut self, limit: usize) -> Self {
        self.max_payload_bytes = limit;
        self
    }

    /// Overrides the control socket path.
    pub(crate) fn control_socket(mut self, path: impl Into<PathBuf>) -> Self {
        self.control_socket = path.into();
        self
    }

    /// Overrides the captured session creation timestamp for distinct server identities.
    pub(crate) fn created_at_unix_seconds(mut self, seconds: u64) -> Self {
        self.created_at_unix_seconds = seconds;
        self
    }

    /// Builds the runtime service.
    pub(crate) fn build(self) -> RuntimeSessionService {
        let session = SessionFixture::new().size(self.size).build();
        self.build_with_session(session)
    }

    /// Builds the runtime service around an explicitly prepared session.
    ///
    /// This test-only path supports lifecycle scenarios that require pending
    /// or approved clients before the async actor takes ownership, without
    /// exposing mutable session access from the production runtime service.
    pub(crate) fn build_with_session(self, session: Session) -> RuntimeSessionService {
        if let Some(parent) = self.control_socket.parent() {
            std::fs::create_dir_all(parent)
                .expect("runtime fixture control socket parent should be creatable");
        }
        let mut service = RuntimeSessionService::with_event_log(
            session,
            self.control_socket,
            self.created_at_unix_seconds,
            self.max_events,
            self.max_payload_bytes,
        )
        .unwrap();
        service.set_host_clipboard_for_tests(HostClipboard::disabled());
        service
            .replace_config_layers(vec![ConfigLayer {
                name: "test-fixture".to_string(),
                path: None,
                format: ConfigFormat::Toml,
                scope: ConfigScope::Primary,
                trusted: true,
                text: "[agents]\nshell_mode = \"pane\"\n[permissions]\napproval_policy = \"ask\"\nsandbox = \"policy-only\"\n"
                    .to_string(),
            }])
            .unwrap();
        service
    }
}

impl Default for RuntimeServiceFixture {
    fn default() -> Self {
        Self::new()
    }
}
