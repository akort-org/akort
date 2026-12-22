use std::collections::BTreeMap;
use std::sync::Mutex;

use tracing_subscriber::layer::{Context, SubscriberExt};

use super::*;
use crate::plan_engine::verify::VerifyConfig;

type Line = BTreeMap<&'static str, String>;

/// Every event this module's code logged, by field.
#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<Line>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Lines {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        if event.metadata().target() == "akort_daemon::retention" {
            let mut line = Fields(Line::from([(
                "level",
                event.metadata().level().to_string(),
            )]));
            event.record(&mut line);
            self.0.lock().expect("lines").push(line.0);
        }
    }
}

struct Fields(Line);

impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name(), format!("{value:?}"));
    }
}

/// Two events a batch, three batches a pass.
fn small_batches(prune: PruneLimits) -> Limits {
    Limits {
        prune: PruneLimits {
            batch_rows: 2,
            ..prune
        },
        pass_batches: 3,
        pause: Duration::ZERO,
        ..LIMITS
    }
}

#[tokio::test]
async fn a_pass_is_capped_and_logs_one_line_with_what_remains() {
    let lines = Lines::default();
    let subscriber = tracing_subscriber::registry().with(lines.clone());
    let _default = tracing::subscriber::set_default(subscriber);
    // While only one dispatcher exists, a parallel test's thread without it would mute these callsites for all.
    let _second = tracing::Dispatch::new(tracing_subscriber::registry());
    let taken = || std::mem::take(&mut *lines.0.lock().expect("lines"));

    let rig = Rig::open(false);
    rig.say(1..12, 10).await;
    rig.prune_pass(small_batches(KEEP)).await;
    assert_eq!(taken(), Vec::<Line>::new(), "nothing due, nothing logged");

    rig.pass(8 * DAY_MS);
    let before = rig.log();
    let first = rig.prune_pass(small_batches(LIMITS.prune)).await;
    assert_eq!((first.aged.rows, first.more), (6, true));
    let bytes: i64 = before[..6].iter().map(|(_, bytes)| bytes).sum();
    let line = Line::from([
        ("level", "INFO".to_owned()),
        ("message", "pruned the event log".to_owned()),
        ("rows", "6".to_owned()),
        ("bytes", bytes.to_string()),
        ("pruned_through", before[5].0.to_string()),
        ("reason", "\"age\"".to_owned()),
        ("remaining_bytes", rig.logged_bytes().to_string()),
        ("more_due", "true".to_owned()),
    ]);
    assert_eq!(taken(), [line]);

    let by_size = PruneLimits {
        max_logged_bytes: rig.logged_bytes() - 1,
        ..KEEP
    };
    rig.prune_pass(small_batches(by_size)).await;
    assert_eq!(taken()[0]["reason"], "\"size\"");

    let far_over = PruneLimits {
        max_logged_bytes: 0,
        batch_bytes: 1,
        ..KEEP
    };
    rig.prune_pass(small_batches(far_over)).await;
    let warned = taken();
    assert_eq!((warned.len(), warned[0]["level"].as_str()), (1, "WARN"));
    assert_eq!(warned[0]["more_due"], "true");

    rig.say(12..20, 10).await;
    rig.pass(8 * DAY_MS);
    rig.write_sql(
        "CREATE TRIGGER refuse_prune BEFORE DELETE ON event_log BEGIN SELECT RAISE(ABORT, 'refused'); END",
    )
    .await;
    let kept = rig.log();
    rig.prune_pass(small_batches(LIMITS.prune)).await;
    let logged = taken();
    assert_eq!((logged.len(), logged[0]["level"].as_str()), (1, "ERROR"));
    assert!(logged[0]["error"].contains("refused"), "{logged:?}");
    assert_eq!(rig.log(), kept);
}

#[tokio::test]
async fn a_crash_between_batches_continues_where_it_stopped() {
    let mut rig = Rig::open(false);
    rig.say(1..12, 10).await;
    rig.pass(8 * DAY_MS);
    let (before, head, tables) = (rig.log(), rig.daemon.head(), rig.other_tables());
    let first = rig.prune_pass(small_batches(LIMITS.prune)).await;
    assert!(first.more);
    assert_eq!(rig.other_tables(), tables);
    rig.reopen();
    let tables = rig.other_tables();
    let bounds = rig.bounds();
    assert_eq!(bounds.pruned_through, first.pruned_through);
    assert_eq!((bounds.head, rig.daemon.head()), (head, head));
    assert_eq!(rig.log(), before[6..]);
    assert_eq!(rig.logged_bytes(), first.logged_bytes);
    while rig.prune_pass(small_batches(LIMITS.prune)).await.more {}
    assert_eq!(rig.log(), before[before.len() - 1..]);
    assert_eq!(rig.other_tables(), tables);
}

#[tokio::test]
async fn commands_run_between_batches_and_shutdown_ends_the_pass() {
    let rig = Rig::open(false);
    rig.say(1..400, 10).await;
    rig.pass(8 * DAY_MS);
    let slow = Limits {
        prune: PruneLimits {
            batch_rows: 1,
            ..LIMITS.prune
        },
        pass_batches: u32::MAX,
        pause: Duration::from_millis(20),
        ..LIMITS
    };
    let daemon = rig.daemon.clone();
    let pass =
        tokio::spawn(async move { Retention::with_limits(&daemon, slow).pass(&daemon).await });
    for ordinal in 500..505 {
        rig.say(ordinal..ordinal + 1, 10).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!pass.is_finished(), "five commands ran inside one pass");
    rig.daemon.signal_shutdown();
    let pruned = tokio::time::timeout(Duration::from_secs(10), pass).await;
    let pruned = pruned.expect("ends promptly").expect("join");
    assert!(pruned.more && pruned.aged.rows > 0, "{pruned:?}");
    assert_eq!(rig.bounds().pruned_through, pruned.pruned_through);
    assert_eq!(
        rig.prune_pass(slow).await,
        Pruned::default(),
        "no batch after it"
    );
}

#[tokio::test]
async fn the_maintenance_loop_prunes() {
    let rig = Rig::open(false);
    rig.say(1..12, 10).await;
    let handle = crate::maintenance::spawn_maintenance(
        rig.daemon.clone(),
        VerifyConfig::default(),
        crate::maintenance::MIN_MAINTENANCE_INTERVAL,
    );
    rig.pass(8 * DAY_MS);
    let pruned = async {
        while rig.bounds().pruned_through == 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let pruned = tokio::time::timeout(Duration::from_secs(30), pruned).await;
    pruned.expect("pruned within a few ticks");
    rig.daemon.signal_shutdown();
    handle.await.expect("maintenance exits");
}
