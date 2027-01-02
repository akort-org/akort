//! TurnObserver adapter feeding the TurnLedger and fan-out observer forwarding.

use std::sync::Arc;

use super::{ProviderSignal, TurnAttempt, TurnLedger, TurnOutcome, UsageSample, Watermark};
use crate::Io;
use crate::mcp::advisories::CommandSample;
use crate::pool::{QuotaWindowSample, ToolCallEvent, ToolResultEvent, TurnObserver};

/// Feeds runtime terminal events and attempt-keyed usage to the [`TurnLedger`].
pub struct SettlementBridge {
    ledger: Arc<TurnLedger>,
}

impl SettlementBridge {
    pub fn new(ledger: Arc<TurnLedger>) -> Self {
        Self { ledger }
    }
}

impl TurnObserver for SettlementBridge {
    fn on_usage<'a>(&'a self, _agent_id: &'a str, _sample: UsageSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_file_edit<'a>(
        &'a self,
        _agent_id: &'a str,
        _path: &'a str,
        _changed_loc: u64,
    ) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_command<'a>(&'a self, _agent_id: &'a str, _sample: CommandSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_attempt_usage<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        sample: UsageSample,
    ) -> Io<'a, ()> {
        self.ledger.record_usage(agent_id, attempt, sample);
        Box::pin(async {})
    }

    fn on_thread_watermark<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        account_key: &'a str,
        thread_id: &'a str,
        total: u64,
    ) -> Io<'a, ()> {
        let watermark = Watermark {
            account_key: account_key.to_owned(),
            thread_id: thread_id.to_owned(),
            total,
        };
        self.ledger.record_watermark(agent_id, attempt, watermark);
        Box::pin(async {})
    }

    fn thread_watermark<'a>(&'a self, account_key: &'a str, thread_id: &'a str) -> Io<'a, u64> {
        let total = self.ledger.committed_watermark(account_key, thread_id);
        Box::pin(async move { total })
    }

    fn on_turn_settled<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        outcome: TurnOutcome,
    ) -> Io<'a, ()> {
        self.ledger.settled(agent_id, attempt, outcome);
        Box::pin(async {})
    }

    fn flush_durably<'a>(&'a self, agent_id: &'a str) -> Io<'a, bool> {
        Box::pin(self.ledger.flush_agent_durably(agent_id))
    }

    fn written<'a>(&'a self, agent_id: &'a str) -> Io<'a, ()> {
        Box::pin(self.ledger.agent_written(agent_id))
    }

    fn release_unwritten<'a>(&'a self, agent_id: &'a str) -> Io<'a, bool> {
        Box::pin(self.ledger.release_unwritten(agent_id))
    }
}

/// Forwards every turn event to each observer in order.
pub struct FanOut(pub Vec<Arc<dyn TurnObserver>>);

impl TurnObserver for FanOut {
    fn on_usage<'a>(&'a self, agent_id: &'a str, sample: UsageSample) -> Io<'a, ()> {
        Box::pin(async move {
            for observer in &self.0 {
                observer.on_usage(agent_id, sample.clone()).await;
            }
        })
    }

    fn on_file_edit<'a>(
        &'a self,
        agent_id: &'a str,
        path: &'a str,
        changed_loc: u64,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            for observer in &self.0 {
                observer.on_file_edit(agent_id, path, changed_loc).await;
            }
        })
    }

    fn on_command<'a>(&'a self, agent_id: &'a str, sample: CommandSample) -> Io<'a, ()> {
        Box::pin(async move {
            for observer in &self.0 {
                observer.on_command(agent_id, sample.clone()).await;
            }
        })
    }

    fn on_attempt_usage<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        sample: UsageSample,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            for observer in &self.0 {
                observer
                    .on_attempt_usage(agent_id, attempt, sample.clone())
                    .await;
            }
        })
    }

    fn on_thread_watermark<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        account_key: &'a str,
        thread_id: &'a str,
        total: u64,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            for observer in &self.0 {
                observer
                    .on_thread_watermark(agent_id, attempt, account_key, thread_id, total)
                    .await;
            }
        })
    }

    fn thread_watermark<'a>(&'a self, account_key: &'a str, thread_id: &'a str) -> Io<'a, u64> {
        Box::pin(async move {
            let mut total = 0;
            for observer in &self.0 {
                total = total.max(observer.thread_watermark(account_key, thread_id).await);
            }
            total
        })
    }

    fn on_provider_error<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        signal: ProviderSignal,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            for observer in &self.0 {
                observer
                    .on_provider_error(agent_id, attempt, signal.clone())
                    .await;
            }
        })
    }

    fn on_quota_telemetry<'a>(
        &'a self,
        account_key: &'a str,
        windows: Vec<QuotaWindowSample>,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            for observer in &self.0 {
                observer
                    .on_quota_telemetry(account_key, windows.clone())
                    .await;
            }
        })
    }

    fn on_text<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        delta: &'a str,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            for observer in &self.0 {
                observer.on_text(agent_id, attempt, delta).await;
            }
        })
    }

    fn on_tool_call<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        call: ToolCallEvent,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            for observer in &self.0 {
                observer.on_tool_call(agent_id, attempt, call.clone()).await;
            }
        })
    }

    fn on_tool_result<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        result: ToolResultEvent,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            for observer in &self.0 {
                observer
                    .on_tool_result(agent_id, attempt, result.clone())
                    .await;
            }
        })
    }

    fn on_turn_settled<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        outcome: TurnOutcome,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            for observer in &self.0 {
                observer
                    .on_turn_settled(agent_id, attempt, outcome.clone())
                    .await;
            }
        })
    }

    fn flush_durably<'a>(&'a self, agent_id: &'a str) -> Io<'a, bool> {
        Box::pin(async move {
            let mut all_flushed = true;
            for observer in &self.0 {
                if !observer.flush_durably(agent_id).await {
                    all_flushed = false;
                }
            }
            all_flushed
        })
    }

    fn written<'a>(&'a self, agent_id: &'a str) -> Io<'a, ()> {
        Box::pin(async move {
            for observer in &self.0 {
                observer.written(agent_id).await;
            }
        })
    }

    fn release_unwritten<'a>(&'a self, agent_id: &'a str) -> Io<'a, bool> {
        Box::pin(async move {
            let mut all_recorded = true;
            for observer in &self.0 {
                if !observer.release_unwritten(agent_id).await {
                    all_recorded = false;
                }
            }
            all_recorded
        })
    }
}
