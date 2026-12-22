//! An iCloud account in the app: signing in with an app-specific password, its mail on screen and
//! triaged, its calendar, folders and other addresses, and what Apple has no way to do left out.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Event, Key, Modifiers, PointerButton, Pos2, Shape, pos2};
use egui_kittest::Harness;
use exo::sign_in::{Browser, SignIn};
use exo::{App, LogIn, Screen, Start};
use exo_auth::{Auth, ClientConfig, MemorySecrets, Provider, SecretStore};
use mock_servers::{Extensions, ICLOUD_PASSWORD, ICloudServer};

use crate::support::{Fixture, start_icloud};

const EMAIL: &str = "maya@brightmoor.co";
const KEY: &str = "icloud maya@brightmoor.co";
/// "Sign in with iCloud" at 1280×800, under Google's and Microsoft's.
const BUTTON: Pos2 = pos2(640.0, 536.0);

struct Device {
    runtime: tokio::runtime::Runtime,
    server: ICloudServer,
    dir: PathBuf,
    secrets: Arc<MemorySecrets>,
}

impl Drop for Device {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Device {
    fn new(name: &str) -> Self {
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let server = runtime
            .block_on(ICloudServer::start(
                &mock_servers::Config::default(),
                Extensions::All,
            ))
            .expect("mock starts");
        let dir = std::env::temp_dir().join(format!("exo-icloud-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self {
            runtime,
            server,
            dir,
            secrets: Arc::default(),
        }
    }

    fn auth(&self) -> Auth {
        let google = gmail::Endpoints::mock(&"http://127.0.0.1:1/".parse().expect("a URL"));
        let client =
            ClientConfig::new("exo-test", "secret", google).with_icloud(self.server.endpoints());
        Auth::open(client, &self.dir, self.secrets.clone()).expect("account list")
    }

    fn launch(&self) -> Harness<'static, App> {
        self.launch_at(self.server.endpoints())
    }

    /// The app with iCloud at `endpoints`.
    fn launch_at(&self, endpoints: icloud::Endpoints) -> Harness<'static, App> {
        let google = gmail::Endpoints::mock(&"http://127.0.0.1:1/".parse().expect("a URL"));
        let client = ClientConfig::new("exo-test", "secret", google).with_icloud(endpoints);
        let (dir, secrets) = (self.dir.clone(), self.secrets.clone());
        let open = move || Auth::open(client.clone(), &dir, secrets.clone());
        let browser: Browser = Arc::new(|url| panic!("nothing opens a browser: {url}"));
        let sign_in = SignIn::new(open, &self.dir.join("stores"), browser).expect("runtime");
        let assets = exo::assets_dir();
        let clock = exo::Clock::fixed(mock_servers::Config::default().now);
        let mut harness = Harness::builder()
            .with_size([1280.0, 800.0])
            .with_os(egui::os::OperatingSystem::Mac)
            .with_step_dt(1.0 / 60.0)
            .build_eframe(move |cc| {
                App::new(cc, &assets, Start::SignIn(sign_in), clock).expect("launches")
            });
        harness.run_steps(2);
        harness
    }
}

fn log_in(app: &App) -> Option<&LogIn> {
    match app.screen() {
        Screen::LogIn(screen) => Some(screen),
        _ => None,
    }
}

fn run_until(app: &mut Harness<'_, App>, what: &str, done: impl Fn(&App) -> bool) {
    let started = Instant::now();
    while !done(app.state()) {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "timed out waiting for {what}"
        );
        app.run_steps(1);
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn click(app: &mut Harness<'_, App>, at: Pos2) {
    app.input_mut().events.push(Event::PointerMoved(at));
    app.run_steps(1);
    for pressed in [true, false] {
        app.input_mut().events.push(Event::PointerButton {
            pos: at,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        });
        app.run_steps(1);
    }
}

fn press(app: &mut Harness<'_, App>, key: Key) {
    for pressed in [true, false] {
        app.input_mut().events.push(Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: Modifiers::NONE,
        });
        app.run_steps(1);
    }
}

fn write(app: &mut Harness<'_, App>, text: &str) {
    app.input_mut().events.push(Event::Text(text.to_owned()));
    app.run_steps(2);
}

fn answered(app: &App) -> bool {
    log_in(app).is_some_and(|screen| !screen.is_loading() && screen.footer().is_some())
}

fn inbox_shows(app: &App) -> bool {
    app.mail()
        .is_some_and(|mail| !mail.inbox().threads().is_empty())
}

#[test]
fn signing_in_with_an_app_specific_password_opens_the_inbox() {
    let device = Device::new("signs-in");
    let mut app = device.launch();
    click(&mut app, BUTTON);
    app.run_steps(2);
    assert!(log_in(app.state()).expect("the form").is_icloud_form());

    // The password is pasted, as it's copied from Apple's page.
    write(&mut app, EMAIL);
    press(&mut app, Key::Tab);
    app.input_mut()
        .events
        .push(Event::Paste(ICLOUD_PASSWORD.to_owned()));
    app.run_steps(2);
    press(&mut app, Key::Enter);
    run_until(&mut app, "the inbox", inbox_shows);

    let account = app.state().mail().expect("mail").account();
    assert_eq!(account.provider(), Provider::ICloud);
    assert_eq!((account.email(), account.key()), (EMAIL, KEY));
    assert_eq!(
        device.secrets.get(KEY).expect("secrets").as_deref(),
        Some(ICLOUD_PASSWORD)
    );
}

fn refusal(app: &mut Harness<'_, App>) -> String {
    press(app, Key::Enter);
    run_until(app, "the refusal", answered);
    let footer = log_in(app.state()).and_then(LogIn::footer);
    footer.expect("a footer").to_owned()
}

#[test]
fn a_refused_password_is_typed_again() {
    let device = Device::new("wrong-password");
    let mut app = device.launch();
    click(&mut app, BUTTON);
    app.run_steps(2);
    write(&mut app, "maya@icloud.com");
    press(&mut app, Key::Tab);
    write(&mut app, "wrong");
    let footer = refusal(&mut app);
    assert!(footer.contains("app-specific password"), "{footer}");
    // The keyboard is in the emptied password field, so Enter alone tries nothing.
    press(&mut app, Key::Enter);
    assert!(!log_in(app.state()).expect("the form").is_loading());
}

#[test]
fn a_refused_address_that_is_not_apples_is_corrected_without_the_password_again() {
    let device = Device::new("wrong-address");
    let mut app = device.launch();
    click(&mut app, BUTTON);
    app.run_steps(2);
    let typo = "x";
    write(&mut app, &format!("{EMAIL}{typo}"));
    press(&mut app, Key::Tab);
    write(&mut app, ICLOUD_PASSWORD);
    let footer = refusal(&mut app);
    assert!(footer.contains("@icloud.com"), "{footer}");
    app.run_steps(2);
    press(&mut app, Key::Backspace);
    press(&mut app, Key::Enter);
    run_until(&mut app, "the inbox", inbox_shows);
}

#[test]
fn an_outage_while_signing_in_is_not_called_a_wrong_password() {
    let mut device = Device::new("outage");
    let mut app = device.launch();
    let Device {
        runtime, server, ..
    } = &mut device;
    runtime.block_on(server.disconnect());
    click(&mut app, BUTTON);
    app.run_steps(2);
    write(&mut app, EMAIL);
    press(&mut app, Key::Tab);
    write(&mut app, ICLOUD_PASSWORD);
    press(&mut app, Key::Enter);
    run_until(&mut app, "the outage", answered);
    let footer = log_in(app.state())
        .and_then(LogIn::footer)
        .map(str::to_owned);
    assert!(
        footer
            .as_deref()
            .is_some_and(|text| text.starts_with("iCloud Mail is not responding")),
        "{footer:?}"
    );
}

#[test]
fn escape_leaves_the_form() {
    let device = Device::new("escape");
    let mut app = device.launch();
    click(&mut app, BUTTON);
    app.run_steps(2);
    press(&mut app, Key::Escape);
    app.run_steps(2);
    assert!(!log_in(app.state()).expect("the screen").is_icloud_form());
}

#[test]
fn a_revoked_password_asks_for_a_new_one() {
    let mut device = Device::new("revoked");
    device
        .runtime
        .block_on(device.auth().sign_in_icloud(EMAIL, ICLOUD_PASSWORD))
        .expect("signs in");
    let Device {
        runtime, server, ..
    } = &mut device;
    runtime
        .block_on(server.change_password("a-newer-one"))
        .expect("restarts");
    let mut app = device.launch();
    // The first sync learns of it.
    run_until(
        &mut app,
        "Almost there…",
        |app| matches!(app.screen(), Screen::SignedOut(alert) if alert.email() == EMAIL),
    );
    press(&mut app, Key::Escape);
    app.run_steps(2);
    assert!(log_in(app.state()).is_some(), "the sign-in screen");
    click(&mut app, BUTTON);
    app.run_steps(2);
    write(&mut app, EMAIL);
    press(&mut app, Key::Tab);
    write(&mut app, "a-newer-one");
    press(&mut app, Key::Enter);
    run_until(&mut app, "the inbox", inbox_shows);
    assert_eq!(
        device.secrets.get(KEY).expect("secrets").as_deref(),
        Some("a-newer-one")
    );
}

#[test]
fn scheduled_is_empty_at_once_while_the_first_sync_goes_on() {
    let device = Device::new("first-sync");
    device
        .runtime
        .block_on(device.auth().sign_in_icloud(EMAIL, ICLOUD_PASSWORD))
        .expect("signs in");
    // The mail server takes connections and says nothing, so the sync doesn't end.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
    let mut endpoints = device.server.endpoints();
    endpoints.imap.port = silent.local_addr().expect("bound").port();
    let mut app = device.launch_at(endpoints);
    run_until(&mut app, "the account", |app| app.mail().is_some());
    app.input_mut().events.push(Event::Key {
        key: Key::K,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::MAC_CMD | Modifiers::COMMAND,
    });
    app.run_steps(2);
    write(&mut app, "go to scheduled");
    press(&mut app, Key::Enter);
    let started = Instant::now();
    while !texts(app.output()).contains(&"No conversations found here.".to_owned()) {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{:?}",
            texts(app.output())
        );
        app.run_steps(1);
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn done_archives_on_the_server_and_undo_brings_it_back() {
    let mut app = start_icloud("icloud-done");
    let first = app.subjects().first().cloned().expect("mail");
    let held = |app: &Fixture, folder: &str| {
        let server = app.icloud.as_ref().expect("iCloud");
        server.messages(folder).len()
    };
    let before = held(&app, "INBOX");
    app.key(Key::E);
    assert_ne!(app.subjects().first(), Some(&first));
    let started = Instant::now();
    while held(&app, "INBOX") == before {
        assert!(started.elapsed() < Duration::from_secs(30), "it's archived");
        app.settle();
    }
    app.key(Key::Z);
    let started = Instant::now();
    while held(&app, "INBOX") != before {
        assert!(started.elapsed() < Duration::from_secs(30), "it's back");
        app.settle();
    }
    assert_eq!(app.subjects().first(), Some(&first));
}

/// Every text painted in the last frame.
fn painted(app: &Fixture) -> Vec<String> {
    texts(app.harness.output())
}

fn texts(output: &egui::FullOutput) -> Vec<String> {
    fn collect(shape: &Shape, texts: &mut Vec<String>) {
        match shape {
            Shape::Text(text) => texts.push(text.galley.text().to_owned()),
            Shape::Vec(shapes) => shapes.iter().for_each(|shape| collect(shape, texts)),
            _ => {}
        }
    }
    let mut texts = Vec::new();
    for clipped in &output.shapes {
        collect(&clipped.shape, &mut texts);
    }
    texts
}

/// What the command palette lists for `query`.
fn commands(app: &mut Fixture, query: &str) -> Vec<String> {
    app.press(Key::K, Modifiers::MAC_CMD | Modifiers::COMMAND);
    app.type_text(query);
    let texts = painted(app);
    // The first clears what's typed.
    app.key(Key::Escape);
    app.key(Key::Escape);
    texts
}

#[test]
fn commands_have_icloud_names_and_leave_out_what_it_cannot_do() {
    let mut app = start_icloud("icloud-commands");
    for (query, title) in [
        ("go to junk", "Junk"),
        ("go to trash", "Trash"),
        ("icloud", "iCloud Mail"),
    ] {
        let texts = commands(&mut app, query);
        assert!(
            texts.iter().any(|text| text.contains(title)),
            "{title} for {query}: {texts:?}"
        );
    }
    for (query, title) in [
        ("block", "Block"),
        ("out of office", "Out of Office"),
        ("junk", "Junk Email"),
        ("deleted", "Deleted Items"),
    ] {
        let texts = commands(&mut app, query);
        assert!(
            !texts
                .iter()
                .any(|text| text.contains(title) && !text.contains("Block Tracking")),
            "{title} for {query}: {texts:?}"
        );
    }
}

const CMD: Modifiers = Modifiers::MAC_CMD.plus(Modifiers::COMMAND);

/// Runs the app until `done`, for up to half a minute.
fn wait_for(app: &mut Fixture, what: &str, done: impl Fn(&Fixture) -> bool) {
    let started = Instant::now();
    while !done(app) {
        assert!(started.elapsed() < Duration::from_secs(30), "{what}");
        app.settle();
    }
}

fn icloud(app: &Fixture) -> &ICloudServer {
    app.icloud.as_ref().expect("iCloud")
}

#[test]
fn the_calendar_shows_icloud_events_and_adds_one() {
    let mut app = start_icloud("icloud-calendar");
    app.key(Key::Num2);
    app.settle();
    let monday = jiff::civil::date(2026, 11, 16);
    let shown = |app: &Fixture, day| -> Vec<String> {
        let events = app.mail().calendar_events_on(day).into_iter();
        events
            .map(|(title, start)| format!("{title} {start}"))
            .collect()
    };
    wait_for(&mut app, "the week's events", |app| {
        shown(app, monday).contains(&"Weekly product sync 10:00 AM".to_owned())
    });

    app.key(Key::B);
    assert_eq!(app.mail().calendar_form(), Some(true));
    // iCloud makes no meeting links.
    assert!(!painted(&app).contains(&"Add a meeting link".to_owned()));
    for query in ["add google meet", "add microsoft teams"] {
        let texts = commands(&mut app, query);
        assert!(
            !texts.iter().any(|text| {
                text.starts_with("Add Google Meet") || text.starts_with("Add Microsoft Teams")
            }),
            "{texts:?}"
        );
    }
    assert_eq!(app.mail().calendar_form(), Some(true));
    app.press(Key::K, CMD);
    app.type_text("edit title");
    app.key(Key::Enter);
    app.type_text("Dentist");
    app.press(Key::Enter, CMD);
    assert_eq!(app.mail().calendar_form(), None);
    let today = jiff::civil::date(2026, 11, 17);
    assert!(
        shown(&app, today)
            .iter()
            .any(|event| event.starts_with("Dentist"))
    );
    // It's held for Undo first.
    wait_for(&mut app, "the event is on iCloud", |app| {
        let files = icloud(app).files("Home");
        files.values().any(|file| file.contains("SUMMARY:Dentist"))
    });
}

#[test]
fn a_folder_made_in_the_move_picker_takes_the_conversation() {
    let mut app = start_icloud("icloud-folder");
    let first = app.subjects().first().cloned().expect("mail");
    app.key(Key::V);
    app.type_text("Q4 Planning");
    app.key(Key::Enter);
    app.settle();
    // The alert that names it asks to make it.
    app.key(Key::Enter);
    wait_for(&mut app, "the folder is on iCloud", |app| {
        icloud(app).folders().contains(&"Q4 Planning".to_owned())
    });
    wait_for(&mut app, "the conversation is in it", |app| {
        !icloud(app).messages("Q4 Planning").is_empty()
    });
    assert_ne!(app.subjects().first(), Some(&first));
}

#[test]
fn an_address_at_the_accounts_own_domain_can_be_sent_from() {
    let mut app = start_icloud("icloud-domain");
    icloud(&app).add_address("maya@lovelace.example", true);
    app.relaunch();
    app.sync();
    app.settle();
    app.key(Key::C);
    app.type_text("ann@example.com");
    app.key(Key::Enter);
    app.key(Key::Tab);
    app.type_text("From my domain");
    app.key(Key::Tab);
    app.type_text("Hi there");
    app.press(Key::F, CMD.plus(Modifiers::SHIFT));
    app.key(Key::ArrowDown);
    app.key(Key::Enter);
    app.wait(1.5);
    let texts = painted(&app);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("maya@lovelace.example")),
        "{texts:?}"
    );
    app.press(Key::Enter, CMD);
    wait_for(&mut app, "it's sent from the address", |app| {
        let sent = icloud(app).sent();
        sent.iter().any(|sent| sent.from == "maya@lovelace.example")
    });
}
