//! Asks every account of a provider for its own models and merges the answers.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Arc;

use akort_daemon_kernel::provider_catalog::{AccountModels, DiscoveredModel};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::provider::ModelListing;

/// How many accounts of one listing are asked at the same time.
pub const ASKED_AT_ONCE: usize = 8;

/// What one account's server listed, and why that may not be all of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Served {
    pub models: Vec<DiscoveredModel>,
    pub problem: Option<String>,
}

pub enum Question<F> {
    Ask(F),
    /// The account cannot be asked: why, and what that says about its models.
    Skip(&'static str, AccountModels),
}

/// One listing out of one question per account; it has no models when nobody named any.
pub async fn ask_accounts<F>(questions: Vec<(String, Question<F>)>) -> ModelListing
where
    F: Future<Output = Result<Served, String>> + Send + 'static,
{
    let turns = Arc::new(Semaphore::new(ASKED_AT_ONCE));
    let mut asked = JoinSet::new();
    let mut answers = Vec::with_capacity(questions.len());
    for (index, (account, question)) in questions.into_iter().enumerate() {
        let unanswered = match question {
            Question::Skip(reason, models) => (Vec::new(), models, Some(reason.to_owned())),
            Question::Ask(ask) => {
                let turns = turns.clone();
                asked.spawn(async move {
                    let _turn = turns.acquire_owned().await;
                    (index, ask.await)
                });
                let aborted = Some("asking its server was aborted".to_owned());
                (Vec::new(), AccountModels::Failed, aborted)
            }
        };
        answers.push((account, unanswered));
    }
    while let Some(joined) = asked.join_next().await {
        if let Ok((index, served)) = joined {
            answers[index].1 = judge(served);
        }
    }
    merge(answers)
}

type Judged = (Vec<DiscoveredModel>, AccountModels, Option<String>);

fn judge(answer: Result<Served, String>) -> Judged {
    let Served { models, problem } = match answer {
        Ok(served) => served,
        Err(problem) => return (Vec::new(), AccountModels::Failed, Some(problem)),
    };
    let keys = models.iter().map(|model| model.model_key.clone()).collect();
    let served = match problem {
        None => AccountModels::Exactly(keys),
        Some(_) => AccountModels::AtLeast(keys),
    };
    (models, served, problem)
}

fn merge(answers: Vec<(String, Judged)>) -> ModelListing {
    let (mut models, mut degraded) = (Vec::new(), Vec::new());
    let (mut accounts, mut seen) = (BTreeMap::new(), BTreeSet::new());
    for (account, (named, served, problem)) in answers {
        degraded.extend(problem.map(|problem| format!("account {account}: {problem}")));
        let new = |model: &DiscoveredModel| seen.insert(model.model_key.clone());
        models.extend(named.into_iter().filter(new));
        accounts.insert(account, served);
    }
    ModelListing {
        models,
        degraded,
        accounts: Some(accounts),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[tokio::test]
    async fn at_most_eight_accounts_are_asked_at_once_and_each_is_asked() {
        let (now, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let questions = (0..30)
            .map(|index| {
                let (now, most) = (now.clone(), most.clone());
                let ask = async move {
                    most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    for _ in 0..5 {
                        tokio::task::yield_now().await;
                    }
                    now.fetch_sub(1, Ordering::SeqCst);
                    Err::<Served, _>("down".to_owned())
                };
                (format!("a{index}"), Question::Ask(ask))
            })
            .collect();
        let listing = ask_accounts(questions).await;
        assert_eq!(listing.degraded.len(), 30);
        assert_eq!(most.load(Ordering::SeqCst), ASKED_AT_ONCE);
    }
}
