use std::{future::Future, sync::Arc};

use serde::{Serialize, de::DeserializeOwned};

use crate::{
    http::{self, HeaderName, HeaderValue, HttpClient, Request, default_http_client},
    providers::{backends::build_url, listing::ListingStore, types::Error},
};

pub struct DiscogsClient {
    client: Arc<dyn HttpClient>,
    user_agent: HeaderValue,
    token: Option<HeaderValue>,
    base_url: Arc<str>,
    /// Serves artist release listings as snapshots when set.
    pub(crate) listings: Option<Arc<ListingStore>>,
}

impl Clone for DiscogsClient {
    fn clone(&self) -> Self {
        Self {
            client: self.client.clone(),
            user_agent: self.user_agent.clone(),
            token: self.token.clone(),
            base_url: self.base_url.clone(),
            listings: self.listings.clone(),
        }
    }
}

const DEFAULT_USER_AGENT: &str = "musiclib-rs/0.1.0 +https://github.com/nrs-org/musiclib-rs";
pub const DEFAULT_BASE_URL: &str = "https://api.discogs.com";

impl DiscogsClient {
    pub fn new(token: Option<String>) -> Result<Self, Error> {
        Self::new_with_client(default_http_client(), token)
    }

    pub fn new_with_client(
        client: Arc<dyn HttpClient>,
        token: Option<String>,
    ) -> Result<Self, Error> {
        Self::new_with_client_and_base_url(client, token, None)
    }

    pub fn new_with_client_and_base_url(
        client: Arc<dyn HttpClient>,
        token: Option<String>,
        base_url: Option<String>,
    ) -> Result<Self, Error> {
        let user_agent = HeaderValue::from_str(DEFAULT_USER_AGENT)
            .map_err(|_| Error::InvalidCredentials("Invalid User-Agent header value".into()))?;
        let token = token
            .map(|t| {
                HeaderValue::from_str(&format!("Discogs token={t}"))
                    .map_err(|_| Error::InvalidCredentials("Invalid Discogs token".into()))
            })
            .transpose()?;
        let base_url: Arc<str> = base_url
            .map(|u| u.trim_end_matches('/').to_string())
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string())
            .into();
        Ok(Self {
            client,
            user_agent,
            token,
            base_url,
            listings: None,
        })
    }

    pub fn build_url(endpoint: &str, params: &[(&str, &str)]) -> String {
        Self::build_url_with_base(DEFAULT_BASE_URL, endpoint, params)
    }

    pub fn build_url_with_base(base: &str, endpoint: &str, params: &[(&str, &str)]) -> String {
        let url = format!("{base}/{endpoint}");
        build_url(url, params)
    }

    pub async fn get<T, F, R, E, FR>(
        &self,
        endpoint: &str,
        params: &[(&str, &str)],
        callback: F,
    ) -> Result<R, E>
    where
        T: std::any::Any + Serialize + DeserializeOwned + Send + Sync + Clone + 'static,
        F: FnOnce(&T) -> FR,
        E: From<Error> + Send + 'static,
        FR: Future<Output = Result<R, E>> + Send + 'static,
    {
        let url = Self::build_url_with_base(&self.base_url, endpoint, params);

        let mut headers = vec![(
            HeaderName::from_static("user-agent"),
            self.user_agent.clone(),
        )];
        if let Some(token) = &self.token {
            headers.push((HeaderName::from_static("authorization"), token.clone()));
        }

        let response = self
            .client
            .get_json::<T>(Request {
                url,
                headers,
                ..Default::default()
            })
            .await
            .map_err(Error::from)?;

        match response.status.as_u16() {
            200..=299 => {
                let result = response.json::<T>().await.map_err(Error::from)?;
                callback(&result).await
            }
            404 => Err(Error::NotFound("Discogs resource not found".into()).into()),
            _ => Err(Error::Http(http::Error::HttpStatus(response.status)).into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_url_with_custom_base() {
        assert_eq!(
            DiscogsClient::build_url_with_base("http://127.0.0.1:5002", "releases/123", &[]),
            "http://127.0.0.1:5002/releases/123"
        );
        assert_eq!(
            DiscogsClient::build_url("artists/1", &[("page", "2")]),
            "https://api.discogs.com/artists/1?page=2"
        );
    }

    #[test]
    fn custom_base_url_trims_trailing_slash() {
        let client = DiscogsClient::new_with_client_and_base_url(
            default_http_client(),
            None,
            Some("http://127.0.0.1:5002/".into()),
        )
        .unwrap();
        assert_eq!(&*client.base_url, "http://127.0.0.1:5002");

        let default_client = DiscogsClient::new_with_client_and_base_url(
            default_http_client(),
            None,
            Some("".into()),
        )
        .unwrap();
        assert_eq!(&*default_client.base_url, DEFAULT_BASE_URL);
    }
}
