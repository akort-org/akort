//! How long a host takes to start, with and without the prepared template: `scripts/test.sh -p akort-demo --run-ignored only --no-capture -E 'test(=start_benchmark)'`.

use std::collections::BTreeMap;
use std::process::Command;
use std::time::Instant;

use akort_demo::DemoHost;

const STARTS: usize = 50;
const MARK: &str = "demo-start";

/// One process: only its first host can use the template, because two hosts of a process must not share an epoch.
#[test]
#[ignore = "one sample of start_benchmark"]
fn start_sample() {
    for _ in 0..2 {
        let asked = Instant::now();
        let host = DemoHost::start();
        let micros = asked.elapsed().as_micros();
        println!("\n{MARK} {micros} {}", host.daemon.stream_epoch());
    }
}

#[test]
#[ignore = "a measurement; run it on a quiet machine"]
fn start_benchmark() {
    let mut epochs = BTreeMap::<String, Vec<u128>>::new();
    for _ in 0..STARTS {
        let mut sample = Command::new(std::env::current_exe().expect("this program"));
        sample.args(["--exact", "start_sample", "--ignored", "--nocapture"]);
        let ended = sample.output().expect("run a sample");
        assert!(ended.status.success(), "{ended:?}");
        let text = String::from_utf8(ended.stdout).expect("UTF-8");
        let starts = text.lines().filter_map(|line| line.strip_prefix(MARK));
        for start in starts {
            let (micros, epoch) = start.trim().split_once(' ').expect("time and epoch");
            let micros = micros.parse().expect("a number");
            epochs.entry(epoch.to_owned()).or_default().push(micros);
        }
    }
    // Every copy of the template has its epoch; a host that seeds anew makes its own.
    let (template, anew): (Vec<_>, Vec<_>) = epochs.into_values().partition(|all| all.len() > 1);
    report("from the prepared template", template.concat());
    report("seeded anew", anew.concat());
}

fn report(how: &str, mut micros: Vec<u128>) {
    micros.sort_unstable();
    match micros.get(micros.len() / 2) {
        Some(median) => {
            let (count, median) = (micros.len(), *median as f64 / 1000.0);
            println!("{how}: median {median:.1} ms of {count} starts");
        }
        None => println!("{how}: no start"),
    }
}
