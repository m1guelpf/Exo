//! The app driven end to end for the integration tests: mock-servers, a fresh store, keys and
//! clicks.

#![allow(
    dead_code,
    reason = "each test binary uses a different part of the fixture"
)]

use std::{
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use egui::{Event, Key, Modifiers, PointerButton, Pos2, vec2};
use egui_kittest::Harness;
use exo::{
    App, Clock, Mail, Start,
    account::{Account, Credentials},
};

/// The app on a fresh store synced from in-process mock servers, at 1280×800.
pub struct Fixture {
    pub harness: Running,
    /// Serves the mock, and runs what other devices do to it.
    runtime: tokio::runtime::Runtime,
    server: mock_servers::MockServer,
    endpoints: gmail::Endpoints,
    /// What time the app thinks it is, which is the mock's clock until [`Fixture::set_now`].
    now: Arc<Mutex<jiff::Zoned>>,
    /// Takes People API connections and never answers, for [`start_with_silent_people`].
    _silent: Option<std::net::TcpListener>,
    /// Whose mail the account's is ([`start_outlook`], [`start_icloud`]).
    service: Service,
    /// iCloud Mail, for [`start_icloud`].
    pub icloud: Option<mock_servers::ICloudServer>,
    /// Last, so the app is gone before its store is.
    dir: Dir,
}

/// Whose mail the account's is.
#[derive(Clone)]
enum Service {
    Google,
    Microsoft,
    ICloud(Box<icloud::Endpoints>),
}

/// The running app's harness. [`Fixture::relaunch`] empties it to quit the app before the next one
/// opens the store, as only one Exo runs at a time.
pub struct Running(Option<Harness<'static, App>>);

impl Deref for Running {
    type Target = Harness<'static, App>;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("the app is running")
    }
}

impl DerefMut for Running {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().expect("the app is running")
    }
}

/// The fixture's folder (the store, attachment previews), deleted when the fixture is.
struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Where in the fixture's folder the app keeps attachment previews.
const PREVIEWS: &str = "previews";

/// Starts the app on an account with one Inbox and no splits, which most tests are about.
/// `name` keeps concurrent tests' stores apart.
pub fn start(name: &str) -> Fixture {
    start_with(
        name,
        mock_servers::Config::default(),
        false,
        true,
        &|_| {},
        Service::Google,
        None,
    )
}

/// [`start`], with the account's settings changed by `change` first.
pub fn start_with_settings(name: &str, change: &dyn Fn(&mut exo_store::Settings)) -> Fixture {
    start_with(
        name,
        mock_servers::Config::default(),
        false,
        true,
        change,
        Service::Google,
        None,
    )
}

/// [`start`], with Google's People API (contacts) taking requests and never answering.
pub fn start_with_silent_people(name: &str) -> Fixture {
    start_with(
        name,
        mock_servers::Config::default(),
        true,
        true,
        &|_| {},
        Service::Google,
        None,
    )
}

/// [`start`] on a new account as Exo sets it up: Important and Other, and the default splits.
pub fn start_new_account(name: &str) -> Fixture {
    start_with(
        name,
        mock_servers::Config::default(),
        false,
        false,
        &|_| {},
        Service::Google,
        None,
    )
}

/// [`start`], with the saved contacts and colleagues having photos of their own.
pub fn start_with_contact_photos(name: &str) -> Fixture {
    let config = mock_servers::Config {
        contact_photos: true,
        ..mock_servers::Config::default()
    };
    start_with(name, config, false, true, &|_| {}, Service::Google, None)
}

/// [`start`], with the mock's account signed in as a Microsoft account, its mail Outlook's.
pub fn start_outlook(name: &str) -> Fixture {
    start_with(
        name,
        mock_servers::Config::default(),
        false,
        true,
        &|_| {},
        Service::Microsoft,
        None,
    )
}

/// [`start_outlook`] with Important/Other and default splits enabled (as on a new account).
pub fn start_outlook_new_account(name: &str) -> Fixture {
    start_with(
        name,
        mock_servers::Config::default(),
        false,
        false,
        &|_| {},
        Service::Microsoft,
        None,
    )
}

/// [`start_outlook`], with saved contacts and directory colleagues having photos of their own.
pub fn start_outlook_with_contact_photos(name: &str) -> Fixture {
    let config = mock_servers::Config {
        contact_photos: true,
        ..mock_servers::Config::default()
    };
    start_with(name, config, false, true, &|_| {}, Service::Microsoft, None)
}

/// [`start`], with the mock's account as an iCloud one, its mail read over IMAP.
pub fn start_icloud(name: &str) -> Fixture {
    let config = mock_servers::Config::default();
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let server = runtime
        .block_on(mock_servers::ICloudServer::start(
            &config,
            mock_servers::Extensions::All,
        ))
        .expect("iCloud starts");
    let service = Service::ICloud(Box::new(server.endpoints()));
    start_with(
        name,
        config,
        false,
        true,
        &|_| {},
        service,
        Some((runtime, server)),
    )
}

fn start_with(
    name: &str,
    config: mock_servers::Config,
    silent_people: bool,
    one_inbox: bool,
    change: &dyn Fn(&mut exo_store::Settings),
    service: Service,
    icloud: Option<(tokio::runtime::Runtime, mock_servers::ICloudServer)>,
) -> Fixture {
    let now = Arc::new(Mutex::new(config.now.clone()));
    let (runtime, icloud) = match icloud {
        Some((runtime, server)) => (runtime, Some(server)),
        None => (tokio::runtime::Runtime::new().expect("runtime"), None),
    };
    let server = runtime
        .block_on(mock_servers::MockServer::start(config))
        .expect("mock starts");
    let mut endpoints = server.endpoints();
    let silent = silent_people.then(|| {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
        let address = listener.local_addr().expect("an address");
        endpoints.people = format!("http://{address}/").parse().expect("a URL");
        listener
    });
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "exo-keyboard-{name}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    // A killed test process leaves its folder behind, and process ids come round again.
    let _ = std::fs::remove_dir_all(&dir);
    if one_inbox {
        runtime.block_on(async {
            let credentials = credentials(&endpoints, &service);
            let store = exo_store::Store::open(&dir, &credentials.key(), remote(&credentials))
                .await
                .expect("store opens");
            let mut settings = exo_store::Settings::default();
            settings.set_up_splits(Vec::new);
            settings.toggle_important_other();
            change(&mut settings);
            store.save_settings(&settings).await.expect("settings save");
        });
    }
    let mut harness = launch(&dir, &endpoints, &now, &service);
    use_split_library(&mut harness, None);
    let mut fixture = Fixture {
        harness: Running(Some(harness)),
        runtime,
        server,
        endpoints,
        now,
        _silent: silent,
        service,
        icloud,
        dir: Dir(dir),
    };
    fixture.settle();
    fixture
}

/// Uses `library` as the split library, whatever the assets hold.
fn use_split_library(
    harness: &mut Harness<'static, App>,
    library: Option<exo_store::SplitLibrary>,
) {
    if let Some(mail) = harness.state_mut().mail_mut() {
        mail.set_split_library(library);
    }
}

/// The mock's account.
const ACCOUNT: &str = "maya@brightmoor.co";

/// The mock's account as `service`'s, Google's and Microsoft's at `endpoints`.
fn credentials(endpoints: &gmail::Endpoints, service: &Service) -> Credentials {
    match service {
        Service::Microsoft => Credentials::Outlook {
            email: ACCOUNT.into(),
            endpoints: outlook::Endpoints::mock(&endpoints.gmail),
            tokens: std::sync::Arc::new(outlook::StaticToken(
                mock_servers::DEV_ACCESS_TOKEN.into(),
            )),
        },
        Service::Google => Credentials::Gmail {
            email: ACCOUNT.into(),
            endpoints: endpoints.clone(),
            tokens: std::sync::Arc::new(gmail::StaticToken(mock_servers::DEV_ACCESS_TOKEN.into())),
        },
        Service::ICloud(endpoints) => Credentials::ICloud {
            email: ACCOUNT.into(),
            endpoints: endpoints.as_ref().clone(),
            passwords: std::sync::Arc::new(icloud::StaticPassword(
                mock_servers::ICLOUD_PASSWORD.into(),
            )),
        },
    }
}

/// Where `credentials`' mail is, for a store.
fn remote(credentials: &Credentials) -> exo_store::Remote {
    match credentials.clone() {
        Credentials::Gmail {
            endpoints, tokens, ..
        } => exo_store::Remote::Gmail { endpoints, tokens },
        Credentials::Outlook {
            endpoints, tokens, ..
        } => exo_store::Remote::Outlook { endpoints, tokens },
        Credentials::ICloud {
            email,
            endpoints,
            passwords,
        } => exo_store::Remote::ICloud {
            endpoints,
            email,
            passwords,
        },
    }
}

/// The app on the mock's account, its store and attachment previews in `dir`, its clock `now`.
fn launch(
    dir: &Path,
    endpoints: &gmail::Endpoints,
    now: &Arc<Mutex<jiff::Zoned>>,
    service: &Service,
) -> Harness<'static, App> {
    let now = now.clone();
    let clock = Clock::new(move || now.lock().expect("the clock's lock").clone());
    let credentials = credentials(endpoints, service);
    let assets = exo::assets_dir();
    let store_dir = dir.to_owned();
    let mut harness = Harness::builder()
        .with_size([1280.0, 800.0])
        .with_os(egui::os::OperatingSystem::Mac)
        .with_step_dt(1.0 / 60.0)
        .build_eframe(move |cc| {
            let account =
                Account::open(&store_dir, credentials, cc.egui_ctx.clone()).expect("store opens");
            App::new(cc, &assets, Start::Mail(Box::new(account)), clock).expect("launches")
        });
    // Tests run side by side, in this process and others, and the cache in the temp directory is
    // shared, so each fixture keeps its previews in its own folder.
    if let Some(mail) = harness.state_mut().mail_mut() {
        mail.set_preview_cache(dir.join(PREVIEWS));
    }
    harness
}

impl Fixture {
    /// Quits the app and opens it again on the same store, as relaunching Exo does. The app is
    /// gone, having saved and sent what it held, before the next one opens the store.
    pub fn relaunch(&mut self) {
        self.harness.0 = None;
        self.harness.0 = Some(launch(
            &self.dir.0,
            &self.endpoints,
            &self.now,
            &self.service,
        ));
        use_split_library(&mut self.harness, None);
        self.settle();
    }

    /// Gives the app the made-up split library in `support/split-library.json`.
    pub fn with_sample_split_library(&mut self) {
        let library = include_str!("split-library.json")
            .parse()
            .expect("the sample parses");
        use_split_library(&mut self.harness, Some(library));
        self.settle();
    }

    /// Sets the app's clock to `at`, as time passing does, and runs a frame.
    pub fn set_now(&mut self, at: jiff::Zoned) {
        *self.now.lock().expect("the clock's lock") = at;
        self.harness.run_steps(1);
    }

    /// The mail on screen.
    pub fn mail(&self) -> &Mail {
        self.harness.state().mail().expect("the fixture shows mail")
    }

    /// The mail on screen, to change.
    pub fn mail_mut(&mut self) -> &mut Mail {
        self.harness
            .state_mut()
            .mail_mut()
            .expect("the fixture shows mail")
    }

    /// Where the app keeps attachment previews.
    pub fn previews(&self) -> PathBuf {
        self.dir.0.join(PREVIEWS)
    }

    /// A folder `name` in the fixture's, deleted with it once the app is gone.
    pub fn folder(&self, name: &str) -> PathBuf {
        self.dir.0.join(name)
    }

    /// Runs frames until the app has nothing in flight and animations (such as the 550 ms
    /// slide-out) are over. While waiting on background work, egui's virtual clock is held steady
    /// so heavy parallel load doesn't advance past short UI timers; once idle, virtual time jumps
    /// past the 550 ms animation window in two frames instead of rendering 40 identical ones.
    pub fn settle(&mut self) {
        let started = Instant::now();
        let mut jumped = false;
        while started.elapsed() < Duration::from_secs(30) {
            if !self.harness.state().is_idle() {
                let now = self.harness.ctx.input(|i| i.time);
                self.harness.input_mut().time = Some(now);
                self.harness.run_steps(1);
                self.harness.input_mut().time = None;
            } else {
                self.harness.run_steps(1);
            }
            if self.harness.state().is_idle() {
                if jumped {
                    // One extra frame so any follow-up state produced at the jumped timestamp
                    // settles before returning.
                    self.harness.run_steps(1);
                    if self.harness.state().is_idle() {
                        break;
                    }
                    jumped = false;
                } else {
                    let now = self.harness.ctx.input(|i| i.time);
                    self.harness.input_mut().time = Some(now + 40.0 / 60.0);
                    self.harness.run_steps(1);
                    self.harness.input_mut().time = None;
                    jumped = true;
                }
            } else {
                jumped = false;
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    pub fn press(&mut self, key: Key, modifiers: Modifiers) {
        let event = |pressed| Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        };
        self.harness.input_mut().events.push(event(true));
        self.harness.run_steps(1);
        self.harness.input_mut().events.push(event(false));
        self.settle();
    }

    pub fn key(&mut self, key: Key) {
        self.press(key, Modifiers::NONE);
    }

    /// Types `text` into whatever has the keyboard.
    pub fn type_text(&mut self, text: &str) {
        for ch in text.chars() {
            self.harness
                .input_mut()
                .events
                .push(Event::Text(ch.to_string()));
            self.harness.run_steps(1);
        }
        self.settle();
    }

    /// Lets `seconds` of app time pass (autosave, toasts), then settles.
    pub fn wait(&mut self, seconds: f32) {
        let total = f64::from(seconds);
        let steps = (total / 0.1).ceil().max(1.0) as usize;
        let dt = total / steps as f64;
        for _ in 0..steps {
            let now = self.harness.ctx.input(|i| i.time);
            self.harness.input_mut().time = Some(now + dt);
            self.harness.run_steps(1);
        }
        self.harness.input_mut().time = None;
        self.settle();
    }

    /// Moves the pointer onto `at` and reads the cursor after one frame, without settling.
    pub fn hover_instant(&mut self, at: Pos2) -> egui::CursorIcon {
        self.harness
            .input_mut()
            .events
            .push(Event::PointerMoved(at));
        self.harness.run_steps(1);
        self.harness.output().platform_output.cursor_icon
    }

    /// Moves the pointer onto `at`, as a mouse arrives, and returns the cursor it shows there.
    pub fn hover(&mut self, at: Pos2) -> egui::CursorIcon {
        for to in [at - vec2(5.0, 0.0), at] {
            self.harness
                .input_mut()
                .events
                .push(Event::PointerMoved(to));
            self.harness.run_steps(1);
        }
        self.settle();
        self.harness.output().platform_output.cursor_icon
    }

    /// Moves the pointer onto `at`, as a mouse arrives, and clicks there.
    pub fn click(&mut self, at: Pos2) {
        for to in [at - vec2(5.0, 0.0), at] {
            self.harness
                .input_mut()
                .events
                .push(Event::PointerMoved(to));
            self.harness.run_steps(1);
        }
        for pressed in [true, false] {
            let button = PointerButton::Primary;
            self.harness.input_mut().events.push(Event::PointerButton {
                pos: at,
                button,
                pressed,
                modifiers: Modifiers::NONE,
            });
            self.harness.run_steps(1);
        }
        self.settle();
    }

    /// Moves the pointer onto `at` and right-clicks there.
    pub fn right_click(&mut self, at: Pos2) {
        for to in [at - vec2(5.0, 0.0), at] {
            self.harness
                .input_mut()
                .events
                .push(Event::PointerMoved(to));
            self.harness.run_steps(1);
        }
        for pressed in [true, false] {
            let button = PointerButton::Secondary;
            self.harness.input_mut().events.push(Event::PointerButton {
                pos: at,
                button,
                pressed,
                modifiers: Modifiers::NONE,
            });
            self.harness.run_steps(1);
        }
        self.settle();
    }

    /// Presses at `from`, moves to `to` in steps with the button down, and lets go there.
    pub fn drag(&mut self, from: Pos2, to: Pos2) {
        let button = PointerButton::Primary;
        self.harness
            .input_mut()
            .events
            .push(Event::PointerMoved(from));
        self.harness.run_steps(1);
        self.harness.input_mut().events.push(Event::PointerButton {
            pos: from,
            button,
            pressed: true,
            modifiers: Modifiers::NONE,
        });
        self.harness.run_steps(1);
        for step in 1..=10 {
            self.harness.input_mut().events.push(Event::PointerMoved(
                from + (to - from) * (step as f32 / 10.0),
            ));
            self.harness.run_steps(1);
        }
        self.harness.input_mut().events.push(Event::PointerButton {
            pos: to,
            button,
            pressed: false,
            modifiers: Modifiers::NONE,
        });
        self.harness.run_steps(1);
        self.settle();
    }

    /// The mock's Gmail, as another device sees it. Run its calls with [`Fixture::block_on`].
    pub fn gmail(&self) -> gmail::Client {
        gmail::Client::new(
            self.server.endpoints(),
            gmail::StaticToken(mock_servers::DEV_ACCESS_TOKEN.into()),
        )
    }

    /// The mock's Microsoft Graph, as another device sees it. Run its calls with
    /// [`Fixture::block_on`].
    pub fn graph(&self) -> outlook::Client {
        outlook::Client::new(
            outlook::Endpoints::mock(&self.server.url()),
            outlook::StaticToken(mock_servers::DEV_ACCESS_TOKEN.into()),
        )
    }

    /// Arms a mock server fault (`/__mock/faults`), or with `None` clears every one.
    pub fn fault(&self, fault: Option<serde_json::Value>) {
        let url = self.server.url().join("/__mock/faults").expect("a URL");
        let client = reqwest::Client::new();
        let request = match fault {
            Some(fault) => client.post(url).json(&fault),
            None => client.delete(url),
        };
        self.block_on(request.send()).expect("the mock takes it");
    }

    /// The Gmail quota units the app has spent so far (`/__mock/quota`), leaving out
    /// `history.list`. The routine sync calls it to look for new mail, and a busy machine can land
    /// that call in any window.
    pub fn units(&self) -> u64 {
        let url = self.server.url().join("/__mock/quota").expect("a URL");
        let quota: serde_json::Value = self
            .block_on(async { reqwest::get(url).await?.json().await })
            .expect("the mock answers");
        let history = quota["methods"]["history.list"]["units"]
            .as_u64()
            .unwrap_or_default();
        quota["units"].as_u64().expect("units") - history
    }

    /// Takes the mock away, as losing the network does, so nothing the app asks gets an answer.
    pub fn disconnect(&mut self) {
        self.runtime.block_on(self.server.disconnect());
    }

    /// Brings the mock back after [`Fixture::disconnect`], on the same port.
    pub fn reconnect(&mut self) {
        self.runtime
            .block_on(self.server.reconnect())
            .expect("the mock's port is free again");
    }

    pub fn mock_url(&self) -> url::Url {
        self.server.url()
    }

    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.runtime.block_on(future)
    }

    /// Syncs now, as the window regaining focus does.
    pub fn sync(&mut self) {
        self.harness.input_mut().focused = false;
        self.harness.run_steps(2);
        self.harness.input_mut().focused = true;
        self.settle();
    }

    pub fn subjects(&self) -> Vec<String> {
        self.mail()
            .inbox()
            .threads()
            .iter()
            .map(|thread| thread.subject.clone())
            .collect()
    }

    pub fn cursor(&self) -> String {
        self.mail()
            .inbox()
            .cursor()
            .map(|thread| thread.subject.clone())
            .unwrap_or_default()
    }
}
