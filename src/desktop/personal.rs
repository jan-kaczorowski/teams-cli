//! A personal Teams session belongs to one caller and ends when its stdin closes.
pub mod chat_port;
mod pipe;
use crate::{
    config::{BackendKind, DesktopAccount, DesktopClientKind, Profile},
    error::AppError,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, BufRead, Read, Write},
    os::unix::fs::OpenOptionsExt,
};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Chats,
    Open {
        chat: String,
    },
    History {
        chat: String,
    },
    Send {
        chat: String,
        body: String,
        reply_to: Option<String>,
    },
    Close,
}

/// A private input pipe closes even if the editor kills its direct CLI child.
pub fn guard_sign_in() -> Result<(), AppError> {
    use std::{
        os::unix::process::CommandExt,
        process::{Command, Stdio},
    };
    let mut worker = Command::new(std::env::current_exe()?)
        .args(std::env::args_os().skip(1))
        .arg("--sign-in-worker")
        .process_group(0)
        .stdin(Stdio::piped())
        .spawn()?;
    let mut input = worker.stdin.take().expect("piped sign-in input");
    std::thread::spawn(move || {
        let _ = io::copy(&mut io::stdin().lock(), &mut input);
    });
    let status = worker.wait()?;
    if !status.success() {
        // The worker already wrote the command's structured diagnostic to stderr.
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

struct ChatSession {
    browser: pipe::Session,
    _lock: fs::File,
    name: String,
    profile: Profile,
    visible: bool,
    selected: Option<String>,
}

async fn start(
    (name, profile): (String, Profile),
    visible: bool,
    account: DesktopAccount,
) -> Result<ChatSession, AppError> {
    if profile.backend != BackendKind::Desktop
        || !profile.desktop_client.scoped()
        || profile.desktop_account != account
    {
        return Err(AppError::InvalidInput(format!(
            "Select a dedicated browser profile configured for {}.",
            account.as_str()
        )));
    }
    let current = crate::config::load(Some(&name))?.1;
    if !same_connection(&current, &profile) {
        return Err(AppError::InvalidInput(
            "The selected Teams connection changed.".into(),
        ));
    }
    let exe = super::browser_install::editor_browser().await?;
    use sha2::{Digest, Sha256};
    let mut identity = Sha256::new();
    identity.update(crate::config::path().as_os_str().as_encoded_bytes());
    identity.update([0]);
    identity.update(name.as_bytes());
    let port_directory = super::browser::directory(profile.desktop_port)?;
    let base = port_directory
        .parent()
        .ok_or_else(|| AppError::InvalidInput("Invalid browser root.".into()))?;
    super::browser::prepare_directory(base)?;
    super::browser::prepare_directory(&port_directory)?;
    let personal_directory = port_directory.join(match account {
        DesktopAccount::WorkSchool => "work-web",
        DesktopAccount::Personal => "personal-web",
        DesktopAccount::Auto => {
            return Err(AppError::InvalidInput(
                "Choose a Teams account type.".into(),
            ));
        }
    });
    super::browser::prepare_directory(&personal_directory)?;
    let directory = personal_directory.join(format!("{:x}", identity.finalize()));
    super::browser::prepare_directory(&directory)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join(".teams-session.lock"))?;
    lock.try_lock().map_err(|_| {
        AppError::Desktop(
            "This Teams browser is already open in another window. Disconnect it there first."
                .into(),
        )
    })?;
    let browser = pipe::Session::launch(
        &exe,
        &directory,
        visible,
        account == DesktopAccount::WorkSchool,
    )?;
    Ok(ChatSession {
        browser,
        _lock: lock,
        name,
        profile,
        visible,
        selected: None,
    })
}

fn same_connection(current: &Profile, expected: &Profile) -> bool {
    current.desktop_client == expected.desktop_client
        && current.desktop_account == expected.desktop_account
        && current.desktop_port == expected.desktop_port
        && current.backend == expected.backend
}

impl ChatSession {
    fn perform(&mut self, request: Request) -> Result<Value, AppError> {
        let Ok((_, current)) = crate::config::load(Some(&self.name)) else {
            return Ok(json!({"error":"profile_changed"}));
        };
        if !same_connection(&current, &self.profile) {
            return Ok(json!({"error":"profile_changed"}));
        }
        let reply = match request {
            Request::Close => return Err(AppError::InvalidInput("Session is closed.".into())),
            Request::Chats => self.browser.view(&json!({"op":"chats"}))?,
            Request::Open { chat } => {
                self.selected = None;
                let result = self.browser.view(&json!({"op":"open","chat":chat}))?;
                if result["opened"] == true {
                    self.selected = Some(chat);
                }
                result
            }
            Request::History { chat } if self.selected.as_ref() == Some(&chat) => {
                self.browser.view(&json!({"op":"history","chat":chat}))?
            }
            Request::Send {
                chat,
                body,
                reply_to,
            } if self.selected.as_ref() == Some(&chat) => {
                if reply_to.is_some() {
                    json!({"error":"unsupported"})
                } else if self.visible
                    || current.require_writable().is_err()
                    || self.profile.require_writable().is_err()
                {
                    json!({"error":"read_only"})
                } else if !super::valid_body(&body) {
                    json!({"error":"invalid_input"})
                } else {
                    self.browser
                        .view(&json!({"op":"send","chat":chat,"body":body})).map_err(|_| AppError::Unconfirmed("The browser connection closed during send. Check the conversation before retrying.".into()))?
                }
            }
            Request::History { .. } | Request::Send { .. } => {
                json!({"error":"chat_not_selected"})
            }
        };
        Ok(reply)
    }
}

pub async fn serve(
    selected: (String, Profile),
    visible: bool,
    account: DesktopAccount,
    on_demand: bool,
) -> Result<(), AppError> {
    let expected = if on_demand {
        DesktopClientKind::OnDemand
    } else {
        DesktopClientKind::Dedicated
    };
    if selected.1.desktop_client != expected {
        return Err(AppError::InvalidInput(
            "The profile connection mode changed. Select it again.".into(),
        ));
    }
    let mut session = start(selected, visible, account).await?;
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let mut out = io::stdout().lock();
    writeln!(out, "{}", json!({"protocol":1}))?;
    out.flush()?;
    loop {
        let mut line = Vec::new();
        const LINE_LIMIT: usize = 6 * super::MAX_BODY + 4096;
        let count = input
            .by_ref()
            .take((LINE_LIMIT + 1) as u64)
            .read_until(b'\n', &mut line)?;
        if count == 0 {
            return Ok(());
        }
        if count > LINE_LIMIT || line.last() != Some(&b'\n') {
            return Err(AppError::InvalidInput(
                "Invalid personal chat request.".into(),
            ));
        }
        let request = serde_json::from_slice::<Request>(&line);
        let terminal = on_demand && !matches!(request, Ok(Request::Open { .. }));
        let reply = match request {
            Ok(Request::Close) => return Ok(()),
            Ok(request) => session.perform(request)?,
            Err(_) => json!({"error":"unsupported"}),
        };
        let profile_changed = reply["error"] == "profile_changed";
        write_reply(&mut out, reply)?;
        if terminal || profile_changed {
            return Ok(());
        }
    }
}

fn write_reply(out: &mut impl Write, reply: Value) -> Result<(), AppError> {
    serde_json::to_writer(&mut *out, &reply).map_err(io::Error::other)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

pub fn dedicated_profile(profile: &Profile) -> bool {
    profile.backend == BackendKind::Desktop
        && profile.desktop_client.scoped()
        && profile.desktop_account != DesktopAccount::Auto
}

fn checked(reply: Value) -> Result<Value, AppError> {
    match reply.get("error").and_then(Value::as_str) {
        None => Ok(reply),
        Some("sign_in") => Err(AppError::Auth(
            "Sign in to this browser profile in Teams Companion first.".into(),
        )),
        Some("unconfirmed") => Err(AppError::Unconfirmed(
            "Delivery could not be confirmed. Check the selected Teams chat before retrying."
                .into(),
        )),
        Some("read_only") => Err(AppError::ReadOnly(
            "Sending is disabled for this profile.".into(),
        )),
        Some("invalid_input") => Err(AppError::InvalidInput("Invalid plain-text message.".into())),
        Some("unsupported") => Err(AppError::Unsupported(
            "Quoted replies are unavailable on this rendered-row browser profile.".into(),
        )),
        Some(reason) => Err(AppError::Desktop(format!(
            "Teams could not complete the request ({reason})."
        ))),
    }
}

impl ChatSession {
    fn open(&mut self, chat: &str) -> Result<(), AppError> {
        let reply = checked(self.perform(Request::Open {
            chat: chat.to_owned(),
        })?)?;
        if reply["opened"] != true {
            return Err(AppError::Desktop(
                "The selected Teams chat did not open.".into(),
            ));
        }
        Ok(())
    }
}

pub async fn read_page(
    selected: (String, Profile),
    chat: Option<&str>,
    limit: u16,
    cursor: Option<&str>,
) -> Result<crate::graph::Page, AppError> {
    if cursor.is_some() {
        return Err(AppError::Unsupported(
            "This browser returns the rows currently shown in Teams and cannot continue a cursor."
                .into(),
        ));
    }
    if let Some(chat) = chat {
        super::check_chat(chat)?;
    }
    let account = selected.1.desktop_account;
    let mut session = start(selected, false, account).await?;
    let request = match chat {
        Some(chat) => {
            session.open(chat)?;
            Request::History {
                chat: chat.to_owned(),
            }
        }
        None => Request::Chats,
    };
    let mut reply = checked(session.perform(request)?)?;
    let Some(items) = reply["items"].as_array_mut() else {
        return Err(AppError::Desktop(
            "Teams did not return a conversation list.".into(),
        ));
    };
    let mut items = std::mem::take(items);
    if chat.is_some() {
        items.reverse();
    }
    let truncated = reply["partial"] == true || items.len() > usize::from(limit);
    items.truncate(usize::from(limit));
    Ok(crate::graph::Page {
        items,
        next_cursor: None,
        next_offset: None,
        truncated,
        source: Some("rendered_ui"),
        partial: None,
        viewer: None,
    })
}

pub async fn send(selected: (String, Profile), chat: &str, body: &str) -> Result<Value, AppError> {
    super::check_chat(chat)?;
    selected.1.require_writable()?;
    if !super::valid_body(body) {
        return Err(AppError::InvalidInput("Invalid plain-text message.".into()));
    }
    let account = selected.1.desktop_account;
    let mut session = start(selected, false, account).await?;
    session.open(chat)?;
    let reply = session.perform(Request::Send {
        chat: chat.into(),
        body: body.into(),
        reply_to: None,
    })?;
    let reply = checked(reply)?;
    if reply["chatId"].as_str() != Some(chat)
        || reply["delivery_state"] != "submitted"
        || reply["id"].as_str().is_none_or(str::is_empty)
    {
        return Err(AppError::Unconfirmed("Teams returned no receipt for the selected chat. Check the conversation before retrying.".into()));
    }
    Ok(reply)
}
