//! Who ends the process: Rust main after the worker, or AppKit during a logout. No AppKit in here.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Phase {
    #[default]
    Running,
    /// AppKit asked to terminate and waits for a reply.
    Terminating,
    /// The worker has ended.
    Ended,
}

/// The answer to `applicationShouldTerminate:`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Terminate {
    Now,
    /// After the worker's end, which `ask_worker` requests.
    Later {
        ask_worker: bool,
    },
}

/// What follows the end of the worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum End {
    /// Remove the icon and return from `run`.
    Leave,
    /// Tell AppKit to go on terminating; the process ends there.
    Reply,
}

impl Phase {
    pub(super) fn terminate(self) -> (Self, Terminate) {
        match self {
            Self::Running => (Self::Terminating, Terminate::Later { ask_worker: true }),
            Self::Terminating => (self, Terminate::Later { ask_worker: false }),
            Self::Ended => (self, Terminate::Now),
        }
    }

    pub(super) fn worker_ended(self) -> (Self, End) {
        let end = match self {
            Self::Running | Self::Ended => End::Leave,
            Self::Terminating => End::Reply,
        };
        (Self::Ended, end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_worker_that_ends_by_itself_leaves_without_a_reply() {
        assert_eq!(Phase::default().worker_ended(), (Phase::Ended, End::Leave));
    }

    #[test]
    fn a_logout_asks_the_worker_once_and_is_answered_after_its_end() {
        let (phase, first) = Phase::Running.terminate();
        assert_eq!(first, Terminate::Later { ask_worker: true });
        let (phase, again) = phase.terminate();
        assert_eq!(again, Terminate::Later { ask_worker: false });
        assert_eq!(phase.worker_ended(), (Phase::Ended, End::Reply));
    }

    #[test]
    fn a_logout_after_the_end_of_the_worker_need_not_wait() {
        for before in [Phase::Running, Phase::Terminating] {
            let (phase, _) = before.worker_ended();
            assert_eq!(phase.terminate(), (Phase::Ended, Terminate::Now));
        }
    }

    #[test]
    fn a_reply_is_given_only_once() {
        let (phase, _) = Phase::Terminating.worker_ended();
        assert_eq!(phase.worker_ended(), (Phase::Ended, End::Leave));
    }
}
