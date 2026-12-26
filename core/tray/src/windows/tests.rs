use std::io;
use std::ptr::null;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::Shell::{
    NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_SELECT, NOTIFY_ICON_MESSAGE,
    NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GUI_INMENUMODE, GUITHREADINFO, GetGUIThreadInfo, GetWindowThreadProcessId,
    PostMessageW, SMTO_NORMAL, SendMessageTimeoutW, WM_CLOSE, WM_COMMAND, WM_CONTEXTMENU,
    WM_KEYDOWN, WM_QUIT,
};

use super::message::{ICON, ICON_ID, taskbar_created};
use super::shell::{Shell, SystemShell};
use super::{icon, run_with, window};
use crate::menu::ItemId;
use crate::session::{Session, StopGuard};
use crate::{TrayActions, TrayCommand, TrayPort, TrayState, TrayView};

// Their bindings need a feature that nothing else uses.
const VK_RETURN: u8 = 0x0D;
const VK_UP: u8 = 0x26;

const LIMIT: Duration = Duration::from_secs(10);
/// What `host` grants a tray that was told to stop.
const STOP_LIMIT: Duration = Duration::from_secs(5);

/// The window class belongs to the process, so one tray at a time.
static ONE_TRAY: Mutex<()> = Mutex::new(());

type Calls = Arc<Mutex<Vec<(NOTIFY_ICON_MESSAGE, String)>>>;

/// Records the calls and refuses those that `refused` names.
#[derive(Clone, Default)]
struct FakeShell {
    calls: Calls,
    refused: Arc<Mutex<Vec<NOTIFY_ICON_MESSAGE>>>,
    panics: bool,
}

impl FakeShell {
    fn refuse(&self, messages: &[NOTIFY_ICON_MESSAGE]) {
        *self.refused.lock().unwrap() = messages.to_vec();
    }

    fn take(&self) -> Vec<NOTIFY_ICON_MESSAGE> {
        let calls = std::mem::take(&mut *self.calls.lock().unwrap());
        calls.into_iter().map(|(message, _)| message).collect()
    }
}

impl Shell for FakeShell {
    fn notify(&self, message: NOTIFY_ICON_MESSAGE, data: &NOTIFYICONDATAW) -> io::Result<()> {
        assert!(!self.panics, "shell down");
        let tip = data.szTip;
        let end = tip.iter().position(|unit| *unit == 0).unwrap();
        let tip = String::from_utf16(&tip[..end]).unwrap();
        self.calls.lock().unwrap().push((message, tip));
        if self.refused.lock().unwrap().contains(&message) {
            return Err(io::Error::other("refused"));
        }
        Ok(())
    }
}

struct Running {
    view: watch::Sender<TrayView>,
    commands: mpsc::UnboundedReceiver<TrayCommand>,
    state: watch::Receiver<TrayState>,
    stop: Option<StopGuard>,
    ended: std_mpsc::Receiver<thread::Result<()>>,
    _alone: MutexGuard<'static, ()>,
}

impl Running {
    fn start(shell: impl Shell + Send + 'static) -> Self {
        let alone = ONE_TRAY.lock().unwrap_or_else(PoisonError::into_inner);
        let (view, view_rx) = watch::channel(view("Akort · Running"));
        let (commands_tx, commands) = mpsc::unbounded_channel();
        let (state_tx, state) = watch::channel(TrayState::Hidden);
        let (session, stop) = Session::new(TrayPort {
            view: view_rx,
            commands: commands_tx,
            state: state_tx,
        });
        let (ended_tx, ended) = std_mpsc::channel();
        thread::spawn(move || {
            let tray = std::panic::AssertUnwindSafe(|| run_with(session, shell));
            ended_tx.send(std::panic::catch_unwind(tray))
        });
        Self {
            view,
            commands,
            state,
            stop: Some(stop),
            ended,
            _alone: alone,
        }
    }

    fn wait_for(&mut self, wanted: TrayState) {
        until(&format!("{wanted:?}"), || *self.state.borrow() == wanted);
    }

    fn window(&self) -> HWND {
        find_window().expect("the tray has no window")
    }

    fn send(&self, message: u32, wparam: usize, lparam: isize) {
        let limit = LIMIT.as_millis() as u32;
        // SAFETY: these messages carry no pointer, and nobody wants the result.
        #[allow(unsafe_code)]
        let answered = unsafe {
            SendMessageTimeoutW(
                self.window(),
                message,
                wparam,
                lparam,
                SMTO_NORMAL,
                limit,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(answered, 0, "{}", io::Error::last_os_error());
    }

    fn post(&self, message: u32, wparam: usize, lparam: isize) {
        // SAFETY: the message carries no pointer.
        #[allow(unsafe_code)]
        let posted = unsafe { PostMessageW(self.window(), message, wparam, lparam) };
        assert_ne!(posted, 0);
    }

    fn open_menu(&self) {
        self.post(ICON, 0, icon_event(WM_CONTEXTMENU));
        until("an open menu", || in_menu(self.window()));
    }

    fn end(&mut self) -> thread::Result<()> {
        let outcome = self.ended.recv_timeout(STOP_LIMIT);
        assert_eq!(find_window(), None, "the window is still there");
        outcome.expect("the tray did not leave")
    }

    fn stop(&mut self) {
        self.stop = None;
        self.end().unwrap();
    }
}

fn view(status: &str) -> TrayView {
    TrayView {
        visible: true,
        status: status.to_owned(),
        actions: TrayActions::All,
    }
}

fn icon_event(event: u32) -> isize {
    (u32::from(ICON_ID) << 16 | event) as isize
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + LIMIT;
    while !done() {
        assert!(Instant::now() < deadline, "never saw {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

#[allow(unsafe_code)]
fn find_window() -> Option<HWND> {
    // SAFETY: the class name is a terminated static string.
    let found = unsafe { FindWindowW(window::CLASS, null()) };
    (!found.is_null()).then_some(found)
}

#[allow(unsafe_code)]
fn in_menu(window: HWND) -> bool {
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is writable and carries its own size.
    let known = unsafe {
        let thread = GetWindowThreadProcessId(window, std::ptr::null_mut());
        GetGUIThreadInfo(thread, &mut info)
    };
    known != 0 && info.flags & GUI_INMENUMODE != 0
}

const OPEN: TrayCommand = TrayCommand::Open {
    activation_token: None,
};

#[test]
fn the_icon_follows_the_view() {
    let shell = FakeShell::default();
    let mut tray = Running::start(shell.clone());
    tray.wait_for(TrayState::Visible);
    assert_eq!(shell.take(), [NIM_ADD, NIM_SETVERSION]);

    tray.view.send_replace(view("Akort · Stopping…"));
    until("the new tooltip", || {
        !shell.calls.lock().unwrap().is_empty()
    });
    let calls = std::mem::take(&mut *shell.calls.lock().unwrap());
    assert_eq!(calls, [(NIM_MODIFY, "Akort · Stopping…".to_owned())]);

    tray.view.send_modify(|view| view.visible = false);
    tray.wait_for(TrayState::Hidden);
    assert_eq!(shell.take(), [NIM_DELETE]);

    tray.view.send_modify(|view| view.visible = true);
    tray.wait_for(TrayState::Visible);
    tray.stop();
    assert_eq!(shell.take(), [NIM_ADD, NIM_SETVERSION, NIM_DELETE]);
}

#[test]
fn a_new_taskbar_gets_the_icon_again() {
    let shell = FakeShell::default();
    shell.refuse(&[NIM_ADD, NIM_MODIFY]);
    let mut tray = Running::start(shell.clone());
    tray.wait_for(TrayState::Unavailable);
    let created = taskbar_created().unwrap();
    tray.send(created, 0, 0);
    assert_eq!(*tray.state.borrow(), TrayState::Unavailable);

    shell.refuse(&[]);
    shell.take();
    tray.send(created, 0, 0);
    assert_eq!(*tray.state.borrow(), TrayState::Visible);
    assert_eq!(shell.take(), [NIM_ADD, NIM_SETVERSION]);

    shell.refuse(&[NIM_ADD]);
    tray.send(created, 0, 0);
    assert_eq!(*tray.state.borrow(), TrayState::Visible);
    assert_eq!(shell.take(), [NIM_ADD, NIM_MODIFY, NIM_SETVERSION]);
    tray.stop();
}

#[test]
fn an_icon_that_would_ignore_clicks_is_taken_away() {
    let shell = FakeShell::default();
    shell.refuse(&[NIM_SETVERSION]);
    let mut tray = Running::start(shell.clone());
    tray.wait_for(TrayState::Unavailable);
    tray.stop();
    assert_eq!(shell.take(), [NIM_ADD, NIM_SETVERSION, NIM_DELETE]);
}

#[test]
fn clicks_become_commands() {
    let mut tray = Running::start(FakeShell::default());
    tray.wait_for(TrayState::Visible);
    tray.send(ICON, 0, icon_event(NIN_SELECT));
    assert_eq!(tray.commands.try_recv(), Ok(OPEN));
    tray.send(WM_COMMAND, ItemId::Quit.raw() as usize, 0);
    assert_eq!(tray.commands.try_recv(), Ok(TrayCommand::Quit));
    tray.view
        .send_modify(|view| view.actions = TrayActions::QuitOnly);
    tray.send(ICON, 0, icon_event(NIN_SELECT));
    tray.send(WM_COMMAND, ItemId::Quit.raw() as usize, 0);
    assert_eq!(tray.commands.try_recv(), Ok(TrayCommand::Quit));
    tray.view
        .send_modify(|view| view.actions = TrayActions::None);
    tray.send(ICON, 0, icon_event(NIN_SELECT));
    tray.send(WM_COMMAND, ItemId::Quit.raw() as usize, 0);
    assert!(tray.commands.try_recv().is_err());
    tray.send(WM_CLOSE, 0, 0);
    tray.window();
    tray.stop();
}

#[test]
fn an_item_chosen_in_the_open_menu_is_a_command() {
    let mut tray = Running::start(FakeShell::default());
    tray.wait_for(TrayState::Visible);
    tray.open_menu();
    // Up from nowhere is the last item.
    tray.post(WM_KEYDOWN, usize::from(VK_UP), 0);
    tray.post(WM_KEYDOWN, usize::from(VK_RETURN), 0);
    let mut chosen = None;
    until("a command", || {
        chosen = tray.commands.try_recv().ok();
        chosen.is_some()
    });
    assert_eq!(chosen, Some(TrayCommand::Quit));
    until("a closed menu", || !in_menu(tray.window()));
    tray.stop();
}

#[test]
fn a_stop_closes_an_open_menu() {
    let mut tray = Running::start(FakeShell::default());
    tray.wait_for(TrayState::Visible);
    tray.open_menu();
    // Handled inside the menu's own message loop.
    tray.send(ICON, 0, icon_event(WM_CONTEXTMENU));
    tray.send(ICON, 0, icon_event(NIN_SELECT));
    assert_eq!(tray.commands.try_recv(), Ok(OPEN));
    assert!(in_menu(tray.window()));
    tray.stop();
    assert!(tray.commands.try_recv().is_err());
}

#[test]
fn hiding_the_icon_closes_its_menu() {
    let mut tray = Running::start(FakeShell::default());
    tray.wait_for(TrayState::Visible);
    tray.open_menu();
    tray.view.send_modify(|view| view.visible = false);
    tray.wait_for(TrayState::Hidden);
    until("a closed menu", || !in_menu(tray.window()));
    tray.stop();
}

#[test]
fn a_panic_leaves_the_loop_and_is_resumed() {
    let mut tray = Running::start(FakeShell {
        panics: true,
        ..Default::default()
    });
    let panic = tray.end().unwrap_err();
    assert_eq!(panic.downcast_ref(), Some(&"shell down"));
}

#[test]
fn a_loop_that_ends_early_is_reported() {
    let mut tray = Running::start(FakeShell::default());
    tray.wait_for(TrayState::Visible);
    tray.post(WM_QUIT, 0, 0);
    tray.end().unwrap();
    assert_eq!(*tray.state.borrow(), TrayState::Unavailable);
}

#[test]
fn every_size_becomes_an_icon() {
    for size in [1, 16, 20, 28, 32, 64, 256] {
        let icon = icon::Icon::new(size).unwrap();
        assert!(!icon.handle().is_null());
        assert_eq!(icon.size(), size);
    }
}

/// A session without a taskbar answers Unavailable; both answers must leave in time.
#[test]
fn the_real_shell_answers() {
    let mut tray = Running::start(SystemShell);
    until("an answer of the shell", || {
        *tray.state.borrow() != TrayState::Hidden
    });
    println!("the real shell: {:?}", *tray.state.borrow());
    tray.stop();
}
