//! Shared operations for CLI, TUI and other frontends. Desktop data access is limited to chats.
use crate::{
    auth,
    config::{self, BackendKind},
    desktop::{self, DesktopClient},
    error::AppError,
    graph::{GraphClient, Page},
};
use serde_json::Value;

pub enum TeamsBackend {
    Graph(GraphClient),
    Desktop(Box<DesktopClient>),
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    BrowserChats(String, Box<config::Profile>),
}

impl TeamsBackend {
    pub async fn connect(profile: Option<&str>) -> Result<Self, AppError> {
        let (name, selected) = config::load(profile)?;
        match selected.backend {
            BackendKind::Graph => Ok(Self::Graph(GraphClient::new(
                auth::access_token(&name, &selected).await?,
            ))),
            BackendKind::Desktop => Ok(Self::Desktop(Box::new(DesktopClient::from_profile(
                &selected,
            )?))),
        }
    }

    /// The terminal inbox requests each browser read explicitly.
    pub async fn inbox(profile: &str) -> Result<Self, AppError> {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let (name, selected) = config::load(Some(profile))?;
            if desktop::personal::dedicated_profile(&selected) {
                return Ok(Self::BrowserChats(name, Box::new(selected)));
            }
        }
        Self::connect(Some(profile)).await
    }

    pub fn on_demand(&self) -> bool {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            matches!(self, Self::BrowserChats(..))
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            false
        }
    }

    fn graph(&self) -> Result<&GraphClient, AppError> {
        match self {
            Self::Graph(client) => Ok(client),
            _ => Err(desktop::messaging_unsupported()),
        }
    }

    pub async fn me(&self) -> Result<Value, AppError> {
        self.graph()?.me().await
    }
    pub async fn teams(&self, limit: u16, offset: usize) -> Result<Page, AppError> {
        self.graph()?.teams(limit, offset).await
    }
    pub async fn teams_available(&self) -> Result<(), AppError> {
        self.graph()?.teams_available().await
    }
    pub async fn channels(&self, team: &str, limit: u16, offset: usize) -> Result<Page, AppError> {
        self.graph()?.channels(team, limit, offset).await
    }
    pub async fn chats(&self, limit: u16, cursor: Option<&str>) -> Result<Page, AppError> {
        match self {
            Self::Graph(client) => client.chats(limit, cursor).await,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            Self::BrowserChats(name, profile) => {
                desktop::personal::read_page((name.clone(), *profile.clone()), None, limit, cursor)
                    .await
            }
            Self::Desktop(client) => client.chats(limit, cursor).await,
        }
    }
    pub async fn search_people(&self, query: &str, limit: u16) -> Result<Page, AppError> {
        crate::graph::validate_people_query(query, usize::from(limit))?;
        match self {
            Self::Graph(client) => client.search_people(query, usize::from(limit)).await,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            Self::BrowserChats(..) => Err(desktop::messaging_unsupported()),
            Self::Desktop(client) => client.search_people(query, limit).await,
        }
    }
    pub async fn search_messages(
        &self,
        query: &str,
        limit: u16,
        offset: usize,
    ) -> Result<Page, AppError> {
        crate::graph::validate_message_search(query, limit, offset)?;
        match self {
            Self::Graph(client) => client.search_messages(query, limit, offset).await,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            Self::BrowserChats(..) => Err(AppError::Unsupported(
                "Global message search needs Graph or a cache-backed desktop profile; rendered-row browser profiles expose only visible messages".into(),
            )),
            Self::Desktop(client) => client.search_messages(query, limit, offset).await,
        }
    }
    pub async fn chat(&self, chat: &str) -> Result<Value, AppError> {
        match self {
            Self::Graph(client) => client.chat(chat).await,
            _ => Err(AppError::Unsupported(
                "This backend must supply chat metadata with its search results".into(),
            )),
        }
    }
    pub async fn create_chat(&self, recipient: &str) -> Result<Value, AppError> {
        match self {
            Self::Graph(client) => client.create_chat(recipient).await,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            Self::BrowserChats(..) => Err(desktop::messaging_unsupported()),
            Self::Desktop(client) => client.create_chat(recipient).await,
        }
    }
    pub async fn messages(
        &self,
        chat: Option<&str>,
        team: Option<&str>,
        channel: Option<&str>,
        limit: u16,
        cursor: Option<&str>,
    ) -> Result<Page, AppError> {
        match (self, chat, team, channel) {
            (Self::Graph(client), ..) => client.messages(chat, team, channel, limit, cursor).await,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            (Self::BrowserChats(name, profile), Some(chat), None, None) => {
                desktop::personal::read_page(
                    (name.clone(), *profile.clone()),
                    Some(chat),
                    limit,
                    cursor,
                )
                .await
            }
            (Self::Desktop(client), Some(chat), None, None) => {
                client.messages(chat, limit, cursor).await
            }
            _ => Err(desktop::messaging_unsupported()),
        }
    }
    pub async fn send(
        &self,
        chat: Option<&str>,
        team: Option<&str>,
        channel: Option<&str>,
        body: &str,
    ) -> Result<Value, AppError> {
        match (self, chat, team, channel) {
            (Self::Graph(client), ..) => client.send(chat, team, channel, body).await,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            (Self::BrowserChats(name, profile), Some(chat), None, None) => {
                desktop::personal::send((name.clone(), *profile.clone()), chat, body).await
            }
            (Self::Desktop(client), Some(chat), None, None) => client.send(chat, body).await,
            _ => Err(desktop::messaging_unsupported()),
        }
    }
}

impl TeamsBackend {
    pub async fn send_with_id(&self, chat: &str, body: &str, id: &str) -> Result<Value, AppError> {
        match self {
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            Self::BrowserChats(..) => self.send(Some(chat), None, None, body).await,
            Self::Desktop(client) => client.send_with_id(chat, body, id).await,
            Self::Graph(client) => client.send(Some(chat), None, None, body).await,
        }
    }
    pub async fn reply_with_quote(
        &self,
        chat: &str,
        message: &str,
        body: &str,
        id: Option<&str>,
    ) -> Result<Value, AppError> {
        match self {
            Self::Graph(client) => client.reply_with_quote(chat, message, body).await,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            Self::BrowserChats(..) => Err(AppError::Unsupported(
                "Quoted replies are unavailable on on-demand and dedicated rendered-row profiles"
                    .into(),
            )),
            Self::Desktop(client) => {
                let id = id.ok_or_else(|| {
                    AppError::InvalidInput("desktop quoted replies need a client message ID".into())
                })?;
                client.reply_with_quote(chat, message, body, id).await
            }
        }
    }

    pub async fn delivery(
        &self,
        chat: &str,
        id: &str,
        reply_to: Option<&str>,
    ) -> Result<Value, AppError> {
        match self {
            Self::Desktop(client) => client.delivery(chat, id, reply_to).await,
            _ => Err(AppError::Unsupported("delivery reconciliation by client message ID is available on desktop profiles only; check the conversation before resending".into())),
        }
    }
}
