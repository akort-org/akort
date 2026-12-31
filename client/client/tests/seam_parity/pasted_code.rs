//! Sign-ins that end with a pasted code: one table of steps, run on the demo host and on the daemon over a fake CLI.

use std::os::unix::fs::PermissionsExt;

use akort_client::ShadowBackend;
use akort_daemon_kernel::identity::Actor;
use akort_daemon_kernel::login_files::LocalLoginCommand;
use akort_daemon_routing::routing::accounts::{self, LocalLoginConfig};
use v1::AccountLoginState as S;

use super::*;

const PROVIDER: &str = "antigravity";
const GOOD: Option<&str> = Some("4/0AbPastedCode-77_z");
const BAD: Option<&str> = Some(REJECTED_SIGN_IN_CODE);
const LINK_HOST: &str = "https://accounts.google.com/";

const NOT_YOURS: &str =
    "not found: No sign-in that you started on this device is waiting for a code.";
const CODE_USED: &str =
    "This sign-in takes only one code and is finishing now. If it fails, start again.";
const ALREADY_ENDED: &str = "This sign-in has already ended. Start again.";

/// Signs in as an email of its own per account, with new tokens each time; `$HOLD` keeps it from finishing.
const CLI: &str = r#"printf 'Open:\n  https://accounts.google.com/o/oauth2/auth?state=x\nCode: '
IFS= read -r code || exit 9
while [ -e "$HOLD" ]; do sleep 0.01; done
[ "$code" = "$BAD" ] && exit 1
umask 077
me=${HOME##*/}
mkdir -p "$HOME/antigravity-acp"
printf '{"token":{"access_token":"a-%s","refresh_token":"r-%s"},"auth_method":"consumer","id_token_email":"%s@x.test"}' "$me-$$" "$me-$$" "$me" > "$HOME/antigravity-acp/antigravity-oauth-token"
"#;

#[derive(Debug, Clone, Copy)]
enum Who {
    Me,
    /// The owner on a second device.
    OtherDesktop,
    /// A paired device, which is not the owner.
    Phone,
}

impl Who {
    fn device(self) -> &'static str {
        match self {
            Self::Me => common::DEVICE,
            Self::OtherDesktop => "desktop-local",
            Self::Phone => "phone",
        }
    }

    fn actor(self) -> Actor {
        match self {
            Self::Me | Self::OtherDesktop => Actor::owner_with("owner", self.device()),
            Self::Phone => Actor::device("owner", self.device()),
        }
    }
}

/// Sign-ins are named by their place in the order of starts.
#[derive(Debug, Clone, Copy)]
enum Step {
    Start(Who, &'static str, &'static str),
    /// A sign-in without a name; the source is the account it signs in to again.
    StartUnnamed(&'static str, &'static str),
    /// Adds a local account with this id some other way.
    Add(&'static str),
    /// The same with the login of another account.
    AddLoginOf(&'static str, &'static str),
    /// Refused for its callback address.
    StartInvalid(&'static str),
    Ask(Who, usize, Option<&'static str>),
    AskUnknown(Option<&'static str>),
    Until(usize, S),
    /// Sends the request that started it again.
    Receipt(usize),
    Accounts,
    /// The next sign-in that gets its code does not finish until `LetGo`.
    Hold,
    LetGo,
}

enum Host {
    Demo(ShadowBackend, ShadowControls),
    Real(Live),
}

type AccountRow = (String, String, u32, bool);

struct Run {
    host: Host,
    /// What the host listed before any sign-in.
    seeded: Vec<AccountRow>,
    started: Vec<(Who, v1::LaunchLocalAccountLoginRequest)>,
    held: Option<oneshot::Sender<()>>,
}

impl Run {
    async fn new(kind: Kind) -> Self {
        let host = match kind {
            Kind::Shadow => {
                let (backend, controls) = ShadowBackend::atlas();
                Host::Demo(backend, controls)
            }
            Kind::Grpc => Host::Real(Live::start_with(None).await),
        };
        if let Host::Real(live) = &host {
            let cli = live.dir.join("cli");
            let hold = Self::hold_file(live);
            let head = format!(
                "#!/bin/sh\nHOLD='{}'\nBAD='{REJECTED_SIGN_IN_CODE}'\n",
                hold.display()
            );
            std::fs::write(&cli, head + CLI).unwrap();
            std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
            let command = |binary: PathBuf| LocalLoginCommand {
                binary,
                args: Vec::new(),
            };
            let commands = [
                (PROVIDER.to_owned(), command(cli)),
                ("codex".to_owned(), command("true".into())),
            ];
            let config = LocalLoginConfig {
                commands: commands.into(),
                timeout: std::time::Duration::from_secs(15),
            };
            accounts::set_local_login_config(live.daemon.state_dir(), config);
        }
        let mut run = Self {
            host,
            seeded: Vec::new(),
            started: Vec::new(),
            held: None,
        };
        run.seeded = run.listed().await;
        let ids: Vec<_> = run.seeded.iter().map(|row| row.0.as_str()).collect();
        assert_eq!(
            ids,
            [
                ACCOUNT_ANTIGRAVITY_MAIN,
                ACCOUNT_CLAUDE_MAX,
                ACCOUNT_CLAUDE_TEAM,
                ACCOUNT_NORTH,
                ACCOUNT_CODEX_TEAM,
                ACCOUNT_CODEX_STUDIO,
                ACCOUNT_STUDIO_GPU,
            ]
        );
        run
    }

    fn hold_file(live: &Live) -> PathBuf {
        live.dir.join("hold")
    }

    async fn submit(&self, who: Who, request: v1::LaunchLocalAccountLoginRequest) -> String {
        let answer = match &self.host {
            Host::Demo(backend, _) => {
                let client = backend.clone().with_device_id(who.device());
                within(client.launch_local_account_login(request)).await
            }
            Host::Real(live) => within(live.daemon.submit(&who.actor(), request))
                .await
                .map_err(ClientError::from),
        };
        match answer {
            Ok(receipt) => seen_receipt(&receipt),
            Err(error) => error.to_string(),
        }
    }

    async fn start(
        &mut self,
        who: Who,
        provider: &str,
        name: &str,
        callback: Option<&str>,
    ) -> String {
        let mut meta = m(env(), 0);
        meta.as_mut().unwrap().device_id = who.device().into();
        let request = v1::LaunchLocalAccountLoginRequest {
            meta,
            provider_key: provider.into(),
            account_name: Some(name.into()),
            callback_uri: callback.map(str::to_owned),
            ..Default::default()
        };
        self.started.push((who, request.clone()));
        self.submit(who, request).await
    }

    async fn ask(
        &self,
        who: Who,
        id: &str,
        code: Option<&str>,
    ) -> Result<(S, String), ClientError> {
        let request = v1::ContinueAccountLoginRequest {
            target: Some(env()),
            client_request_id: id.into(),
            code: code.map(str::to_owned),
        };
        let told = match &self.host {
            Host::Demo(backend, _) => {
                let client = backend.clone().with_device_id(who.device());
                within(client.continue_account_login(request)).await?
            }
            Host::Real(live) => {
                let actor = who.actor();
                within(live.daemon.continue_account_login(&actor, request)).await?
            }
        };
        let link = match told.sign_in_url.starts_with(LINK_HOST) {
            true => LINK_HOST.to_owned(),
            false => told.sign_in_url.clone(),
        };
        Ok((told.state(), link))
    }

    fn id(&self, at: usize) -> &str {
        let meta = self.started[at].1.meta.as_ref();
        &meta.unwrap().client_request_id
    }

    async fn asked(&self, who: Who, id: &str, code: Option<&str>) -> String {
        match self.ask(who, id, code).await {
            Ok((state, link)) => format!("{state:?} {link}").trim_end().to_owned(),
            Err(error) => error.to_string(),
        }
    }

    async fn until(&self, at: usize, wanted: S) -> String {
        let who = self.started[at].0;
        let reached = async {
            while self.ask(who, self.id(at), None).await.expect("its own").0 != wanted {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        within(reached).await;
        self.asked(who, self.id(at), None).await
    }

    async fn start_unnamed(&mut self, provider: &str, source_id: &str) -> String {
        let request = v1::LaunchLocalAccountLoginRequest {
            meta: m(env(), 0),
            provider_key: provider.into(),
            source_id: source_id.into(),
            ..Default::default()
        };
        self.started.push((Who::Me, request.clone()));
        self.submit(Who::Me, request).await
    }

    async fn add(&self, id: &str, login: &str) -> String {
        let source = v1::AccountSource {
            harness_key: PROVIDER.into(),
            upstream_identity: format!("up-{login}"),
            home_path: None,
            ..local_source(id, std::path::Path::new("/unused"))
        };
        let request = v1::AddAccountSourceRequest {
            meta: m(env(), 0),
            source: Some(source),
            import_source_path: None,
            ..Default::default()
        };
        let answer = match &self.host {
            Host::Demo(backend, _) => {
                let client = backend.clone().with_device_id(common::DEVICE);
                within(client.add_account_source(request)).await
            }
            Host::Real(live) => within(live.daemon.submit(&Who::Me.actor(), request))
                .await
                .map_err(ClientError::from),
        };
        match answer {
            Ok(receipt) => seen_receipt(&receipt),
            Err(error) => error.to_string(),
        }
    }

    async fn listed(&self) -> Vec<AccountRow> {
        let request = v1::ListAccountSourcesRequest::default();
        let listed = match &self.host {
            Host::Demo(backend, _) => within(backend.list_account_sources(request)).await,
            Host::Real(live) => {
                let owner = Actor::owner();
                let read = live.daemon.read_account_sources(&owner, request);
                within(read).await.map_err(ClientError::from)
            }
        };
        let rows = listed.expect("listed").rows.into_iter();
        rows.map(|row| (rid(&row.r#ref), row.label, row.priority, row.enabled))
            .collect()
    }

    /// The accounts added since the start; the seeded ones must still be listed unchanged.
    async fn accounts(&self) -> String {
        let (seeded, added): (Vec<_>, Vec<_>) = self
            .listed()
            .await
            .into_iter()
            .partition(|row| self.seeded.contains(row));
        assert_eq!(seeded, self.seeded);
        format!("{added:?}")
    }

    async fn step(&mut self, step: Step) -> String {
        match step {
            Step::Start(who, provider, name) => self.start(who, provider, name, None).await,
            Step::StartUnnamed(provider, source_id) => {
                self.start_unnamed(provider, source_id).await
            }
            Step::Add(id) => self.add(id, id).await,
            Step::AddLoginOf(id, other) => self.add(id, other).await,
            Step::StartInvalid(name) => {
                self.start(Who::Me, PROVIDER, name, Some("not a uri")).await
            }
            Step::Ask(who, at, code) => self.asked(who, self.id(at), code).await,
            Step::AskUnknown(code) => {
                let id = akort_proto::new_request_id();
                self.asked(Who::Me, &id, code).await
            }
            Step::Until(at, wanted) => self.until(at, wanted).await,
            Step::Receipt(at) => {
                let (who, request) = self.started[at].clone();
                self.submit(who, request).await
            }
            Step::Accounts => self.accounts().await,
            Step::Hold => {
                match &self.host {
                    Host::Demo(_, controls) => self.held = Some(controls.hold_next_sign_in()),
                    Host::Real(live) => std::fs::write(Self::hold_file(live), "").unwrap(),
                }
                String::new()
            }
            Step::LetGo => {
                match &self.host {
                    Host::Demo(..) => self.held.take().unwrap().send(()).unwrap(),
                    Host::Real(live) => std::fs::remove_file(Self::hold_file(live)).unwrap(),
                }
                String::new()
            }
        }
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        if let Host::Real(live) = &self.host {
            accounts::clear_local_login_config(live.daemon.state_dir());
        }
    }
}

/// All of a receipt but its request, its time and the made-up id of the session.
fn seen_receipt(receipt: &v1::Receipt) -> String {
    let place = |r: &v1::Ref| match r.kind.as_str() {
        "local_account_login" => r.kind.clone(),
        kind => format!("{kind}/{}", r.id),
    };
    let issue = receipt.issue.as_ref().map(|issue| {
        let named = [&issue.winner, &issue.blockers].map(|r| r.as_ref().map(place));
        (issue.code(), named, issue.blocker_count)
    });
    let result = receipt.result.as_ref().map(place);
    format!(
        "{:?} r{} {result:?} {issue:?}",
        phase(receipt),
        receipt.revision
    )
}

/// Runs `steps` on both hosts; the answers are equal, and each listed one has the given text in it.
async fn table(steps: &[(Step, &str)]) {
    let mut seen = Vec::new();
    for kind in [Kind::Shadow, Kind::Grpc] {
        let mut run = Run::new(kind).await;
        let mut answers = Vec::new();
        for (at, (step, expected)) in steps.iter().enumerate() {
            let answer = run.step(*step).await;
            assert!(
                answer.contains(expected),
                "{kind:?} step {at} {step:?}: {answer:?} has no {expected:?}"
            );
            answers.push(answer);
        }
        seen.push(answers);
    }
    for (at, (demo, real)) in seen[0].iter().zip(&seen[1]).enumerate() {
        assert_eq!(demo, real, "step {at} {:?}", steps[at].0);
    }
}

use self::Step::{
    Accounts, Add, AddLoginOf, Ask, AskUnknown, Hold, LetGo, Receipt, Start, StartInvalid,
    StartUnnamed, Until,
};
use self::Who::{Me, OtherDesktop, Phone};

const WORK_ADDED: &str = "Completed r1 Some(\"account_sources/antigravity-work\")";
const WAITS: &str = "AwaitingCode https://accounts.google.com/";

#[tokio::test]
async fn a_good_code_adds_the_account() {
    table(&[
        (Start(Me, PROVIDER, "Work"), "Accepted"),
        (Accounts, "[]"),
        (Until(0, S::AwaitingCode), WAITS),
        (Receipt(0), "Accepted r1 Some(\"local_account_login\")"),
        (Ask(Me, 0, GOOD), "Finishing"),
        (Until(0, S::Ended), "Ended"),
        (Receipt(0), WORK_ADDED),
        (Accounts, "antigravity-work"),
        (Ask(Me, 0, GOOD), ALREADY_ENDED),
        (Start(Me, PROVIDER, "work"), "RevisionConflict"),
        (Start(Me, PROVIDER, "Private"), "Accepted"),
        (Until(2, S::AwaitingCode), WAITS),
        (Ask(Me, 2, GOOD), "Finishing"),
        (Until(2, S::Ended), "Ended"),
        (Receipt(2), "Completed"),
        (Accounts, "\"Private\", 102, true"),
    ])
    .await;
}

#[tokio::test]
async fn a_bad_code_fails_the_sign_in_and_frees_its_name() {
    table(&[
        (Start(Me, PROVIDER, "Work"), "Accepted"),
        (Until(0, S::AwaitingCode), WAITS),
        (Ask(Me, 0, BAD), "Finishing"),
        (Until(0, S::Ended), "Ended"),
        (Receipt(0), "Failed r0 None Some((ProviderFailure"),
        (Accounts, "[]"),
        (Ask(Me, 0, GOOD), ALREADY_ENDED),
        (Start(Me, PROVIDER, "Work"), "Accepted"),
        (Until(1, S::AwaitingCode), WAITS),
        (Ask(Me, 1, GOOD), "Finishing"),
        (Until(1, S::Ended), "Ended"),
        (Receipt(1), WORK_ADDED),
    ])
    .await;
}

#[tokio::test]
async fn only_the_owner_device_that_started_it_may_ask() {
    let owner_only = "ContinueAccountLogin is restricted to the owner";
    table(&[
        (Start(Me, PROVIDER, "Work"), "Accepted"),
        (Until(0, S::AwaitingCode), WAITS),
        (Ask(OtherDesktop, 0, None), NOT_YOURS),
        (Ask(OtherDesktop, 0, GOOD), NOT_YOURS),
        (
            Start(Phone, PROVIDER, "Work"),
            "paired device is not authorized for owner-only command LaunchLocalAccountLoginRequest",
        ),
        (Ask(Phone, 0, None), owner_only),
        (Ask(Phone, 0, GOOD), owner_only),
        (Ask(Phone, 0, Some("two\nlines")), owner_only),
        (AskUnknown(None), NOT_YOURS),
        (AskUnknown(GOOD), NOT_YOURS),
        (Ask(Me, 0, Some("two\nlines")), "one line of printable"),
        (
            Start(OtherDesktop, PROVIDER, "Work"),
            "Rejected r0 None Some((GateBlocked, [None, Some(\"account_sources/antigravity-work\")]",
        ),
        (Ask(Me, 0, None), WAITS),
        (Start(Me, "codex", "Work"), "Accepted"),
        (Ask(Me, 3, None), NOT_YOURS),
        (Ask(Me, 3, GOOD), NOT_YOURS),
    ])
    .await;
}

#[tokio::test]
async fn a_sign_in_that_has_its_code_takes_no_other_and_is_not_replaced() {
    table(&[
        (Hold, ""),
        (Start(Me, PROVIDER, "Work"), "Accepted"),
        (Until(0, S::AwaitingCode), WAITS),
        (Ask(Me, 0, GOOD), "Finishing"),
        (Ask(Me, 0, GOOD), CODE_USED),
        (Ask(Me, 0, BAD), CODE_USED),
        (Ask(Me, 0, None), "Finishing"),
        (Accounts, "[]"),
        (Start(Me, PROVIDER, "Work"), "GateBlocked"),
        (Ask(Me, 0, None), "Finishing"),
        (LetGo, ""),
        (Until(0, S::Ended), "Ended"),
        (Receipt(0), WORK_ADDED),
    ])
    .await;
}

#[tokio::test]
async fn a_new_sign_in_replaces_the_one_that_waits() {
    table(&[
        (Start(Me, PROVIDER, "Work"), "Accepted"),
        (Until(0, S::AwaitingCode), WAITS),
        (StartInvalid("Work"), "Rejected"),
        (Ask(Me, 0, None), WAITS),
        (Start(Me, PROVIDER, " WORK "), "Accepted"),
        (Ask(Me, 0, None), "Ended"),
        (Receipt(0), "Failed r0 None Some((ProviderFailure"),
        (Ask(Me, 0, GOOD), ALREADY_ENDED),
        (Until(2, S::AwaitingCode), WAITS),
        (Ask(Me, 2, GOOD), "Finishing"),
        (Until(2, S::Ended), "Ended"),
        (Receipt(2), "Completed"),
        (Accounts, "antigravity-work"),
    ])
    .await;
}

/// Such receipts stay accepted on both hosts, so only the poll says that the sign-in ended.
#[tokio::test]
async fn a_sign_in_without_an_account_takes_a_code_too() {
    table(&[
        (StartUnnamed(PROVIDER, ""), "Accepted"),
        (StartUnnamed(PROVIDER, ""), "Accepted"),
        (Until(0, S::AwaitingCode), WAITS),
        (Until(1, S::AwaitingCode), WAITS),
        (Ask(OtherDesktop, 0, None), NOT_YOURS),
        (Ask(Me, 0, BAD), "Finishing"),
        (Until(0, S::Ended), "Ended"),
        (Receipt(0), "Accepted"),
        (Ask(Me, 1, GOOD), "Finishing"),
        (Until(1, S::Ended), "Ended"),
        (Receipt(1), "Accepted"),
        (Ask(Me, 1, GOOD), ALREADY_ENDED),
        (Accounts, "[]"),
        (StartUnnamed("codex", ""), "Accepted"),
        (Ask(Me, 2, None), NOT_YOURS),
        (StartUnnamed("", "gone"), "NotFound"),
    ])
    .await;
}

const RUNS_ALREADY: &str =
    "Rejected r0 None Some((GateBlocked, [None, Some(\"account_sources/antigravity-work\")]";

#[tokio::test]
async fn a_renewal_settles_its_receipt_and_keeps_the_account() {
    const WORK: Step = StartUnnamed("", "antigravity-work");
    table(&[
        (Start(Me, PROVIDER, "Work"), "Accepted"),
        (Until(0, S::AwaitingCode), WAITS),
        (Ask(Me, 0, GOOD), "Finishing"),
        (Until(0, S::Ended), "Ended"),
        (WORK, "Accepted r1 Some(\"local_account_login\")"),
        (Until(1, S::AwaitingCode), WAITS),
        (Start(Me, PROVIDER, "Work"), "RevisionConflict"),
        (Ask(Me, 1, None), WAITS),
        (WORK, "Accepted"),
        (Until(1, S::Ended), "Ended"),
        (Receipt(1), "Failed r0 None Some((ProviderFailure"),
        (Ask(Me, 1, GOOD), ALREADY_ENDED),
        (Until(3, S::AwaitingCode), WAITS),
        (Start(Me, PROVIDER, "Private"), "Accepted"),
        (Until(4, S::AwaitingCode), WAITS),
        (Hold, ""),
        (Ask(Me, 3, GOOD), "Finishing"),
        (Ask(Me, 3, GOOD), CODE_USED),
        (WORK, RUNS_ALREADY),
        (Ask(Me, 4, None), WAITS),
        (LetGo, ""),
        (Until(3, S::Ended), "Ended"),
        (Receipt(3), WORK_ADDED),
        (WORK, "Accepted"),
        (Until(6, S::AwaitingCode), WAITS),
        (Ask(Me, 6, BAD), "Finishing"),
        (Until(6, S::Ended), "Ended"),
        (Receipt(6), "Failed r0 None Some((ProviderFailure"),
        (Accounts, "[(\"antigravity-work\", \"Work\", 101, true)]"),
        (Ask(Me, 4, GOOD), "Finishing"),
        (Until(4, S::Ended), "Ended"),
        (Accounts, "\"Private\", 102, true"),
    ])
    .await;
}

#[tokio::test]
async fn an_account_whose_name_is_signing_in_is_not_added() {
    let blocked =
        "Rejected r0 None Some((GateBlocked, [None, Some(\"account_sources/antigravity-work\")]";
    table(&[
        (Start(Me, PROVIDER, "Work"), "Accepted"),
        (Until(0, S::AwaitingCode), WAITS),
        (Add("antigravity-work"), blocked),
        (Ask(Me, 0, None), WAITS),
        (Hold, ""),
        (Ask(Me, 0, BAD), "Finishing"),
        (Add("antigravity-work"), blocked),
        (LetGo, ""),
        (Until(0, S::Ended), "Ended"),
        (Add("antigravity-work"), "Completed"),
        (Add("antigravity-work"), "RevisionConflict"),
        (Start(Me, PROVIDER, "Private"), "Accepted"),
        (Until(1, S::AwaitingCode), WAITS),
        (
            // The account that has the login comes before the name that is signing in.
            AddLoginOf("antigravity-private", "antigravity-work"),
            RUNS_ALREADY,
        ),
    ])
    .await;
}

/// `Add` adds Antigravity accounts, so these ids belong to accounts of another harness.
#[tokio::test]
async fn an_id_that_has_a_source_is_taken_for_every_harness() {
    table(&[
        (Add("codex-team"), "RevisionConflict"),
        (Start(Me, "codex", "Team"), "RevisionConflict"),
        (Add("codex-work"), "Completed"),
        (Start(Me, "codex", "Work"), "RevisionConflict"),
        (Accounts, "[(\"codex-work\", "),
    ])
    .await;
}
