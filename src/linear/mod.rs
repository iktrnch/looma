//! Typed bindings for the Linear GraphQL and webhook operations Looma uses.

mod endpoint;
mod graphql;
#[cfg(test)]
pub(crate) mod tests;
mod types;
mod webhook;

pub use endpoint::webhook_router;
pub use types::*;
pub use webhook::*;

use reqwest::{Client, Response, header::HeaderValue};
use serde::Deserialize;
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

#[derive(Debug, thiserror::Error)]
pub enum LinearError {
    #[error("{0}")]
    Block(String),
    #[error("{0}")]
    Retry(String, Option<u64>),
    #[error("Linear rate limited")]
    RateLimited(Option<u64>),
    #[error("Linear issue changed")]
    Changed,
}

type Result<T> = std::result::Result<T, LinearError>;

pub struct LinearClient {
    client: Client,
    endpoint: String,
    oauth: OAuth,
    credential: Mutex<Credential>,
    identity: AppIdentity,
    webhook_secret: Option<String>,
    sessions: Mutex<HashMap<String, String>>,
    session_store: Option<sqlx::SqlitePool>,
}

struct OAuth {
    endpoint: String,
    client_id: String,
    client_secret: String,
}

struct Credential {
    authorization: HeaderValue,
    renew_at: Instant,
}

#[derive(Deserialize)]
struct TokenGrant {
    access_token: String,
    token_type: String,
    expires_in: u64,
    scope: String,
}

const APP_SCOPES: &[&str] = &["read", "write", "app:assignable", "app:mentionable"];
const VIEWER: &str = "query Viewer { viewer { id app active } organization { id } }";

impl OAuth {
    async fn authenticate(&self, client: &Client) -> Result<Credential> {
        let requested_at = Instant::now();
        let response = client
            .post(&self.endpoint)
            .basic_auth(&self.client_id, Some(&self.client_secret))
            .form(&[
                ("grant_type", "client_credentials"),
                ("scope", &APP_SCOPES.join(",")),
            ])
            .send()
            .await
            .map_err(|_| LinearError::Retry("Linear OAuth transport failed".into(), None))?;
        accepted(&response, false)?;
        let grant: TokenGrant = response.json().await.map_err(|_| malformed())?;
        let granted = grant
            .scope
            .split(|c: char| c == ',' || c.is_ascii_whitespace());
        if !grant.token_type.eq_ignore_ascii_case("Bearer")
            || grant.access_token.is_empty()
            || grant.access_token.chars().any(char::is_whitespace)
            || !APP_SCOPES
                .iter()
                .all(|scope| granted.clone().any(|value| value == *scope))
        {
            return Err(LinearError::Block(
                "Linear OAuth did not return the required application scopes and bearer token"
                    .into(),
            ));
        }
        let renew_at = requested_at
            .checked_add(Duration::from_secs(
                grant.expires_in - (grant.expires_in / 10).min(300),
            ))
            .filter(|time| *time > Instant::now())
            .ok_or_else(malformed)?;
        let mut authorization = HeaderValue::from_str(&format!("Bearer {}", grant.access_token))
            .map_err(|_| malformed())?;
        authorization.set_sensitive(true);
        Ok(Credential {
            authorization,
            renew_at,
        })
    }
}

impl LinearClient {
    pub async fn new(client_id: String, client_secret: String) -> Result<Self> {
        Self::new_at(
            "https://api.linear.app/graphql".into(),
            OAuth {
                endpoint: "https://api.linear.app/oauth/token".into(),
                client_id,
                client_secret,
            },
        )
        .await
    }

    /// Connect to explicitly supplied OAuth and GraphQL endpoints without a system proxy.
    pub async fn with_endpoints(
        client_id: String,
        client_secret: String,
        endpoint: String,
        oauth_endpoint: String,
    ) -> Result<Self> {
        Self::connect(
            Self::http_builder()
                .no_proxy()
                .build()
                .map_err(|_| malformed())?,
            endpoint,
            OAuth {
                endpoint: oauth_endpoint,
                client_id,
                client_secret,
            },
        )
        .await
    }

    /// Configure verification with the secret from the Linear webhook settings.
    pub fn with_webhook_secret(mut self, secret: String) -> Self {
        self.webhook_secret = Some(secret);
        self
    }

    pub async fn with_session_store(mut self, pool: sqlx::SqlitePool) -> anyhow::Result<Self> {
        *self.sessions.get_mut() = sqlx::query_as::<_, (String, String)>(
            "SELECT issue_id, session_id FROM linear_sessions",
        )
        .fetch_all(&pool)
        .await?
        .into_iter()
        .inspect(|(issue_id, session_id)| {
            tracing::info!(issue_id, session_id, "Linear session restored");
        })
        .collect();
        self.session_store = Some(pool);
        Ok(self)
    }

    pub fn identity(&self) -> &AppIdentity {
        &self.identity
    }

    fn http_client() -> Result<Client> {
        Self::http_builder()
            .build()
            .map_err(|_| LinearError::Block("Linear HTTP setup failed".into()))
    }

    fn http_builder() -> reqwest::ClientBuilder {
        Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
    }

    async fn new_at(endpoint: String, oauth: OAuth) -> Result<Self> {
        Self::connect(Self::http_client()?, endpoint, oauth).await
    }

    async fn connect(client: Client, endpoint: String, oauth: OAuth) -> Result<Self> {
        let credential = oauth.authenticate(&client).await?;
        let identity = Self::viewer(&client, &endpoint, &credential).await?;
        Ok(Self {
            client,
            endpoint,
            oauth,
            credential: Mutex::new(credential),
            identity,
            webhook_secret: None,
            sessions: Mutex::default(),
            session_store: None,
        })
    }

    async fn viewer(
        client: &Client,
        endpoint: &str,
        credential: &Credential,
    ) -> Result<AppIdentity> {
        let request = GraphqlRequest::<()> {
            query: VIEWER,
            variables: None,
        };
        let data: ViewerResponse = graphql::decode(
            graphql::send(client, endpoint, &credential.authorization, &request).await?,
        )
        .await?;
        if !data.viewer.app
            || !data.viewer.active
            || data.viewer.id.is_empty()
            || data.organization.id.is_empty()
        {
            return Err(LinearError::Block(
                "Linear viewer must be an active application account in a workspace".into(),
            ));
        }
        Ok(AppIdentity {
            user_id: data.viewer.id,
            organization_id: data.organization.id,
        })
    }

    async fn authorization(&self, rejected: Option<&HeaderValue>) -> Result<HeaderValue> {
        let mut credential = self.credential.lock().await;
        if credential.renew_at <= Instant::now() || rejected == Some(&credential.authorization) {
            let renewed = self.oauth.authenticate(&self.client).await?;
            if Self::viewer(&self.client, &self.endpoint, &renewed).await? != self.identity {
                return Err(LinearError::Block(
                    "Linear OAuth renewal changed the application identity".into(),
                ));
            }
            *credential = renewed;
        }
        Ok(credential.authorization.clone())
    }
}

fn accepted(response: &Response, graphql: bool) -> Result<Option<u64>> {
    let code = response.status().as_u16();
    let after = response
        .headers()
        .get("retry-after")
        .and_then(|h| h.to_str().ok()?.parse().ok());
    match code {
        200 => Ok(after),
        400 if graphql => Ok(after),
        429 => Err(LinearError::RateLimited(after)),
        408 | 500.. => Err(LinearError::Retry(format!("Linear HTTP {code}"), after)),
        _ => Err(LinearError::Block(format!("Linear HTTP {code}"))),
    }
}

fn malformed() -> LinearError {
    LinearError::Retry("invalid Linear response".into(), None)
}
