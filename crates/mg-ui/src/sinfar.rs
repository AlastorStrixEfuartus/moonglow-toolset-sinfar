//! Builder account and queued area saves. One worker preserves save order.
use crate::sinfar_portal::{AreaSnapshot, Erf, SESSION_EXPIRED, Session, area_prefix, destination};
use crate::{Log, SinfarSaveMode, Tab};
use mg_core::{ResRef, ResType};
use mg_module::Module;
use mg_resman::ResKey;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;
use zeroize::Zeroizing;

#[cfg(windows)]
mod credentials;
#[cfg(not(windows))]
mod credentials {
    pub(super) const SUPPORTED: bool = false;
    pub(super) const SINFAR: Unavailable = Unavailable;
    pub(super) struct Unavailable;

    impl Unavailable {
        pub(super) fn contains(&self) -> std::io::Result<bool> {
            Ok(false)
        }

        pub(super) fn read(&self) -> std::io::Result<Option<super::Login>> {
            Ok(None)
        }

        pub(super) fn write(&self, _: &str, _: &str) -> std::io::Result<()> {
            Err(std::io::ErrorKind::Unsupported.into())
        }

        pub(super) fn forget(&self) -> std::io::Result<()> {
            Ok(())
        }
    }
}

type Login = (String, Zeroizing<String>);
type ReadSavedLogin = fn() -> std::io::Result<Option<Login>>;

struct SavedLogin {
    read: ReadSavedLogin,
    tried_initial: bool,
}

impl SavedLogin {
    fn new(read: ReadSavedLogin) -> Self {
        Self { read, tried_initial: false }
    }
}

fn read_login(read: ReadSavedLogin) -> Result<Login, String> {
    read()
        .map_err(|e| format!("Could not read the saved Sinfar login: {e}. {SIGN_IN}"))?
        .ok_or_else(|| SIGN_IN.to_owned())
}

const SIGN_IN: &str = "Sign in under Options › Sinfar to upload.";

enum Job {
    Login {
        login: Login,
        remember: bool,
    },
    Refresh,
    Logout,
    Save {
        area: String,
        archive: Vec<u8>,
        path: PathBuf,
        local_before: AreaSnapshot,
        saved_login: Option<ReadSavedLogin>,
    },
}
enum Reply {
    Access { session: Result<(String, Vec<Erf>), String>, remembered: Option<std::io::Result<()>> },
    Save { result: Result<String, String>, session: Option<(String, Vec<Erf>)> },
    Logout,
}
struct Worker {
    jobs: Sender<Job>,
    replies: Receiver<Reply>,
}
struct SignedIn {
    name: String,
    client: Session,
    erfs: Vec<Erf>,
}

fn renew_session(
    read: Option<ReadSavedLogin>,
    account: &str,
    authenticate: &impl Fn(&str, &str) -> Result<Session, String>,
) -> Result<SignedIn, String> {
    let (name, password) = read_login(read.ok_or(SIGN_IN)?)?;
    if !name.eq_ignore_ascii_case(account) {
        return Err(format!("The saved login belongs to a different Sinfar account. {SIGN_IN}"));
    }
    let client = authenticate(&name, &password)?;
    drop(password);
    let erfs = client.erfs()?;
    Ok(SignedIn { name, client, erfs })
}

impl Worker {
    fn start() -> Self {
        Self::with_login(Session::login)
    }

    fn with_login(
        authenticate: impl Fn(&str, &str) -> Result<Session, String> + Send + 'static,
    ) -> Self {
        let (jobs, requests) = mpsc::channel();
        let (tx, replies) = mpsc::channel();
        std::thread::spawn(move || {
            let mut session: Option<SignedIn> = None;
            let mut unverified = BTreeMap::new();
            for job in requests {
                let reply = match job {
                    Job::Login { login: (name, password), remember } => {
                        session = None;
                        let mut remembered = None;
                        let access = authenticate(&name, &password).and_then(|client| {
                            if remember {
                                remembered = Some(credentials::SINFAR.write(&name, &password));
                            }
                            drop(password);
                            let erfs = client.erfs()?;
                            session =
                                Some(SignedIn { name: name.clone(), client, erfs: erfs.clone() });
                            Ok((name, erfs))
                        });
                        Reply::Access { session: access, remembered }
                    }
                    Job::Refresh => {
                        let access =
                            session.as_mut().ok_or_else(|| SIGN_IN.to_owned()).and_then(|s| {
                                s.erfs = s.client.erfs()?;
                                Ok((s.name.clone(), s.erfs.clone()))
                            });
                        if access.is_err() {
                            session = None
                        }
                        Reply::Access { session: access, remembered: None }
                    }
                    Job::Logout => {
                        if let Some(s) = session.take() {
                            s.client.logout();
                        }
                        Reply::Logout
                    }
                    Job::Save { area, archive, path, local_before, saved_login } => {
                        let result = (|| {
                            let s = session
                                .as_ref()
                                .ok_or_else(|| format!("{area}: Upload skipped. {SIGN_IN}"))?;
                            let erf = destination(&s.erfs, &area)
                                .map_err(|e| format!("{area}: Upload skipped. {e}."))?;
                            let id = erf.id;
                            let label = format!("{area} (ERF {id})");
                            // Keep the original local baseline across retries.
                            let key = (id, path, area.clone());
                            let original = unverified.entry(key.clone()).or_insert(local_before);
                            let mut result = s.client.publish(erf, &area, &archive, original);
                            // This exact error comes from the authenticated ERF list
                            // before the upload POST, so the save can be retried once.
                            if result.as_ref().is_err_and(|error| error == SESSION_EXPIRED) {
                                let account = s.name.clone();
                                session = None;
                                let signed_in = renew_session(saved_login, &account, &authenticate)
                                    .map_err(|e| format!("{label}: {SESSION_EXPIRED}. {e}"))?;
                                session = Some(signed_in);
                                let s = session.as_ref().unwrap();
                                let erf = destination(&s.erfs, &area).map_err(|e| {
                                    format!("{label}: Upload skipped after sign-in. {e}.")
                                })?;
                                if erf.id != id {
                                    return Err(format!(
                                        "{label}: Upload skipped after sign-in. The matching ERF changed."
                                    ));
                                }
                                result = s.client.publish(erf, &area, &archive, original);
                                if result.as_ref().is_err_and(|error| error == SESSION_EXPIRED) {
                                    session = None;
                                    result = Err(format!("{SESSION_EXPIRED}. {SIGN_IN}"));
                                }
                                result = result.map(|message| {
                                    format!(
                                        "Signed in again with the saved Sinfar login. {message}"
                                    )
                                });
                            }
                            if result.is_ok() {
                                unverified.remove(&key);
                            }
                            result
                                .map(|m| format!("{label}: {m}"))
                                .map_err(|e| format!("{label}: {e}"))
                        })();
                        let session = session.as_ref().map(|s| (s.name.clone(), s.erfs.clone()));
                        Reply::Save { result, session }
                    }
                };
                if tx.send(reply).is_err() {
                    break;
                }
            }
        });
        Self { jobs, replies }
    }
}
#[derive(Default)]
pub(super) struct Portal {
    worker: Option<Worker>,
    pending: usize,
    signing_in: bool,
    /// Allows the initial save and expired sessions to use the saved login until sign-out.
    saved_login_on_save: Option<SavedLogin>,
    account: Option<String>,
    name: String,
    password: Zeroizing<String>,
    remember: bool,
    has_saved_login: Option<bool>,
    storage_status: String,
    erfs: Vec<Erf>,
    status: String,
}
impl Portal {
    pub(super) fn use_saved_login_on_save(&mut self) {
        self.saved_login_on_save = Some(SavedLogin::new(|| credentials::SINFAR.read()));
    }

    fn queue(&mut self, job: Job) -> Result<(), String> {
        let login = matches!(&job, Job::Login { .. });
        let logout = matches!(&job, Job::Logout);
        self.worker
            .get_or_insert_with(Worker::start)
            .jobs
            .send(job)
            .map_err(|_| "Sinfar worker stopped".to_owned())?;
        self.pending += 1;
        if login {
            self.signing_in = true;
        }
        if logout {
            self.saved_login_on_save = None;
            self.account = None;
            self.erfs.clear();
        }
        Ok(())
    }
    pub(super) fn poll(&mut self, ctx: &egui::Context, log: &mut Log) {
        while self.pending > 0 {
            let Some(worker) = &self.worker else { break };
            let reply = match worker.replies.try_recv() {
                Ok(r) => r,
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(150));
                    break;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.worker = None;
                    self.pending = 0;
                    self.signing_in = false;
                    self.account = None;
                    self.erfs.clear();
                    self.status = "Sinfar worker stopped".into();
                    log.error(&self.status);
                    break;
                }
            };
            self.pending -= 1;
            let result = match reply {
                Reply::Access { session, remembered } => {
                    self.signing_in = false;
                    if let Some(result) = remembered {
                        match result {
                            Ok(()) => {
                                self.has_saved_login = Some(true);
                                self.storage_status =
                                    "Login saved in Windows Credential Manager.".into();
                            }
                            Err(e) => {
                                self.storage_status =
                                    format!("Could not remember the Sinfar login: {e}");
                            }
                        }
                    }
                    self.account = None;
                    self.erfs.clear();
                    session.map(|(name, erfs)| {
                        let writable = erfs.iter().filter(|erf| erf.writable).count();
                        let msg = format!(
                            "Signed in as {name}. {writable} writable ERFs, {} visible.",
                            erfs.len()
                        );
                        self.account = Some(name);
                        self.erfs = erfs;
                        msg
                    })
                }
                Reply::Logout => {
                    self.account = None;
                    self.erfs.clear();
                    Ok("Signed out of Sinfar".into())
                }
                Reply::Save { result, session } => {
                    let (account, erfs) = session.map_or_else(
                        || (None, Vec::new()),
                        |(account, erfs)| (Some(account), erfs),
                    );
                    self.account = account;
                    self.erfs = erfs;
                    result
                }
            };
            match result {
                Ok(s) => {
                    log.info(&s);
                    self.status = s;
                }
                Err(s) => {
                    log.error(&s);
                    self.status = s;
                }
            }
        }
    }

    pub(super) fn options(&mut self, ui: &mut egui::Ui, on_save: &mut SinfarSaveMode) {
        crate::widgets::section_heading(ui, "Builder account");
        if credentials::SUPPORTED && self.has_saved_login.is_none() {
            self.has_saved_login = Some(match credentials::SINFAR.contains() {
                Ok(found) => found,
                Err(e) => {
                    self.storage_status = format!("Could not check for a saved Sinfar login: {e}");
                    false
                }
            });
        }
        let mut job = None;
        ui.add_enabled_ui(self.pending == 0, |ui| {
            if let Some(name) = &self.account {
                ui.label(format!("Signed in as {name}"));
                ui.horizontal(|ui| {
                    if ui.button("Refresh ERFs").clicked() {
                        job = Some(Job::Refresh)
                    }
                    if ui.button("Sign out").clicked() {
                        job = Some(Job::Logout)
                    }
                });
                for (title, writable) in [("Writable ERFs", true), ("Read-only ERFs", false)] {
                    ui.collapsing(title, |ui| {
                        for erf in self.erfs.iter().filter(|erf| erf.writable == writable) {
                            ui.hyperlink_to(
                                format!("{}  ·  ERF {}", erf.prefixes.join(", "), erf.id),
                                format!("https://nwn.sinfar.net/res_list.php?erf_id={}", erf.id),
                            );
                        }
                    });
                }
            } else {
                ui.label("Player name");
                ui.text_edit_singleline(&mut self.name);
                ui.label("Password");
                let password =
                    ui.add(egui::TextEdit::singleline(&mut *self.password).password(true));
                let enter = password.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if credentials::SUPPORTED {
                    ui.checkbox(&mut self.remember, "Remember this login").on_hover_text(
                        "Save this login in Windows Credential Manager after Sinfar accepts it",
                    );
                }
                let ready = !self.name.trim().is_empty() && !self.password.is_empty();
                if (ui.add_enabled(ready, egui::Button::new("Sign in")).clicked() || enter) && ready
                {
                    self.storage_status.clear();
                    job = Some(Job::Login {
                        login: (self.name.trim().to_owned(), std::mem::take(&mut self.password)),
                        remember: std::mem::take(&mut self.remember),
                    });
                }
            }
            if self.has_saved_login == Some(true) {
                ui.horizontal(|ui| {
                    if self.account.is_none() && ui.button("Sign in with saved login").clicked() {
                        self.storage_status.clear();
                        match credentials::SINFAR.read() {
                            Ok(Some(login)) => {
                                self.password = Zeroizing::default();
                                self.remember = false;
                                job = Some(Job::Login { login, remember: false });
                            }
                            Ok(None) => {
                                self.has_saved_login = Some(false);
                                self.storage_status = "The saved Sinfar login is missing.".into();
                            }
                            Err(e) => {
                                self.storage_status =
                                    format!("Could not read the saved Sinfar login: {e}");
                            }
                        }
                    }
                    if ui.button("Forget saved login").clicked() {
                        match credentials::SINFAR.forget() {
                            Ok(()) => {
                                self.has_saved_login = Some(false);
                                self.remember = false;
                                self.storage_status = "Saved Sinfar login removed.".into();
                            }
                            Err(e) => {
                                self.storage_status =
                                    format!("Could not forget the saved Sinfar login: {e}");
                            }
                        }
                    }
                });
            }
        });
        if let Some(job) = job
            && let Err(e) = self.queue(job)
        {
            self.status = e;
        }
        ui.separator();
        crate::widgets::section_heading(ui, "On Ctrl+S");
        ui.radio_value(on_save, SinfarSaveMode::Off, "Save module only");
        ui.radio_value(on_save, SinfarSaveMode::UploadAndReload, "Upload and reload active area")
            .on_hover_text(
                "Export the active area to a local ERF, then merge it into the matching Sinfar ERF",
            );
        ui.radio_value(on_save, SinfarSaveMode::LocalErf, "Export local ERF only")
            .on_hover_text("Overwrite the active area’s prefix-named ERF for manual upload");
        if self.pending > 0 {
            ui.label("Contacting Sinfar…");
        }
        if !self.status.is_empty() {
            ui.label(&self.status);
        }
        if !self.storage_status.is_empty() {
            ui.label(&self.storage_status);
        }
    }
    pub(super) fn saved(
        &mut self,
        module: &Module,
        area: ResRef,
        mode: SinfarSaveMode,
        local_before: AreaSnapshot,
    ) -> Result<String, String> {
        let name = area.to_lowercase().to_string();
        if mode == SinfarSaveMode::Off {
            return Ok(format!("{name} saved locally."));
        }
        let prefix = area_prefix(&name).map_err(|e| format!("{name} saved locally. {e}"))?;
        let location =
            module.location.as_ref().ok_or("Save the module before exporting the area")?;
        let path = location.path().with_added_extension("sinfar").join(format!("{prefix}.erf"));
        let archive = area_erf(module, area)?;
        mg_module::write_replacing(&path, &archive).map_err(|e| {
            format!("{name} saved locally. Could not export {}: {e}", path.display())
        })?;
        let saved = format!("{name} saved locally. Exported {}.", path.display());
        if mode == SinfarSaveMode::LocalErf {
            return Ok(format!("{saved} Ready for manual upload."));
        }
        let automatic = self.sign_in_for_save().map_err(|e| format!("{saved} {e}"))?;
        // The worker routes the saved bytes using the account active after
        // earlier jobs, including any sign-in still in progress.
        let saved_login = self.saved_login_on_save.as_ref().map(|saved| saved.read);
        self.queue(Job::Save { area: name, archive, path, local_before, saved_login })
            .map_err(|e| format!("{saved} {e}"))?;
        let next = if automatic {
            "Signing in with the saved Sinfar login, then uploading if the prefix is writable."
        } else {
            "Queued for Sinfar upload."
        };
        Ok(format!("{saved} {next}"))
    }

    fn sign_in_for_save(&mut self) -> Result<bool, String> {
        if self.account.is_some() || self.signing_in {
            return Ok(false);
        }
        let saved = self.saved_login_on_save.as_mut().ok_or(SIGN_IN)?;
        if saved.tried_initial {
            return Err(SIGN_IN.to_owned());
        }
        saved.tried_initial = true;
        let login = read_login(saved.read)?;
        self.queue(Job::Login { login, remember: false })?;
        Ok(true)
    }
}

fn area_erf(module: &Module, area: ResRef) -> Result<Vec<u8>, String> {
    let keys = [ResType::ARE, ResType::GIT].map(|ty| ResKey::new(area, ty));
    if let Some(k) = keys.iter().find(|k| !module.contains(k)) {
        return Err(format!("Missing {k} in the saved module"));
    }
    mg_module::transfer::export_erf(module, &keys, "", false).map_err(|e| e.to_string())
}

pub(super) fn area_of(tab: &Tab) -> Option<ResRef> {
    match tab {
        Tab::Area(r)
        | Tab::AreaProperties(r)
        | Tab::Instance { area: r, .. }
        | Tab::InstanceModel { area: r, .. } => Some(*r),
        Tab::Instances { objects } => Tab::one_area(objects),
        Tab::Gff(key) if [ResType::ARE, ResType::GIT, ResType::GIC].contains(&key.restype) => {
            Some(key.resref)
        }
        _ => None,
    }
}

#[cfg(test)]
fn dummy_saved_login() -> std::io::Result<Option<Login>> {
    Ok(Some(("Builder".into(), Zeroizing::new("A&B".into()))))
}

#[cfg(test)]
pub(super) fn save_with_test_login(origin: &str, archive: &[u8]) -> Result<String, String> {
    let area = ResRef::from_str("atcg_stellarnurs").unwrap();
    let root = mg_testkit::scratch_dir("sinfar-autologin");
    let path = root.join("world.mod");
    let mut module = Module::new();
    module.location = Some(mg_module::ModuleLocation::Archive(path.clone()));
    let contents = mg_erf::Erf::read(archive).unwrap();
    for ty in [ResType::ARE, ResType::GIT] {
        module.set(ResKey::new(area, ty), contents.get(&area, ty).unwrap().unwrap().into_owned());
    }
    let origin = origin.to_owned();
    let mut portal = Portal {
        saved_login_on_save: Some(SavedLogin::new(dummy_saved_login)),
        worker: Some(Worker::with_login(move |user, password| {
            Session::login_at(&origin, user, password)
        })),
        ..Portal::default()
    };
    let queued =
        portal.saved(&module, area, SinfarSaveMode::UploadAndReload, AreaSnapshot::default())?;
    assert!(queued.contains("Signing in with the saved Sinfar login"));
    assert_eq!(
        std::fs::read(path.with_added_extension("sinfar").join("atcg.erf")).unwrap(),
        archive
    );
    let replies = &portal.worker.as_ref().unwrap().replies;
    let receive = || replies.recv_timeout(Duration::from_secs(10)).unwrap();
    let Reply::Access { session, remembered: None } = receive() else {
        panic!("expected sign-in before uploading")
    };
    let (name, erfs) = session?;
    assert_eq!(name, "Builder");
    assert_eq!(destination(&erfs, "atcg_stellarnurs").unwrap().id, 1059);
    let Reply::Save { result, session } = receive() else {
        panic!("expected the original save to upload")
    };
    if result.is_ok() {
        assert_eq!(session.map(|(name, _)| name).as_deref(), Some("Builder"));
    } else {
        assert!(session.is_none());
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sinfar_renewal_never_authenticates_with_another_accounts_saved_login() {
        let no_login = |_: &str, _: &str| panic!("must not authenticate");
        assert!(
            renew_session(Some(dummy_saved_login), "Different", &no_login)
                .err()
                .unwrap()
                .contains("different Sinfar account")
        );
        assert_eq!(renew_session(None, "Builder", &no_login).err().as_deref(), Some(SIGN_IN));
    }

    #[test]
    fn sinfar_saved_login_is_queued_once_and_sign_out_disables_it() {
        let (jobs, queued) = mpsc::channel();
        let mut portal = Portal {
            saved_login_on_save: Some(SavedLogin::new(dummy_saved_login)),
            worker: Some(Worker { jobs, replies: mpsc::channel().1 }),
            ..Portal::default()
        };
        assert_eq!(portal.sign_in_for_save(), Ok(true));
        assert_eq!(portal.sign_in_for_save(), Ok(false), "a second save waits for the sign-in");
        assert!(matches!(queued.try_recv(), Ok(Job::Login { remember: false, .. })));
        assert!(queued.try_recv().is_err());
        portal.signing_in = false; // the worker returned a failed login
        assert_eq!(portal.sign_in_for_save().unwrap_err(), SIGN_IN);
        assert!(queued.try_recv().is_err());

        portal.saved_login_on_save = Some(SavedLogin::new(dummy_saved_login));
        portal.account = Some("Builder".into());
        portal.queue(Job::Logout).unwrap();
        assert!(matches!(queued.try_recv(), Ok(Job::Logout)));
        assert_eq!(portal.sign_in_for_save().unwrap_err(), SIGN_IN);
        assert!(queued.try_recv().is_err());
    }
    #[test]
    fn sinfar_overwrites_one_local_erf_per_prefix_and_queues_each_save_in_order() {
        let root = mg_testkit::scratch_dir("sinfar-erf-export");
        let mut module = Module::new();
        let module_path = root.join("world.mod");
        module.location = Some(mg_module::ModuleLocation::Archive(module_path.clone()));
        let folder = module_path.with_added_extension("sinfar");
        let path = folder.join("atcg.erf");
        let mut portal = Portal::default();
        let (jobs, queued) = mpsc::channel();
        let mut expected = Vec::new();
        for (revision, name) in
            ["atcg_stellarnurs", "atcg_stellarnurs", "atcg_room", "atcg_stellarnurs"]
                .into_iter()
                .enumerate()
        {
            let area = ResRef::from_str(name).unwrap();
            for (ty, kind) in [(ResType::ARE, *b"ARE "), (ResType::GIT, *b"GIT ")] {
                let mut gff = mg_gff::Gff::new(kind);
                gff.root.set("Tag", mg_gff::Value::String(format!("save{revision}").into_bytes()));
                module.set(ResKey::new(area, ty), gff.to_bytes().unwrap());
            }
            if revision == 0 {
                let message = portal
                    .saved(&module, area, SinfarSaveMode::UploadAndReload, AreaSnapshot::default())
                    .unwrap_err();
                assert!(
                    message.contains("Sign in")
                        && message.contains(path.display().to_string().as_str())
                );
                assert!(portal.worker.is_none());
                portal.account = Some("Builder".into());
                portal.erfs = vec![Erf { id: 1059, prefixes: vec!["atcg".into()], writable: true }];
            } else {
                if portal.worker.is_none() {
                    portal.worker = Some(Worker { jobs: jobs.clone(), replies: mpsc::channel().1 });
                }
                portal
                    .saved(&module, area, SinfarSaveMode::UploadAndReload, AreaSnapshot::default())
                    .unwrap();
                expected.push((name, area_erf(&module, area).unwrap()));
            }
            let bytes = std::fs::read(&path).unwrap();
            assert_eq!(bytes, area_erf(&module, area).unwrap());
            assert_eq!(mg_erf::Erf::read(&bytes).unwrap().entries.len(), 2);
            assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
        }
        for (name, snapshot) in expected {
            let Job::Save { area, archive, .. } = queued.try_recv().unwrap() else {
                panic!("expected area save")
            };
            assert_eq!(area, name);
            assert_eq!(archive, snapshot);
        }
    }
    #[test]
    fn sinfar_local_erf_replaces_the_file_without_reading_the_saved_login() {
        let root = mg_testkit::scratch_dir("sinfar-local-only");
        let mut module = Module::new();
        let module_path = root.join("world.mod");
        module.location = Some(mg_module::ModuleLocation::Archive(module_path.clone()));
        let path = module_path.with_added_extension("sinfar").join("atcg.erf");
        let area = ResRef::from_str("atcg_stellarnurs").unwrap();
        let mut portal = Portal {
            saved_login_on_save: Some(SavedLogin::new(|| {
                panic!("local export must not read saved credentials")
            })),
            ..Portal::default()
        };
        for tag in [b"first".as_slice(), b"second".as_slice()] {
            for (ty, kind) in [(ResType::ARE, *b"ARE "), (ResType::GIT, *b"GIT ")] {
                let mut gff = mg_gff::Gff::new(kind);
                gff.root.set("Tag", mg_gff::Value::String(tag.to_vec()));
                module.set(ResKey::new(area, ty), gff.to_bytes().unwrap());
            }
            let message = portal
                .saved(&module, area, SinfarSaveMode::LocalErf, AreaSnapshot::default())
                .unwrap();
            assert!(message.contains("Ready for manual upload"));
            assert_eq!(std::fs::read(&path).unwrap(), area_erf(&module, area).unwrap());
        }
        assert!(portal.worker.is_none());
        assert!(portal.saved_login_on_save.is_some());
    }

    #[test]
    fn sinfar_area_upload_contains_only_the_saved_area_pair() {
        let area = ResRef::from_str("atcg_stellarnurs").unwrap();
        let other = ResRef::from_str("atcg_another").unwrap();
        let mut module = Module::new();
        let bytes = |kind| mg_gff::Gff::new(kind).to_bytes().unwrap();
        let are = bytes(*b"ARE ");
        let git = bytes(*b"GIT ");
        module.set(ResKey::new(area, ResType::ARE), are.clone());
        module.set(ResKey::new(other, ResType::GIT), git.clone());
        assert!(area_erf(&module, area).is_err());
        module.set(ResKey::new(area, ResType::GIT), git.clone());
        module.set(ResKey::new(area, ResType::GIC), bytes(*b"GIC "));
        let payload = area_erf(&module, area).unwrap();
        let parsed = mg_erf::Erf::read(&payload).unwrap();
        assert_eq!(parsed.entries.len(), 2);
        assert_eq!(parsed.get(&area, ResType::ARE).unwrap().unwrap().as_ref(), are);
        assert_eq!(parsed.get(&area, ResType::GIT).unwrap().unwrap().as_ref(), git);
    }
}
