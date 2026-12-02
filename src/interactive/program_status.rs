//! OSC 7501 reports for an interactive terminal. Only fixed state values go
//! on the wire. Prompts, tool arguments, paths, and credentials stay in Pi.

use std::io::{self, IsTerminal, Write};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum TerminalStatus {
    #[default]
    Idle,
    Working,
    Permission,
    Question,
    Auth,
    Done,
    Error,
}

impl TerminalStatus {
    const fn report(self) -> &'static [u8] {
        match self {
            Self::Idle => b"\x1b]7501;app=pi:state=idle\x1b\\",
            Self::Working => b"\x1b]7501;app=pi:state=working\x1b\\",
            Self::Permission => b"\x1b]7501;app=pi:state=blocked:kind=permission\x1b\\",
            Self::Question => b"\x1b]7501;app=pi:state=blocked:kind=question\x1b\\",
            Self::Auth => b"\x1b]7501;app=pi:state=blocked:kind=auth\x1b\\",
            Self::Done => b"\x1b]7501;app=pi:state=done\x1b\\",
            Self::Error => b"\x1b]7501;app=pi:state=error\x1b\\",
        }
    }
}

#[derive(Default)]
pub(crate) struct ProgramStatus {
    /// Only live UI launchers enable terminal writes.
    enabled: bool,
    last: Option<TerminalStatus>,
    /// Retain a completed result across spinner ticks, resizes and redraws.
    pub(crate) resting: TerminalStatus,
}

impl ProgramStatus {
    pub(crate) fn start(&mut self) {
        self.enabled = io::stdout().is_terminal()
            && io::stdin().is_terminal()
            && std::env::var_os("TERM").is_none_or(|value| value != "dumb");
        self.refresh(None);
    }

    pub(crate) fn refresh(&mut self, foreground: Option<TerminalStatus>) {
        let Some(report) = self.transition(foreground) else {
            return;
        };
        if self.enabled {
            let mut stdout = io::stdout().lock();
            let _ = stdout.write_all(report).and_then(|()| stdout.flush());
        }
    }

    #[cfg(test)]
    pub(crate) const fn reported(&self) -> Option<TerminalStatus> {
        self.last
    }

    fn transition(&mut self, foreground: Option<TerminalStatus>) -> Option<&'static [u8]> {
        if foreground.is_some() {
            self.resting = TerminalStatus::Idle;
        }
        let status = foreground.unwrap_or(self.resting);
        (self.last.replace(status) != Some(status)).then(|| status.report())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn program_status_emits_only_transitions_and_preserves_unseen_results() {
        let mut status = ProgramStatus::default();
        assert_eq!(
            status.transition(None),
            Some(&b"\x1b]7501;app=pi:state=idle\x1b\\"[..])
        );
        assert!(status.transition(None).is_none());
        assert_eq!(
            status.transition(Some(TerminalStatus::Working)),
            Some(TerminalStatus::Working.report())
        );
        for (blocked, kind) in [
            (TerminalStatus::Permission, "permission"),
            (TerminalStatus::Question, "question"),
            (TerminalStatus::Auth, "auth"),
        ] {
            assert_eq!(
                status.transition(Some(blocked)),
                Some(format!("\x1b]7501;app=pi:state=blocked:kind={kind}\x1b\\").as_bytes())
            );
            assert!(status.transition(Some(blocked)).is_none());
        }
        for result in [TerminalStatus::Done, TerminalStatus::Error] {
            status.resting = result;
            assert_eq!(status.transition(None), Some(result.report()));
            assert!(status.transition(None).is_none());
            assert_eq!(
                status.transition(Some(TerminalStatus::Working)),
                Some(TerminalStatus::Working.report())
            );
            assert_eq!(status.transition(None), Some(TerminalStatus::Idle.report()));
        }
    }
}
