use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use zeroize::{Zeroize, Zeroizing};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Session {
    /// Persistent identity for new/updated sessions; legacy files omit this.
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub username: Option<String>,
    pub password: String,
    /// SSH username for the SFTP file-transfer panel (optional; remembered per host).
    #[serde(default)]
    pub ssh_user: String,
}

impl Session {
    /// Identity of this row for an in-flight connection.
    ///
    /// A non-empty ID is that identity only when it appears once in `sessions`.
    /// A shared ID is not a row. Credential writeback is skipped for it.
    /// A legacy empty ID binds by name and account only while the row's ID is
    /// still empty, so a recreated row with a new ID cannot take the password.
    pub fn identity(&self, sessions: &[Session]) -> SessionIdentity {
        let shared_id = id_is_duplicated(sessions, &self.id);
        SessionIdentity {
            id: if self.id.is_empty() || shared_id {
                String::new()
            } else {
                self.id.clone()
            },
            name: self.name.clone(),
            host: self.host.clone(),
            port: self.port,
            username: self.username.clone(),
            password: self.password.clone(),
            shared_id,
        }
    }

    pub fn display_label(&self) -> String {
        if self.name.is_empty() {
            format!("{}:{}", self.host, self.port)
        } else {
            format!("{} ({}:{})", self.name, self.host, self.port)
        }
    }
}

/// An immutable reference to the session that launched a connection. Legacy
/// sessions use their original name/endpoint/account until an ID is saved.
#[derive(Clone, PartialEq, Eq)]
pub struct SessionIdentity {
    id: String,
    name: String,
    host: String,
    port: u16,
    username: Option<String>,
    password: String,
    /// The source row's ID was shared. Name and account are not a substitute.
    shared_id: bool,
}

impl std::fmt::Debug for SessionIdentity {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionIdentity")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &"[redacted]")
            .field("shared_id", &self.shared_id)
            .finish()
    }
}

impl SessionIdentity {
    /// The parent already decided this connection must not store a password.
    /// A row deleted and recreated before the child loads can look unique.
    fn forbid_credential_writeback(mut self) -> Self {
        self.shared_id = true;
        self.id.clear();
        self
    }

    fn bound_id(&self) -> Option<&str> {
        if self.shared_id || self.id.is_empty() {
            None
        } else {
            Some(self.id.as_str())
        }
    }

    fn is_empty_legacy(&self) -> bool {
        self.id.is_empty() && !self.shared_id
    }

    fn matches_empty_account(&self, session: &Session) -> bool {
        self.is_empty_legacy()
            && session.id.is_empty()
            && self.name == session.name
            && self.host == session.host
            && self.port == session.port
            && self.username == session.username
    }
}

impl SessionIdentity {
    fn matches(&self, session: &Session) -> bool {
        // A shared ID identifies no row. Matching the name and account would
        // write this connection's password into a recreated identical row.
        if self.shared_id {
            return false;
        }
        if !self.id.is_empty() {
            // A label can change while connecting. An endpoint or account
            // edit invalidates this in-flight connection's credential snapshot.
            // The caller must already have required this ID to occur once.
            self.id == session.id
                && self.host == session.host
                && self.port == session.port
                && self.username == session.username
                && self.password == session.password
        } else {
            // The source row had no ID. A replacement with the same name and
            // account but a new ID is a different row.
            session.id.is_empty()
                && self.name == session.name
                && self.host == session.host
                && self.port == session.port
                && self.username == session.username
                && self.password == session.password
        }
    }
}

/// Host, port, and VNC username of the row a parent window asked to open.
/// The password stays off the command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchAccount {
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
}

fn account_matches(session: &Session, account: &LaunchAccount) -> bool {
    session.host == account.host
        && session.port == account.port
        && session.username == account.username
}

/// Resolve `--session-id` only when that ID is one row and still has the
/// name and account the parent window selected. A stale shared ID that now
/// belongs only to a sibling does not match.
pub fn find_launched_session<'a>(
    sessions: &'a [Session],
    id: &str,
    name: &str,
    account: &LaunchAccount,
) -> Result<&'a Session> {
    let session = find_by_id(sessions, id)?;
    anyhow::ensure!(
        session.name == name && account_matches(session, account),
        "Saved session ID does not match the requested name and account"
    );
    Ok(session)
}

/// Resolve `--session` and, when the parent supplied an account, require it.
/// `expected_name` is the saved name of the row the parent selected. Without
/// it, a deleted name falls through to a different row that uses that string
/// as its host.
pub fn find_named_account<'a>(
    sessions: &'a [Session],
    key: &str,
    account: Option<&LaunchAccount>,
    expected_name: Option<&str>,
) -> Result<&'a Session> {
    let session = find_named(sessions, key)?;
    if let Some(account) = account {
        anyhow::ensure!(
            account_matches(session, account),
            "Saved session does not match the requested account"
        );
    }
    if let Some(expected_name) = expected_name {
        anyhow::ensure!(
            session.name == expected_name,
            "Saved session name does not match the selected row"
        );
    }
    Ok(session)
}

/// What the parent told the child to open. `no_writeback` survives auth:
/// the child must not recompute it from the file it loaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedLaunch {
    pub id: Option<String>,
    pub key: Option<String>,
    pub expected_name: Option<String>,
    pub account: Option<LaunchAccount>,
    pub no_writeback: bool,
    /// The parent row's ID was empty. The loaded row must still have none.
    pub expect_empty_id: bool,
    /// A shared ID from the parent. The named row must still have this ID.
    pub expect_id: Option<String>,
    /// The private snapshot supplied by the parent for a shared ID.
    pub snapshot: Option<LaunchSnapshot>,
}

pub fn open_saved_launch<'a>(
    sessions: &'a [Session],
    launch: &SavedLaunch,
) -> Result<(&'a Session, SessionIdentity)> {
    let session =
        if let Some(id) = launch.id.as_deref() {
            let name = launch.expected_name.as_deref().ok_or_else(|| {
                anyhow::anyhow!("--session-id requires the selected session name")
            })?;
            let account = launch.account.as_ref().ok_or_else(|| {
                anyhow::anyhow!("--session-id requires the selected session account")
            })?;
            find_launched_session(sessions, id, name, account)?
        } else if let Some(key) = launch.key.as_deref() {
            find_named_account(
                sessions,
                key,
                launch.account.as_ref(),
                launch.expected_name.as_deref(),
            )?
        } else {
            anyhow::bail!("No saved session was selected");
        };
    if launch.expect_empty_id && !session.id.is_empty() {
        anyhow::bail!("Saved session no longer has an empty ID");
    }
    if launch.expect_id.is_some() || launch.snapshot.is_some() {
        let expected = launch
            .snapshot
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Saved session snapshot is missing"))?;
        anyhow::ensure!(
            Some(session.id.as_str()) == launch.expect_id.as_deref()
                && session.id == expected.0
                && session.password == expected.1,
            "Saved session changed"
        );
    }
    let identity = session.identity(sessions);
    let identity = if launch.no_writeback {
        identity.forbid_credential_writeback()
    } else {
        identity
    };
    Ok((session, identity))
}

/// Find the row a stale window should open in `fresh`.
///
/// A unique ID follows only the same host, port, and username, and only when
/// that ID was unique in both the displayed list and `fresh`. A shared ID must
/// match the selected record, including its label and password. An empty ID
/// matches only a row that is still empty: a new ID may be a replacement.
pub fn locate_launch_row(
    displayed: &[Session],
    stale: &Session,
    fresh: &[Session],
) -> Option<usize> {
    if stale.id.is_empty() {
        let same_legacy = |row: &Session| {
            row.id.is_empty()
                && row.name == stale.name
                && row.host == stale.host
                && row.port == stale.port
                && row.username == stale.username
        };
        // A sibling with the same account is also a match. The row the user
        // clicked must be the only one in both lists.
        if one_row(displayed, same_legacy).is_none() {
            return None;
        }
        return one_row(fresh, same_legacy);
    }
    let shared = id_is_duplicated(displayed, &stale.id) || id_is_duplicated(fresh, &stale.id);
    if !shared {
        return fresh.iter().position(|row| {
            row.id == stale.id
                && row.host == stale.host
                && row.port == stale.port
                && row.username == stale.username
        });
    }
    let same_record = |row: &Session| {
        row.id == stale.id
            && row.name == stale.name
            && row.host == stale.host
            && row.port == stale.port
            && row.username == stale.username
            && row.password == stale.password
    };
    if one_row(displayed, same_record).is_none() {
        return None;
    }
    one_row(fresh, same_record)
}

fn one_row(sessions: &[Session], matches: impl Fn(&Session) -> bool) -> Option<usize> {
    let mut found = sessions.iter().enumerate().filter(|(_, row)| matches(row));
    let (index, _) = found.next()?;
    found.next().is_none().then_some(index)
}

/// The launch arguments contain no password. A bounded snapshot, when needed,
/// is transferred separately through the explicitly piped stdin of the child.
pub struct WindowLaunch {
    pub args: Vec<String>,
    snapshot: Option<Zeroizing<Vec<u8>>>,
}

impl std::fmt::Debug for WindowLaunch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowLaunch")
            .field("has_snapshot", &self.snapshot.is_some())
            .finish_non_exhaustive()
    }
}

impl WindowLaunch {
    pub fn plain(args: Vec<String>) -> Self {
        Self {
            args,
            snapshot: None,
        }
    }

    #[cfg(test)]
    pub fn testing_snapshot(&self) -> Option<LaunchSnapshot> {
        self.snapshot
            .as_ref()
            .map(|bytes| read_launch_snapshot(bytes.as_slice()).unwrap())
    }

    fn require_snapshot(mut self, session: &Session) -> Result<Self, String> {
        self.snapshot = Some(encode_launch_snapshot(session)?);
        self.args.extend([
            "--expect-id".to_string(),
            session.id.clone(),
            "--session-snapshot-stdin".to_string(),
            "--no-session-writeback".to_string(),
        ]);
        Ok(self)
    }

    pub fn spawn(self, command: &mut Command) -> Result<(), String> {
        command.args(self.args);
        if self.snapshot.is_some() {
            command.stdin(Stdio::piped());
        }
        let mut child = command
            .spawn()
            .map_err(|error| format!("Could not start the new window: {error}"))?;
        if let Some(bytes) = self.snapshot {
            let mut pipe = child
                .stdin
                .take()
                .ok_or("Could not open the saved session snapshot pipe.")?;
            // The new window can drain its stdin while this worker writes. Never
            // wait for the child or fill an unread pipe on the UI thread.
            std::thread::Builder::new().name("session-snapshot".into())
                .spawn(move || {
                    if let Err(error) = pipe.write_all(&bytes) {
                        tracing::warn!(kind = ?error.kind(), "Could not send the saved session snapshot");
                    }
                })
                .map_err(|error| format!("Could not send the saved session snapshot: {error}"))?;
        }
        Ok(())
    }
}

/// A shared ID in the displayed list must still match the snapshot and
/// prohibit credential writeback even if the fresh list has just one copy.
pub fn launch_args_for_saved_row(
    displayed: &[Session],
    fresh: &[Session],
    stale: &Session,
) -> Result<WindowLaunch, String> {
    let row = locate_launch_row(displayed, stale, fresh)
        .and_then(|index| fresh.get(index))
        .ok_or("That saved session changed. Select it again before connecting.")?;
    let launch = session_window_args(fresh, row)?;
    if id_is_duplicated(displayed, &stale.id) && launch.snapshot.is_none() {
        launch.require_snapshot(row)
    } else {
        Ok(launch)
    }
}

pub fn session_window_args(
    sessions: &[Session],
    session: &Session,
) -> Result<WindowLaunch, String> {
    let account_args = launch_account_args(session);
    if !session.id.is_empty() && !id_is_duplicated(sessions, &session.id) {
        let mut args = vec![
            "--session-id".to_string(),
            session.id.clone(),
            "--session-name".to_string(),
            session.name.clone(),
        ];
        args.extend(account_args);
        return Ok(WindowLaunch::plain(args));
    }

    let ambiguous = "More than one saved session has this name. Give each one a distinct name.";
    let key = if session.name.is_empty() {
        &session.host
    } else {
        &session.name
    };
    let found = find_named(sessions, key).map_err(|_| ambiguous)?;
    if found.name != session.name
        || found.host != session.host
        || found.port != session.port
        || found.username != session.username
    {
        return Err(ambiguous.into());
    }
    let mut args = vec!["--session".to_string(), key.to_string()];
    args.extend(account_args);
    // Reject a fallback to a different row on the same host.
    args.extend(["--session-name".to_string(), session.name.clone()]);
    if session.id.is_empty() {
        args.push("--expect-empty-id".to_string());
        Ok(WindowLaunch::plain(args))
    } else {
        WindowLaunch::plain(args).require_snapshot(session)
    }
}

fn launch_account_args(session: &Session) -> Vec<String> {
    let mut args = vec![
        "--session-host".to_string(),
        session.host.clone(),
        "--session-port".to_string(),
        session.port.to_string(),
    ];
    if let Some(username) = &session.username {
        args.push("--session-username".to_string());
        args.push(username.clone());
    }
    args
}

const MAX_LAUNCH_SNAPSHOT_BYTES: usize = 128 * 1024;

#[derive(Clone, PartialEq, Eq, Deserialize)]
pub struct LaunchSnapshot(String, String);

impl std::fmt::Debug for LaunchSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchSnapshot").finish_non_exhaustive()
    }
}

impl Drop for LaunchSnapshot {
    fn drop(&mut self) {
        self.1.zeroize();
    }
}

fn encode_launch_snapshot(session: &Session) -> Result<Zeroizing<Vec<u8>>, String> {
    let too_large = "Saved session snapshot is too large. Shorten the session ID or password.";
    if session.id.len().saturating_add(session.password.len()) > MAX_LAUNCH_SNAPSHOT_BYTES {
        return Err(too_large.into());
    }
    let bytes = Zeroizing::new(
        serde_json::to_vec(&(&session.id, &session.password))
            .map_err(|_| "Could not prepare the saved session snapshot.")?,
    );
    if bytes.len() > MAX_LAUNCH_SNAPSHOT_BYTES {
        return Err(too_large.into());
    }
    Ok(bytes)
}

pub fn read_launch_snapshot(input: impl Read) -> Result<LaunchSnapshot> {
    let mut bytes = Zeroizing::new(Vec::new());
    input
        .take((MAX_LAUNCH_SNAPSHOT_BYTES + 1) as u64)
        .read_to_end(&mut *bytes)
        .map_err(|error| anyhow::anyhow!("Could not read the saved session snapshot: {error}"))?;
    anyhow::ensure!(
        bytes.len() <= MAX_LAUNCH_SNAPSHOT_BYTES,
        "Saved session snapshot is too large"
    );
    serde_json::from_slice(&bytes)
        .map_err(|_| anyhow::anyhow!("Saved session snapshot is invalid or missing"))
}

pub fn new_id() -> String {
    format!("{:032x}", rand::random::<u128>())
}

/// True when a non-empty ID belongs to more than one session.
pub fn id_is_duplicated(sessions: &[Session], id: &str) -> bool {
    if id.is_empty() {
        return false;
    }
    let mut matches = sessions.iter().filter(|session| session.id == id);
    matches.next().is_some() && matches.next().is_some()
}

/// Keep `preferred` when it is non-empty and unused.
/// `exempt` is a slot being replaced, so its current ID is not a conflict.
/// Empty IDs stay available for legacy records and are never returned.
pub fn unique_session_id(sessions: &[Session], exempt: Option<usize>, preferred: &str) -> String {
    let taken = |id: &str| {
        !id.is_empty()
            && sessions
                .iter()
                .enumerate()
                .any(|(index, session)| Some(index) != exempt && session.id == id)
    };
    if !preferred.is_empty() && !taken(preferred) {
        return preferred.to_string();
    }
    loop {
        let id = new_id();
        if !taken(&id) {
            return id;
        }
    }
}

/// Insert `session` without replacing any existing record.
/// A missing or already-used ID is replaced before the push, in this same call.
pub fn insert_session(sessions: &mut Vec<Session>, mut session: Session) -> usize {
    session.id = unique_session_id(sessions, None, &session.id);
    sessions.push(session);
    sessions.len() - 1
}

/// Write `session` into `index` only when that slot still has `expected_id`.
/// A different row that happens to share the ID is left untouched. If this
/// slot's ID is already used by another row, the stored copy gets a new ID.
/// The previous ID remains on that other row and is not this row's identity.
pub fn replace_session_instance(
    sessions: &mut [Session],
    index: usize,
    expected_id: &str,
    mut session: Session,
) -> bool {
    let Some(current) = sessions.get(index) else {
        return false;
    };
    if current.id != expected_id {
        return false;
    }
    session.id = unique_session_id(sessions, Some(index), &session.id);
    sessions[index] = session;
    true
}

/// Remove `index` only when it still holds `expected`.
/// Another session with the same ID stays in the list.
pub fn remove_indexed_instance(
    sessions: &mut Vec<Session>,
    index: usize,
    expected: &Session,
) -> bool {
    if sessions.get(index) != Some(expected) {
        return false;
    }
    sessions.remove(index);
    true
}

/// Resolve a saved name before considering the legacy host-name shortcut.
/// Ambiguous names/hosts require an explicit choice rather than first-match auth.
pub fn find_named<'a>(sessions: &'a [Session], key: &str) -> Result<&'a Session> {
    let mut named = sessions.iter().filter(|s| s.name == key);
    if let Some(session) = named.next() {
        anyhow::ensure!(
            named.next().is_none(),
            "More than one saved session is named {key:?}"
        );
        return Ok(session);
    }
    let mut by_host = sessions.iter().filter(|s| s.host == key);
    let session = by_host
        .next()
        .ok_or_else(|| anyhow::anyhow!("Saved session {key:?} was not found"))?;
    anyhow::ensure!(
        by_host.next().is_none(),
        "More than one saved session uses host {key:?}; choose its session name"
    );
    Ok(session)
}

/// Internal window selector: IDs must identify exactly one saved session.
pub fn find_by_id<'a>(sessions: &'a [Session], id: &str) -> Result<&'a Session> {
    anyhow::ensure!(!id.is_empty(), "Saved session ID must not be empty");
    let mut matches = sessions.iter().filter(|s| s.id == id);
    let session = matches
        .next()
        .ok_or_else(|| anyhow::anyhow!("Saved session ID was not found"))?;
    anyhow::ensure!(
        matches.next().is_none(),
        "More than one saved session has this ID"
    );
    Ok(session)
}

/// Reuse credentials only when the endpoint/account selects exactly one session.
pub fn for_endpoint<'a>(
    sessions: &'a [Session],
    host: &str,
    port: u16,
    username: Option<&str>,
) -> Option<&'a Session> {
    let mut matches = sessions.iter().filter(|s| {
        s.host == host
            && s.port == port
            && username.map_or(true, |u| s.username.as_deref() == Some(u))
    });
    let session = matches.next()?;
    matches.next().is_none().then_some(session)
}

/// Update only the selected session. Ad-hoc connections may update a unique
/// endpoint/account match, or create a distinct saved account.
pub fn remember_connection(
    sessions: &mut Vec<Session>,
    host: &str,
    port: u16,
    username: Option<String>,
    password: &str,
    source: Option<&SessionIdentity>,
) -> bool {
    // Uniqueness was true at connection start. The reloaded list can share
    // the ID, and the old password can then match only the sibling.
    if let Some(identity) = source {
        if let Some(id) = identity.bound_id() {
            if id_is_duplicated(sessions, id) {
                return false;
            }
        } else if identity.is_empty_legacy() {
            // Count name and account matches before the password snapshot.
            // A sibling that kept the old password must not be the only hit.
            let index = {
                let mut rows = sessions
                    .iter()
                    .enumerate()
                    .filter(|(_, session)| identity.matches_empty_account(session));
                let Some((index, _)) = rows.next() else {
                    return false;
                };
                if rows.next().is_some() {
                    return false;
                }
                index
            };
            if !identity.matches(&sessions[index]) {
                return false;
            }
            return store_remembered_credentials(sessions, index, username, password);
        }
    }
    let mut matches = sessions.iter().enumerate().filter(|(_, s)| {
        source.map_or_else(
            || s.host == host && s.port == port && s.username == username,
            |identity| identity.matches(s),
        )
    });
    let index = matches.next().map(|(i, _)| i);
    if matches.next().is_some() {
        return false;
    }
    if let Some(i) = index {
        store_remembered_credentials(sessions, i, username, password)
    } else if source.is_none() {
        insert_session(
            sessions,
            Session {
                id: String::new(),
                name: String::new(),
                host: host.to_string(),
                port,
                username,
                password: password.to_string(),
                ssh_user: String::new(),
            },
        );
        true
    } else {
        // The selected session was deleted/changed while connecting.
        false
    }
}

fn store_remembered_credentials(
    sessions: &mut [Session],
    index: usize,
    username: Option<String>,
    password: &str,
) -> bool {
    let mut changed = false;
    if sessions[index].id.is_empty() {
        let id = unique_session_id(sessions, Some(index), "");
        sessions[index].id = id;
        changed = true;
    }
    let session = &mut sessions[index];
    if session.username != username {
        session.username = username;
        changed = true;
    }
    if !password.is_empty() && session.password != password {
        session.password = password.to_string();
        changed = true;
    }
    changed
}

#[derive(Default, Serialize, Deserialize)]
struct Store {
    sessions: Vec<Session>,
}

/// Primary location: `sessions.json` right next to the executable. This is a
/// fixed, predictable path that resolves identically regardless of how the app
/// is launched or which user context resolves it — unlike `config_dir()`,
/// which can differ between interactive and non-interactive sessions on
/// domain/redirected profiles.
fn exe_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join("sessions.json"))
}

/// Legacy location under the user's config dir (kept only for one-way migration
/// so previously-saved sessions aren't lost).
fn config_path() -> PathBuf {
    let dir = dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("ironvnc");
    let _ = std::fs::create_dir_all(&dir);
    dir.join("sessions.json")
}

/// The path the app reads from and writes to (shown in the UI).
pub fn path() -> PathBuf {
    if let Some(primary) = exe_path() {
        if matches!(belongs_to_other_user(&primary), Ok(false)) {
            return primary;
        }
    }
    config_path()
}

pub fn display_path() -> String {
    path().display().to_string()
}

pub fn load() -> Result<Vec<Session>> {
    load_from(exe_path().as_deref(), &config_path())
}

fn load_from(
    primary: Option<&std::path::Path>,
    personal: &std::path::Path,
) -> Result<Vec<Session>> {
    if let Some(path) = primary {
        if !belongs_to_other_user(path)? {
            match read_session_file(path) {
                Ok(Some(sessions)) => return Ok(sessions),
                Ok(None) => {}
                Err(error) if permission_denied(&error) => {}
                Err(error) => return Err(error),
            }
        }
    }
    if let Some(sessions) = read_session_file(personal)? {
        return Ok(sessions);
    }
    Ok(Vec::new())
}

/// True when the executable-adjacent file is another user's store. A later
/// read would fail before the personal config, so callers use that config.
fn belongs_to_other_user(path: &std::path::Path) -> Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let ownership = match std::fs::metadata(path) {
            Ok(metadata) => Ok(metadata.uid() == current_uid()),
            Err(error) => Err(error.kind()),
        };
        return foreign_primary(ownership);
    }
    #[cfg(windows)]
    {
        return foreign_primary(windows_current_user_owns(path));
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Ok(false)
    }
}

/// `Ok(true)` means the current user owns the file. A missing file is not
/// another user's store. Access denied is: the caller cannot use it.
fn foreign_primary(ownership: Result<bool, std::io::ErrorKind>) -> Result<bool> {
    match ownership {
        Ok(true) | Err(std::io::ErrorKind::NotFound) => Ok(false),
        Ok(false) | Err(std::io::ErrorKind::PermissionDenied) => Ok(true),
        Err(kind) => Err(anyhow::anyhow!("sessions file is unreadable: {kind}")),
    }
}

#[cfg(windows)]
fn windows_current_user_owns(path: &std::path::Path) -> Result<bool, std::io::ErrorKind> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "advapi32")]
    extern "system" {
        fn GetNamedSecurityInfoW(
            name: *const u16,
            object_type: u32,
            info: u32,
            owner: *mut *mut std::ffi::c_void,
            group: *mut *mut std::ffi::c_void,
            dacl: *mut *mut std::ffi::c_void,
            sacl: *mut *mut std::ffi::c_void,
            descriptor: *mut *mut std::ffi::c_void,
        ) -> u32;
        fn EqualSid(left: *const std::ffi::c_void, right: *const std::ffi::c_void) -> i32;
        fn OpenProcessToken(
            process: *mut std::ffi::c_void,
            access: u32,
            token: *mut *mut std::ffi::c_void,
        ) -> i32;
        fn GetTokenInformation(
            token: *mut std::ffi::c_void,
            class: i32,
            info: *mut std::ffi::c_void,
            length: u32,
            needed: *mut u32,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        fn LocalFree(memory: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    }

    const SE_FILE_OBJECT: u32 = 1;
    const OWNER_SECURITY_INFORMATION: u32 = 1;
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER: i32 = 1;

    let mut token = std::ptr::null_mut();
    let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if opened == 0 {
        return Err(std::io::Error::last_os_error().kind());
    }
    let mut needed = 0u32;
    unsafe {
        GetTokenInformation(token, TOKEN_USER, std::ptr::null_mut(), 0, &mut needed);
    }
    if needed == 0 {
        unsafe { CloseHandle(token) };
        return Err(std::io::Error::last_os_error().kind());
    }
    let words = (needed as usize).div_ceil(std::mem::size_of::<usize>());
    let mut token_buf = vec![0usize; words];
    let informed = unsafe {
        GetTokenInformation(
            token,
            TOKEN_USER,
            token_buf.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    };
    if informed == 0 {
        let kind = std::io::Error::last_os_error().kind();
        unsafe { CloseHandle(token) };
        return Err(kind);
    }
    let user_sid = unsafe { *(token_buf.as_ptr() as *const *mut std::ffi::c_void) };
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    let mut owner = std::ptr::null_mut();
    let mut descriptor = std::ptr::null_mut();
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        unsafe { CloseHandle(token) };
        return Err(std::io::Error::from_raw_os_error(status as i32).kind());
    }
    let ours = unsafe { EqualSid(owner, user_sid) } != 0;
    unsafe {
        LocalFree(descriptor);
        CloseHandle(token);
    }
    Ok(ours)
}

#[cfg(unix)]
fn current_uid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    unsafe { geteuid() }
}

/// `Ok(None)` is a missing file. A read or parse error is not an empty list.
fn permission_denied(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied)
}

fn read_session_file(path: &std::path::Path) -> Result<Option<Vec<Session>>> {
    match std::fs::read_to_string(path) {
        Ok(content) => Ok(Some(parse_sessions(&content)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => Err(error.into()),
        Err(error) => Err(anyhow::anyhow!("sessions file is unreadable: {error}")),
    }
}

pub fn parse_sessions(content: &str) -> Result<Vec<Session>> {
    let store: Store = serde_json::from_str(content)
        .map_err(|error| anyhow::anyhow!("sessions file is unreadable: {error}"))?;
    Ok(store.sessions)
}

/// Replace the on-disk session list with `sessions`.
///
/// The file is one snapshot of the whole list. Two windows can each load,
/// edit, and save; the later save replaces the earlier snapshot, including
/// rows that window did not change. That whole-list race is a known limit
/// and is out of scope for the per-row identity checks.
pub fn save(sessions: &[Session]) -> Result<()> {
    let store = Store {
        sessions: sessions.to_vec(),
    };
    let json = serde_json::to_string_pretty(&store)?;
    let primary = match exe_path() {
        Some(path) if use_primary_for_save(&path)? => Some(path),
        _ => None,
    };
    save_paths(json.as_bytes(), primary.as_deref(), &config_path())
}

fn use_primary_for_save(path: &std::path::Path) -> Result<bool> {
    if belongs_to_other_user(path)? {
        return Ok(false);
    }
    match std::fs::File::open(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => Ok(false),
        Err(error) => Err(anyhow::anyhow!("sessions file is unreadable: {error}")),
    }
}

/// Write `bytes` to the primary sessions file, or to `fallback` only when a
/// later load would read that fallback. A primary file that remains in place
/// hides the fallback, so a failed replacement is an error.
fn save_paths(
    bytes: &[u8],
    primary: Option<&std::path::Path>,
    fallback: &std::path::Path,
) -> Result<()> {
    if let Some(path) = primary {
        if publish_primary(path, bytes)? {
            return Ok(());
        }
    }
    if let Some(parent) = fallback.parent() {
        std::fs::create_dir_all(parent)?;
    }
    write_atomic(fallback, bytes, true)
}

/// `Ok(true)` means `bytes` is now the primary file. `Ok(false)` means the
/// primary belongs to someone else and the caller should use the personal store.
fn publish_primary(path: &std::path::Path, bytes: &[u8]) -> Result<bool> {
    match path.try_exists() {
        Ok(false) => match write_atomic(path, bytes, false) {
            Ok(()) => Ok(true),
            Err(error) if already_exists(&error) => contended_primary(path, bytes),
            Err(_) => match path.try_exists() {
                Ok(false) | Err(_) => Ok(false),
                Ok(true) => contended_primary(path, bytes),
            },
        },
        Ok(true) => contended_primary(path, bytes),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => Ok(false),
        Err(error) => Err(anyhow::anyhow!("sessions file is unreadable: {error}")),
    }
}

fn contended_primary(path: &std::path::Path, bytes: &[u8]) -> Result<bool> {
    if belongs_to_other_user(path)? {
        Ok(false)
    } else {
        write_atomic(path, bytes, true)?;
        Ok(true)
    }
}

fn already_exists(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::AlreadyExists)
}

#[cfg(unix)]
fn resolve_linked_store(path: &std::path::Path) -> Result<Option<std::path::PathBuf>> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(path) {
        Ok(info) if info.file_type().is_symlink() => {}
        Ok(_) => return Ok(None),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    let target = std::fs::canonicalize(path)?;
    let info = std::fs::symlink_metadata(&target)?;
    anyhow::ensure!(
        info.is_file() && info.uid() == current_uid(),
        "linked sessions store must be a regular file owned by the current user"
    );
    anyhow::ensure!(
        read_session_file(&target)?.is_some(),
        "linked sessions store is missing or invalid"
    );
    Ok(Some(target))
}

fn write_atomic(path: &std::path::Path, bytes: &[u8], replace: bool) -> Result<()> {
    #[cfg(unix)]
    let linked = if replace {
        resolve_linked_store(path)?
    } else {
        None
    };
    #[cfg(unix)]
    let destination = linked.as_deref().unwrap_or(path);
    #[cfg(not(unix))]
    let destination = path;
    let parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let file_name = destination
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("sessions file has no name"))?;
    let temp = parent.join(format!(
        ".{}.{}.{}.tmp",
        file_name.to_string_lossy(),
        std::process::id(),
        rand::random::<u64>()
    ));
    let file = match create_private(&temp) {
        Ok(file) => file,
        Err(error) => return Err(anyhow::anyhow!("sessions file is unwritable: {error}")),
    };
    if let Err(error) = write_private(file, bytes) {
        let _ = std::fs::remove_file(&temp);
        return Err(anyhow::anyhow!("sessions file is unwritable: {error}"));
    }
    #[cfg(unix)]
    if let Some(target) = &linked {
        // The link must still refer to the same valid target path.
        // This is not a lock against unrelated writers in the user's store.
        match resolve_linked_store(path) {
            Ok(Some(current)) if &current == target => {}
            result => {
                let _ = std::fs::remove_file(&temp);
                result?;
                anyhow::bail!("linked sessions store changed while saving");
            }
        }
    }
    let installed = if replace {
        std::fs::rename(&temp, destination)
    } else {
        install_without_replace(&temp, destination)
    };
    if let Err(error) = installed {
        let _ = std::fs::remove_file(&temp);
        return Err(error.into());
    }
    Ok(())
}

fn install_without_replace(temp: &std::path::Path, dest: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let result = std::fs::hard_link(temp, dest);
        let _ = std::fs::remove_file(temp);
        result
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
        }
        let mut from: Vec<u16> = temp.as_os_str().encode_wide().collect();
        from.push(0);
        let mut to: Vec<u16> = dest.as_os_str().encode_wide().collect();
        to.push(0);
        let moved = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) };
        if moved == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (temp, dest);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "exclusive publish is unavailable",
        ))
    }
}

fn create_private(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        let file = options.open(path)?;
        use std::os::unix::fs::PermissionsExt;
        if let Err(error) = file.set_permissions(std::fs::Permissions::from_mode(0o600)) {
            drop(file);
            let _ = std::fs::remove_file(path);
            return Err(error);
        }
        Ok(file)
    }
    #[cfg(windows)]
    {
        create_private_windows(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
    }
}

#[cfg(windows)]
fn create_private_windows(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;

    #[repr(C)]
    struct SecurityAttributes {
        length: u32,
        descriptor: *mut std::ffi::c_void,
        inherit: i32,
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            string: *const u16,
            revision: u32,
            descriptor: *mut *mut std::ffi::c_void,
            size: *mut u32,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            security: *const SecurityAttributes,
            disposition: u32,
            flags: u32,
            template: *mut std::ffi::c_void,
        ) -> *mut std::ffi::c_void;
        fn LocalFree(memory: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
        fn GetLastError() -> u32;
    }

    const SDDL_REVISION_1: u32 = 1;
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const CREATE_NEW: u32 = 1;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;

    // Protected DACL, full access for the owner only, no inherited grants.
    let sddl: Vec<u16> = "D:P(A;;FA;;;OW)\0".encode_utf16().collect();
    let mut descriptor = std::ptr::null_mut();
    let converted = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    };
    if converted == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let security = SecurityAttributes {
        length: std::mem::size_of::<SecurityAttributes>() as u32,
        descriptor,
        inherit: 0,
    };
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            &security,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    let error = unsafe { GetLastError() };
    unsafe {
        LocalFree(descriptor);
    }
    if handle.is_null() || handle as isize == -1 {
        return Err(std::io::Error::from_raw_os_error(error as i32));
    }
    Ok(unsafe { std::fs::File::from_raw_handle(handle) })
}

#[cfg(windows)]
fn windows_dacl_is_owner_only(path: &std::path::Path) -> bool {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "advapi32")]
    extern "system" {
        fn GetFileSecurityW(
            name: *const u16,
            requested: u32,
            descriptor: *mut std::ffi::c_void,
            length: u32,
            needed: *mut u32,
        ) -> i32;
        fn GetSecurityDescriptorControl(
            descriptor: *const std::ffi::c_void,
            control: *mut u16,
            revision: *mut u32,
        ) -> i32;
    }

    const DACL_SECURITY_INFORMATION: u32 = 0x4;
    const SE_DACL_PROTECTED: u16 = 0x1000;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    let mut needed = 0u32;
    unsafe {
        GetFileSecurityW(
            wide.as_ptr(),
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            0,
            &mut needed,
        );
    }
    if needed == 0 {
        return false;
    }
    let mut buffer = vec![0u8; needed as usize];
    let ok = unsafe {
        GetFileSecurityW(
            wide.as_ptr(),
            DACL_SECURITY_INFORMATION,
            buffer.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    };
    if ok == 0 {
        return false;
    }
    let mut control = 0u16;
    let mut revision = 0u32;
    let described = unsafe {
        GetSecurityDescriptorControl(buffer.as_ptr().cast(), &mut control, &mut revision)
    };
    described != 0 && control & SE_DACL_PROTECTED != 0
}

fn write_private(mut file: std::fs::File, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(name: &str, username: &str, password: &str) -> Session {
        Session {
            id: String::new(),
            name: name.to_string(),
            host: "desktop.example".to_string(),
            port: 5900,
            username: Some(username.to_string()),
            password: password.to_string(),
            ssh_user: String::new(),
        }
    }

    #[cfg(windows)]
    fn create_windows_file_without_read(
        path: &std::path::Path,
        sddl_text: &str,
        access: u32,
    ) -> std::io::Result<()> {
        use std::os::windows::ffi::OsStrExt;

        #[repr(C)]
        struct SecurityAttributes {
            length: u32,
            descriptor: *mut std::ffi::c_void,
            inherit: i32,
        }

        #[link(name = "advapi32")]
        extern "system" {
            fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
                string: *const u16,
                revision: u32,
                descriptor: *mut *mut std::ffi::c_void,
                size: *mut u32,
            ) -> i32;
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn CreateFileW(
                name: *const u16,
                access: u32,
                share: u32,
                security: *const SecurityAttributes,
                disposition: u32,
                flags: u32,
                template: *mut std::ffi::c_void,
            ) -> *mut std::ffi::c_void;
            fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
            fn LocalFree(memory: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
        }

        let mut sddl: Vec<u16> = sddl_text.encode_utf16().collect();
        sddl.push(0);
        let mut descriptor = std::ptr::null_mut();
        let converted = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        };
        if converted == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let security = SecurityAttributes {
            length: std::mem::size_of::<SecurityAttributes>() as u32,
            descriptor,
            inherit: 0,
        };
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                access,
                0,
                &security,
                1,
                0x80,
                std::ptr::null_mut(),
            )
        };
        unsafe { LocalFree(descriptor) };
        if handle.is_null() || handle as isize == -1 {
            return Err(std::io::Error::last_os_error());
        }
        unsafe { CloseHandle(handle) };
        Ok(())
    }

    #[test]
    fn access_denied_primary_belongs_to_another_user() {
        use std::io::ErrorKind;
        assert!(!foreign_primary(Ok(true)).unwrap());
        assert!(foreign_primary(Ok(false)).unwrap());
        assert!(!foreign_primary(Err(ErrorKind::NotFound)).unwrap());
        assert!(foreign_primary(Err(ErrorKind::PermissionDenied)).unwrap());
        assert!(foreign_primary(Err(ErrorKind::Other)).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn unreadable_windows_primary_uses_the_personal_store() {
        let dir = std::env::temp_dir().join(format!(
            "ironvnc-win-owner-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let primary = dir.join("sessions.json");
        create_windows_file_without_read(&primary, "D:P(A;;RCSDWD;;;OW)", 0x0007_0000).unwrap();
        let personal = dir.join("personal.json");
        let personal_body = r#"{"sessions":[{"name":"Mine","host":"desktop.example","port":5900,"password":"mine","id":"","username":null,"ssh_user":""}]}"#;
        std::fs::write(&personal, personal_body).unwrap();
        let loaded = load_from(Some(&primary), &personal).expect("personal store is readable");
        assert_eq!(loaded[0].name, "Mine");
        assert_eq!(loaded[0].password, "mine");
        assert!(
            !belongs_to_other_user(&primary).unwrap(),
            "owner query must succeed when READ_CONTROL is granted"
        );
        assert!(!use_primary_for_save(&primary).unwrap());
        let updated = serde_json::to_vec(&Store {
            sessions: vec![account("Mine", "alice", "updated")],
        })
        .unwrap();
        save_paths(&updated, None, &personal).unwrap();
        let personal_sessions =
            parse_sessions(&std::fs::read_to_string(&personal).unwrap()).unwrap();
        assert_eq!(personal_sessions[0].password, "updated");
        let _ = std::fs::remove_file(&primary);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn windows_ownership_query_denial_uses_the_personal_store() {
        let dir = std::env::temp_dir().join(format!(
            "ironvnc-win-owner-query-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let primary = dir.join("sessions.json");
        // The old same-owner DACL did not reliably deny the owner query. Set
        // classic delete disposition (not POSIX unlink) while a reader is open:
        // reopening the name is denied until the final handle closes.
        use std::io::Read;
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        const DELETE: u32 = 0x0001_0000;
        const FILE_DISPOSITION_INFO: i32 = 4;
        #[link(name = "kernel32")]
        extern "system" {
            fn SetFileInformationByHandle(
                file: std::os::windows::io::RawHandle,
                class: i32,
                buffer: *mut std::ffi::c_void,
                size: u32,
            ) -> i32;
        }
        std::fs::write(&primary, b"original primary").unwrap();
        let mut held = std::fs::File::open(&primary).unwrap();
        let marker = std::fs::OpenOptions::new()
            .access_mode(DELETE)
            .open(&primary)
            .unwrap();
        // FILE_DISPOSITION_INFO contains a single Win32 BOOLEAN (one byte).
        let mut delete = 1u8;
        let marked = unsafe {
            SetFileInformationByHandle(
                marker.as_raw_handle(),
                FILE_DISPOSITION_INFO,
                std::ptr::from_mut(&mut delete).cast(),
                std::mem::size_of_val(&delete) as u32,
            )
        };
        assert_ne!(marked, 0, "{}", std::io::Error::last_os_error());
        drop(marker);
        assert_eq!(
            windows_current_user_owns(&primary),
            Err(std::io::ErrorKind::PermissionDenied),
            "the actual Windows ownership query must be denied"
        );
        let personal = dir.join("personal.json");
        let personal_body = r#"{"sessions":[{"name":"Mine","host":"desktop.example","port":5900,"password":"mine","id":"","username":null,"ssh_user":""}]}"#;
        std::fs::write(&personal, personal_body).unwrap();
        assert!(belongs_to_other_user(&primary).unwrap());
        let loaded = load_from(Some(&primary), &personal).expect("personal store is readable");
        assert_eq!(loaded[0].password, "mine");
        let selected = use_primary_for_save(&primary)
            .unwrap()
            .then_some(primary.as_path());
        assert!(selected.is_none());
        let updated = serde_json::to_vec(&Store {
            sessions: vec![account("Mine", "alice", "updated")],
        })
        .unwrap();
        save_paths(&updated, selected, &personal).unwrap();
        assert_eq!(
            load_from(Some(&primary), &personal).unwrap()[0].password,
            "updated"
        );
        let mut original = String::new();
        held.read_to_string(&mut original).unwrap();
        assert_eq!(original, "original primary");
        drop(held);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn legacy_sessions_deserialize_without_vnc_username_or_identity() {
        let json = r#"{"sessions":[{"name":"Old desktop","host":"desktop.example","port":5900,"password":"legacy"}]}"#;
        let store: Store = serde_json::from_str(json).unwrap();
        let session = &store.sessions[0];
        assert_eq!(session.username, None);
        assert!(session.id.is_empty());
        assert!(session.ssh_user.is_empty());
        let roundtrip: Store =
            serde_json::from_str(&serde_json::to_string(&store).unwrap()).unwrap();
        assert_eq!(roundtrip.sessions, store.sessions);
    }

    #[test]
    fn named_bob_connection_updates_only_bob_on_the_same_endpoint() {
        let mut sessions = vec![
            account("Alice", "alice", "alice secret"),
            account("Bob", "bob", "old bob"),
        ];
        let alice = sessions[0].clone();
        let source = find_named(&sessions, "Bob").unwrap().identity(&sessions);
        assert!(remember_connection(
            &mut sessions,
            "desktop.example",
            5900,
            Some("bob".to_string()),
            "new bob",
            Some(&source)
        ));
        assert_eq!(sessions[0], alice);
        assert_eq!(sessions[1].username.as_deref(), Some("bob"));
        assert_eq!(sessions[1].password, "new bob");
        assert!(!sessions[1].id.is_empty());
        let roundtrip: Vec<Session> =
            serde_json::from_str(&serde_json::to_string(&sessions).unwrap()).unwrap();
        assert_eq!(roundtrip, sessions);
    }

    #[test]
    fn persistent_identity_survives_session_label_edits() {
        let mut bob = account("Bob", "bob", "old");
        bob.id = "stable-bob-id".to_string();
        let source = bob.identity(std::slice::from_ref(&bob));
        bob.name = "Work login".to_string();
        let mut sessions = vec![account("Alice", "alice", "alice secret"), bob];
        assert!(remember_connection(
            &mut sessions,
            "desktop.example",
            5900,
            Some("bob.updated".to_string()),
            "updated",
            Some(&source)
        ));
        assert_eq!(sessions[0].password, "alice secret");
        assert_eq!(sessions[1].id, "stable-bob-id");
        assert_eq!(sessions[1].name, "Work login");
        assert_eq!(sessions[1].password, "updated");
    }

    #[test]
    fn in_flight_login_cannot_replace_edited_credentials() {
        for edit in ["host", "port", "username", "password"] {
            let mut saved = account("Work", "alice", "old");
            saved.id = "same-id".into();
            let source = saved.identity(std::slice::from_ref(&saved));
            match edit {
                "host" => saved.host = "new-host.example".into(),
                "port" => saved.port = 5901,
                "username" => saved.username = Some("bob".into()),
                "password" => saved.password = "new secret".into(),
                _ => unreachable!(),
            }
            let expected = saved.clone();
            let mut sessions = vec![saved];
            assert!(!remember_connection(
                &mut sessions,
                "desktop.example",
                5900,
                Some("alice".into()),
                "old",
                Some(&source),
            ));
            assert_eq!(sessions, vec![expected]);
        }
    }

    #[test]
    fn endpoint_lookup_requires_an_unambiguous_account() {
        let mut sessions = vec![
            account("Alice", "alice", "alice secret"),
            account("Bob", "bob", "bob secret"),
        ];
        assert!(for_endpoint(&sessions, "desktop.example", 5900, None).is_none());
        assert_eq!(
            for_endpoint(&sessions, "desktop.example", 5900, Some("bob"))
                .unwrap()
                .name,
            "Bob"
        );
        assert!(for_endpoint(&sessions, "desktop.example", 5900, Some("charlie")).is_none());
        sessions.push(account("Other Bob", "bob", "other secret"));
        assert!(for_endpoint(&sessions, "desktop.example", 5900, Some("bob")).is_none());
    }

    #[test]
    fn exact_id_selects_an_unnamed_account_on_a_shared_endpoint() {
        let mut alice = account("", "alice", "alice secret");
        alice.id = "alice-id".to_string();
        let mut bob = account("", "bob", "bob secret");
        bob.id = "bob-id".to_string();
        let mut sessions = vec![alice, bob];
        let selected = find_by_id(&sessions, "bob-id").unwrap();
        assert_eq!(selected.username.as_deref(), Some("bob"));
        assert_eq!(selected.password, "bob secret");
        assert!(find_named(&sessions, "desktop.example").is_err());
        assert!(find_by_id(&sessions, "missing-id").is_err());
        assert!(find_by_id(&sessions, "").is_err());
        sessions.push(sessions[1].clone());
        assert!(find_by_id(&sessions, "bob-id").is_err());
    }

    #[test]
    fn missing_or_ambiguous_source_never_updates_another_account() {
        let bob = account("Bob", "bob", "old");
        let source = bob.identity(std::slice::from_ref(&bob));
        let mut sessions = vec![account("Alice", "alice", "alice secret")];
        let original = sessions.clone();
        assert!(!remember_connection(
            &mut sessions,
            "desktop.example",
            5900,
            Some("bob".to_string()),
            "new",
            Some(&source)
        ));
        assert_eq!(sessions, original);
        sessions = vec![bob.clone(), bob];
        let original = sessions.clone();
        assert!(!remember_connection(
            &mut sessions,
            "desktop.example",
            5900,
            Some("bob".to_string()),
            "new",
            Some(&source)
        ));
        assert_eq!(sessions, original);
    }

    #[test]
    fn ad_hoc_account_save_does_not_replace_other_endpoint_accounts() {
        let mut sessions = vec![
            account("Alice", "alice", "alice secret"),
            account("Bob", "bob", "bob secret"),
        ];
        let original = sessions.clone();
        assert!(remember_connection(
            &mut sessions,
            "desktop.example",
            5900,
            Some("charlie".to_string()),
            "charlie secret",
            None
        ));
        assert_eq!(&sessions[..2], &original);
        assert_eq!(sessions[2].username.as_deref(), Some("charlie"));
        assert_eq!(sessions[2].password, "charlie secret");
        assert_ne!(sessions[2].id, sessions[0].id);
        assert_ne!(sessions[2].id, sessions[1].id);
    }

    #[test]
    fn duplicate_id_insert_keeps_both_payloads() {
        let mut existing = account("Alice", "alice", "alice secret");
        existing.id = "shared-id".into();
        let mut incoming = account("Bob", "bob", "bob secret");
        incoming.id = "shared-id".into();
        let mut sessions = vec![existing.clone()];
        insert_session(&mut sessions, incoming);
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0], existing);
        assert_eq!(sessions[1].name, "Bob");
        assert_eq!(sessions[1].username.as_deref(), Some("bob"));
        assert_eq!(sessions[1].password, "bob secret");
        assert_ne!(sessions[1].id, "shared-id");
        assert!(!sessions[1].id.is_empty());
    }

    #[test]
    fn replace_and_remove_touch_only_the_matching_instance() {
        let mut alice = account("Alice", "alice", "alice secret");
        alice.id = "shared-id".into();
        let mut bob = account("Bob", "bob", "bob secret");
        bob.id = "shared-id".into();
        let mut sessions = vec![alice.clone(), bob.clone()];
        let mut edited = bob.clone();
        edited.name = "Bob edited".into();
        edited.password = "new bob".into();
        edited.id = "shared-id".into();
        assert!(replace_session_instance(
            &mut sessions,
            1,
            "shared-id",
            edited
        ));
        assert_eq!(sessions[0], alice);
        assert_eq!(sessions[1].name, "Bob edited");
        assert_eq!(sessions[1].password, "new bob");
        assert_eq!(sessions[1].host, bob.host);
        assert_ne!(sessions[1].id, sessions[0].id);
        assert!(!remove_indexed_instance(&mut sessions, 0, &bob));
        assert!(remove_indexed_instance(&mut sessions, 0, &alice));
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].name, "Bob edited");
        assert_eq!(sessions[0].password, "new bob");
    }

    fn shared_account(name: &str) -> Session {
        let mut session = account(name, "shared-user", "old secret");
        session.id = "shared-id".into();
        session
    }

    /// `--session A` while two rows share an ID, then one row is saved.
    /// Saving gives that row a new ID and leaves `shared-id` on the sibling.
    fn session_a_after_shared_id_save(
        edit_saved_password: bool,
    ) -> (Vec<Session>, SessionIdentity) {
        let first = shared_account("A");
        let second = shared_account("B");
        let mut sessions = vec![first.clone(), second];
        let source = find_named(&sessions, "A").unwrap().identity(&sessions);
        let mut saved = first;
        if edit_saved_password {
            saved.password = "form password".into();
        }
        assert!(replace_session_instance(
            &mut sessions,
            0,
            "shared-id",
            saved
        ));
        assert_ne!(sessions[0].id, "shared-id");
        assert_eq!(sessions[1].id, "shared-id");
        (sessions, source)
    }

    #[test]
    fn shared_id_save_does_not_write_password_into_the_reidentified_row() {
        let (mut sessions, source) = session_a_after_shared_id_save(false);
        let before = sessions.clone();
        assert!(!remember_connection(
            &mut sessions,
            "desktop.example",
            5900,
            Some("shared-user".into()),
            "password from --session A",
            Some(&source),
        ));
        assert_eq!(sessions, before);
    }

    #[test]
    fn shared_id_save_does_not_bind_session_password_to_the_sibling() {
        let (mut sessions, source) = session_a_after_shared_id_save(true);
        let before = sessions.clone();
        assert!(!remember_connection(
            &mut sessions,
            "desktop.example",
            5900,
            Some("shared-user".into()),
            "password from --session A",
            Some(&source),
        ));
        assert_eq!(sessions, before);
    }

    #[test]
    fn shared_id_does_not_write_password_into_a_recreated_row() {
        let first = shared_account("A");
        let second = shared_account("B");
        let mut sessions = vec![first.clone(), second];
        let source = find_named(&sessions, "A").unwrap().identity(&sessions);
        assert!(remove_indexed_instance(&mut sessions, 0, &first));
        let mut recreated = first;
        recreated.id.clear();
        insert_session(&mut sessions, recreated);
        let before = sessions.clone();
        assert!(!remember_connection(
            &mut sessions,
            "desktop.example",
            5900,
            Some("shared-user".into()),
            "password from --session A",
            Some(&source),
        ));
        assert_eq!(sessions, before);
        assert_eq!(sessions[0].password, "old secret");
    }

    impl std::ops::Deref for WindowLaunch {
        type Target = [String];
        fn deref(&self) -> &[String] {
            &self.args
        }
    }

    #[test]
    fn stale_shared_id_is_not_a_window_argument() {
        let first = shared_account("A");
        let second = shared_account("B");
        let sessions = vec![first.clone(), second];
        let args = session_window_args(&sessions, &first).unwrap();
        assert!(!args.iter().any(|arg| arg == "--session-id"));
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--expect-id", "shared-id"]));
        assert_eq!(
            &args[..2],
            ["--session".to_string(), "A".to_string()].as_slice()
        );
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--session-host", "desktop.example"]));
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--session-port", "5900"]));
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--session-username", "shared-user"]));
    }

    #[test]
    fn ambiguous_shared_id_does_not_launch_a_window() {
        let first = shared_account("A");
        let mut twin = first.clone();
        twin.password = "other secret".into();
        assert!(session_window_args(&[first.clone(), twin], &first).is_err());
    }

    #[test]
    fn unique_id_launch_carries_name_and_account() {
        let mut session = account("A", "alice", "secret");
        session.id = "only-a".into();
        let args = session_window_args(std::slice::from_ref(&session), &session).unwrap();
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--session-id", "only-a"]));
        assert!(args.windows(2).any(|pair| pair == ["--session-name", "A"]));
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--session-host", "desktop.example"]));
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--session-username", "alice"]));
    }

    #[test]
    fn launched_id_must_still_match_name_and_account() {
        let mut saved_a = shared_account("A");
        saved_a.id = "new-id".into();
        let saved_b = shared_account("B");
        let saved = vec![saved_a.clone(), saved_b];
        let account = LaunchAccount {
            host: saved_a.host.clone(),
            port: saved_a.port,
            username: saved_a.username.clone(),
        };
        assert!(find_launched_session(&saved, "shared-id", "A", &account).is_err());
        assert_eq!(
            find_launched_session(&saved, "new-id", "A", &account)
                .unwrap()
                .name,
            "A"
        );
        let named = find_named_account(&saved, "A", Some(&account), Some("A")).unwrap();
        assert_eq!(named.id, "new-id");
        let other_account = LaunchAccount {
            host: "other.example".into(),
            port: 5901,
            username: Some("other".into()),
        };
        assert!(find_named_account(&saved, "A", Some(&other_account), Some("A")).is_err());
    }

    #[test]
    fn name_launch_keeps_writeback_off_when_the_row_is_recreated() {
        let first = shared_account("A");
        let second = shared_account("B");
        let argv = session_window_args(&[first.clone(), second], &first).unwrap();
        assert!(argv.iter().any(|arg| arg == "--no-session-writeback"));
        assert!(argv.windows(2).any(|pair| pair == ["--session-name", "A"]));
        let launch = saved_launch_from_argv(&argv);
        assert!(launch.no_writeback);
        assert_eq!(launch.expect_id.as_deref(), Some("shared-id"));
        let mut recreated = first;
        recreated.id.clear();
        recreated.password = "replacement secret".into();
        let mut loaded = Vec::new();
        insert_session(&mut loaded, recreated);
        assert!(open_saved_launch(&loaded, &launch).is_err());
        assert_eq!(loaded[0].password, "replacement secret");
        assert_ne!(loaded[0].id, "shared-id");
    }

    #[test]
    fn shared_id_launch_rejects_a_renamed_sibling() {
        let mut selected = account("A", "alice", "selected secret");
        selected.id = "shared".into();
        let mut sibling = account("B", "alice", "sibling secret");
        sibling.id = "shared".into();
        let argv = session_window_args(&[selected.clone(), sibling.clone()], &selected).unwrap();
        assert!(argv.iter().any(|arg| arg == "--no-session-writeback"));
        assert!(argv.iter().any(|arg| arg == "--session-snapshot-stdin"));
        let launch = saved_launch_from_argv(&argv);
        sibling.name = "A".into();
        let child = vec![sibling.clone()];
        assert!(open_saved_launch(&child, &launch).is_err());
        assert_eq!(child[0].password, "sibling secret");
        assert_eq!(child[0].name, "A");
        assert_eq!(child[0].id, "shared");
    }

    #[test]
    fn invalid_snapshot_input_is_rejected_without_diagnostics_echo() {
        for bytes in [
            b"".as_slice(),
            b"not a snapshot",
            b"[\"cut off",
            b"[\"a\",\"b\"] {}",
        ] {
            let error = read_launch_snapshot(bytes).unwrap_err();
            assert_eq!(
                error.to_string(),
                "Saved session snapshot is invalid or missing"
            );
        }
        let overflow = vec![b' '; MAX_LAUNCH_SNAPSHOT_BYTES + 7];
        assert!(read_launch_snapshot(overflow.as_slice())
            .unwrap_err()
            .to_string()
            .contains("too large"));
    }

    #[test]
    fn snapshots_stay_out_of_argv_and_oversize_is_not_a_name_conflict() {
        let mut selected = shared_account("--session-snapshot-stdin");
        selected.password = "fixture only".into();
        let mut sibling = selected.clone();
        sibling.name = "Elsewhere".into();
        let argv = session_window_args(&[selected.clone(), sibling.clone()], &selected).unwrap();
        assert!(!argv.args.iter().any(|arg| arg.contains("fixture only")));
        assert_eq!(
            saved_launch_from_argv(&argv).snapshot.unwrap().1.as_str(),
            "fixture only"
        );
        selected.password = "x".repeat(MAX_LAUNCH_SNAPSHOT_BYTES);
        let error = session_window_args(&[selected.clone(), sibling], &selected).unwrap_err();
        assert!(error.contains("snapshot is too large"));
    }

    #[cfg(unix)]
    #[test]
    fn large_snapshot_is_written_after_child_can_read() {
        let mut selected = shared_account("Large");
        selected.password = "x".repeat(96 * 1024);
        let bytes = encode_launch_snapshot(&selected).unwrap();
        assert!(bytes.len() > 64 * 1024);
        let (tx, rx) = std::sync::mpsc::channel();
        let (done, output) = std::io::pipe().unwrap();
        let runner = std::thread::spawn(move || {
            WindowLaunch {
                args: vec!["-c".into(), "sleep 3; wc -c".into()],
                snapshot: Some(bytes),
            }
            .spawn(Command::new("/bin/sh").stdout(output))
            .unwrap();
            tx.send(()).unwrap();
        });
        rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut bytes = String::new();
            let mut done = done;
            done.read_to_string(&mut bytes).unwrap();
            tx.send(bytes).unwrap();
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(8))
                .unwrap()
                .trim()
                .parse::<usize>()
                .unwrap()
                > 64 * 1024
        );
        runner.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn noreplace_publish_does_not_clobber_an_existing_session_file() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "ironvnc-noreplace-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("shared");
        std::fs::create_dir_all(&dir).unwrap();
        let primary = dir.join("sessions.json");
        std::fs::write(&primary, b"first-user-secret").unwrap();
        let error = write_atomic(&primary, b"second-user-secret", false).unwrap_err();
        assert!(already_exists(&error));
        assert_eq!(std::fs::read(&primary).unwrap(), b"first-user-secret");
        let personal = root.join("personal.json");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let saved = save_paths(b"second-user-secret", Some(&primary), &personal);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(saved.is_ok());
        assert_eq!(std::fs::read(&primary).unwrap(), b"first-user-secret");
        assert_eq!(std::fs::read(&personal).unwrap(), b"second-user-secret");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn deleted_name_does_not_open_a_host_fallback_sibling() {
        let mut selected = account("A", "alice", "selected secret");
        selected.host = "A".into();
        selected.id = "shared".into();
        let mut sibling = account("Other", "alice", "sibling secret");
        sibling.host = "A".into();
        sibling.id = "shared".into();
        let argv = session_window_args(&[selected.clone(), sibling.clone()], &selected).unwrap();
        assert!(argv.windows(2).any(|pair| pair == ["--session-name", "A"]));
        let launch = saved_launch_from_argv(&argv);
        let child = vec![sibling];
        assert!(open_saved_launch(&child, &launch).is_err());
        assert_eq!(child[0].password, "sibling secret");
        assert_eq!(child[0].name, "Other");
    }

    #[test]
    fn shared_id_lookup_does_not_open_the_other_profile() {
        let mut selected = account("A", "alice", "selected secret");
        selected.id = "shared".into();
        let mut sibling = account("B", "alice", "sibling secret");
        sibling.id = "shared".into();
        let displayed = vec![selected.clone(), sibling.clone()];
        let fresh = vec![sibling.clone()];
        assert!(locate_launch_row(&displayed, &selected, &fresh).is_none());
        assert!(launch_args_for_saved_row(&displayed, &fresh, &selected).is_err());
    }

    #[test]
    fn shared_id_survivor_keeps_writeback_disabled() {
        let mut selected = account("A", "alice", "selected secret");
        selected.id = "shared".into();
        let mut sibling = account("B", "alice", "sibling secret");
        sibling.id = "shared".into();
        let displayed = vec![selected.clone(), sibling];
        let fresh = vec![selected.clone()];
        let args = launch_args_for_saved_row(&displayed, &fresh, &selected).unwrap();
        assert!(args.iter().any(|arg| arg == "--no-session-writeback"));
        assert!(args.windows(2).any(|pair| pair == ["--session-name", "A"]));
        let launch = saved_launch_from_argv(&args);
        assert!(launch.no_writeback);
        let mut replaced = fresh.clone();
        replaced[0].password = "replacement fixture".into();
        assert!(open_saved_launch(&replaced, &launch).is_err());
        let (opened, identity) = open_saved_launch(&fresh, &launch).unwrap();
        assert_eq!(opened.name, "A");
        let mut loaded = fresh;
        let before = loaded.clone();
        assert!(!remember_connection(
            &mut loaded,
            "desktop.example",
            5900,
            Some("alice".into()),
            "typed password",
            Some(&identity),
        ));
        assert_eq!(loaded, before);
    }

    #[test]
    fn duplicate_id_at_writeback_does_not_update_the_sibling() {
        let mut selected = account("Selected", "alice", "original");
        selected.id = "shared-at-writeback".into();
        let identity = selected.identity(std::slice::from_ref(&selected));
        let mut changed = selected.clone();
        changed.password = "changed-on-disk".into();
        let mut sibling = account("Sibling", "alice", "original");
        sibling.id = selected.id.clone();
        let mut sessions = vec![changed, sibling];
        assert!(!remember_connection(
            &mut sessions,
            "desktop.example",
            5900,
            Some("alice".into()),
            "typed password",
            Some(&identity),
        ));
        assert_eq!(sessions[0].password, "changed-on-disk");
        assert_eq!(sessions[1].password, "original");
        assert_eq!(sessions[1].name, "Sibling");

        let mut unique = vec![selected];
        assert!(remember_connection(
            &mut unique,
            "desktop.example",
            5900,
            Some("alice".into()),
            "typed password",
            Some(&identity),
        ));
        assert_eq!(unique[0].password, "typed password");
    }

    #[test]
    fn empty_id_writeback_does_not_update_the_sibling_that_kept_the_password() {
        let mut selected = account("A", "alice", "original");
        selected.id.clear();
        let identity = selected.identity(std::slice::from_ref(&selected));
        let mut changed = selected.clone();
        changed.password = "changed-on-disk".into();
        let mut sibling = account("A", "alice", "original");
        sibling.id.clear();
        let mut sessions = vec![changed, sibling];
        assert!(!remember_connection(
            &mut sessions,
            "desktop.example",
            5900,
            Some("alice".into()),
            "typed password",
            Some(&identity),
        ));
        assert_eq!(sessions[0].password, "changed-on-disk");
        assert!(sessions[0].id.is_empty());
        assert_eq!(sessions[1].password, "original");
        assert!(sessions[1].id.is_empty());
        assert_eq!(sessions[1].name, "A");
    }

    #[test]
    fn primary_save_does_not_succeed_when_its_replacement_fails() {
        let dir = std::env::temp_dir().join(format!(
            "ironvnc-save-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let primary = dir.join("sessions.json");
        let original = r#"{"sessions":[{"name":"Kept","host":"desktop.example","port":5900,"password":"old secret"}]}"#;
        std::fs::write(&primary, original).unwrap();
        let fallback_dir = dir.join("config");
        std::fs::create_dir_all(&fallback_dir).unwrap();
        let fallback = fallback_dir.join("sessions.json");
        let saved = vec![account("New", "alice", "new secret")];
        let bytes = serde_json::to_string_pretty(&Store { sessions: saved }).unwrap();
        save_paths(bytes.as_bytes(), Some(&primary), &fallback).unwrap();
        let loaded = parse_sessions(&std::fs::read_to_string(&primary).unwrap()).unwrap();
        assert_eq!(loaded[0].name, "New");
        assert_eq!(loaded[0].password, "new secret");
        assert!(dir.read_dir().unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".tmp")));

        std::fs::remove_file(&primary).unwrap();
        std::fs::create_dir(&primary).unwrap();
        let blocked = vec![account("Blocked", "alice", "blocked secret")];
        let blocked_bytes = serde_json::to_string_pretty(&Store { sessions: blocked }).unwrap();
        assert!(save_paths(blocked_bytes.as_bytes(), Some(&primary), &fallback).is_err());
        assert!(primary.is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_primary_is_saved_to_the_fallback() {
        let dir = std::env::temp_dir().join(format!(
            "ironvnc-fallback-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let primary = dir.join("missing").join("sessions.json");
        let fallback = dir.join("fallback.json");
        let bytes = br#"{"sessions":[]}"#;
        save_paths(bytes, Some(&primary), &fallback).unwrap();
        assert_eq!(std::fs::read(&fallback).unwrap(), bytes);
        assert!(primary.try_exists().unwrap() == false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn saved_sessions_stay_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "ironvnc-mode-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let probe = dir.join("probe");
        std::fs::write(&probe, b"x").unwrap();
        let probe_mode = std::fs::metadata(&probe).unwrap().permissions().mode() & 0o777;
        let primary = dir.join("sessions.json");
        let fallback = dir.join("fallback.json");
        save_paths(br#"{"sessions":[]}"#, Some(&primary), &fallback).unwrap();
        let mode = std::fs::metadata(&primary).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode & 0o077, 0, "mode {mode:o} is readable by other users");
        if probe_mode & 0o077 != 0 {
            assert_eq!(
                mode, 0o600,
                "umask leaves {probe_mode:o}; save wrote {mode:o}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn save_does_not_follow_a_temp_symlink() {
        let dir = std::env::temp_dir().join(format!(
            "ironvnc-link-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let secret = dir.join("secret.txt");
        std::fs::write(&secret, b"do-not-truncate").unwrap();
        let planted = dir.join(format!(".sessions.json.{}.tmp", std::process::id()));
        std::os::unix::fs::symlink(&secret, &planted).unwrap();
        let primary = dir.join("sessions.json");
        let fallback = dir.join("fallback.json");
        let bytes = br#"{"sessions":[]}"#;
        save_paths(bytes, Some(&primary), &fallback).unwrap();
        assert_eq!(std::fs::read(&secret).unwrap(), b"do-not-truncate");
        assert_eq!(std::fs::read(&primary).unwrap(), bytes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_save_preserves_an_owned_relative_store_link() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = std::env::temp_dir().join(format!(
            "ironvnc-linked-store-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir(&dir).unwrap();
        let target = dir.join("real.json");
        let primary = dir.join("sessions.json");
        let alias = dir.join("other.json");
        let fallback = dir.join("personal.json");
        std::fs::write(&target, br#"{"sessions":[]}"#).unwrap();
        symlink("real.json", &primary).unwrap();
        symlink("real.json", &alias).unwrap();

        let bytes = serde_json::to_vec(&Store {
            sessions: vec![account("Mine", "alice", "updated")],
        })
        .unwrap();
        save_paths(&bytes, Some(&primary), &fallback).unwrap();
        assert!(std::fs::symlink_metadata(&primary).unwrap().is_symlink());
        assert_eq!(
            std::fs::read_link(&primary).unwrap(),
            std::path::Path::new("real.json")
        );
        assert_eq!(std::fs::read(&alias).unwrap(), bytes);
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!fallback.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn atomic_save_rejects_an_invalid_target_without_replacing_the_link() {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(format!(
            "ironvnc-invalid-linked-store-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir(&dir).unwrap();
        let target = dir.join("other.txt");
        let fallback = dir.join("personal.json");
        std::fs::write(&target, b"not a session store").unwrap();
        symlink("other.txt", &fallback).unwrap();

        assert!(save_paths(br#"{"sessions":[]}"#, None, &fallback).is_err());
        assert!(std::fs::symlink_metadata(&fallback).unwrap().is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), b"not a session store");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_primary_is_not_saved_through_the_fallback() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "ironvnc-access-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let blocked = dir.join("blocked");
        std::fs::create_dir(&blocked).unwrap();
        let primary = blocked.join("sessions.json");
        std::fs::write(&primary, b"{}").unwrap();
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let fallback = dir.join("fallback.json");
        let result = save_paths(br#"{"sessions":[]}"#, Some(&primary), &fallback);
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(result.is_ok());
        assert_eq!(std::fs::read(&primary).unwrap(), b"{}");
        assert_eq!(std::fs::read(&fallback).unwrap(), br#"{"sessions":[]}"#);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn other_users_primary_does_not_hide_the_personal_store() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "ironvnc-foreign-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let blocked = dir.join("exe");
        std::fs::create_dir(&blocked).unwrap();
        let primary = blocked.join("sessions.json");
        std::fs::write(&primary, b"{}").unwrap();
        let personal = dir.join("personal.json");
        let personal_body = r#"{"sessions":[{"name":"Mine","host":"desktop.example","port":5900,"password":"mine","id":"","username":null,"ssh_user":""}]}"#;
        std::fs::write(&personal, personal_body).unwrap();
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let loaded = load_from(Some(&primary), &personal);
        let saved = {
            let row = account("Mine", "alice", "updated");
            let bytes = serde_json::to_vec(&Store {
                sessions: vec![row],
            })
            .unwrap();
            if belongs_to_other_user(&primary).unwrap() {
                save_paths(&bytes, None, &personal)
            } else {
                save_paths(&bytes, Some(&primary), &personal)
            }
        };
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o700)).unwrap();
        let loaded = loaded.expect("personal sessions stay reachable");
        assert_eq!(loaded[0].name, "Mine");
        assert_eq!(loaded[0].password, "mine");
        assert!(saved.is_ok());
        let personal_sessions =
            parse_sessions(&std::fs::read_to_string(&personal).unwrap()).unwrap();
        assert_eq!(personal_sessions[0].password, "updated");
        assert_eq!(std::fs::read(&primary).unwrap(), b"{}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn windows_session_file_does_not_inherit_directory_access() {
        let dir = std::env::temp_dir().join(format!(
            "ironvnc-dacl-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let primary = dir.join("sessions.json");
        let fallback = dir.join("fallback.json");
        save_paths(br#"{"sessions":[]}"#, Some(&primary), &fallback).unwrap();
        assert!(windows_dacl_is_owner_only(&primary));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_id_selection_does_not_open_a_row_that_gained_an_id() {
        let mut legacy = account("A", "alice", "old secret");
        legacy.id.clear();
        let mut saved = legacy.clone();
        saved.id = "assigned-id".into();
        saved.password = "typed password".into();
        let displayed = vec![legacy.clone()];
        assert!(locate_launch_row(&displayed, &legacy, &[saved.clone()]).is_none());
        let error = launch_args_for_saved_row(&displayed, &[saved], &legacy).unwrap_err();
        assert!(error.contains("Select it again"));
    }

    #[test]
    fn empty_id_lookup_does_not_open_a_sibling_with_the_same_account() {
        let mut selected = account("A", "alice", "selected secret");
        let mut sibling = account("A", "alice", "sibling secret");
        selected.id.clear();
        sibling.id.clear();
        let displayed = vec![selected.clone(), sibling.clone()];
        let fresh = vec![sibling];
        assert!(locate_launch_row(&displayed, &selected, &fresh).is_none());
        assert!(launch_args_for_saved_row(&displayed, &fresh, &selected).is_err());
    }

    #[test]
    fn shared_id_lookup_requires_one_match_in_the_displayed_list() {
        let mut row = account("A", "alice", "secret");
        row.id = "shared".into();
        let displayed = vec![row.clone(), row.clone()];
        let fresh = vec![row.clone()];
        assert!(locate_launch_row(&displayed, &row, &fresh).is_none());
    }

    #[test]
    fn writeback_flag_is_emitted_when_the_name_is_the_flag_text() {
        let mut selected = account("--no-session-writeback", "alice", "selected secret");
        selected.id = "shared".into();
        let mut sibling = account("B", "alice", "sibling secret");
        sibling.id = "shared".into();
        let displayed = vec![selected.clone(), sibling];
        let fresh = vec![selected.clone()];
        let args = launch_args_for_saved_row(&displayed, &fresh, &selected).unwrap();
        let launch = saved_launch_from_argv(&args);
        assert!(launch.no_writeback);
        assert_eq!(
            launch.expected_name.as_deref(),
            Some("--no-session-writeback")
        );
    }

    #[test]
    fn unreadable_sessions_are_not_an_empty_list() {
        assert!(parse_sessions("{").is_err());
        assert!(parse_sessions("").is_err());
        assert!(parse_sessions(r#"{"sessions":[]}"#).unwrap().is_empty());
    }

    #[test]
    fn empty_id_selection_still_opens_an_unidentified_row() {
        let mut legacy = account("A", "alice", "old secret");
        legacy.id.clear();
        let displayed = vec![legacy.clone()];
        let args = launch_args_for_saved_row(&displayed, &displayed, &legacy).unwrap();
        assert!(args.iter().any(|arg| arg == "--expect-empty-id"));
        assert!(!args.iter().any(|arg| arg == "--session-id"));
        let launch = saved_launch_from_argv(&args);
        let (opened, _) = open_saved_launch(&displayed, &launch).unwrap();
        assert!(opened.id.is_empty());
        assert_eq!(opened.name, "A");
    }

    #[test]
    fn empty_id_launch_rejects_a_row_recreated_before_the_child_loads() {
        let legacy = account("A", "alice", "old secret");
        let argv = session_window_args(std::slice::from_ref(&legacy), &legacy).unwrap();
        assert!(argv.iter().any(|arg| arg == "--expect-empty-id"));
        let launch = saved_launch_from_argv(&argv);
        assert!(launch.expect_empty_id);
        let mut loaded = Vec::new();
        insert_session(&mut loaded, legacy);
        assert!(!loaded[0].id.is_empty());
        assert!(open_saved_launch(&loaded, &launch).is_err());
        assert_eq!(loaded[0].password, "old secret");
    }

    #[test]
    fn empty_id_writeback_skips_a_row_recreated_after_the_child_loads() {
        let legacy = account("A", "alice", "old secret");
        let parent = vec![legacy.clone()];
        let launch = saved_launch_from_argv(
            &session_window_args(&parent, &legacy).expect("legacy row launches"),
        );
        let (opened, identity) = open_saved_launch(&parent, &launch).unwrap();
        assert!(opened.id.is_empty());
        let mut loaded = Vec::new();
        insert_session(&mut loaded, legacy);
        let before = loaded.clone();
        assert!(!remember_connection(
            &mut loaded,
            "desktop.example",
            5900,
            Some("alice".into()),
            "typed password",
            Some(&identity),
        ));
        assert_eq!(loaded, before);
    }

    #[test]
    fn empty_id_launch_still_updates_the_same_row() {
        let legacy = account("A", "alice", "old secret");
        let mut sessions = vec![legacy.clone()];
        let launch = saved_launch_from_argv(
            &session_window_args(&sessions, &legacy).expect("legacy row launches"),
        );
        let (_opened, identity) = open_saved_launch(&sessions, &launch).unwrap();
        assert!(remember_connection(
            &mut sessions,
            "desktop.example",
            5900,
            Some("alice".into()),
            "typed password",
            Some(&identity),
        ));
        assert_eq!(sessions[0].password, "typed password");
        assert!(!sessions[0].id.is_empty());
    }

    fn saved_launch_from_argv(plan: &WindowLaunch) -> SavedLaunch {
        let argv = &plan.args;
        let mut launch = SavedLaunch {
            id: None,
            key: None,
            expected_name: None,
            account: None,
            no_writeback: false,
            expect_empty_id: false,
            expect_id: None,
            snapshot: None,
        };
        let mut host = None;
        let mut port = None;
        let mut username = None;
        let mut index = 0;
        while index < argv.len() {
            let arg = argv[index].as_str();
            let value = argv.get(index + 1).map(String::as_str);
            match arg {
                "--session-id" => launch.id = value.map(str::to_string),
                "--session" => launch.key = value.map(str::to_string),
                "--session-name" => launch.expected_name = value.map(str::to_string),
                "--session-host" => host = value.map(str::to_string),
                "--session-port" => port = value.and_then(|text| text.parse().ok()),
                "--session-username" => username = value.map(str::to_string),
                "--no-session-writeback" => {
                    launch.no_writeback = true;
                    index += 1;
                    continue;
                }
                "--expect-empty-id" => {
                    launch.expect_empty_id = true;
                    index += 1;
                    continue;
                }
                "--expect-id" => launch.expect_id = value.map(str::to_string),
                "--session-snapshot-stdin" => {
                    launch.snapshot = Some(
                        read_launch_snapshot(plan.snapshot.as_ref().unwrap().as_slice()).unwrap(),
                    );
                    index += 1;
                    continue;
                }
                _ => {}
            }
            index += if value.is_some() && (arg.starts_with("--session") || arg == "--expect-id") {
                2
            } else {
                1
            };
        }
        if let (Some(host), Some(port)) = (host, port) {
            launch.account = Some(LaunchAccount {
                host,
                port,
                username,
            });
        }
        launch
    }

    fn insert_locked(sessions: &std::sync::Mutex<Vec<Session>>, session: Session) -> usize {
        let mut guard = sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        insert_session(&mut guard, session)
    }

    fn remove_matching_locked(
        sessions: &std::sync::Mutex<Vec<Session>>,
        expected: &Session,
    ) -> bool {
        let mut guard = sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(index) = guard.iter().position(|session| session == expected) else {
            return false;
        };
        remove_indexed_instance(&mut guard, index, expected)
    }

    #[test]
    fn concurrent_duplicate_ids_do_not_overwrite_or_remove_the_other_instance() {
        use std::sync::{Arc, Barrier, Mutex};
        use std::thread;

        let sessions = Arc::new(Mutex::new(Vec::new()));
        let writers = 8;
        let start = Arc::new(Barrier::new(writers));
        let mut handles = Vec::new();
        for index in 0..writers {
            let sessions = Arc::clone(&sessions);
            let start = Arc::clone(&start);
            handles.push(thread::spawn(move || {
                start.wait();
                insert_locked(
                    &sessions,
                    Session {
                        id: "shared-id".into(),
                        name: format!("account-{index}"),
                        host: "desktop.example".into(),
                        port: 5900,
                        username: Some(format!("user-{index}")),
                        password: format!("secret-{index}"),
                        ssh_user: String::new(),
                    },
                )
            }));
        }
        for handle in handles {
            handle.join().expect("insert thread");
        }

        let stored = sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        assert_eq!(stored.len(), writers);
        let mut ids: Vec<&str> = stored.iter().map(|session| session.id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(
            ids.len(),
            writers,
            "duplicate IDs were stored or overwritten"
        );
        assert_eq!(
            stored
                .iter()
                .filter(|session| session.id == "shared-id")
                .count(),
            1
        );
        for index in 0..writers {
            let name = format!("account-{index}");
            let username = format!("user-{index}");
            let session = stored
                .iter()
                .find(|session| session.name == name)
                .unwrap_or_else(|| panic!("missing {name}"));
            assert_eq!(session.password, format!("secret-{index}"));
            assert_eq!(session.username.as_deref(), Some(username.as_str()));
        }

        let alice = stored[0].clone();
        let bob = stored[1].clone();
        assert_ne!(alice, bob);
        let removed_names = [alice.name.clone(), bob.name.clone()];
        let start = Arc::new(Barrier::new(3));
        let mut handles = Vec::new();
        for expected in [alice.clone(), alice.clone(), bob.clone()] {
            let sessions = Arc::clone(&sessions);
            let start = Arc::clone(&start);
            handles.push(thread::spawn(move || {
                start.wait();
                remove_matching_locked(&sessions, &expected)
            }));
        }
        let removed: Vec<bool> = handles
            .into_iter()
            .map(|handle| handle.join().expect("remove thread"))
            .collect();
        assert_eq!(removed.iter().filter(|removed| **removed).count(), 2);
        let stored = sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        assert_eq!(stored.len(), writers - 2);
        assert!(stored
            .iter()
            .all(|session| !removed_names.contains(&session.name)));
        for session in &stored {
            assert_eq!(
                stored.iter().filter(|other| other.id == session.id).count(),
                1
            );
        }
    }
}
