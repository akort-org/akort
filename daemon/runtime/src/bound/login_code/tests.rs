use std::time::Duration;

use akort_daemon_routing::routing::accounts::{
    LocalLoginOutcome, LocalLoginStatus, claim_login, end_login,
};
use tokio::io::{DuplexStream, duplex};
use tonic::Code;

use super::*;
use crate::daemon::test_support::account_port::FakeAccountPort;
use crate::routing::accounts::test_support::Dir;

const HOSTS: &[&str] = &["accounts.test"];
const PASTES: Option<LoginStyle> = Some(LoginStyle::PasteCode { url_hosts: HOSTS });
const LINK: &str = "https://accounts.test/auth?state=x";
const CODE: &str = "4/a code";
const ACCOUNT: &str = "claude-work";
const LIMIT: Duration = Duration::from_secs(10);

/// A sign-in of the owner under a state dir that no other test uses.
struct SignIn {
    dir: PathBuf,
    request: String,
    session: String,
    shutdown: watch::Sender<bool>,
}

impl SignIn {
    fn new() -> Self {
        let request = akort_proto::new_request_id();
        Self {
            dir: PathBuf::from(format!("/no-such-state/{request}")),
            session: format!("s-{request}"),
            request,
            shutdown: watch::channel(false).0,
        }
    }

    fn claim(&self, session: &str) -> bool {
        let status = LocalLoginStatus {
            session_id: session.into(),
            source_id: String::new(),
            provider: "claude".into(),
            isolated_home: PathBuf::new(),
            outcome: LocalLoginOutcome::Running,
        };
        claim_login(self.dir.clone(), status)
    }

    fn open(&self) -> LoginCode {
        let code = self.open_unconfirmed();
        assert_eq!(code.link_hosts(PASTES), Some(HOSTS));
        code
    }

    fn open_unconfirmed(&self) -> LoginCode {
        assert!(self.claim(&self.session));
        LoginCode::open(
            &self.dir,
            &Actor::owner(),
            &self.request,
            &self.session,
            Some(ACCOUNT),
            self.shutdown.subscribe(),
        )
    }

    fn ask(&self, code: Option<&str>) -> Result<v1::ContinueAccountLoginResponse, Status> {
        self.ask_as(&Actor::owner(), code)
    }

    fn ask_as(
        &self,
        actor: &Actor,
        code: Option<&str>,
    ) -> Result<v1::ContinueAccountLoginResponse, Status> {
        let code = code.map(|code| Zeroizing::new(code.to_owned()));
        answer(&self.dir, actor, &self.request, code)
    }

    fn state(&self) -> (v1::AccountLoginState, String) {
        let answer = self.ask(None).expect("the starter may ask");
        (answer.state(), answer.sign_in_url)
    }

    fn refusal(&self, code: Option<&str>) -> (Code, String) {
        let refused = self.ask(code).expect_err("refused");
        (refused.code(), refused.message().to_owned())
    }

    fn entry_exists(&self) -> bool {
        let starter = Starter::new(&self.dir, &Actor::owner(), &self.request);
        ENTRIES.lock().contains_key(&starter)
    }

    async fn reaches(&self, wanted: v1::AccountLoginState) {
        let reached = async {
            while self.state().0 != wanted {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(LIMIT, reached).await.expect("in time");
    }
}

fn gone() -> (Code, String) {
    (Code::NotFound, NOT_YOURS.into())
}

fn refused(text: &str) -> (Code, String) {
    (Code::FailedPrecondition, text.into())
}

type Talking = tokio::task::JoinHandle<Result<(), &'static str>>;

/// The CLI's ends of both pipes, and the talk that serves the others.
fn talking(code: &Arc<LoginCode>) -> (DuplexStream, DuplexStream, Talking) {
    let (to, stdin) = duplex(64);
    let (stdout, from) = duplex(1024);
    let code = Arc::clone(code);
    let talk = tokio::spawn(async move { code.talk(HOSTS, to, from).await });
    (stdin, stdout, talk)
}

async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(LIMIT, future).await.expect("in time")
}

#[tokio::test]
async fn one_code_goes_from_the_starter_to_the_cli() {
    use v1::AccountLoginState as S;

    let sign_in = SignIn::new();
    let code = Arc::new(sign_in.open());
    assert_eq!(sign_in.state(), (S::Starting, String::new()));
    assert_eq!(sign_in.refusal(Some(CODE)), refused(TOO_EARLY));
    assert_eq!(
        sign_in.state().0,
        S::Starting,
        "an early code changes nothing"
    );

    let (mut stdin, mut stdout, talk) = talking(&code);
    let text = format!("Open {LINK}\nCode: ");
    stdout.write_all(text.as_bytes()).await.unwrap();
    within(sign_in.reaches(S::AwaitingCode)).await;
    assert_eq!(sign_in.state(), (S::AwaitingCode, LINK.into()));
    assert_eq!(
        sign_in.state(),
        (S::AwaitingCode, LINK.into()),
        "asked again"
    );

    let sent = sign_in.ask(Some(CODE)).unwrap();
    assert_eq!(
        (sent.state(), sent.sign_in_url.as_str()),
        (S::Finishing, "")
    );
    assert_eq!(sign_in.refusal(Some("another")), refused(CODE_USED));
    let mut got = String::new();
    within(stdin.read_to_string(&mut got)).await.unwrap();
    assert_eq!(got, format!("{CODE}\n"), "one line, then the end of stdin");

    // Far more than the pipe holds: it is still read, so the CLI cannot block.
    within(stdout.write_all(&vec![b'x'; 200 * 1024]))
        .await
        .unwrap();
    drop(stdout);
    talk.abort();
    assert!(within(talk).await.unwrap_err().is_cancelled());

    code.finish().unwrap();
    assert_eq!(sign_in.state(), (S::Finishing, String::new()));
    drop(code);
    assert_eq!(sign_in.state(), (S::Ended, String::new()));
    assert_eq!(sign_in.refusal(Some(CODE)), refused(ALREADY_ENDED));
}

#[tokio::test]
async fn the_end_takes_the_link_and_the_place_of_the_code_away() {
    let sign_in = SignIn::new();
    let code = Arc::new(sign_in.open());
    let (mut stdin, mut stdout, talk) = talking(&code);
    stdout
        .write_all(format!("{LINK}\n").as_bytes())
        .await
        .unwrap();
    within(sign_in.reaches(v1::AccountLoginState::AwaitingCode)).await;
    code.finish().unwrap();
    let (state, link) = sign_in.state();
    assert_eq!(state, v1::AccountLoginState::Finishing);
    assert_eq!(link, "");
    assert_eq!(sign_in.refusal(Some(CODE)), refused(CODE_USED));
    let mut got = Vec::new();
    within(stdin.read_to_end(&mut got)).await.unwrap();
    assert!(got.is_empty());
    talk.abort();
}

#[tokio::test]
async fn too_much_output_without_a_link_fails_and_a_closed_one_waits_for_the_exit() {
    let sign_in = SignIn::new();
    let code = Arc::new(sign_in.open());
    let (_stdin, mut stdout, talk) = talking(&code);
    // The talk may end before the last byte is taken.
    let _ = within(stdout.write_all(&vec![b' '; link::MAX_SEARCHED_BYTES + 1])).await;
    assert_eq!(within(talk).await.unwrap(), Err(NO_LINK));

    let (mut stdin, stdout, talk) = talking(&code);
    drop(stdout);
    assert_eq!(within(stdin.read(&mut [0; 8])).await.unwrap(), 0);
    assert!(!talk.is_finished());
    assert!(replace(&sign_in.dir, &Actor::owner(), ACCOUNT).is_some());
    assert_eq!(within(talk).await.unwrap(), Err(REPLACED));
}

#[test]
fn a_stranger_a_wrong_id_and_a_browser_sign_in_get_one_answer() {
    let sign_in = SignIn::new();
    let _code = sign_in.open();
    let others = [
        Actor::owner_with("owner", "another-device"),
        Actor::owner_with("another-owner", "desktop-local"),
    ];
    let unknown = SignIn::new();
    for text in [None, Some(CODE)] {
        for other in &others {
            let refused = sign_in.ask_as(other, text).unwrap_err();
            assert_eq!((refused.code(), refused.message().to_owned()), gone());
        }
        assert_eq!(unknown.refusal(text), gone());
    }
    let elsewhere = answer(
        Path::new("/no-such-state"),
        &Actor::owner(),
        &sign_in.request,
        None,
    );
    assert_eq!(elsewhere.unwrap_err().code(), Code::NotFound);

    let sign_in = SignIn::new();
    let code = sign_in.open_unconfirmed();
    assert_eq!(sign_in.refusal(None), gone(), "its style is not known yet");
    assert_eq!(code.link_hosts(Some(LoginStyle::OpensBrowser)), None);
    assert_eq!(sign_in.refusal(None), gone());
    assert_eq!(sign_in.refusal(Some(CODE)), gone());
    code.finish().unwrap();
    drop(code);
    assert_eq!(sign_in.refusal(None), gone(), "also after its end");
}

#[test]
fn an_ended_sign_in_is_forgotten_with_its_session() {
    let ended = SignIn::new();
    drop(ended.open());
    end_login(&ended.dir, &ended.session, LocalLoginOutcome::Succeeded);
    let running = SignIn::new();
    let _code = running.open();
    assert_eq!(ended.state().0, v1::AccountLoginState::Ended);

    // `LocalLogins` keeps 256 sessions and drops the oldest ended one first.
    for n in 0..512 {
        let session = format!("{}-{n}", ended.session);
        assert!(ended.claim(&session));
        end_login(&ended.dir, &session, LocalLoginOutcome::Succeeded);
    }
    let next = SignIn::new();
    let _next = next.open();
    assert!(!ended.entry_exists());
    assert_eq!(ended.refusal(None), gone());
    assert_eq!(ended.refusal(Some(CODE)), gone());
    assert_eq!(running.state().0, v1::AccountLoginState::Starting);
}

#[test]
fn a_saved_login_must_be_one_its_provider_can_use() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let dir = Dir::new();
    let home = dir.0.join("signed-in");
    let folder = home.join("kept");
    std::fs::create_dir_all(&folder).unwrap();
    for level in [&home, &folder] {
        std::fs::set_permissions(level, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let uid = std::fs::metadata(&home).unwrap().uid();
    let port = FakeAccountPort::signing_in("exit 0");
    let check = || check_saved(&port, "claude", &home, uid, &LoginSnapshot::default());
    assert_eq!(check(), Err(NOTHING_SAVED), "no file");
    std::fs::write(folder.join("first"), "").unwrap();
    assert_eq!(check(), Err(NOTHING_SAVED), "refused by its provider");
    std::fs::remove_file(folder.join("first")).unwrap();
    std::os::unix::fs::symlink("/etc/hostname", folder.join("first")).unwrap();
    assert_eq!(check(), Err(NOTHING_SAVED), "a link is not followed");
    std::fs::remove_file(folder.join("first")).unwrap();
    std::fs::write(folder.join("first"), "key=x").unwrap();
    assert_eq!(check(), Ok(()));
}

#[tokio::test]
async fn a_replaced_sign_in_takes_no_code_and_ends_before_the_next_one() {
    let sign_in = SignIn::new();
    let owner = Actor::owner();
    let code = Arc::new(sign_in.open());
    let (mut stdin, mut stdout, talk) = talking(&code);
    let text = format!("{LINK}\n");
    stdout.write_all(text.as_bytes()).await.unwrap();
    within(sign_in.reaches(v1::AccountLoginState::AwaitingCode)).await;

    for other in [
        Actor::owner_with("owner", "another-device"),
        Actor::owner_with("another-owner", "desktop-local"),
    ] {
        assert!(replace(&sign_in.dir, &other, ACCOUNT).is_none());
    }
    assert!(replace(&sign_in.dir, &owner, "claude-private").is_none());
    let outgoing = replace(&sign_in.dir, &owner, ACCOUNT).expect("it still waits");
    assert_eq!(sign_in.refusal(Some(CODE)), refused(ALREADY_ENDED));
    let (state, link) = sign_in.state();
    assert_eq!(
        (state, link.as_str()),
        (v1::AccountLoginState::Finishing, "")
    );
    assert_eq!(within(talk).await.unwrap(), Err(REPLACED));
    let mut got = Vec::new();
    within(stdin.read_to_end(&mut got)).await.unwrap();
    assert!(got.is_empty());
    assert_eq!(
        code.finish(),
        Err(REPLACED),
        "even when the CLI just succeeded"
    );

    let ended = outgoing.ended();
    tokio::pin!(ended);
    let early = tokio::time::timeout(Duration::from_millis(20), ended.as_mut()).await;
    assert!(early.is_err(), "not before the old one is settled");
    drop(code);
    within(ended).await;
    assert_eq!(sign_in.state().0, v1::AccountLoginState::Ended);
    assert!(replace(&sign_in.dir, &owner, ACCOUNT).is_none());
}

#[tokio::test]
async fn a_sign_in_with_its_code_or_without_a_need_for_one_is_not_replaced() {
    let owner = Actor::owner();
    let sign_in = SignIn::new();
    let code = Arc::new(sign_in.open());
    let (_stdin, mut stdout, talk) = talking(&code);
    let text = format!("{LINK}\n");
    stdout.write_all(text.as_bytes()).await.unwrap();
    within(sign_in.reaches(v1::AccountLoginState::AwaitingCode)).await;
    sign_in.ask(Some(CODE)).unwrap();
    assert!(replace(&sign_in.dir, &owner, ACCOUNT).is_none());
    talk.abort();

    let exited = SignIn::new();
    let code = exited.open();
    code.finish().unwrap();
    assert!(replace(&exited.dir, &owner, ACCOUNT).is_none());

    let browser = SignIn::new();
    let code = browser.open_unconfirmed();
    code.link_hosts(Some(LoginStyle::OpensBrowser));
    assert!(replace(&browser.dir, &owner, ACCOUNT).is_none());
}

#[test]
fn a_replacement_takes_the_waiting_sign_in_and_not_one_that_is_leaving() {
    // The order of the entries is random, so one round could pass by luck.
    for _ in 0..32 {
        let leaving = SignIn::new();
        let _leaving = leaving.open();
        assert!(replace(&leaving.dir, &Actor::owner(), ACCOUNT).is_some());
        let live = SignIn {
            dir: leaving.dir.clone(),
            ..SignIn::new()
        };
        let live_code = live.open();
        let outgoing = replace(&live.dir, &Actor::owner(), ACCOUNT).expect("it waits");
        assert!(Arc::ptr_eq(&outgoing.0, &live_code.session));
        assert!(
            replace(&live.dir, &Actor::owner(), ACCOUNT).is_some(),
            "both leave"
        );
    }
}

#[tokio::test]
async fn a_shutdown_stops_the_talk_and_forgets_the_sign_in() {
    for signalled in [true, false] {
        let mut sign_in = SignIn::new();
        let code = Arc::new(sign_in.open());
        let (mut stdin, mut stdout, talk) = talking(&code);
        let text = format!("{LINK}\n");
        stdout.write_all(text.as_bytes()).await.unwrap();
        within(sign_in.reaches(v1::AccountLoginState::AwaitingCode)).await;
        match signalled {
            true => drop(sign_in.shutdown.send_replace(true)),
            false => sign_in.shutdown = watch::channel(false).0,
        }
        assert_eq!(within(talk).await.unwrap(), Err(STOPPED));
        assert_eq!(within(stdin.read(&mut [0; 8])).await.unwrap(), 0);
        code.finish().unwrap();
        assert_eq!(sign_in.state().1, "", "the link is gone");

        let dir = sign_in.dir.clone();
        let drained = tokio::spawn(async move { drain(&dir).await });
        tokio::task::yield_now().await;
        assert!(!drained.is_finished());
        drop(code);
        within(drained).await.unwrap();
        assert_eq!(sign_in.refusal(None), gone());
        assert_eq!(sign_in.refusal(Some(CODE)), gone());
    }
}

#[tokio::test]
async fn opens_printed_url_tracks_lifecycle_without_taking_a_code() {
    let owner = Actor::owner();
    let sign_in = SignIn::new();
    let code = sign_in.open_unconfirmed();
    assert_eq!(
        code.begin(Some(LoginStyle::OpensPrintedUrl { url_hosts: HOSTS })),
        LoginFlow::OpenPrintedUrl(HOSTS)
    );
    assert!(!code.takes_code());
    assert!(code.tracks_lifecycle());
    assert!(is_running(&sign_in.dir, ACCOUNT));
    assert_eq!(sign_in.refusal(None), gone());
    assert_eq!(sign_in.refusal(Some(CODE)), gone());

    for other in [
        Actor::owner_with("owner", "another-device"),
        Actor::owner_with("another-owner", "desktop-local"),
    ] {
        assert!(replace(&sign_in.dir, &other, ACCOUNT).is_none());
    }
    let outgoing = replace(&sign_in.dir, &owner, ACCOUNT).expect("awaiting browser is replaceable");
    assert_eq!(code.finish(), Err(REPLACED));
    assert_eq!(sign_in.refusal(None), gone());
    assert_eq!(sign_in.refusal(Some(CODE)), gone());

    let dir = sign_in.dir.clone();
    let drained = tokio::spawn(async move { drain(&dir).await });
    tokio::task::yield_now().await;
    assert!(!drained.is_finished());

    let ended = outgoing.ended();
    tokio::pin!(ended);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), ended.as_mut())
            .await
            .is_err()
    );
    drop(code);
    within(ended).await;
    within(drained).await.unwrap();
    assert_eq!(sign_in.refusal(None), gone());
    assert_eq!(sign_in.refusal(Some(CODE)), gone());
}

#[tokio::test]
async fn talk_printed_url_aborts_on_replace_and_shutdown() {
    let hosts: &[&str] = &["opencode.ai"];
    let url = "https://opencode.ai/console/device?user_code=REPL-1234";

    let sign_in = SignIn::new();
    let code = Arc::new(sign_in.open_unconfirmed());
    assert_eq!(
        code.begin(Some(LoginStyle::OpensPrintedUrl { url_hosts: hosts })),
        LoginFlow::OpenPrintedUrl(hosts)
    );
    let (_stdout, from) = duplex(256);
    let opened = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = Arc::clone(&opened);
    let task = {
        let code = Arc::clone(&code);
        tokio::spawn(async move {
            code.talk_printed_url(hosts, from, move |link| {
                seen.lock().push(link.to_owned());
                Ok(())
            })
            .await
        })
    };
    tokio::task::yield_now().await;
    assert!(replace(&sign_in.dir, &Actor::owner(), ACCOUNT).is_some());
    assert_eq!(within(task).await.unwrap(), Err(REPLACED));
    assert!(!code.link_opened());
    assert!(opened.lock().is_empty());

    let sign_in = SignIn::new();
    let code = Arc::new(sign_in.open_unconfirmed());
    assert_eq!(
        code.begin(Some(LoginStyle::OpensPrintedUrl { url_hosts: hosts })),
        LoginFlow::OpenPrintedUrl(hosts)
    );
    let (mut stdout, from) = duplex(256);
    let opened = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = Arc::clone(&opened);
    let task = {
        let code = Arc::clone(&code);
        tokio::spawn(async move {
            code.talk_printed_url(hosts, from, move |link| {
                seen.lock().push(link.to_owned());
                Ok(())
            })
            .await
        })
    };
    stdout
        .write_all(format!("{url}\n").as_bytes())
        .await
        .unwrap();
    within(async {
        while !code.link_opened() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert_eq!(*opened.lock(), vec![url.to_owned()]);
    assert!(replace(&sign_in.dir, &Actor::owner(), ACCOUNT).is_some());
    assert_eq!(within(task).await.unwrap(), Err(REPLACED));

    let sign_in = SignIn::new();
    let code = Arc::new(sign_in.open_unconfirmed());
    assert_eq!(
        code.begin(Some(LoginStyle::OpensPrintedUrl { url_hosts: hosts })),
        LoginFlow::OpenPrintedUrl(hosts)
    );
    let (_stdout, from) = duplex(256);
    let task = {
        let code = Arc::clone(&code);
        tokio::spawn(async move { code.talk_printed_url(hosts, from, |_| Ok(())).await })
    };
    tokio::task::yield_now().await;
    sign_in.shutdown.send_replace(true);
    assert_eq!(within(task).await.unwrap(), Err(STOPPED));
}

#[tokio::test]
async fn open_printed_link_opens_split_ansi_url_once_and_drains_to_eof() {
    let hosts: &[&str] = &["opencode.ai"];
    let expected = "https://opencode.ai/console/device?user_code=ABCD-1234";
    let (mut stdout, from) = duplex(1024);
    let opened = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = Arc::clone(&opened);
    let reader = tokio::spawn(async move {
        open_printed_link(hosts, from, move |url| {
            seen.lock().push(url.to_owned());
            Ok(())
        })
        .await
    });

    let parts = [
        "Enter code: ABCD-1234\n\x1b[4mhttps://opencode.ai/console/",
        "device?user_code=ABCD-1234\x1b[0m\n",
        "Waiting for approval...\n",
    ];
    for part in parts {
        within(stdout.write_all(part.as_bytes())).await.unwrap();
    }
    within(stdout.write_all(&vec![b'z'; 200 * 1024]))
        .await
        .unwrap();
    drop(stdout);

    assert_eq!(within(reader).await.unwrap(), Ok(()));
    assert_eq!(*opened.lock(), vec![expected.to_owned()]);
}

#[tokio::test]
async fn open_printed_link_ignores_disallowed_hosts_and_fails_when_full() {
    let hosts: &[&str] = &["opencode.ai"];
    let (mut stdout, from) = duplex(1024);
    let called = Arc::new(Mutex::new(false));
    let seen = Arc::clone(&called);
    let reader = tokio::spawn(async move {
        open_printed_link(hosts, from, move |_| {
            *seen.lock() = true;
            Ok(())
        })
        .await
    });

    let noise = format!(
        "https://evil.example/console/device?user_code=1234\n{}",
        " ".repeat(link::MAX_SEARCHED_BYTES)
    );
    let _ = within(stdout.write_all(noise.as_bytes())).await;
    drop(stdout);

    assert_eq!(within(reader).await.unwrap(), Err(NO_LINK));
    assert!(!*called.lock());
}

#[tokio::test]
async fn open_printed_link_fails_on_immediate_eof() {
    let hosts: &[&str] = &["opencode.ai"];
    let (stdout, from) = duplex(64);
    drop(stdout);
    let mut called = false;
    let result = within(open_printed_link(hosts, from, |_| {
        called = true;
        Ok(())
    }))
    .await;
    assert_eq!(result, Err(NO_SIGN_IN_LINK));
    assert!(!called);
}

#[tokio::test]
async fn open_printed_link_propagates_opener_error() {
    let hosts: &[&str] = &["opencode.ai"];
    let (mut stdout, from) = duplex(256);
    let err = "the browser could not be opened for the sign-in link";
    let reader = tokio::spawn(async move { open_printed_link(hosts, from, |_| Err(err)).await });
    stdout
        .write_all(b"https://opencode.ai/console/device?user_code=ABCD-1234\n")
        .await
        .unwrap();
    assert_eq!(within(reader).await.unwrap(), Err(err));
    drop(stdout);
}

#[tokio::test]
async fn open_printed_link_reports_read_error() {
    struct BrokenReader;

    impl AsyncRead for BrokenReader {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Err(std::io::Error::other("pipe failed")))
        }
    }

    let result = within(open_printed_link(
        &["opencode.ai"],
        BrokenReader,
        |_| Ok(()),
    ))
    .await;
    assert_eq!(result, Err(READ_FAILED));
}
