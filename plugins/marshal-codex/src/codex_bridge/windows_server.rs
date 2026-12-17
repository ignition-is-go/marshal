use super::{authenticated_request, codex_child, ephemeral_loopback_endpoint, loopback_address};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use tokio_tungstenite::{connect_async, tungstenite::Error};
use uuid::Uuid;
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_SHARING_VIOLATION, HANDLE},
    System::{
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        },
        Threading::{CREATE_BREAKAWAY_FROM_JOB, DETACHED_PROCESS, GetCurrentProcess},
    },
};

const START_TIMEOUT: Duration = Duration::from_secs(10);
const READY_TIMEOUT: Duration = Duration::from_secs(12);
const CONTROL_POLL: Duration = Duration::from_millis(100);
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);
const OWNER_LOCK: &str = "owner.lock";
const STARTUP_LOCK: &str = "startup.lock";

#[derive(Deserialize, Serialize)]
pub(super) struct Connection {
    pub(super) endpoint: String,
    token: String,
    generation: Uuid,
    server_pid: u32,
}

struct SharedServer {
    home: PathBuf,
    directory: PathBuf,
}

impl SharedServer {
    fn locate(home: PathBuf) -> Result<Self> {
        let canonical_home = home.canonicalize().context("resolving CODEX_HOME")?;
        let app_data = std::env::var_os("LOCALAPPDATA")
            .filter(|value| !value.is_empty())
            .context("LOCALAPPDATA is required to manage the shared Codex server")?;
        let path_bytes: Vec<u8> = canonical_home
            .as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes)
            .collect();
        let identity = digest(&path_bytes);
        let directory = PathBuf::from(app_data)
            .join("marshal")
            .join("codex-servers")
            .join(identity);
        Ok(Self {
            home: canonical_home,
            directory,
        })
    }

    fn connection_path(&self) -> PathBuf {
        self.directory.join("connection.json")
    }

    fn connection(&self) -> Result<Option<Connection>> {
        let encoded = match fs::read(self.connection_path()) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("reading the Windows Codex connection"),
        };
        let connection: Connection =
            serde_json::from_slice(&encoded).context("decoding the Windows Codex connection")?;
        loopback_address(&connection.endpoint)?;
        Ok(Some(connection))
    }

    fn stop_path(&self, generation: Uuid) -> PathBuf {
        self.directory.join(format!("stop-{generation}"))
    }

    fn try_lock(&self, name: &str) -> Result<Option<File>> {
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .share_mode(0)
            .open(self.directory.join(name));
        match lock {
            Ok(lock) => Ok(Some(lock)),
            Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => Ok(None),
            Err(error) => {
                Err(error).with_context(|| format!("opening Windows Codex server {name}"))
            }
        }
    }

    fn lock_startup(&self) -> Result<File> {
        let deadline = Instant::now() + READY_TIMEOUT;
        loop {
            if let Some(lock) = self.try_lock(STARTUP_LOCK)? {
                return Ok(lock);
            }
            ensure!(
                Instant::now() < deadline,
                "timed out coordinating Windows Codex server startup"
            );
            thread::sleep(CONTROL_POLL);
        }
    }

    fn start(&self, codex: &str) -> Result<(Connection, PathBuf)> {
        fs::create_dir_all(&self.directory)
            .context("creating the Windows Codex runtime directory")?;
        let runtime = runtime()?;
        let _startup = self.lock_startup()?;
        let mut supervisor = if let Some(owner) = self.try_lock(OWNER_LOCK)? {
            remove_if_present(&self.connection_path())?;
            remove_if_present(&self.directory.join("startup-error"))?;
            let executable = self.stage_supervisor()?;
            drop(owner);
            Some(self.spawn_supervisor(&executable, codex)?)
        } else {
            None
        };
        let deadline = Instant::now() + READY_TIMEOUT;
        loop {
            if let Some(connection) = self.connection()?
                && runtime.block_on(probe(&connection.endpoint, Some(&connection.token)))?
            {
                return Ok((connection, self.connection_path()));
            }
            if let Some(status) = supervisor
                .as_mut()
                .map(Child::try_wait)
                .transpose()?
                .flatten()
            {
                let error = fs::read_to_string(self.directory.join("startup-error")).ok();
                anyhow::bail!(
                    "Windows Codex server failed to start ({status}): {}",
                    error
                        .as_deref()
                        .unwrap_or("supervisor exited before publishing readiness")
                );
            }
            ensure!(
                Instant::now() < deadline,
                "timed out starting the shared Windows Codex server"
            );
            thread::sleep(CONTROL_POLL);
        }
    }

    fn stage_supervisor(&self) -> Result<PathBuf> {
        let source = std::env::current_exe().context("locating the Marshal executable")?;
        let runtime_image = self.directory.join("supervisor.exe");
        let deadline = Instant::now() + PROBE_TIMEOUT;
        loop {
            match fs::copy(&source, &runtime_image) {
                Ok(_) => return Ok(runtime_image),
                // A prior supervisor can still be exiting after it releases its file lock.
                Err(error)
                    if matches!(error.raw_os_error(), Some(5 | 32))
                        && Instant::now() < deadline =>
                {
                    thread::sleep(CONTROL_POLL);
                }
                Err(error) => return Err(error).context("staging the Windows Codex supervisor"),
            }
        }
    }

    fn spawn_supervisor(&self, executable: &Path, codex: &str) -> Result<Child> {
        Command::new(executable)
            .args(["codex-server", "supervise", codex])
            .env("CODEX_HOME", &self.home)
            .creation_flags(DETACHED_PROCESS | CREATE_BREAKAWAY_FROM_JOB)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("starting the detached Windows Codex supervisor")
    }

    fn supervise(&self, codex: &str) -> Result<()> {
        let Some(_lock) = self.try_lock(OWNER_LOCK)? else {
            return Ok(());
        };
        let result = self.run_owned_server(codex);
        if let Err(error) = &result {
            fs::write(self.directory.join("startup-error"), format!("{error:#}"))?;
        }
        result
    }

    fn run_owned_server(&self, codex: &str) -> Result<()> {
        remove_if_present(&self.connection_path())?;
        // This Job contains the supervisor before it spawns Codex, so a crash cannot orphan Codex.
        ServerJob::attach_current()?;
        let runtime = runtime()?;
        let generation = Uuid::new_v4();
        let endpoint = ephemeral_loopback_endpoint()?;
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let mut child = codex_child(codex)
            .args([
                "app-server",
                "--listen",
                &endpoint,
                "--ws-auth",
                "capability-token",
                "--ws-token-sha256",
                &digest(token.as_bytes()),
            ])
            .env("CODEX_HOME", &self.home)
            .current_dir(&self.home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("starting the Windows Codex app-server")?;
        let record = Connection {
            endpoint,
            token,
            generation,
            server_pid: child.id(),
        };
        let stop = self.stop_path(generation);
        let temporary = self.directory.join(format!("{generation}.connection"));
        let result = (|| {
            let deadline = Instant::now() + START_TIMEOUT;
            loop {
                if let Some(status) = child.try_wait()? {
                    anyhow::bail!(
                        "Codex app-server exited before authentication was ready: {status}"
                    );
                }
                if runtime.block_on(probe(&record.endpoint, Some(&record.token)))? {
                    ensure!(
                        runtime.block_on(denies_anonymous(&record.endpoint)),
                        "Codex app-server did not explicitly reject unauthenticated connections"
                    );
                    break;
                }
                ensure!(
                    Instant::now() < deadline,
                    "timed out waiting for the Codex app-server"
                );
                thread::sleep(CONTROL_POLL);
            }
            fs::write(&temporary, serde_json::to_vec(&record)?)?;
            fs::rename(&temporary, self.connection_path())
                .context("publishing the Windows Codex connection")?;
            while child.try_wait()?.is_none() && !stop.try_exists()? {
                thread::sleep(CONTROL_POLL);
            }
            Ok(())
        })();
        if child.try_wait()?.is_none() {
            child
                .kill()
                .context("stopping the owned Windows Codex app-server")?;
            child
                .wait()
                .context("waiting for the owned Windows Codex app-server")?;
        }
        remove_if_present(&self.connection_path())?;
        remove_if_present(&temporary)?;
        remove_if_present(&stop)?;
        result
    }

    fn stop(&self) -> Result<()> {
        if !self.directory.try_exists()? {
            return Ok(());
        }
        let _startup = self.lock_startup()?;
        let deadline = Instant::now() + READY_TIMEOUT;
        let record = loop {
            if let Some(_lock) = self.try_lock(OWNER_LOCK)? {
                return remove_if_present(&self.connection_path());
            }
            if let Some(record) = self.connection()? {
                break record;
            }
            ensure!(
                Instant::now() < deadline,
                "the Windows Codex server is still starting and has no shutdown identity"
            );
            thread::sleep(CONTROL_POLL);
        };
        let stop = self.stop_path(record.generation);
        fs::write(&stop, []).context("requesting shutdown of the owned Windows Codex server")?;
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            let connection = self.connection()?;
            let replaced =
                connection.is_some_and(|current| current.generation != record.generation);
            if replaced || self.try_lock(OWNER_LOCK)?.is_some() {
                return remove_if_present(&stop);
            }
            ensure!(
                Instant::now() < deadline,
                "waiting for the Windows Codex server to stop"
            );
            thread::sleep(CONTROL_POLL);
        }
    }
}

pub(super) fn owned_reload_request(home: &Path) -> Result<Option<super::Request>> {
    let server = SharedServer::locate(home.to_path_buf())?;
    server
        .connection()?
        .map(|connection| authenticated_request(&connection.endpoint, Some(&connection.token)))
        .transpose()
}

pub(super) fn connect_or_start(codex: &str) -> Result<(Connection, PathBuf)> {
    let home = crate::codex_setup::codex_home(None)?;
    fs::create_dir_all(&home).context("creating CODEX_HOME")?;
    SharedServer::locate(home)?.start(codex)
}

pub(super) fn command(args: &[String]) -> Result<()> {
    match args {
        [action] if action == "status" => {
            let server = SharedServer::locate(crate::codex_setup::codex_home(None)?)?;
            let active = match server.connection()? {
                Some(record)
                    if runtime()?.block_on(probe(&record.endpoint, Some(&record.token)))? =>
                {
                    serde_json::json!({
                        "endpoint": record.endpoint,
                        "pid": record.server_pid,
                        "connectionFile": server.connection_path().to_string_lossy(),
                    })
                }
                _ => serde_json::Value::Null,
            };
            println!("{active}");
            Ok(())
        }
        [action] if action == "stop" => {
            SharedServer::locate(crate::codex_setup::codex_home(None)?)?.stop()
        }
        [action] if matches!(action.as_str(), "--help" | "-h") => {
            println!("usage: marshal-codex codex-server <status|stop>");
            Ok(())
        }
        [action, codex] if action == "supervise" => {
            SharedServer::locate(crate::codex_setup::codex_home(None)?)?.supervise(codex)
        }
        _ => anyhow::bail!("usage: marshal-codex codex-server <status|stop>"),
    }
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("removing {}", path.display())),
    }
}

fn digest(value: &[u8]) -> String {
    format!("{:x}", Sha256::digest(value))
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("building Windows Codex startup runtime")
}

async fn probe(endpoint: &str, token: Option<&str>) -> Result<bool> {
    let request = authenticated_request(endpoint, token)?;
    Ok(tokio::time::timeout(PROBE_TIMEOUT, connect_async(request))
        .await
        .is_ok_and(|result| result.is_ok()))
}

async fn denies_anonymous(endpoint: &str) -> bool {
    matches!(
        tokio::time::timeout(PROBE_TIMEOUT, connect_async(endpoint)).await,
        Ok(Err(Error::Http(response)))
            if matches!(response.status().as_u16(), 401 | 403)
    )
}

struct ServerJob(HANDLE);

impl ServerJob {
    fn attach_current() -> Result<()> {
        // SAFETY: null arguments create an unnamed Job with default security.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error())
                .context("creating the Codex supervisor Job");
        }
        let job = Self(handle);
        // SAFETY: the Windows C structure permits zero for every field.
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the information class, buffer layout and length match the API.
        if unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&limits).cast(),
                std::mem::size_of_val(&limits) as u32,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error())
                .context("configuring the Codex supervisor Job");
        }
        // SAFETY: the Job handle is live, and GetCurrentProcess yields a valid process handle.
        if unsafe { AssignProcessToJobObject(job.0, GetCurrentProcess()) } == 0 {
            return Err(std::io::Error::last_os_error())
                .context("attaching the Codex supervisor Job");
        }
        // The OS closes this non-inheritable handle when the supervisor exits.
        // Closing it earlier would terminate the supervisor before reporting its result.
        std::mem::forget(job);
        Ok(())
    }
}

impl Drop for ServerJob {
    fn drop(&mut self) {
        // SAFETY: this wrapper owns the Job handle.
        unsafe { CloseHandle(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_waits_for_the_starting_owners_generation() {
        let directory = tempfile::tempdir().unwrap();
        let server = SharedServer {
            home: directory.path().to_path_buf(),
            directory: directory.path().to_path_buf(),
        };
        let owner = server.try_lock(OWNER_LOCK).unwrap().unwrap();
        let generation = Uuid::new_v4();
        thread::scope(|scope| {
            let stop = scope.spawn(|| server.stop());
            wait_until(|| server.try_lock(STARTUP_LOCK).unwrap().is_none());
            assert!(!stop.is_finished());

            let record = Connection {
                endpoint: "ws://127.0.0.1:1".into(),
                token: "test-capability".into(),
                generation,
                server_pid: 0,
            };
            fs::write(
                server.connection_path(),
                serde_json::to_vec(&record).unwrap(),
            )
            .unwrap();
            let signal = server.stop_path(generation);
            wait_until(|| signal.exists());
            assert!(!stop.is_finished());
            remove_if_present(&server.connection_path()).unwrap();
            drop(owner);
            stop.join().unwrap().unwrap();
            assert!(!signal.exists());
        });
    }

    fn wait_until(mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !ready() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
    }
}
