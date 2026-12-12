use anyhow::{Result, anyhow};
use crossterm::{
    cursor::Show,
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{
        EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
        supports_keyboard_enhancement,
    },
    tty::IsTty,
};
use ratatui::{Terminal, backend::CrosstermBackend};
use std::{
    env,
    io::{self, Stdout},
    panic::{self, PanicHookInfo},
    sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError},
    thread::{self, ThreadId},
};

pub(crate) type TuiTerminal = Terminal<CrosstermBackend<Stdout>>;

const TUI_KEYBOARD_ENHANCEMENT_PROBE_ENV: &str = "TRUEFLOW_TUI_KEYBOARD_ENHANCEMENT_PROBE";
const TUI_KEYBOARD_ENHANCEMENT_PROBE_AUTO_VALUE: &str = "auto";
const TUI_KEYBOARD_ENHANCEMENT_PROBE_SKIP_VALUE: &str = "skip";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyboardEnhancementProbeMode {
    Auto,
    Skip,
}

impl KeyboardEnhancementProbeMode {
    fn from_environment() -> Result<Self> {
        match env::var(TUI_KEYBOARD_ENHANCEMENT_PROBE_ENV) {
            Ok(value) => Self::from_env_value(Some(value.as_str())),
            Err(env::VarError::NotPresent) => Self::from_env_value(None),
            Err(env::VarError::NotUnicode(_)) => Err(anyhow!(
                "{TUI_KEYBOARD_ENHANCEMENT_PROBE_ENV} must be valid UTF-8"
            )),
        }
    }

    fn from_env_value(value: Option<&str>) -> Result<Self> {
        match value {
            None => Ok(Self::Auto),
            Some(TUI_KEYBOARD_ENHANCEMENT_PROBE_AUTO_VALUE) => Ok(Self::Auto),
            Some(TUI_KEYBOARD_ENHANCEMENT_PROBE_SKIP_VALUE) => Ok(Self::Skip),
            Some(value) => Err(anyhow!(
                "unsupported {TUI_KEYBOARD_ENHANCEMENT_PROBE_ENV} value {value:?}; expected {TUI_KEYBOARD_ENHANCEMENT_PROBE_AUTO_VALUE:?} or {TUI_KEYBOARD_ENHANCEMENT_PROBE_SKIP_VALUE:?}"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TerminalCapabilities {
    keyboard_enhancement_supported: bool,
}

impl TerminalCapabilities {
    pub(crate) fn detect() -> Result<Self> {
        Ok(Self::detect_with_probe_mode(
            KeyboardEnhancementProbeMode::from_environment()?,
            supports_keyboard_enhancement,
        ))
    }

    fn detect_with_probe_mode<F>(probe_mode: KeyboardEnhancementProbeMode, probe: F) -> Self
    where
        F: FnOnce() -> io::Result<bool>,
    {
        if !cfg!(windows) {
            // On Unix, `should_request_keyboard_enhancement` always requests
            // kitty enhancement optimistically regardless of probe output, so
            // avoid running crossterm's blocking 2s TTY probe.
            let _ = (probe_mode, probe);
            return Self {
                keyboard_enhancement_supported: true,
            };
        }

        match probe_mode {
            KeyboardEnhancementProbeMode::Auto => {
                Self::from_keyboard_enhancement_support_result(probe())
            }
            KeyboardEnhancementProbeMode::Skip => {
                Self::from_keyboard_enhancement_support_result(Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "keyboard enhancement probe skipped",
                )))
            }
        }
    }

    fn from_keyboard_enhancement_support_result(result: io::Result<bool>) -> Self {
        Self {
            keyboard_enhancement_supported: should_request_keyboard_enhancement(result),
        }
    }

    pub(crate) fn keyboard_enhancement_supported(self) -> bool {
        self.keyboard_enhancement_supported
    }

    #[cfg(test)]
    pub(crate) fn with_keyboard_enhancement_supported(
        keyboard_enhancement_supported: bool,
    ) -> Self {
        Self {
            keyboard_enhancement_supported,
        }
    }
}

/// Kitty-protocol flags pushed on entry. `REPORT_ALTERNATE_KEYS` makes the
/// terminal include the shifted character, which crossterm reports as
/// `Char('C')` (or `!`) with SHIFT cleared; without it, Shift+c arrives as
/// `Char('c')` + SHIFT and matches lowercase bindings.
pub(crate) fn tui_keyboard_enhancement_flags() -> KeyboardEnhancementFlags {
    KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
        | KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
        | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
        | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
}

pub(crate) fn enter_tui_mode<W: io::Write>(
    writer: &mut W,
    capabilities: TerminalCapabilities,
) -> Result<()> {
    execute!(
        writer,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;

    if capabilities.keyboard_enhancement_supported()
        && let Err(error) = execute!(
            writer,
            PushKeyboardEnhancementFlags(tui_keyboard_enhancement_flags())
        )
    {
        let primary = anyhow::Error::new(error);

        if let Err(restore) = leave_base_tui_mode(writer) {
            return Err(merge_primary_and_restore_error(&primary, &restore));
        }

        return Err(primary);
    }

    Ok(())
}

fn leave_base_tui_mode<W: io::Write>(writer: &mut W) -> Result<()> {
    execute!(writer, DisableMouseCapture, DisableBracketedPaste)?;
    execute!(writer, LeaveAlternateScreen)?;
    Ok(())
}

pub(crate) fn leave_tui_mode<W: io::Write>(
    writer: &mut W,
    capabilities: TerminalCapabilities,
) -> Result<()> {
    let mut first_error = None;

    if let Err(error) = execute!(writer, DisableMouseCapture, DisableBracketedPaste) {
        first_error.get_or_insert_with(|| error.into());
    }

    if capabilities.keyboard_enhancement_supported()
        && let Err(error) = execute!(writer, PopKeyboardEnhancementFlags)
    {
        first_error.get_or_insert_with(|| error.into());
    }

    if let Err(error) = execute!(writer, LeaveAlternateScreen) {
        first_error.get_or_insert_with(|| error.into());
    }

    if let Some(error) = first_error {
        Err(error)
    } else {
        Ok(())
    }
}

fn validate_tty_preflight(stdin_is_tty: bool, stdout_is_tty: bool) -> Result<()> {
    if stdin_is_tty && stdout_is_tty {
        return Ok(());
    }

    let mut missing_streams = Vec::new();

    if !stdin_is_tty {
        missing_streams.push("stdin");
    }

    if !stdout_is_tty {
        missing_streams.push("stdout");
    }

    Err(anyhow!(
        "trueflow tui requires an interactive terminal; {} {} not TTY",
        missing_streams.join(" and "),
        if missing_streams.len() == 1 {
            "is"
        } else {
            "are"
        }
    ))
}

fn ensure_tty_preflight() -> Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    validate_tty_preflight(stdin.is_tty(), stdout.is_tty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalPhase {
    Active,
    Suspended,
    Restored,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalModeState {
    Enabled,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TerminalSessionStatus {
    phase: TerminalPhase,
    raw_mode: TerminalModeState,
    tui_mode: TerminalModeState,
}

impl TerminalSessionStatus {
    fn active() -> Self {
        Self {
            phase: TerminalPhase::Active,
            raw_mode: TerminalModeState::Enabled,
            tui_mode: TerminalModeState::Enabled,
        }
    }

    fn is_restored(self) -> bool {
        matches!(self.phase, TerminalPhase::Restored)
    }

    fn raw_mode_enabled(self) -> bool {
        matches!(self.raw_mode, TerminalModeState::Enabled)
    }

    fn tui_mode_enabled(self) -> bool {
        matches!(self.tui_mode, TerminalModeState::Enabled)
    }

    fn mark_raw_mode_disabled(&mut self) {
        self.raw_mode = TerminalModeState::Disabled;

        if self.tui_mode_enabled() {
            return;
        }

        if !self.is_restored() {
            self.phase = TerminalPhase::Suspended;
        }
    }

    fn mark_tui_mode_disabled(&mut self) {
        self.tui_mode = TerminalModeState::Disabled;

        if self.raw_mode_enabled() {
            return;
        }

        if !self.is_restored() {
            self.phase = TerminalPhase::Suspended;
        }
    }

    fn mark_raw_mode_enabled(&mut self) {
        self.raw_mode = TerminalModeState::Enabled;
        self.phase = TerminalPhase::Active;
    }

    fn mark_tui_mode_enabled(&mut self) {
        self.tui_mode = TerminalModeState::Enabled;
        self.phase = TerminalPhase::Active;
    }

    fn mark_restored(&mut self) {
        self.phase = TerminalPhase::Restored;
        self.raw_mode = TerminalModeState::Disabled;
        self.tui_mode = TerminalModeState::Disabled;
    }
}

pub(crate) struct TerminalSession {
    terminal: TuiTerminal,
    capabilities: TerminalCapabilities,
    status: Arc<Mutex<TerminalSessionStatus>>,
    /// Held only so the previous panic hook comes back when the session drops.
    _panic_hook: SessionPanicHook,
}

impl TerminalSession {
    pub(crate) fn enter() -> Result<Self> {
        ensure_tty_preflight()?;
        let capabilities = TerminalCapabilities::detect()?;
        let mut stdout = io::stdout();
        enter_tui_mode(&mut stdout, capabilities)?;

        if let Err(error) = enable_raw_mode() {
            let _ = leave_tui_mode(&mut stdout, capabilities);
            return Err(error.into());
        }

        let backend = CrosstermBackend::new(stdout);

        match Terminal::new(backend) {
            Ok(terminal) => {
                let status = Arc::new(Mutex::new(TerminalSessionStatus::active()));
                let panic_hook = SessionPanicHook::install(SessionPanicContext {
                    owner: thread::current().id(),
                    capabilities,
                    status: Arc::clone(&status),
                });

                Ok(Self {
                    terminal,
                    capabilities,
                    status,
                    _panic_hook: panic_hook,
                })
            }
            Err(error) => {
                let mut stdout = io::stdout();
                let _ = disable_raw_mode();
                let _ = leave_tui_mode(&mut stdout, capabilities);
                Err(error.into())
            }
        }
    }

    pub(crate) fn terminal_mut(&mut self) -> &mut TuiTerminal {
        &mut self.terminal
    }

    pub(crate) fn suspend<F>(&mut self, action: F) -> Result<()>
    where
        F: FnOnce() -> Result<()>,
    {
        self.deactivate()?;
        let action_result = action();
        let restore_result = self.reactivate();

        match (action_result, restore_result) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(primary), Ok(())) => Err(primary),
            (Ok(()), Err(restore)) => Err(restore),
            (Err(primary), Err(restore)) => {
                Err(merge_primary_and_restore_error(&primary, &restore))
            }
        }
    }

    pub(crate) fn restore(&mut self) -> Result<()> {
        restore_terminal(
            &mut lock_status(&self.status),
            self.terminal.backend_mut(),
            self.capabilities,
            disable_raw_mode,
        )
    }

    fn deactivate(&mut self) -> Result<()> {
        let mut status = lock_status(&self.status);

        if status.raw_mode_enabled() {
            disable_raw_mode()?;
            status.mark_raw_mode_disabled();
        }

        if status.tui_mode_enabled() {
            leave_tui_mode(self.terminal.backend_mut(), self.capabilities)?;
            status.mark_tui_mode_disabled();
        }

        Ok(())
    }

    fn reactivate(&mut self) -> Result<()> {
        let mut status = lock_status(&self.status);

        if !status.tui_mode_enabled() {
            enter_tui_mode(self.terminal.backend_mut(), self.capabilities)?;
            status.mark_tui_mode_enabled();
        }

        if !status.raw_mode_enabled() {
            enable_raw_mode()?;
            status.mark_raw_mode_enabled();
        }

        drop(status);
        self.terminal.clear()?;
        Ok(())
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        if let Err(error) = self.restore() {
            tracing::error!(error = %format!("{error:#}"), "failed to restore terminal");
        }
    }
}

fn lock_status(status: &Mutex<TerminalSessionStatus>) -> MutexGuard<'_, TerminalSessionStatus> {
    // The status is plain data, so a lock poisoned by a panic still holds a
    // usable value.
    status.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Idempotent: once `status` is restored, nothing more is written. A second
/// `LeaveAlternateScreen` would restore the cursor saved on entry and let the
/// shell overwrite whatever was printed after the first restore.
fn restore_terminal<W, R>(
    status: &mut TerminalSessionStatus,
    writer: &mut W,
    capabilities: TerminalCapabilities,
    disable_raw: R,
) -> Result<()>
where
    W: io::Write,
    R: FnOnce() -> io::Result<()>,
{
    if status.is_restored() {
        return Ok(());
    }

    let mut first_error = None;

    if status.raw_mode_enabled() {
        if let Err(error) = disable_raw() {
            first_error.get_or_insert_with(|| error.into());
        } else {
            status.mark_raw_mode_disabled();
        }
    }

    if status.tui_mode_enabled() {
        if let Err(error) = leave_tui_mode(writer, capabilities) {
            first_error.get_or_insert(error);
        } else {
            status.mark_tui_mode_disabled();
        }
    }

    if let Err(error) = execute!(writer, Show) {
        first_error.get_or_insert_with(|| error.into());
    }

    if let Some(error) = first_error {
        Err(error)
    } else {
        status.mark_restored();
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanicThread {
    SessionOwner,
    Other,
}

struct SessionPanicContext {
    owner: ThreadId,
    capabilities: TerminalCapabilities,
    status: Arc<Mutex<TerminalSessionStatus>>,
}

impl SessionPanicContext {
    /// While the session is live, a panic on the owning thread restores the
    /// terminal before `delegate` prints, so unwinding cannot erase the message
    /// with the alternate screen. Panics on other threads go to `log` instead
    /// of printing over the TUI. Once restored, every panic goes to `delegate`.
    fn handle_panic<W, R, D, L>(
        &self,
        current: ThreadId,
        terminal: &mut W,
        disable_raw: R,
        delegate: D,
        log: L,
    ) where
        W: io::Write,
        R: FnOnce() -> io::Result<()>,
        D: FnOnce(),
        L: FnOnce(),
    {
        let thread = if current == self.owner {
            PanicThread::SessionOwner
        } else {
            PanicThread::Other
        };
        // The owner holds the lock while switching terminal modes; blocking
        // here would deadlock a panic raised inside that switch.
        let mut status = match self.status.try_lock() {
            Ok(status) => status,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => {
                match thread {
                    PanicThread::SessionOwner => delegate(),
                    PanicThread::Other => log(),
                }

                return;
            }
        };

        match (status.is_restored(), thread) {
            (true, _) => {
                drop(status);
                delegate();
            }
            (false, PanicThread::Other) => {
                drop(status);
                log();
            }
            (false, PanicThread::SessionOwner) => {
                if let Err(error) =
                    restore_terminal(&mut status, terminal, self.capabilities, disable_raw)
                {
                    tracing::error!(
                        error = %format!("{error:#}"),
                        "failed to restore terminal before reporting panic"
                    );
                }

                drop(status);
                delegate();
            }
        }
    }
}

type PanicHook = dyn Fn(&PanicHookInfo<'_>) + Send + Sync + 'static;

struct SessionPanicHook {
    previous: Arc<PanicHook>,
}

impl SessionPanicHook {
    fn install(context: SessionPanicContext) -> Self {
        let previous: Arc<PanicHook> = Arc::from(panic::take_hook());
        let delegate = Arc::clone(&previous);
        panic::set_hook(Box::new(move |info| {
            context.handle_panic(
                thread::current().id(),
                &mut io::stdout(),
                disable_raw_mode,
                || delegate(info),
                || {
                    tracing::error!(
                        thread = thread::current().name().unwrap_or("<unnamed>"),
                        "{info}"
                    );
                },
            );
        }));

        Self { previous }
    }
}

impl Drop for SessionPanicHook {
    fn drop(&mut self) {
        // `set_hook` panics on a panicking thread, which would abort. The hook
        // left behind delegates every panic once the session is restored.
        if thread::panicking() {
            return;
        }

        let previous = Arc::clone(&self.previous);
        panic::set_hook(Box::new(move |info| previous(info)));
    }
}

// On Unix, requesting kitty keyboard enhancement is cheap and terminals that
// do not support it generally ignore the escape sequence. The probe itself is
// the flaky part, so we request it optimistically there.
fn should_request_keyboard_enhancement(result: io::Result<bool>) -> bool {
    if cfg!(windows) {
        result.unwrap_or(false)
    } else {
        let _ = result;
        true
    }
}

fn merge_primary_and_restore_error(
    primary: &anyhow::Error,
    restore: &anyhow::Error,
) -> anyhow::Error {
    anyhow!("{primary:#}\nterminal restore also failed: {restore:#}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_capabilities_enable_keyboard_enhancement_when_probe_succeeds() {
        let capabilities = TerminalCapabilities::from_keyboard_enhancement_support_result(Ok(true));
        assert!(capabilities.keyboard_enhancement_supported());
    }

    #[test]
    fn terminal_capabilities_follow_platform_keyboard_enhancement_fallback_policy() {
        let unsupported = TerminalCapabilities::from_keyboard_enhancement_support_result(Ok(false));
        let error = TerminalCapabilities::from_keyboard_enhancement_support_result(Err(
            io::Error::new(io::ErrorKind::Unsupported, "no keyboard enhancement"),
        ));

        if cfg!(windows) {
            assert!(!unsupported.keyboard_enhancement_supported());
            assert!(!error.keyboard_enhancement_supported());
        } else {
            assert!(unsupported.keyboard_enhancement_supported());
            assert!(error.keyboard_enhancement_supported());
        }
    }

    #[test]
    fn terminal_capabilities_auto_mode_skips_probe_on_unix_and_probes_on_windows() {
        let mut probe_called = false;

        let capabilities = TerminalCapabilities::detect_with_probe_mode(
            KeyboardEnhancementProbeMode::Auto,
            || {
                probe_called = true;
                Ok(true)
            },
        );

        assert_eq!(probe_called, cfg!(windows));
        assert!(capabilities.keyboard_enhancement_supported());
    }

    #[test]
    fn terminal_capabilities_skip_mode_avoids_keyboard_enhancement_probe() {
        let capabilities = TerminalCapabilities::detect_with_probe_mode(
            KeyboardEnhancementProbeMode::Skip,
            || panic!("keyboard enhancement probe should not run in skip mode"),
        );

        if cfg!(windows) {
            assert!(!capabilities.keyboard_enhancement_supported());
        } else {
            assert!(capabilities.keyboard_enhancement_supported());
        }
    }

    #[test]
    fn keyboard_enhancement_probe_mode_parses_explicit_env_values() {
        assert_eq!(
            KeyboardEnhancementProbeMode::from_env_value(None).unwrap(),
            KeyboardEnhancementProbeMode::Auto
        );
        assert_eq!(
            KeyboardEnhancementProbeMode::from_env_value(Some("auto")).unwrap(),
            KeyboardEnhancementProbeMode::Auto
        );
        assert_eq!(
            KeyboardEnhancementProbeMode::from_env_value(Some("skip")).unwrap(),
            KeyboardEnhancementProbeMode::Skip
        );
        assert!(KeyboardEnhancementProbeMode::from_env_value(Some("later")).is_err());
    }

    #[test]
    fn validate_tty_preflight_accepts_interactive_stdio() {
        validate_tty_preflight(true, true)
            .unwrap_or_else(|error| panic!("expected tty ok: {error}"));
    }

    #[test]
    fn validate_tty_preflight_mentions_stdin() {
        let error = validate_tty_preflight(false, true).unwrap_err();
        assert!(error.to_string().contains("stdin"));
    }

    #[test]
    fn validate_tty_preflight_mentions_stdout() {
        let error = validate_tty_preflight(true, false).unwrap_err();
        assert!(error.to_string().contains("stdout"));
    }

    #[test]
    fn validate_tty_preflight_mentions_both_streams() {
        let error = validate_tty_preflight(false, false).unwrap_err();
        let rendered = error.to_string();
        assert!(rendered.contains("stdin"));
        assert!(rendered.contains("stdout"));
    }

    #[test]
    fn enter_tui_mode_skips_keyboard_enhancement_when_unsupported() {
        let mut output = Vec::new();
        enter_tui_mode(
            &mut output,
            TerminalCapabilities::with_keyboard_enhancement_supported(false),
        )
        .unwrap_or_else(|error| panic!("enter tui mode: {error}"));

        let rendered =
            String::from_utf8(output).unwrap_or_else(|error| panic!("invalid ansi bytes: {error}"));
        assert!(rendered.contains("\u{1b}[?2004h"));
        assert!(!rendered.contains("\u{1b}[>15u"));
    }

    #[test]
    fn enter_tui_mode_rolls_back_base_modes_when_keyboard_enhancement_fails() {
        struct FailOnceOnKeyboardPush {
            output: Vec<u8>,
            failed: bool,
        }

        impl io::Write for FailOnceOnKeyboardPush {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                let base_modes_entered = self
                    .output
                    .windows(b"\x1b[?2004h".len())
                    .any(|part| part == b"\x1b[?2004h");

                if !self.failed && base_modes_entered {
                    self.failed = true;
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "keyboard enhancement write failed",
                    ));
                }

                self.output.extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut writer = FailOnceOnKeyboardPush {
            output: Vec::new(),
            failed: false,
        };
        let error = enter_tui_mode(
            &mut writer,
            TerminalCapabilities::with_keyboard_enhancement_supported(true),
        )
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("keyboard enhancement write failed")
        );
        let rendered = String::from_utf8(writer.output)
            .unwrap_or_else(|error| panic!("invalid ansi bytes: {error}"));
        assert!(rendered.contains("\u{1b}[?2004h"));
        assert!(rendered.contains("\u{1b}[?2004l"));
        assert!(rendered.contains("\u{1b}[?1049l"));
    }

    #[test]
    fn leave_tui_mode_skips_keyboard_enhancement_when_unsupported() {
        let mut output = Vec::new();
        leave_tui_mode(
            &mut output,
            TerminalCapabilities::with_keyboard_enhancement_supported(false),
        )
        .unwrap_or_else(|error| panic!("leave tui mode: {error}"));

        let rendered =
            String::from_utf8(output).unwrap_or_else(|error| panic!("invalid ansi bytes: {error}"));
        assert!(rendered.contains("\u{1b}[?2004l"));
        assert!(!rendered.contains("\u{1b}[<1u"));
    }

    #[test]
    fn terminal_session_status_starts_active_with_both_modes_enabled() {
        let status = TerminalSessionStatus::active();

        assert_eq!(status.phase, TerminalPhase::Active);
        assert!(status.raw_mode_enabled());
        assert!(status.tui_mode_enabled());
        assert!(!status.is_restored());
    }

    #[test]
    fn terminal_session_status_becomes_suspended_once_both_modes_are_disabled() {
        let mut status = TerminalSessionStatus::active();

        status.mark_raw_mode_disabled();
        assert_eq!(status.phase, TerminalPhase::Active);
        status.mark_tui_mode_disabled();

        assert_eq!(status.phase, TerminalPhase::Suspended);
        assert!(!status.raw_mode_enabled());
        assert!(!status.tui_mode_enabled());
    }

    #[test]
    fn leave_tui_mode_attempts_alternate_screen_leave_when_keyboard_pop_fails() {
        struct FailOnceAfterBaseLeave {
            output: Vec<u8>,
            failed: bool,
        }

        impl io::Write for FailOnceAfterBaseLeave {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                let base_modes_left = self
                    .output
                    .windows(b"\x1b[?2004l".len())
                    .any(|part| part == b"\x1b[?2004l");

                if !self.failed && base_modes_left {
                    self.failed = true;
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "keyboard enhancement pop failed",
                    ));
                }

                self.output.extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut writer = FailOnceAfterBaseLeave {
            output: Vec::new(),
            failed: false,
        };
        let error = leave_tui_mode(
            &mut writer,
            TerminalCapabilities::with_keyboard_enhancement_supported(true),
        )
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("keyboard enhancement pop failed")
        );
        let rendered = String::from_utf8(writer.output)
            .unwrap_or_else(|error| panic!("invalid ansi bytes: {error}"));
        assert!(rendered.contains("\u{1b}[?2004l"));
        assert!(rendered.contains("\u{1b}[?1049l"));
    }

    #[test]
    fn terminal_session_status_marks_restored_explicitly() {
        let mut status = TerminalSessionStatus::active();

        status.mark_raw_mode_disabled();
        status.mark_tui_mode_disabled();
        status.mark_restored();

        assert_eq!(status.phase, TerminalPhase::Restored);
        assert!(status.is_restored());
        assert!(!status.raw_mode_enabled());
        assert!(!status.tui_mode_enabled());
    }

    #[test]
    fn merge_primary_and_restore_error_mentions_both_failures() {
        let primary = anyhow!("primary action failed");
        let restore = anyhow!("restore failed");
        let error = merge_primary_and_restore_error(&primary, &restore);
        let rendered = error.to_string();
        assert!(rendered.contains("primary action failed"));
        assert!(rendered.contains("restore failed"));
    }

    #[derive(Clone, Default)]
    struct SharedOutput(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

    impl SharedOutput {
        fn rendered(&self) -> String {
            String::from_utf8(self.0.borrow().clone())
                .unwrap_or_else(|error| panic!("invalid ansi bytes: {error}"))
        }
    }

    impl io::Write for SharedOutput {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn active_panic_context() -> SessionPanicContext {
        SessionPanicContext {
            owner: thread::current().id(),
            capabilities: TerminalCapabilities::with_keyboard_enhancement_supported(true),
            status: Arc::new(Mutex::new(TerminalSessionStatus::active())),
        }
    }

    fn other_thread_id() -> ThreadId {
        thread::spawn(|| thread::current().id())
            .join()
            .unwrap_or_else(|_| panic!("thread id probe panicked"))
    }

    #[test]
    fn session_panic_on_owner_thread_restores_terminal_before_panic_message() {
        let context = active_panic_context();
        let output = SharedOutput::default();
        let mut terminal = output.clone();
        let mut raw_mode_disabled = false;
        let mut logged = false;

        context.handle_panic(
            thread::current().id(),
            &mut terminal,
            || {
                raw_mode_disabled = true;
                Ok(())
            },
            || {
                io::Write::write_all(&mut output.clone(), b"panicked at boom")
                    .unwrap_or_else(|error| panic!("write panic message: {error}"));
            },
            || logged = true,
        );

        let rendered = output.rendered();
        let message = rendered
            .find("panicked at boom")
            .unwrap_or_else(|| panic!("panic message not delegated: {rendered:?}"));
        let before_message = &rendered[..message];
        assert!(before_message.contains("\u{1b}[<1u"), "{rendered:?}");
        assert!(before_message.contains("\u{1b}[?1049l"), "{rendered:?}");
        assert!(raw_mode_disabled);
        assert!(!logged);

        let mut status = lock_status(&context.status);
        assert!(status.is_restored());
        let mut later_restore = Vec::new();
        restore_terminal(
            &mut status,
            &mut later_restore,
            context.capabilities,
            || panic!("raw mode already disabled"),
        )
        .unwrap_or_else(|error| panic!("later restore: {error}"));
        assert!(later_restore.is_empty(), "{later_restore:?}");
    }

    #[test]
    fn session_panic_on_other_thread_logs_without_touching_terminal() {
        let context = active_panic_context();
        let mut terminal = Vec::new();
        let mut delegated = false;
        let mut logged = false;

        context.handle_panic(
            other_thread_id(),
            &mut terminal,
            || panic!("raw mode must stay enabled"),
            || delegated = true,
            || logged = true,
        );

        assert!(terminal.is_empty(), "{terminal:?}");
        assert!(logged);
        assert!(!delegated);
        assert!(!lock_status(&context.status).is_restored());
    }

    #[test]
    fn session_panic_after_restore_delegates_on_any_thread() {
        let context = active_panic_context();
        lock_status(&context.status).mark_restored();
        let mut terminal = Vec::new();
        let mut delegated = false;
        let mut logged = false;

        context.handle_panic(
            other_thread_id(),
            &mut terminal,
            || panic!("raw mode already disabled"),
            || delegated = true,
            || logged = true,
        );

        assert!(terminal.is_empty(), "{terminal:?}");
        assert!(delegated);
        assert!(!logged);
    }
}
