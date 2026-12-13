//! One explicit operation per TLS connection, restricted to a single on-demand profile.
use super::{dedicated_profile, read_page, same_connection, send};
use crate::{
    config::{self, DesktopClientKind, Profile},
    error::AppError,
    graph::Page,
};
use rustls::{
    ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection, StreamOwned,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, Shutdown, SocketAddr, TcpStream},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use subtle::ConstantTimeEq;

const DEADLINE: Duration = Duration::from_secs(120);
const REQUEST_LIMIT: usize = super::super::MAX_BODY * 6 + 4096;
const RESPONSE_LIMIT: usize = 4 * 1024 * 1024;
type Selected = (String, Profile);

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Chats {
        limit: u16,
    },
    History {
        chat: String,
        limit: u16,
    },
    Send {
        chat: String,
        body: String,
        reply_to: Option<String>,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Credentials {
    certificate: Vec<u8>,
    token: [u8; 32],
}
fn failed() -> AppError {
    AppError::Desktop("Could not authenticate the local chat port. Start desktop chat-port for this on-demand profile.".into())
}

pub fn require_profile(selected: &Selected) -> Result<(), AppError> {
    if !dedicated_profile(&selected.1) || selected.1.desktop_client != DesktopClientKind::OnDemand {
        return Err(AppError::InvalidInput(
            "The local chat port requires an on-demand browser profile.".into(),
        ));
    }
    Ok(())
}

fn address(profile: &Profile) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, profile.desktop_port))
}

fn credential_path(selected: &Selected) -> Result<PathBuf, AppError> {
    use sha2::{Digest, Sha256};
    let root = super::super::browser::directory(selected.1.desktop_port)?;
    let mut identity = Sha256::new();
    identity.update(config::path().as_os_str().as_encoded_bytes());
    identity.update([0]);
    identity.update(selected.0.as_bytes());
    identity.update([0]);
    identity.update(selected.1.desktop_account.as_str().as_bytes());
    Ok(root.join(format!("chat-port-{:x}.json", identity.finalize())))
}

fn read_credentials(path: &Path) -> Result<Credentials, AppError> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| failed())?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.mode() & 0o077 != 0
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.len() > 16384
    {
        return Err(failed());
    }
    serde_json::from_reader(file.take(16385)).map_err(|_| failed())
}

fn frame(reader: &mut impl BufRead, limit: usize) -> io::Result<Value> {
    let mut data = Vec::new();
    reader.take(limit as u64 + 1).read_until(b'\n', &mut data)?;
    if data.len() > limit || data.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid local chat frame.",
        ));
    }
    serde_json::from_slice(&data).map_err(io::Error::other)
}

fn client(selected: &Selected, operation: Operation) -> Result<Value, AppError> {
    require_profile(selected)?;
    let credentials = read_credentials(&credential_path(selected)?)?;
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(credentials.certificate))
        .map_err(|_| failed())?;
    let config =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|_| failed())?
            .with_root_certificates(roots)
            .with_no_client_auth();
    let connection = ClientConnection::new(
        Arc::new(config),
        ServerName::IpAddress(Ipv4Addr::LOCALHOST.into()),
    )
    .map_err(|_| failed())?;
    let socket = TcpStream::connect_timeout(&address(&selected.1), Duration::from_secs(3))
        .map_err(|_| failed())?;
    socket.set_read_timeout(Some(DEADLINE))?;
    socket.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut stream = StreamOwned::new(connection, socket);
    stream.write_all(&credentials.token).map_err(|_| failed())?;
    stream.flush().map_err(|_| failed())?;
    let mut ready = [0; 1];
    stream.read_exact(&mut ready).map_err(|_| failed())?;
    if ready != [1] {
        return Err(failed());
    }
    let sending = matches!(operation, Operation::Send { .. });
    let read_reply = || -> Result<Value, AppError> {
        super::write_reply(
            &mut stream,
            serde_json::to_value(operation).map_err(|_| failed())?,
        )?;
        Ok(frame(&mut BufReader::new(stream), RESPONSE_LIMIT)?)
    };
    let response = read_reply().map_err(|error| if sending {
        AppError::Unconfirmed("The local chat connection ended during send. Check the conversation before retrying.".into())
    } else {error})?;
    if let Some(result) = response.get("result") {
        return Ok(result.clone());
    }
    match response["error"].as_str() {
        Some("read_only") => Err(AppError::ReadOnly(
            "Replies are off for this profile or chat port.".into(),
        )),
        Some("unconfirmed") => Err(AppError::Unconfirmed(
            "Check the selected conversation before retrying.".into(),
        )),
        Some("auth") => Err(AppError::Auth(
            "Sign in to the dedicated browser for this profile.".into(),
        )),
        Some("invalid_input") => Err(AppError::InvalidInput(
            "The local chat request or profile changed.".into(),
        )),
        Some("busy") => Err(AppError::Desktop("This Teams browser is already open in another window. Wait for the current request to finish.".into())),
        _ if sending => Err(AppError::Unconfirmed("Check the selected conversation before retrying.".into())),
        _ => Err(AppError::Desktop("The local chat operation failed.".into())),
    }
}

pub fn page(
    selected: &Selected,
    chat: Option<&str>,
    limit: u16,
    cursor: Option<&str>,
) -> Result<Page, AppError> {
    if cursor.is_some() {
        return Err(AppError::Unsupported(
            "On-demand chats do not support cursors.".into(),
        ));
    }
    let result = client(
        selected,
        match chat {
            Some(chat) => Operation::History {
                chat: chat.into(),
                limit,
            },
            None => Operation::Chats { limit },
        },
    )?;
    let items = result["items"].as_array().ok_or_else(failed)?.clone();
    let truncated = result["truncated"].as_bool().ok_or_else(failed)?;
    Ok(Page {
        items,
        truncated,
        next_cursor: None,
        next_offset: None,
        source: Some("rendered_ui"),
        partial: None,
        viewer: None,
    })
}

pub fn reply(selected: &Selected, chat: &str, body: &str) -> Result<Value, AppError> {
    selected.1.require_writable()?;
    client(
        selected,
        Operation::Send {
            chat: chat.into(),
            body: body.into(),
            reply_to: None,
        },
    )
}

async fn execute(
    selected: &Selected,
    operation: Operation,
    allow_replies: bool,
) -> Result<Value, AppError> {
    let current = config::load(Some(&selected.0))?.1;
    if !same_connection(&current, &selected.1) {
        return Err(AppError::InvalidInput(
            "The selected profile changed.".into(),
        ));
    }
    let (chat, limit) = match operation {
        Operation::Send {
            chat,
            body,
            reply_to,
        } => {
            if reply_to.is_some() {
                return Err(AppError::Unsupported(
                    "Quoted replies are unavailable through the dedicated-browser chat port."
                        .into(),
                ));
            }
            if !allow_replies {
                return Err(AppError::ReadOnly(
                    "Replies are off for this chat port.".into(),
                ));
            }
            current.require_writable()?;
            return send(selected.clone(), &chat, &body).await;
        }
        Operation::Chats { limit } => (None, limit),
        Operation::History { chat, limit } => (Some(chat), limit),
    };
    if !(1..=50).contains(&limit) {
        return Err(AppError::InvalidInput("Limit must be 1 through 50.".into()));
    }
    let page = read_page(selected.clone(), chat.as_deref(), limit, None).await?;
    Ok(json!({"items":page.items,"truncated":page.truncated}))
}

fn handle(
    socket: TcpStream,
    tls: Arc<ServerConfig>,
    token: [u8; 32],
    selected: &Selected,
    allow_replies: bool,
    authenticated: tokio::sync::oneshot::Sender<()>,
    operation_slot: &tokio::sync::Semaphore,
) -> Result<(), AppError> {
    socket.set_read_timeout(Some(Duration::from_secs(4)))?;
    socket.set_write_timeout(Some(Duration::from_secs(4)))?;
    let mut stream = BufReader::new(StreamOwned::new(
        ServerConnection::new(tls).map_err(|_| failed())?,
        socket,
    ));
    let mut presented = [0; 32];
    stream.read_exact(&mut presented)?;
    if !bool::from(token.ct_eq(&presented)) {
        return Err(failed());
    }
    stream.get_mut().write_all(&[1])?;
    stream.get_mut().flush()?;
    let request =
        serde_json::from_value(frame(&mut stream, REQUEST_LIMIT)?).map_err(|_| failed())?;
    authenticated.send(()).map_err(|_| failed())?;
    let Ok(_permit) = operation_slot.try_acquire() else {
        return super::write_reply(stream.get_mut(), json!({"error":"busy"}));
    };
    let response = tokio::runtime::Handle::current().block_on(async {
        match tokio::time::timeout(DEADLINE, execute(selected, request, allow_replies)).await {
            Ok(Ok(result)) => json!({"result":result}),
            Ok(Err(error)) => json!({"error":error.contract().kind}),
            Err(_) => json!({"error":"unconfirmed"}),
        }
    });
    super::write_reply(stream.get_mut(), response)
}

pub async fn serve(selected: Selected, allow_replies: bool) -> Result<(), AppError> {
    require_profile(&selected)?;
    if allow_replies {
        selected.1.require_writable()?;
    }
    let listener = tokio::net::TcpListener::bind(address(&selected.1)).await?;
    let path = credential_path(&selected)?;
    let dir = path.parent().ok_or_else(failed)?;
    super::super::browser::prepare_directory(dir.parent().ok_or_else(failed)?)?;
    super::super::browser::prepare_directory(dir)?;
    let certificate =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).map_err(|_| failed())?;
    let tls =
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|_| failed())?
            .with_no_client_auth()
            .with_single_cert(
                vec![certificate.cert.der().clone()],
                PrivatePkcs8KeyDer::from(certificate.signing_key.serialize_der()).into(),
            )
            .map_err(|_| failed())?;
    let tls = Arc::new(tls);
    let credentials = Credentials {
        certificate: certificate.cert.der().to_vec(),
        token: rand::random(),
    };
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut file, &credentials).map_err(io::Error::other)?;
    file.flush()?;
    file.persist(&path).map_err(|e| e.error)?;
    struct Registration(PathBuf);
    impl Drop for Registration {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    let _registration = Registration(path);
    super::write_reply(
        &mut io::stdout(),
        json!({"listening":true,"port":selected.1.desktop_port,"transport":"tls_loopback","allow_replies":allow_replies}),
    )?;
    let slots = Arc::new(tokio::sync::Semaphore::new(16));
    let operation_slot = Arc::new(tokio::sync::Semaphore::new(1));
    let mut input = tokio::io::stdin();
    let mut byte = [0];
    loop {
        use tokio::io::AsyncReadExt;
        tokio::select! {
            read=input.read(&mut byte)=>if read?==0 {return Ok(());},
            accepted=listener.accept()=>{
                let Ok((socket, _)) = accepted else {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
                let Ok(socket) = socket.into_std() else { continue };
                if socket.set_nonblocking(false).is_err() { continue }
                let Ok(watchdog) = socket.try_clone() else { continue };
                let tls = tls.clone();
                let selected = selected.clone();
                let token = credentials.token;
                let operation_slot = operation_slot.clone();
                let (authenticated, ready) = tokio::sync::oneshot::channel();
                tokio::spawn(async move {
                    let task = tokio::task::spawn_blocking(move || {
                        let _slot = slot;
                        handle(socket, tls, token, &selected, allow_replies, authenticated, &operation_slot)
                    });
                    if tokio::time::timeout(Duration::from_secs(4), ready).await.is_err()
                        || tokio::time::timeout(DEADLINE, task).await.is_err() {
                        let _ = watchdog.shutdown(Shutdown::Both);
                    }
                });
            }
        }
    }
}
