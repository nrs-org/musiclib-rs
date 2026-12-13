//! Opt-in Discord Social SDK presence. Credentials live outside the library.
//! The SDK runs in a child with anonymous pipes so its global callback loop
//! and native dependencies are isolated from the single-threaded player.
use super::{Edge, now};
use anyhow::{Context, bail, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use bytes::Bytes;
use hyper::{HeaderMap, Method, Response, StatusCode, header};
use musiclib_rs::player::{
    presence::{self, Presence},
    privacy::check_shareable,
    respond::{self, HyperResponse},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{Mutex, Notify},
    time::{Instant, timeout},
};

const TOKEN_URL: &str = "https://discord.com/api/v10/oauth2/token";
const CALLBACK: &str = "/api/discord/callback";
const SCOPES: &str = "openid sdk.social_layer_presence";

#[derive(Deserialize, Serialize)]
struct Session {
    client_id: String,
    access_token: String,
    refresh_token: String,
    expires_at: i64,
}

#[derive(Deserialize)]
struct Token {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: i64,
    scope: String,
}

struct Login {
    client_id: String,
    redirect: String,
    state: String,
    browser: String,
    verifier: String,
    started: Instant,
}

fn nonce() -> anyhow::Result<String> {
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn form(values: &[(&str, &str)]) -> String {
    values
        .iter()
        .map(|(k, v)| format!("{k}={}", urlencoding::encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

impl Login {
    fn new(client_id: &str, origin: &str) -> anyhow::Result<Self> {
        ensure!(
            client_id.bytes().all(|b| b.is_ascii_digit())
                && client_id.parse::<u64>().is_ok_and(|n| n > 0),
            "Enter a numeric Discord application ID."
        );
        let url = reqwest::Url::parse(origin)?;
        ensure!(
            url.scheme() == "https" && url.origin().ascii_serialization() == origin,
            "Open the player over HTTPS before connecting Discord."
        );
        Ok(Self {
            client_id: client_id.to_owned(),
            redirect: format!("{origin}{CALLBACK}"),
            state: nonce()?,
            browser: nonce()?,
            verifier: nonce()?,
            started: Instant::now(),
        })
    }

    fn authorize(&self) -> String {
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(self.verifier.as_bytes()));
        let params = form(&[
            ("client_id", &self.client_id),
            ("response_type", "code"),
            ("redirect_uri", &self.redirect),
            ("scope", SCOPES),
            ("state", &self.state),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ]);
        format!("https://discord.com/oauth2/authorize?{params}")
    }

    fn matches(&self, query: &str, cookies: &str) -> bool {
        let params = respond::parse_query(query);
        self.started.elapsed() < Duration::from_secs(600)
            && params.get("state") == Some(&self.state)
            && params
                .get("iss")
                .is_some_and(|v| v == "https://discord.com")
            && cookies
                .split(';')
                .any(|c| c.trim().strip_prefix("__Host-musiclib-discord=") == Some(&self.browser))
    }
}

#[derive(Default)]
struct State {
    login: Option<Login>,
    session: Option<Session>,
    sharing: bool,
    error: Option<String>,
}

pub struct Discord {
    helper: Option<PathBuf>,
    path: PathBuf,
    client: reqwest::Client,
    state: Mutex<State>,
    changed: Notify,
}

impl Discord {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join("discord.json");
        let mut state = State::default();
        let helper = std::env::var_os("MUSICLIB_DISCORD_HELPER")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute() && p.is_file());
        if helper.is_some() && path.exists() {
            state.session = std::fs::read(&path)
                .ok()
                .and_then(|v| serde_json::from_slice(&v).ok());
            if state.session.is_none() {
                state.error = Some("Cannot read discord.json. Connect Discord again.".into());
            }
        }
        Self {
            helper,
            path,
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(12))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("Discord HTTPS client"),
            state: Mutex::new(state),
            changed: Notify::new(),
        }
    }

    async fn exchange(
        &self,
        client_id: &str,
        params: &[(&str, &str)],
        previous: Option<&str>,
    ) -> anyhow::Result<Session> {
        let response = self
            .client
            .post(TOKEN_URL)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(format!("client_id={client_id}&{}", form(params)))
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Could not reach Discord."))?;
        ensure!(
            response.status().is_success(),
            "Discord rejected authorization (HTTP {}). Check Public Client and the registered redirect URL.",
            response.status().as_u16()
        );
        let token: Token = response
            .json()
            .await
            .map_err(|_| anyhow::anyhow!("Invalid Discord token response."))?;
        ensure!(
            token
                .scope
                .split_whitespace()
                .any(|s| s == "sdk.social_layer_presence"),
            "Discord did not grant Rich Presence."
        );
        let refresh_token = token
            .refresh_token
            .or_else(|| previous.map(String::from))
            .filter(|s| !s.is_empty())
            .context("Discord did not return a refresh token.")?;
        ensure!(
            !token.access_token.is_empty() && token.expires_in > 0,
            "Invalid Discord access token."
        );
        let session = Session {
            client_id: client_id.to_owned(),
            refresh_token,
            access_token: token.access_token,
            expires_at: now().saturating_add(token.expires_in),
        };
        self.save(&session)
            .await
            .context("Could not save the Discord login.")?;
        Ok(session)
    }

    async fn save(&self, session: &Session) -> anyhow::Result<()> {
        let temp = self.path.with_extension(format!("tmp-{}", nonce()?));
        let mut opts = tokio::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut file = opts.open(&temp).await?;
        file.write_all(&serde_json::to_vec(session)?).await?;
        file.sync_all().await?;
        tokio::fs::rename(temp, &self.path).await?;
        Ok(())
    }

    async fn handle(
        &self,
        method: &Method,
        path: &str,
        query: &str,
        headers: &HeaderMap,
        body: &Bytes,
    ) -> anyhow::Result<HyperResponse> {
        let mut state = self.state.lock().await;
        if method == Method::GET && path == "/api/discord/status" {
            return Ok(respond::json(
                StatusCode::OK,
                json!({
                    "available":self.helper.is_some(), "connected":state.session.is_some(),
                    "client_id":state.session.as_ref().map(|s| &s.client_id),
                    "sharing":state.sharing, "error":state.error,
                }),
            ));
        }
        let value = |name: header::HeaderName| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
        };
        if method == Method::GET && path == CALLBACK {
            ensure!(
                state
                    .login
                    .as_ref()
                    .is_some_and(|l| l.matches(query, value(header::COOKIE))),
                "Invalid or expired Discord authorization. Restart from Settings."
            );
            let login = state.login.take().unwrap();
            let args = respond::parse_query(query);
            if let Some(code) = args.get("code") {
                match self
                    .exchange(
                        &login.client_id,
                        &[
                            ("grant_type", "authorization_code"),
                            ("redirect_uri", &login.redirect),
                            ("code", code),
                            ("code_verifier", &login.verifier),
                        ],
                        None,
                    )
                    .await
                {
                    Ok(session) => {
                        state.session = Some(session);
                        state.error = None;
                        self.changed.notify_one();
                    }
                    Err(e) => state.error = Some(e.to_string()),
                }
            } else {
                state.error = Some("Discord authorization cancelled.".into());
            }
            return Ok(Response::builder()
                .status(StatusCode::SEE_OTHER)
                .header(header::LOCATION, "/settings")
                .header(
                    header::SET_COOKIE,
                    "__Host-musiclib-discord=; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=0",
                )
                .header(header::REFERRER_POLICY, "no-referrer")
                .body(respond::full(Bytes::new()))?);
        }
        // Cross-origin pages cannot send this header without a CORS preflight.
        ensure!(
            headers.get("x-musiclib-discord").is_some_and(|v| v == "1"),
            "Use the Discord panel in Settings."
        );
        match (method, path) {
            (&Method::POST, "/api/discord/authorize") => {
                ensure!(
                    self.helper.is_some(),
                    "Install the Discord SDK build first."
                );
                ensure!(
                    state.session.is_none(),
                    "Disconnect the current account before connecting another."
                );
                #[derive(Deserialize)]
                struct Configure {
                    client_id: String,
                }
                let config: Configure =
                    serde_json::from_slice(body).context("Enter a Discord application ID.")?;
                let login = Login::new(&config.client_id, value(header::ORIGIN))?;
                let mut response = respond::json(StatusCode::OK, json!({"url":login.authorize()}));
                response.headers_mut().insert(header::SET_COOKIE,format!("__Host-musiclib-discord={}; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=600",login.browser).parse()?);
                state.login = Some(login);
                Ok(response)
            }
            (&Method::DELETE, "/api/discord/session") => {
                if let Err(e) = tokio::fs::remove_file(&self.path).await
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    bail!("Unable to remove the Discord login.");
                }
                *state = State::default();
                self.changed.notify_one();
                Ok(respond::json(StatusCode::OK, json!({"ok":true})))
            }
            _ => Ok(respond::not_found()),
        }
    }

    pub async fn route(
        &self,
        method: &Method,
        path: &str,
        query: &str,
        headers: &HeaderMap,
        body: &Bytes,
    ) -> HyperResponse {
        let mut response = self
            .handle(method, path, query, headers, body)
            .await
            .unwrap_or_else(|e| respond::error(StatusCode::BAD_REQUEST, "discord", &e.to_string()));
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
        response
    }
}

struct Helper {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Helper {
    async fn start(path: &Path, token: &str) -> anyhow::Result<Self> {
        ensure!(!token.contains(['\r', '\n']), "Invalid Discord token.");
        let mut child = Command::new(path)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("Cannot launch the Discord SDK.")?;
        let mut helper = Self {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
        };
        helper.send(token, "ready", 25).await.context(
            "Discord SDK connection failed. Check the app and reconnect if this persists.",
        )?;
        Ok(helper)
    }

    async fn send(&mut self, line: &str, expected: &str, seconds: u64) -> anyhow::Result<()> {
        timeout(Duration::from_secs(seconds), async {
            self.input.write_all(line.as_bytes()).await?;
            self.input.write_all(b"\n").await?;
            let mut response = String::new();
            self.output.read_line(&mut response).await?;
            ensure!(
                response.trim() == expected,
                "Unexpected Discord SDK response."
            );
            Ok(())
        })
        .await?
    }

    async fn update(&mut self, activity: Value) -> anyhow::Result<()> {
        self.send(&activity.to_string(), "ok", 10)
            .await
            .context("Discord SDK could not update presence.")
    }
}

async fn current(edge: &Edge) -> Option<(Presence, presence::Extras)> {
    let core = edge.core()?;
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis() as i64;
    let p = edge.playback.playing_presence(ms)?;
    shareable(&core.db, p).await
}

async fn shareable(
    db: &musiclib_rs::musicdb::MusicDb,
    p: Presence,
) -> Option<(Presence, presence::Extras)> {
    let provider = p.provider.as_deref()?;
    match provider {
        "youtube" if check_shareable(db, &(provider.into(), p.url.clone()?)).await => (),
        "spotify" | "soundcloud" | "nicovideo" | "bandcamp" => (),
        _ => return None,
    }
    let mut extras = presence::extras(db, p.entry_id?).await;
    if let Some(url) = &extras.cover
        && !presence::cover_shareable(db, url).await
    {
        extras.cover = None;
    }
    Some((p, extras))
}

impl Discord {
    pub fn available(&self) -> bool {
        self.helper.is_some()
    }

    pub async fn run(edge: Arc<Edge>) {
        let this = &edge.discord;
        let Some(path) = this.helper.as_deref() else {
            return;
        };
        loop {
            if this.state.lock().await.session.is_none() {
                this.changed.notified().await;
                continue;
            }
            // Disconnecting cancels even a pending SDK call and drops its child.
            let result = tokio::select! {
                biased;
                _=this.changed.notified()=>continue,
                result=this.publish(&edge,path)=>result,
            };
            let mut state = this.state.lock().await;
            state.sharing = false;
            if state.session.is_none() {
                continue;
            }
            let delay = match result {
                Ok(()) => 4,
                Err(e) => {
                    state.error = Some(e.to_string());
                    30
                }
            };
            drop(state);
            tokio::select! {
                _=this.changed.notified()=>(),
                _=tokio::time::sleep(Duration::from_secs(delay))=>(),
            }
        }
    }

    // Start the native client only during shareable playback. Re-read playback
    // after connecting so a skip or pause during login cannot leak stale data.
    async fn publish(&self, edge: &Edge, path: &Path) -> anyhow::Result<()> {
        if current(edge).await.is_none() {
            return Ok(());
        }
        let (token, expires) = {
            let mut state = self.state.lock().await;
            let Some(session) = state.session.as_mut() else {
                return Ok(());
            };
            if session.expires_at <= now() + 120 {
                *session = self
                    .exchange(
                        &session.client_id,
                        &[
                            ("grant_type", "refresh_token"),
                            ("refresh_token", &session.refresh_token),
                        ],
                        Some(&session.refresh_token),
                    )
                    .await?;
            }
            (session.access_token.clone(), session.expires_at)
        };
        let mut helper = Helper::start(path, &token).await?;
        let mut last: Option<(Presence, presence::Extras)> = None;
        loop {
            ensure!(
                helper.child.try_wait()?.is_none(),
                "Discord SDK disconnected. Retrying."
            );
            let Some((p, extras)) = current(edge).await else {
                helper.update(Value::Null).await?;
                self.state.lock().await.sharing = false;
                // Let the SDK flush the clear before closing its connection.
                tokio::time::sleep(Duration::from_secs(1)).await;
                return Ok(());
            };
            if expires <= now() + 120 {
                return Ok(());
            }
            if !last
                .as_ref()
                .is_some_and(|(old, e)| old.same_as(&p) && e == &extras)
            {
                helper.update(p.activity(&extras)).await?;
                last = Some((p, extras));
                let mut state = self.state.lock().await;
                state.sharing = true;
                state.error = None;
            }
            tokio::time::sleep(Duration::from_secs(4)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;
    use musiclib_rs::{musicdb::MusicDb, providers::types::Privacy};

    #[test]
    fn login_binds_pkce_state_browser_and_issuer() {
        assert!(Login::new("broken", "https://example.com").is_err());
        assert!(Login::new("123", "http://example.com").is_err());
        let mut login = Login::new("123", "https://edge.example").unwrap();
        let url = reqwest::Url::parse(&login.authorize()).unwrap();
        let args = respond::parse_query(url.query().unwrap());
        assert_eq!(args["scope"], SCOPES);
        assert_eq!(
            args["redirect_uri"],
            "https://edge.example/api/discord/callback"
        );
        assert_eq!(args["code_challenge_method"], "S256");
        assert_eq!(
            args["code_challenge"],
            URL_SAFE_NO_PAD.encode(Sha256::digest(login.verifier.as_bytes()))
        );
        assert!(!url.as_str().contains(&login.verifier));
        let query = format!("state={}&iss=https%3A%2F%2Fdiscord.com", args["state"]);
        let cookie = format!("__Host-musiclib-discord={}", login.browser);
        assert!(login.matches(&query, &cookie));
        assert!(!login.matches(&query, ""));
        assert!(!login.matches(&query.replace("discord.com", "other.example"), &cookie));
        assert!(!login.matches(&query.replace(&login.state, "wrong"), &cookie));
        login.started -= Duration::from_secs(601);
        assert!(!login.matches(&query, &cookie));
    }

    #[tokio::test]
    async fn youtube_requires_explicit_public_privacy() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let id = "https://youtu.be/test";
        let p = Presence::from_snapshot(
            &json!({
                "current":{"title":"song","entry_id":4},
                "playing":true,"mounted":{"provider":"youtube","identifier":id}
            }),
            1000,
        )
        .unwrap();
        assert!(shareable(&db, p.clone()).await.is_none());
        for privacy in [Privacy::Private, Privacy::Unlisted, Privacy::Public] {
            db.set_manual_privacy("youtube", id, Some(privacy))
                .await
                .unwrap();
            assert_eq!(
                shareable(&db, p.clone()).await.is_some(),
                privacy == Privacy::Public
            );
        }
    }

    #[tokio::test]
    async fn local_disconnect_deletes_private_tokens_and_status_never_returns_them() {
        let dir = tempfile::tempdir().unwrap();
        let discord = Discord::load(dir.path());
        let session = Session {
            client_id: "123".into(),
            access_token: "secret-access".into(),
            refresh_token: "secret-refresh".into(),
            expires_at: now() + 3600,
        };
        discord.save(&session).await.unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&discord.path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        discord.state.lock().await.session = Some(session);
        let mut headers = HeaderMap::new();
        let status = discord
            .route(
                &Method::GET,
                "/api/discord/status",
                "",
                &headers,
                &Bytes::new(),
            )
            .await;
        let body = status.into_body().collect().await.unwrap().to_bytes();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["connected"], true);
        assert!(!value.to_string().contains("secret"));
        let clear = async |h: HeaderMap| {
            discord
                .route(
                    &Method::DELETE,
                    "/api/discord/session",
                    "",
                    &h,
                    &Bytes::new(),
                )
                .await
                .status()
        };
        assert_eq!(clear(headers.clone()).await, StatusCode::BAD_REQUEST);
        headers.insert("x-musiclib-discord", "1".parse().unwrap());
        assert_eq!(clear(headers).await, StatusCode::OK);
        assert!(!discord.path.exists());
        assert!(discord.state.lock().await.session.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn helper_receives_token_then_activity_then_clear() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mock");
        std::fs::write(
            &path,
            r#"#!/bin/sh
set -eu
test "$#" = 0
read -r token
test "$token" = example
echo ready
read -r data
test "$data" = '{"details":"Song"}'
echo ok
read -r data
test "$data" = null
echo ok
"#,
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut helper = Helper::start(&path, "example").await.unwrap();
        helper.update(json!({"details":"Song"})).await.unwrap();
        helper.update(Value::Null).await.unwrap();
        assert!(helper.child.wait().await.unwrap().success());
    }
}
