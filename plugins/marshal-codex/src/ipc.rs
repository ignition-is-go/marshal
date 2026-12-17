//! One local listener per Codex home. MCP uses its native newline stream.
//! Hooks use framed JSON and confirm delivery after flushing Codex stdout.
use crate::{activity, codex_hook, codex_setup, mcp, tools};
use anyhow::{Context, Result, ensure};
use marshal_entities::*;
use myko::client::MykoClient;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;

const LIMIT: usize = 16 << 20;
const DEADLINE: Duration = Duration::from_secs(10);

#[cfg(unix)]
mod local {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt},
    };
    use tokio::net::{UnixListener, UnixStream};
    pub struct Listener {
        socket: UnixListener,
        _lock: fs::File,
    }
    impl Listener {
        pub fn bind() -> Result<Self> {
            let dir = codex_setup::codex_home(None)?.join("marshal");
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)?;
            let meta = fs::symlink_metadata(&dir)?;
            // SAFETY: geteuid takes no pointers or arguments.
            ensure!(
                meta.is_dir()
                    && meta.uid() == unsafe { libc::geteuid() }
                    && meta.mode() & 0o022 == 0,
                "unsafe service directory {}",
                dir.display()
            );
            let lock = fs::File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(dir.join("service.lock"))?;
            lock.try_lock()
                .context("marshal-codex already running or service lock unavailable")?;
            let path = dir.join("service.sock");
            if let Ok(metadata) = fs::symlink_metadata(&path) {
                ensure!(
                    metadata.file_type().is_socket(),
                    "refusing to remove non-socket {}",
                    path.display()
                );
                fs::remove_file(&path)?;
            }
            let socket = UnixListener::bind(&path)?;
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
            Ok(Self {
                socket,
                _lock: lock,
            })
        }
        pub async fn accept(&mut self) -> Result<UnixStream> {
            Ok(self.socket.accept().await?.0)
        }
    }
    pub async fn connect() -> Result<UnixStream> {
        Ok(
            UnixStream::connect(codex_setup::codex_home(None)?.join("marshal/service.sock"))
                .await?,
        )
    }
}

#[cfg(windows)]
mod local {
    use super::*;
    use tokio::net::windows::named_pipe::*;
    fn name() -> Result<String> {
        use sha2::{Digest, Sha256};
        let home = codex_setup::codex_home(None)?.canonicalize()?;
        Ok(format!(
            r"\\.\pipe\marshal-codex-{:x}",
            Sha256::digest(home.as_os_str().as_encoded_bytes())
        ))
    }
    pub struct Listener(NamedPipeServer);
    impl Listener {
        pub fn bind() -> Result<Self> {
            Ok(Self(
                ServerOptions::new()
                    .reject_remote_clients(true)
                    .first_pipe_instance(true)
                    .create(name()?)?,
            ))
        }
        pub async fn accept(&mut self) -> Result<NamedPipeServer> {
            self.0.connect().await?;
            Ok(std::mem::replace(
                &mut self.0,
                ServerOptions::new()
                    .reject_remote_clients(true)
                    .create(name()?)?,
            ))
        }
    }
    pub async fn connect() -> Result<NamedPipeClient> {
        let pipe = name()?;
        loop {
            match ClientOptions::new().open(&pipe) {
                Err(e) if e.raw_os_error() == Some(231) => {
                    tokio::time::sleep(Duration::from_millis(20)).await
                }
                result => return Ok(result?),
            }
        }
    }
}

pub async fn listen(
    client: Arc<MykoClient>,
    base: String,
) -> Result<impl Future<Output = Result<()>>> {
    let mut listener = local::Listener::bind()?;
    let host = Arc::new(tools::ToolHost {
        pid: std::process::id(),
        cwd: String::new(),
        is_codex: true,
        harness: "codex",
        session: Arc::new(Mutex::new(serde_json::from_value(
            serde_json::json!({"id":"codex-service","pid":0,"cwd":"","connectedAt":1}),
        )?)),
        sessions_cell: client.watch_query::<GetAllSessions>(GetAllSessions {}),
        rooms_cell: client.watch_query::<GetAllRooms>(GetAllRooms {}),
        members_cell: client.watch_query::<GetAllRoomMembers>(GetAllRoomMembers {}),
        nicknames_cell: client.watch_query::<GetAllSessionNicknames>(GetAllSessionNicknames {}),
        wake_watchers_cell: client.watch_query::<GetAllWakeWatchers>(GetAllWakeWatchers {}),
        client,
    });
    Ok(async move {
        loop {
            let stream = listener.accept().await?;
            let host = host.clone();
            let base = base.clone();
            tokio::spawn(async move {
                if let Err(error) = handle(stream, host, base).await {
                    log::warn!("local connection failed: {error:#}");
                }
            });
        }
    })
}

async fn handle(
    mut io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    host: Arc<tools::ToolHost>,
    base: String,
) -> Result<()> {
    match timeout(DEADLINE, io.read_u8()).await?? {
        b'm' => {
            let config = mcp::ServerConfig {
                name: "marshal".into(),
                version: env!("CARGO_PKG_VERSION").into(),
                instructions: format!(
                    "Use the latest <marshal_session> id as asSession on writes and ?asSession= on caller-relative reads. Host thread metadata overrides explicit identity. {}",
                    COORDINATION_GUIDANCE
                ),
                tools: tools::tools_def(true),
                resources: tools::resources_def(true),
            };
            let (r, w) = tokio::io::split(io);
            mcp::serve(
                config,
                Arc::new(tools::CoordHandler { host }),
                Arc::new(activity::Activity::new()),
                |_| {},
                r,
                w,
            )
            .await?;
        }
        b'd' => io.write_u8(b'd').await?,
        b'h' => {
            timeout(DEADLINE, async {
                let (event, input): (String, serde_json::Value) =
                    serde_json::from_slice(&read_frame(&mut io).await?)?;
                ensure!(
                    matches!(
                        event.as_str(),
                        "session-start"
                            | "session-end"
                            | "prompt-submit"
                            | "pre-tool-use"
                            | "post-tool-use"
                    ),
                    "unknown event"
                );
                let url = base.clone();
                if let Some(batch) =
                    tokio::task::spawn_blocking(move || codex_hook::prepare(&url, &event, input))
                        .await?
                {
                    write_frame(&mut io, &serde_json::to_vec(&batch.output)?).await?;
                    ensure!(io.read_u8().await? == 1, "hook output unconfirmed");
                    if !batch.ids.is_empty() {
                        codex_hook::acknowledge_inbox(
                            base,
                            SessionId(batch.session.into()),
                            batch.ids,
                        )
                        .await?;
                    }
                    io.write_u8(1).await?;
                } else {
                    write_frame(&mut io, &[]).await?;
                }
                Ok::<_, anyhow::Error>(())
            })
            .await??
        }
        _ => anyhow::bail!("unknown adapter"),
    }
    Ok(())
}

async fn read_frame(io: &mut (impl AsyncRead + Unpin)) -> Result<Vec<u8>> {
    let len = io.read_u32().await? as usize;
    ensure!(len <= LIMIT, "oversized frame");
    let mut data = vec![0; len];
    io.read_exact(&mut data).await?;
    Ok(data)
}
async fn write_frame(io: &mut (impl AsyncWrite + Unpin), data: &[u8]) -> Result<()> {
    ensure!(data.len() <= LIMIT, "oversized frame");
    io.write_u32(data.len() as u32).await?;
    io.write_all(data).await?;
    Ok(())
}

pub async fn doctor() -> Result<()> {
    timeout(DEADLINE, async {
        let mut io = local::connect()
            .await
            .context("cannot reach marshal-codex serve")?;
        io.write_u8(b'd').await?;
        ensure!(io.read_u8().await? == b'd', "unexpected service reply");
        println!("marshal-codex service reachable");
        Ok(())
    })
    .await?
}

pub async fn mcp() -> Result<()> {
    let mut stream = timeout(DEADLINE, local::connect()).await??;
    stream.write_u8(b'm').await?;
    let (mut r, mut w) = tokio::io::split(stream);
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    tokio::select! {
        res=tokio::io::copy(&mut stdin,&mut w)=>{res?;}
        res=tokio::io::copy(&mut r,&mut stdout)=>{res?;}
    }
    stdout.flush().await?;
    Ok(())
}

pub async fn hook(event: &str) -> Result<()> {
    let mut data = Vec::new();
    tokio::io::stdin()
        .take(LIMIT as u64 + 1)
        .read_to_end(&mut data)
        .await?;
    ensure!(data.len() <= LIMIT, "oversized hook input");
    timeout(DEADLINE, async {
        let Ok(mut io) = local::connect().await else {
            return Ok(());
        };
        io.write_u8(b'h').await?;
        let input: serde_json::Value = serde_json::from_slice(&data)?;
        write_frame(&mut io, &serde_json::to_vec(&(event, input))?).await?;
        let output = read_frame(&mut io).await?;
        if !output.is_empty() {
            let mut stdout = tokio::io::stdout();
            stdout.write_all(&output).await?;
            stdout.write_all(b"\n").await?;
            stdout.flush().await?;
            io.write_u8(1).await?;
            ensure!(io.read_u8().await? == 1, "hook acknowledgement failed");
        }
        Ok(())
    })
    .await?
}
