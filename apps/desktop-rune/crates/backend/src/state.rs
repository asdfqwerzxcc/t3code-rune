//! The environments and servers behind the public functions.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use rune::Tx;
use t3_core::{App, EnvironmentId, intent};

use crate::catalog::{Catalog, Route, Saved, Secrets};
use crate::connection::{
    Blocked, Connection, ConnectionStatus, Connector, Failure, Link, Phase, Update,
};
use crate::connectors::{OwnServer, Paired, attached_server};
use crate::http::Descriptor;
use crate::message::Message;
use crate::paths::{Home, persistent_id};
use crate::settings::DesktopSettings;
use crate::ssh::{Ask, PasswordQuestion, Passwords, Ssh, SshTarget};
use crate::{LOCAL, QUIT_LIMIT, WSL};

/// Emitted when a connection or server is added, removed or changes its status.
pub struct Changed;

#[derive(Clone, Debug, PartialEq)]
pub enum ConnectionKind {
    /// Run by this app on this computer.
    Local,
    /// Run by this app inside WSL.
    Wsl,
    /// A paired server at `address`.
    Remote,
    Ssh(SshTarget),
    /// Added with `add_connector`.
    Custom,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ConnectionInfo {
    pub id: Arc<str>,
    /// Known once it has connected; saved environments always know it.
    pub environment: Option<EnvironmentId>,
    pub kind: ConnectionKind,
    pub label: String,
    /// What to show for where it is: a URL, or `user@host`.
    pub address: Option<String>,
    pub enabled: bool,
    pub status: ConnectionStatus,
}

pub struct Entry {
    pub info: ConnectionInfo,
    /// Tells late news from a connection that was replaced under the same id.
    pub serial: u64,
    pub connection: Option<Connection>,
    /// The connection's own view.
    pub status: ConnectionStatus,
}

impl Entry {
    pub fn worker(&self) -> Option<&Connection> {
        self.connection.as_ref()
    }

    /// The attached connection's status is the only status.
    pub fn settle(&mut self) {
        self.info.status = self.status.clone();
    }
}

type Job = Box<dyn FnOnce() + Send>;

pub struct Backend {
    pub home: Result<Home, String>,
    pub settings: DesktopSettings,
    catalog: Catalog,
    pub secrets: Result<Secrets, String>,
    pub passwords: Passwords,
    pub entries: Vec<Entry>,
    pub questions: VecDeque<PasswordQuestion>,
    pub answer: rune::TextEdit,
    pub serial: u64,
    /// Runs file and keyring writes one after another, off the UI thread.
    writer: Sender<Job>,
}

impl Backend {
    pub fn new(home: Result<Home, String>) -> Self {
        let settings = home.as_ref().map(DesktopSettings::load).unwrap_or_default();
        let (writer, jobs) = channel::<Job>();
        std::thread::spawn(move || jobs.into_iter().for_each(|job| job()));
        Self {
            settings,
            catalog: home.as_ref().map(Catalog::load).unwrap_or_default(),
            secrets: home.as_ref().map(Secrets::new).map_err(Clone::clone),
            passwords: Passwords::default(),
            entries: Vec::new(),
            questions: VecDeque::new(),
            answer: rune::TextEdit::default(),
            serial: 0,
            writer,
            home,
        }
    }

    pub fn entry(&self, id: &str) -> Option<&Entry> {
        self.entries.iter().find(|entry| &*entry.info.id == id).or_else(|| {
            self.entries.iter().find(|entry| entry.info.environment.as_deref() == Some(id))
        })
    }

    pub fn entry_mut(&mut self, id: &str) -> Option<&mut Entry> {
        let id = Arc::clone(&self.entry(id)?.info.id);
        self.entries.iter_mut().find(|entry| entry.info.id == id)
    }

    pub fn write(&self, job: impl FnOnce() + Send + 'static) {
        let _ = self.writer.send(Box::new(job));
    }

    fn save_catalog(&self) {
        let catalog = self.catalog.clone();
        self.write(move || {
            if let Err(error) = catalog.save() {
                eprintln!("could not save the environment list: {error}");
            }
        });
    }
}

/// Failure for a debug build that was pointed at the live home.
pub fn no_home(error: &str) -> Failure {
    Failure::blocked(Blocked::Configuration, Message::plain(error.to_owned()))
}

/// Runs `work` on its own thread and `done` with the result on the UI thread.
pub fn background<T: Send + 'static>(
    app: &App,
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(&mut App, &mut Tx, T) + Send + 'static,
) {
    let Some(handle) = app.handle.clone() else { return };
    std::thread::spawn(move || {
        let result = work();
        handle.update(move |app: &mut App, tx: &mut Tx| done(app, tx, result));
    });
}

pub fn start(app: &mut App) {
    if let Some((url, token)) = attached_server() {
        let connector = OwnServer { url: url.clone(), token };
        let info = info(LOCAL, ConnectionKind::Local, "Local environment", Some(url), true);
        add_entry(app, info, Some(Box::new(connector)));
    } else {
        // No bundled Node server exists to start. Without T3_URL/T3_TOKEN (normally supplied by
        // the HelmR launcher), show an honest disabled local environment.
        let label = if cfg!(windows) { "Windows" } else { "Local environment" };
        let info = info(LOCAL, ConnectionKind::Local, label, None, false);
        add_entry(app, info, None);
    }
    for saved in app.get::<Backend>().catalog.environments.clone() {
        add_saved(app, saved);
    }
}

pub fn info(
    id: &str,
    kind: ConnectionKind,
    label: &str,
    address: Option<String>,
    enabled: bool,
) -> ConnectionInfo {
    ConnectionInfo {
        id: id.into(),
        environment: None,
        kind,
        label: label.to_owned(),
        address,
        enabled,
        status: ConnectionStatus::default(),
    }
}

/// Puts an entry in the list, in place of one with the same id, and starts connecting.
pub fn add_entry(app: &mut App, info: ConnectionInfo, connector: Option<Box<dyn Connector>>) {
    let handle = app.handle.clone();
    let backend = app.get_mut::<Backend>();
    backend.serial += 1;
    let serial = backend.serial;
    let id = Arc::clone(&info.id);
    let connection = connector.zip(handle).map(|(connector, handle)| {
        Connection::start(connector, info.enabled, move |update| {
            let id = Arc::clone(&id);
            handle
                .update(move |app: &mut App, tx: &mut Tx| on_update(app, tx, &id, serial, update));
        })
    });
    let entry = Entry { info, serial, connection, status: ConnectionStatus::default() };
    match backend.entries.iter_mut().find(|old| old.info.id == entry.info.id) {
        Some(old) => *old = entry,
        None => backend.entries.push(entry),
    }
}

fn on_update(app: &mut App, tx: &mut Tx, id: &str, serial: u64, update: Update) {
    let backend = app.get_mut::<Backend>();
    let Some(entry) = backend.entry_mut(id).filter(|entry| entry.serial == serial) else { return };
    match update {
        Update::Status(status) => {
            entry.status = status;
            entry.settle();
        }
        Update::Connected(Link { id: environment, environment: details }) => {
            entry.info.environment = Some(environment.clone());
            let own = matches!(entry.info.kind, ConnectionKind::Local | ConnectionKind::Wsl);
            let renamed = !own && entry.info.label != details.label;
            if renamed {
                entry.info.label.clone_from(&details.label);
            }
            let known = backend.catalog.environments.iter_mut();
            if let Some(saved) =
                known.into_iter().find(|saved| renamed && *saved.environment_id == *environment)
            {
                saved.label.clone_from(&details.label);
                backend.save_catalog();
            }
            app.environments.insert(environment.clone(), details);
            app.emit(tx, intent::Connected(environment));
        }
        Update::Disconnected(environment) => {
            disconnected(app, tx, id, &environment);
        }
    }
    app.emit(tx, Changed);
}

/// Takes an environment out of the app, unless another connection to the same one is open.
pub fn disconnected(app: &mut App, tx: &mut Tx, id: &str, environment: &EnvironmentId) {
    let elsewhere = app.get::<Backend>().entries.iter().any(|entry| {
        &*entry.info.id != id
            && entry.info.environment.as_ref() == Some(environment)
            && entry.status.phase == Phase::Connected
    });
    if !elsewhere && app.environments.remove(environment).is_some() {
        app.emit(tx, intent::Disconnected(environment.clone()));
    }
}

fn add_saved(app: &mut App, saved: Saved) {
    let environment = EnvironmentId::from(saved.environment_id.as_str());
    let Ok(secrets) = app.get::<Backend>().secrets.clone() else { return };
    let (kind, address, connector): (_, _, Box<dyn Connector>) = match saved.route {
        Route::Bearer { http_base } => {
            let connector =
                Paired { http_base: http_base.clone(), environment: saved.environment_id, secrets };
            (ConnectionKind::Remote, http_base, Box::new(connector))
        }
        Route::Ssh { target } => {
            let ssh = ssh(app, target.clone(), Some(saved.environment_id), secrets);
            (ConnectionKind::Ssh(target.clone()), target.host_spec(), Box::new(ssh))
        }
    };
    let mut info = info(&environment, kind, &saved.label, Some(address), saved.enabled);
    info.environment = Some(Arc::clone(&environment));
    add_entry(app, info, Some(connector));
}

fn ssh(app: &App, target: SshTarget, environment: Option<String>, secrets: Secrets) -> Ssh {
    let backend = app.get::<Backend>();
    let launcher = backend.home.as_ref().ok();
    let launcher = launcher.and_then(|home| persistent_id(&home.state.join("ssh-launcher-id")));
    let handle = app.handle.clone();
    let ask: Ask = Arc::new(move |question| {
        if let Some(handle) = &handle {
            handle.update(|app: &mut App, tx: &mut Tx| crate::view::ask(app, tx, question));
        }
    });
    let passwords = backend.passwords.clone();
    Ssh { target, environment, secrets, passwords, ask, launcher, tunnel: None }
}

/// Keeps a new environment and connects to it. Pairing again with a saved one replaces its route.
pub fn save(app: &mut App, tx: &mut Tx, saved: Saved) -> Result<EnvironmentId, Failure> {
    let id = EnvironmentId::from(saved.environment_id.as_str());
    let own = app.get::<Backend>().entry(&id).filter(|entry| entry.info.id != id);
    if own.is_some() {
        // This computer's own server needs no second route.
        return Ok(id);
    }
    let backend = app.get_mut::<Backend>();
    backend.catalog.put(saved.clone());
    backend.save_catalog();
    let was_open = app.get::<Backend>().entry(&id).is_some();
    add_saved(app, saved);
    if was_open {
        disconnected(app, tx, "", &id);
    }
    app.emit(tx, Changed);
    Ok(id)
}

pub fn add_ssh(
    app: &App,
    target: SshTarget,
    done: impl FnOnce(&mut App, &mut Tx, Result<EnvironmentId, Failure>) + Send + 'static,
) {
    let secrets = app.get::<Backend>().secrets.clone();
    let ssh = secrets.map(|secrets| ssh(app, target, None, secrets));
    let add = move || {
        let mut ssh = ssh.map_err(|error| no_home(&error))?;
        ssh.target = ssh.target.resolve();
        ssh.add()
    };
    background(app, add, |app, tx, saved: Result<Saved, Failure>| {
        let result = saved.and_then(|saved| save(app, tx, saved));
        done(app, tx, result);
    });
}

pub fn update_address(
    app: &App,
    id: &str,
    address: &str,
    done: impl FnOnce(&mut App, &mut Tx, Result<(), Failure>) + Send + 'static,
) {
    let saved = app.get::<Backend>().catalog.environments.iter().find(|e| e.environment_id == id);
    let blocked = |message: Message| Failure::blocked(Blocked::Configuration, message);
    let saved = match saved {
        None => Err(blocked("This environment is no longer saved.".into())),
        Some(Saved { route: Route::Ssh { .. }, .. }) => {
            Err(blocked("Only saved bearer environments can be edited.".into()))
        }
        Some(saved) => crate::pairing::http_base(address)
            .map(|http_base| Saved { route: Route::Bearer { http_base }, ..saved.clone() })
            .map_err(blocked),
    };
    let check = move || {
        let saved = saved?;
        let Route::Bearer { http_base } = &saved.route else { return Ok(saved) };
        let descriptor = Descriptor::fetch(http_base)?;
        if descriptor.environment_id != saved.environment_id {
            let text = "That address reaches {host}, a different machine. Add it as its own environment instead.";
            return Err(blocked(Message::new(text).with("host", descriptor.label)));
        }
        Ok(saved)
    };
    background(app, check, |app, tx, saved: Result<Saved, Failure>| {
        let result = saved.and_then(|saved| save(app, tx, saved)).map(drop);
        done(app, tx, result);
    });
}

pub fn add_connector(
    app: &mut App,
    tx: &mut Tx,
    id: &str,
    label: &str,
    connector: Box<dyn Connector>,
) {
    let open = app.get::<Backend>().entry(id).and_then(|entry| entry.info.environment.clone());
    add_entry(app, info(id, ConnectionKind::Custom, label, None, true), Some(connector));
    if let Some(environment) = open {
        disconnected(app, tx, id, &environment);
    }
    app.emit(tx, Changed);
}

pub fn set_enabled(app: &mut App, tx: &mut Tx, id: &str, enabled: bool) {
    let backend = app.get_mut::<Backend>();
    let Some(entry) = backend.entry_mut(id) else { return };
    if entry.info.enabled == enabled {
        return;
    }
    entry.info.enabled = enabled;
    let id = Arc::clone(&entry.info.id);
    if let Some(connection) = &entry.connection {
        connection.enable(enabled);
    }
    if &*id == LOCAL || &*id == WSL {
        let settings = &mut app.get_mut::<Backend>().settings;
        let field = if &*id == LOCAL {
            &mut settings.local_environment_enabled
        } else {
            &mut settings.wsl_backend_enabled
        };
        *field = enabled;
        save_settings(app);
    } else {
        let known = backend.catalog.environments.iter_mut();
        if let Some(saved) = known.into_iter().find(|saved| *saved.environment_id == *id) {
            saved.enabled = enabled;
            backend.save_catalog();
        }
    }
    app.emit(tx, Changed);
}

pub fn restart(app: &mut App, _tx: &mut Tx, id: &str) {
    if let Some(connection) = app.get::<Backend>().entry(id).and_then(Entry::worker) {
        connection.retry();
    }
}

pub fn update_settings(app: &mut App, tx: &mut Tx, change: impl FnOnce(&mut DesktopSettings)) {
    let backend = app.get_mut::<Backend>();
    let before = backend.settings.clone();
    change(&mut backend.settings);
    let now = backend.settings.clone();
    if now == before {
        return;
    }
    save_settings(app);
    app.emit(tx, Changed);
}

pub fn save_settings(app: &App) {
    let backend = app.get::<Backend>();
    let settings = backend.settings.clone();
    let Ok(home) = backend.home.clone() else { return };
    backend.write(move || {
        if let Err(error) = settings.save(&home) {
            eprintln!("could not save the desktop settings: {error}");
        }
    });
}

pub fn remove(app: &mut App, tx: &mut Tx, id: &str) {
    let backend = app.get_mut::<Backend>();
    let Some(entry) = backend.entry(id) else { return };
    if matches!(entry.info.kind, ConnectionKind::Local | ConnectionKind::Wsl) {
        return;
    }
    let (id, environment) = (Arc::clone(&entry.info.id), entry.info.environment.clone());
    // Dropping the connection closes it on its own thread.
    backend.entries.retain(|entry| entry.info.id != id);
    let before = backend.catalog.environments.len();
    backend.catalog.environments.retain(|saved| *saved.environment_id != *id);
    if backend.catalog.environments.len() != before {
        backend.save_catalog();
        if let Ok(secrets) = backend.secrets.clone() {
            let id = Arc::clone(&id);
            backend.write(move || {
                if let Err(error) = secrets.delete(&id) {
                    eprintln!("could not delete a saved token: {error}");
                }
            });
        }
    }
    if let Some(environment) = environment {
        disconnected(app, tx, &id, &environment);
    }
    app.emit(tx, Changed);
}

/// Everything that is still closing.
#[must_use = "the servers stop on their own, but only `wait` knows when"]
pub struct Shutdown(Vec<Receiver<()>>);

impl Shutdown {
    /// Blocks until all of it closed, or the quit limit passed.
    pub fn wait(self) {
        // Leaves time to clean up before the app is ended anyway.
        let until = Instant::now() + QUIT_LIMIT - Duration::from_millis(500);
        for closed in self.0 {
            let _ = closed.recv_timeout(until.saturating_duration_since(Instant::now()));
        }
        crate::ssh::clean_up();
    }
}

pub fn shutdown(app: &mut App) -> Shutdown {
    let backend = app.get_mut::<Backend>();
    // Anyone still waiting for a password hears no.
    backend.questions.clear();
    let mut closing = Vec::new();
    for entry in std::mem::take(&mut backend.entries) {
        closing.extend(entry.connection.map(|connection| connection.end()));
    }
    let (done, written) = channel();
    backend.write(move || {
        let _ = done.send(());
    });
    closing.push(written);
    app.environments.clear();
    Shutdown(closing)
}
