// SPDX-License-Identifier: GPL-3.0-or-later
//
// AI subscription usage for the bar.
//
// These endpoints need bearer credentials and do not permit a file:// shell
// to call them cross-origin. Keep both the credentials and the network wait on
// this worker; the shell receives only normalized percentages or dollars.

use std::sync::mpsc;
use std::time::Duration;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use viewport_ipc::event::AiUsage as Usage;

const REFRESH: Duration = Duration::from_secs(5 * 60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const OPENAI_ISSUER: &str = "https://auth.openai.com";
const OPENAI_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

#[derive(Clone)]
pub struct Account {
    provider: crate::config::AiProvider,
    token_env: Option<String>,
    account_id_env: Option<String>,
}

pub enum Message {
    Usage(Vec<Usage>),
    /// The answer to one `view.query`'s replay request. `client` is the
    /// asker's connection id (0 for the in-process shell, which is answered
    /// by broadcast); the event loop routes it to that client alone, so a
    /// query from one socket client does not replay AI usage to the shell.
    Replay {
        usage: Vec<Usage>,
        client: u64,
    },
    Auth {
        state: &'static str,
        url: Option<String>,
        code: Option<String>,
        message: Option<String>,
    },
}

#[derive(Default)]
pub struct AiUsage {
    worker: Option<mpsc::Sender<Command>>,
    accounts: Vec<Account>,
    events: Option<smithay::reexports::calloop::channel::Sender<Message>>,
}

impl AiUsage {
    pub fn attach(&mut self, events: smithay::reexports::calloop::channel::Sender<Message>) {
        self.events = Some(events);
        let accounts = std::mem::take(&mut self.accounts);
        self.configure(accounts);
    }

    /// Replace providers atomically on config reload. Empty disables all
    /// polling and clears any values already drawn by the shell.
    pub fn configure(&mut self, accounts: Vec<Account>) {
        let mut seen = std::collections::HashSet::new();
        self.accounts = accounts
            .into_iter()
            .filter(|account| seen.insert(account.provider))
            .collect();
        let Some(events) = self.events.clone() else {
            return;
        };
        if self.worker.is_none() {
            if self.accounts.is_empty() {
                return;
            }
            self.worker = start(events).ok();
        }
        if let Some(worker) = &self.worker {
            let _ = worker.send(Command::Configure(self.accounts.clone()));
        }
    }

    pub fn login_openai(&mut self) {
        let Some(events) = self.events.clone() else {
            return;
        };
        if self.worker.is_none() {
            self.worker = start(events).ok();
        }
        if let Some(worker) = &self.worker {
            let _ = worker.send(Command::LoginOpenai);
        }
    }

    pub fn replay(&self) {
        self.replay_to(0);
    }

    /// Ask the worker to replay the last sample to one client's `view.query`
    /// answer (client 0 broadcasts, as the in-process shell has no socket of
    /// its own).
    pub fn replay_to(&self, client: u64) {
        if let Some(worker) = &self.worker {
            let _ = worker.send(Command::Replay(client));
        }
    }
}

/// Retain only where credentials come from. Values are resolved on every poll
/// so OAuth rotation by Claude Code or Codex is picked up without a reload.
pub fn account(widget: &crate::config::BarWidgetConfig) -> Option<Account> {
    let crate::config::BarWidgetConfig::Ai {
        provider,
        token_env,
        account_id_env,
    } = widget
    else {
        return None;
    };
    Some(Account {
        provider: *provider,
        token_env: token_env.clone(),
        account_id_env: account_id_env.clone(),
    })
}

enum Command {
    Configure(Vec<Account>),
    Replay(u64),
    LoginOpenai,
    LoginFinished(Result<(), String>),
}

fn start(
    events: smithay::reexports::calloop::channel::Sender<Message>,
) -> std::io::Result<mpsc::Sender<Command>> {
    let (commands, inbox) = mpsc::channel();
    let worker_commands = commands.clone();
    std::thread::Builder::new()
        .name("ai-usage".to_owned())
        .spawn(move || worker(inbox, worker_commands, events))?;
    Ok(commands)
}

fn worker(
    inbox: mpsc::Receiver<Command>,
    commands: mpsc::Sender<Command>,
    events: smithay::reexports::calloop::channel::Sender<Message>,
) {
    // ureq 3 replaced the per-phase timeouts with one end-to-end one. That is a
    // tighter bound than the three it replaces — a server dribbling bytes
    // slowly used to get 15s each for connect, read and write, and now gets 15s
    // for the whole call — which is what `REQUEST_TIMEOUT` was there to say.
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(REQUEST_TIMEOUT))
        .build()
        .into();
    let mut accounts = Vec::new();
    let mut last = Vec::new();
    let mut login_active = false;

    loop {
        let configured = match inbox.recv_timeout(if accounts.is_empty() {
            Duration::from_secs(24 * 60 * 60)
        } else {
            REFRESH
        }) {
            Ok(Command::Configure(next)) => {
                accounts = next;
                true
            }
            Ok(Command::Replay(client)) => {
                if events
                    .send(Message::Replay {
                        usage: last.clone(),
                        client,
                    })
                    .is_err()
                {
                    return;
                }
                continue;
            }
            Ok(Command::LoginOpenai) => {
                if !login_active {
                    let agent = agent.clone();
                    let login_events = events.clone();
                    let commands = commands.clone();
                    match std::thread::Builder::new()
                        .name("openai-login".to_owned())
                        .spawn(move || {
                            let result = openai_login(&agent, &login_events);
                            let _ = commands.send(Command::LoginFinished(result));
                        }) {
                        Ok(_) => login_active = true,
                        Err(error) => {
                            let _ = events.send(Message::Auth {
                                state: "error",
                                url: None,
                                code: None,
                                message: Some(format!("starting OpenAI login worker: {error}")),
                            });
                        }
                    }
                }
                false
            }
            Ok(Command::LoginFinished(result)) => {
                login_active = false;
                match result {
                    Ok(()) => {
                        let _ = events.send(Message::Auth {
                            state: "complete",
                            url: None,
                            code: None,
                            message: None,
                        });
                    }
                    Err(error) => {
                        let _ = events.send(Message::Auth {
                            state: "error",
                            url: None,
                            code: None,
                            message: Some(error),
                        });
                    }
                }
                true
            }
            Err(mpsc::RecvTimeoutError::Timeout) => false,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        };

        let next = refresh(&agent, &accounts, &last, login_active);
        // Re-send on config even when unchanged: a shell may have reloaded and
        // lost its cache while this longer-lived worker kept its own.
        if configured || next != last {
            last = next;
            if events.send(Message::Usage(last.clone())).is_err() {
                return;
            }
        }
    }
}

/// Keep a provider's last good value through a transient API failure. A config
/// reload still removes providers immediately because only configured entries
/// are copied into the next snapshot.
fn refresh(
    agent: &ureq::Agent,
    accounts: &[Account],
    previous: &[Usage],
    openai_login_active: bool,
) -> Vec<Usage> {
    accounts
        .iter()
        .filter_map(|account| {
            if openai_login_active && account.provider == crate::config::AiProvider::Openai {
                return previous
                    .iter()
                    .find(|usage| usage.provider == account.provider.name())
                    .cloned();
            }
            match fetch(agent, account) {
                Ok(usage) => Some(usage),
                Err(error) => {
                    tracing::warn!(
                        "ai usage: {} refresh failed: {error}",
                        account.provider.name()
                    );
                    previous
                        .iter()
                        .find(|usage| usage.provider == account.provider.name())
                        .cloned()
                }
            }
        })
        .collect()
}

fn fetch(agent: &ureq::Agent, account: &Account) -> Result<Usage, String> {
    let (token, account_id, own_openai_auth) = credentials(agent, account)?;
    match fetch_with(agent, account, &token, account_id.as_deref()) {
        Err(FetchError::Http(error))
            if own_openai_auth && matches!(error.as_ref(), ureq::Error::StatusCode(401)) =>
        {
            let auth = refresh_openai_auth(agent, &load_openai_auth()?)?;
            fetch_with(
                agent,
                account,
                &auth.access_token,
                auth.account_id.as_deref(),
            )
            .map_err(|error| fetch_error(account.provider.usage_url(), error))
        }
        result => result.map_err(|error| fetch_error(account.provider.usage_url(), error)),
    }
}

enum FetchError {
    Http(Box<ureq::Error>),
    Body(String),
}

fn fetch_error(url: &str, error: FetchError) -> String {
    match error {
        FetchError::Http(error) => format!("{url}: {error}"),
        FetchError::Body(error) => format!("{url}: {error}"),
    }
}

fn fetch_with(
    agent: &ureq::Agent,
    account: &Account,
    token: &str,
    account_id: Option<&str>,
) -> Result<Usage, FetchError> {
    use crate::config::AiProvider;
    let mut request = match account.provider {
        AiProvider::Claude => {
            let url = "https://api.anthropic.com/api/oauth/usage";
            agent.get(url).header("anthropic-beta", "oauth-2025-04-20")
        }
        AiProvider::Openai => {
            let url = "https://chatgpt.com/backend-api/wham/usage";
            agent.get(url)
        }
        AiProvider::Openrouter => {
            let url = "https://openrouter.ai/api/v1/credits";
            agent.get(url)
        }
    };
    request = request.header("Authorization", format!("Bearer {token}"));
    if account.provider == AiProvider::Openai {
        if let Some(id) = account_id {
            request = request.header("ChatGPT-Account-Id", id);
        }
    }
    let mut response = request
        .call()
        .map_err(|error| FetchError::Http(Box::new(error)))?;
    let body = read_bounded_body(response.body_mut()).map_err(FetchError::Body)?;
    parse(account.provider, &body).map_err(FetchError::Body)
}

/// Cap HTTP response bodies read from usage and OAuth endpoints (usage JSON is
/// a few kilobytes; 1 MiB leaves generous headroom without allowing unbounded
/// allocation before the global timeout fires).
const MAX_HTTP_BODY: u64 = 1024 * 1024;

fn read_bounded_body(body: &mut ureq::Body) -> Result<String, String> {
    body.with_config()
        .limit(MAX_HTTP_BODY)
        .read_to_string()
        .map_err(|error| error.to_string())
}

/// Cap credential/auth files the AI worker reads. The provider loads and our
/// own `openai-auth.json` are small JSON objects; 1 MiB leaves headroom while
/// refusing huge or non-regular files rather than blocking/OOMing the worker.
const MAX_CREDENTIAL_BYTES: u64 = 1024 * 1024;

fn read_credential_file(path: &std::path::Path) -> std::io::Result<String> {
    use std::io::Read as _;

    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // O_NONBLOCK so a FIFO at this path returns from open() instead of
        // blocking the AI worker before the regular-file check can refuse it.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    if metadata.len() > MAX_CREDENTIAL_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "larger than the credential-file cap",
        ));
    }
    let mut text = String::new();
    file.take(MAX_CREDENTIAL_BYTES + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > MAX_CREDENTIAL_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "larger than the credential-file cap",
        ));
    }
    Ok(text)
}

fn credentials(
    agent: &ureq::Agent,
    account: &Account,
) -> Result<(String, Option<String>, bool), String> {
    use crate::config::AiProvider;
    let from_env = |name: &str| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    };
    let file = || -> Option<Value> {
        let home = std::env::var_os("HOME")?;
        let relative = match account.provider {
            AiProvider::Claude => ".claude/.credentials.json",
            AiProvider::Openai => ".codex/auth.json",
            AiProvider::Openrouter => return None,
        };
        let text = read_credential_file(&std::path::Path::new(&home).join(relative)).ok()?;
        serde_json::from_str(&text).ok()
    };

    let token_name = account
        .token_env
        .as_deref()
        .unwrap_or_else(|| account.provider.token_env());
    let env_token = from_env(token_name);
    let own = (env_token.is_none()
        && account.provider == AiProvider::Openai
        && account.token_env.is_none())
    .then(|| current_openai_auth(agent).ok())
    .flatten();
    let token = env_token
        .clone()
        .or_else(|| own.as_ref().map(|auth| auth.access_token.clone()))
        .or_else(|| {
            if account.token_env.is_some() {
                return None;
            }
            let value = file()?;
            match account.provider {
                AiProvider::Claude => value
                    .pointer("/claudeAiOauth/accessToken")
                    .and_then(Value::as_str),
                AiProvider::Openai => value
                    .pointer("/tokens/access_token")
                    .and_then(Value::as_str),
                AiProvider::Openrouter => None,
            }
            .map(str::to_owned)
        })
        .ok_or_else(|| format!("no token in ${token_name} or provider login file"))?;

    let account_id = if account.provider == AiProvider::Openai {
        let name = account
            .account_id_env
            .as_deref()
            .unwrap_or("OPENAI_ACCOUNT_ID");
        let env_account = from_env(name);
        if env_token.is_some() || account.account_id_env.is_some() {
            env_account
        } else {
            env_account
                .or_else(|| own.as_ref().and_then(|auth| auth.account_id.clone()))
                .or_else(|| {
                    file()?
                        .pointer("/tokens/account_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
        }
    } else {
        None
    };
    let own_openai_auth = env_token.is_none() && own.is_some();
    Ok((token, account_id, own_openai_auth))
}

#[derive(Clone, Deserialize, Serialize)]
struct OpenAiAuth {
    access_token: String,
    refresh_token: String,
    id_token: String,
    account_id: Option<String>,
}

fn openai_auth_path() -> Result<std::path::PathBuf, String> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| std::path::Path::new(&home).join(".config"))
        })
        .ok_or_else(|| "neither $XDG_CONFIG_HOME nor $HOME is set".to_owned())?;
    Ok(base.join("viewport/openai-auth.json"))
}

fn load_openai_auth() -> Result<OpenAiAuth, String> {
    let path = openai_auth_path()?;
    let text = read_credential_file(&path)
        .map_err(|error| format!("reading {}: {error}", path.display()))?;
    serde_json::from_str(&text).map_err(|error| format!("reading {}: {error}", path.display()))
}

fn save_openai_auth(auth: &OpenAiAuth) -> Result<(), String> {
    use std::io::Write as _;
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};

    let path = openai_auth_path()?;
    let parent = path
        .parent()
        .ok_or_else(|| "invalid auth path".to_owned())?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .map_err(|error| format!("creating {}: {error}", parent.display()))?;
    let temporary = parent.join(format!(".openai-auth-{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&temporary);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .map_err(|error| format!("creating {}: {error}", temporary.display()))?;
    let bytes = serde_json::to_vec(auth).map_err(|error| error.to_string())?;
    if let Err(error) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
        let _ = std::fs::remove_file(&temporary);
        return Err(format!("writing {}: {error}", temporary.display()));
    }
    // The temporary file carries the refresh token and is 0600, but the
    // rename-error arms below must not leave it behind on any path.
    match std::fs::rename(&temporary, &path) {
        Ok(()) => Ok(()),
        Err(error) if error.raw_os_error() == Some(libc::EBUSY) => {
            // A file persisted by bind-mounting it cannot be replaced, but the
            // mounted inode can still be updated safely and kept private.
            let result = update_mounted_auth(&path, &bytes, &error);
            let _ = std::fs::remove_file(&temporary);
            result
        }
        Err(error) => {
            let _ = std::fs::remove_file(&temporary);
            Err(format!("saving {}: {error}", path.display()))
        }
    }
}

fn update_mounted_auth(
    path: &std::path::Path,
    bytes: &[u8],
    replace_error: &std::io::Error,
) -> Result<(), String> {
    use std::io::Write as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|error| {
            format!(
                "saving {}: {replace_error}; updating mount: {error}",
                path.display()
            )
        })?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(|error| {
            format!(
                "saving {}: {replace_error}; securing mount: {error}",
                path.display()
            )
        })?;
    file.set_len(0).map_err(|error| {
        format!(
            "saving {}: {replace_error}; truncating mount: {error}",
            path.display()
        )
    })?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| {
            format!(
                "saving {}: {replace_error}; updating mount: {error}",
                path.display()
            )
        })
}

fn jwt_claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn account_id(id_token: &str) -> Option<String> {
    let claims = jwt_claims(id_token)?;
    claims
        .get("chatgpt_account_id")
        .or_else(|| claims.pointer("/https:~1~1api.openai.com~1auth/chatgpt_account_id"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn current_openai_auth(agent: &ureq::Agent) -> Result<OpenAiAuth, String> {
    let auth = load_openai_auth()?;
    let expiring = jwt_claims(&auth.access_token)
        .and_then(|claims| claims.get("exp").and_then(Value::as_u64))
        .is_some_and(|expires| {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            expires <= now + 120
        });
    if !expiring {
        return Ok(auth);
    }
    refresh_openai_auth(agent, &auth)
}

fn refresh_openai_auth(agent: &ureq::Agent, prior: &OpenAiAuth) -> Result<OpenAiAuth, String> {
    let mut response = agent
        .post(&format!("{OPENAI_ISSUER}/oauth/token"))
        .send_form([
            ("grant_type", "refresh_token"),
            ("client_id", OPENAI_CLIENT_ID),
            ("refresh_token", prior.refresh_token.as_str()),
        ])
        .map_err(|error| format!("refreshing OpenAI OAuth: {error}"))?;
    let value: Value = serde_json::from_str(
        &read_bounded_body(response.body_mut())
            .map_err(|error| format!("refreshing OpenAI OAuth: {error}"))?,
    )
    .map_err(|error| format!("refreshing OpenAI OAuth: {error}"))?;
    let access_token = required_text(&value, "access_token")?;
    let id_token = value
        .get("id_token")
        .and_then(Value::as_str)
        .unwrap_or(&prior.id_token)
        .to_owned();
    let auth = OpenAiAuth {
        access_token,
        refresh_token: value
            .get("refresh_token")
            .and_then(Value::as_str)
            .unwrap_or(&prior.refresh_token)
            .to_owned(),
        account_id: account_id(&id_token).or_else(|| prior.account_id.clone()),
        id_token,
    };
    save_openai_auth(&auth)?;
    Ok(auth)
}

/// Clamp a server-supplied poll interval into 1..=30s. The endpoint can claim
/// anything; an unbounded value would sleep past the 15-minute login window,
/// wedge `login_active` forever, and leak the login thread.
fn poll_interval(value: &Value) -> u64 {
    value
        .get("interval")
        .and_then(|value| {
            value
                .as_str()
                .and_then(|text| text.parse().ok())
                .or_else(|| value.as_u64())
        })
        .unwrap_or(5)
        .clamp(1, 30)
}

fn openai_login(
    agent: &ureq::Agent,
    events: &smithay::reexports::calloop::channel::Sender<Message>,
) -> Result<(), String> {
    let mut response = agent
        .post(&format!("{OPENAI_ISSUER}/api/accounts/deviceauth/usercode"))
        .header("Content-Type", "application/json")
        .send(format!(r#"{{"client_id":"{OPENAI_CLIENT_ID}"}}"#))
        .map_err(|error| format!("starting OpenAI OAuth: {error}"))?;
    let value: Value = serde_json::from_str(
        &read_bounded_body(response.body_mut())
            .map_err(|error| format!("starting OpenAI OAuth: {error}"))?,
    )
    .map_err(|error| format!("starting OpenAI OAuth: {error}"))?;
    let device_auth_id = required_text(&value, "device_auth_id")?;
    let user_code = value
        .get("user_code")
        .or_else(|| value.get("usercode"))
        .and_then(Value::as_str)
        .ok_or_else(|| "OpenAI OAuth response has no user code".to_owned())?
        .to_owned();
    let interval = poll_interval(&value);
    let verification_url = format!("{OPENAI_ISSUER}/codex/device");
    events
        .send(Message::Auth {
            state: "pending",
            url: Some(verification_url),
            code: Some(user_code.clone()),
            message: None,
        })
        .map_err(|_| "the compositor stopped during OpenAI login".to_owned())?;

    let started = std::time::Instant::now();
    let deadline = Duration::from_secs(15 * 60);
    let code = loop {
        // Serialize with json! rather than hand-quoting: a `to_string().unwrap()`
        // here panicked in the login thread and wedged `login_active` forever
        // because `LoginFinished` was never sent.
        let body = serde_json::json!({
            "device_auth_id": device_auth_id,
            "user_code": user_code,
        })
        .to_string();
        let response = agent
            .post(&format!("{OPENAI_ISSUER}/api/accounts/deviceauth/token"))
            .header("Content-Type", "application/json")
            .send(body);
        match response {
            Ok(mut response) => {
                let body = read_bounded_body(response.body_mut())?;
                break serde_json::from_str::<Value>(&body)
                    .map_err(|error| format!("finishing OpenAI OAuth: {error}"))?;
            }
            Err(ureq::Error::StatusCode(403 | 404)) if started.elapsed() < deadline => {
                // Cap each sleep by the remaining budget so a large interval
                // cannot sleep past the deadline and wedge the login.
                // `saturating_sub`: `elapsed()` advances between the guard
                // and here, and a plain `-` would panic past the deadline.
                let remaining = deadline.saturating_sub(started.elapsed());
                std::thread::sleep(Duration::from_secs(interval).min(remaining));
            }
            Err(error) => return Err(format!("finishing OpenAI OAuth: {error}")),
        }
    };

    let authorization_code = required_text(&code, "authorization_code")?;
    let code_verifier = required_text(&code, "code_verifier")?;
    let redirect_uri = format!("{OPENAI_ISSUER}/deviceauth/callback");
    let mut response = agent
        .post(&format!("{OPENAI_ISSUER}/oauth/token"))
        .send_form([
            ("grant_type", "authorization_code"),
            ("code", authorization_code.as_str()),
            ("redirect_uri", redirect_uri.as_str()),
            ("client_id", OPENAI_CLIENT_ID),
            ("code_verifier", code_verifier.as_str()),
        ])
        .map_err(|error| format!("exchanging OpenAI OAuth code: {error}"))?;
    let tokens: Value = serde_json::from_str(
        &read_bounded_body(response.body_mut())
            .map_err(|error| format!("exchanging OpenAI OAuth code: {error}"))?,
    )
    .map_err(|error| format!("exchanging OpenAI OAuth code: {error}"))?;
    let id_token = required_text(&tokens, "id_token")?;
    save_openai_auth(&OpenAiAuth {
        access_token: required_text(&tokens, "access_token")?,
        refresh_token: required_text(&tokens, "refresh_token")?,
        account_id: account_id(&id_token),
        id_token,
    })
}

fn required_text(value: &Value, key: &str) -> Result<String, String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("OpenAI OAuth response has no {key}"))
}

fn parse(provider: crate::config::AiProvider, body: &str) -> Result<Usage, String> {
    let value: Value = serde_json::from_str(body).map_err(|error| error.to_string())?;
    match provider {
        crate::config::AiProvider::Claude => {
            let primary = number(&value, &["five_hour", "utilization"]).map(percent);
            let secondary = number(&value, &["seven_day", "utilization"]).map(percent);
            if primary.is_none() && secondary.is_none() {
                return Err("Claude usage response has no usage windows".to_owned());
            }
            Ok(Usage {
                provider: provider.name().to_owned(),
                primary,
                secondary,
                remaining: None,
                primary_seconds: Some(5 * 60 * 60),
                secondary_seconds: Some(7 * 24 * 60 * 60),
                primary_reset: text(&value, &["five_hour", "resets_at"]),
                secondary_reset: text(&value, &["seven_day", "resets_at"]),
            })
        }
        crate::config::AiProvider::Openai => {
            let limits = value.get("rate_limit").unwrap_or(&value);
            let primary = number(limits, &["primary_window", "used_percent"]).map(percent);
            let secondary = number(limits, &["secondary_window", "used_percent"]).map(percent);
            if primary.is_none() && secondary.is_none() {
                return Err("OpenAI usage response has no usage windows".to_owned());
            }
            Ok(Usage {
                provider: provider.name().to_owned(),
                primary,
                secondary,
                remaining: None,
                primary_seconds: integer(limits, &["primary_window", "limit_window_seconds"]),
                secondary_seconds: integer(limits, &["secondary_window", "limit_window_seconds"]),
                primary_reset: text(limits, &["primary_window", "reset_at"]),
                secondary_reset: text(limits, &["secondary_window", "reset_at"]),
            })
        }
        crate::config::AiProvider::Openrouter => {
            let data = value.get("data").unwrap_or(&value);
            let total = number(data, &["total_credits"]);
            let used = number(data, &["total_usage"]);
            let remaining = total
                .zip(used)
                // `total - used` overflows to `inf` for two huge finite
                // operands, and `inf` serializes as `null`, which the shell
                // reads as "no value" and blanks the widget. Clamp to the
                // credit total: it is the most the balance can be worth.
                .map(|(total, used)| (total - used).clamp(0.0, total.max(0.0)))
                .ok_or_else(|| "OpenRouter usage response has no credit totals".to_owned())?;
            Ok(Usage {
                provider: provider.name().to_owned(),
                primary: None,
                secondary: None,
                remaining: Some(remaining),
                primary_seconds: None,
                secondary_seconds: None,
                primary_reset: None,
                secondary_reset: None,
            })
        }
    }
}

fn at<'a>(value: &'a Value, path: &[&str]) -> Option<&'a Value> {
    path.iter().try_fold(value, |value, key| value.get(key))
}

fn number(value: &Value, path: &[&str]) -> Option<f64> {
    at(value, path)?.as_f64().filter(|value| value.is_finite())
}

/// Percentages the bar draws: clamp to the displayable range so a provider
/// reporting an impossible value cannot make the widget render "250%".
fn percent(value: f64) -> f64 {
    value.clamp(0.0, 100.0)
}

/// `Number.MAX_SAFE_INTEGER`: the widest integer a JavaScript number holds
/// exactly. Durations cross the socket as `u64` but the shell reads them as
/// JSON numbers, so anything above this loses precision at the other end.
const JS_MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

fn integer(value: &Value, path: &[&str]) -> Option<u64> {
    at(value, path)?
        .as_u64()
        .map(|value| value.min(JS_MAX_SAFE_INTEGER))
}

fn text(value: &Value, path: &[&str]) -> Option<String> {
    let value = at(value, path)?;
    value
        .as_str()
        .map(str::to_owned)
        .or_else(|| value.as_i64().map(|number| number.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AiProvider;

    #[test]
    fn mounted_openai_auth_is_updated_in_place_and_kept_private() {
        use std::os::unix::fs::PermissionsExt as _;

        let path = std::env::temp_dir().join(format!(
            "viewport-mounted-openai-auth-{}",
            std::process::id()
        ));
        std::fs::write(&path, b"").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let replace_error = std::io::Error::from_raw_os_error(libc::EBUSY);

        update_mounted_auth(&path, br#"{"access_token":"token"}"#, &replace_error).unwrap();

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            r#"{"access_token":"token"}"#
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn openai_account_id_comes_from_the_namespaced_id_token_claim() {
        let claims = serde_json::json!({
            "https://api.openai.com/auth": { "chatgpt_account_id": "acct-123" }
        });
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&claims).unwrap());
        assert_eq!(
            account_id(&format!("header.{payload}.signature")).as_deref(),
            Some("acct-123")
        );
    }

    #[test]
    fn claude_windows_are_normalized() {
        let usage = parse(
            AiProvider::Claude,
            r#"{"five_hour":{"utilization":42.5,"resets_at":"2026-08-26T12:00:00Z"},"seven_day":{"utilization":18}}"#,
        )
        .unwrap();
        assert_eq!(usage.primary, Some(42.5));
        assert_eq!(usage.secondary, Some(18.0));
        assert_eq!(usage.primary_reset.as_deref(), Some("2026-08-26T12:00:00Z"));
    }

    #[test]
    fn openai_windows_are_normalized() {
        let usage = parse(
            AiProvider::Openai,
            r#"{"rate_limit":{"primary_window":{"used_percent":12,"reset_at":1787745600},"secondary_window":{"used_percent":34}}}"#,
        )
        .unwrap();
        assert_eq!(usage.primary, Some(12.0));
        assert_eq!(usage.secondary, Some(34.0));
        assert_eq!(usage.primary_reset.as_deref(), Some("1787745600"));
    }

    #[test]
    fn openrouter_reports_credits_left() {
        let usage = parse(
            AiProvider::Openrouter,
            r#"{"data":{"total_credits":20,"total_usage":7.25}}"#,
        )
        .unwrap();
        assert_eq!(usage.remaining, Some(12.75));
    }

    #[test]
    fn successful_bodies_without_usage_are_not_good_samples() {
        for provider in [
            AiProvider::Claude,
            AiProvider::Openai,
            AiProvider::Openrouter,
        ] {
            assert!(parse(provider, r#"{"error":"schema changed"}"#).is_err());
        }
    }

    const TEST_SECRET: &str = "viewport-test-secret-sentinel";

    fn test_agent() -> ureq::Agent {
        ureq::Agent::config_builder()
            .timeout_global(Some(REQUEST_TIMEOUT))
            .build()
            .into()
    }

    fn sample_usage(provider: &str, primary: f64) -> Usage {
        Usage {
            provider: provider.to_owned(),
            primary: Some(primary),
            secondary: None,
            remaining: None,
            primary_seconds: None,
            secondary_seconds: None,
            primary_reset: None,
            secondary_reset: None,
        }
    }

    /// Set a credential variable for a test. SAFETY: the variable names below
    /// are unique to this module, nothing else in the test binary reads them,
    /// and every test clears the variables it sets.
    fn set_test_env(name: &str, value: &str) {
        unsafe { std::env::set_var(name, value) }
    }

    fn clear_test_env(name: &str) {
        unsafe { std::env::remove_var(name) }
    }

    /// An account whose credential lookup fails before any network call:
    /// naming an env var that is unset also skips the provider login file,
    /// so `fetch` errors immediately and `refresh` must fall back.
    fn failing_account(provider: AiProvider) -> Account {
        const UNSET_ENV: &str = "VIEWPORT_TEST_UNSET_TOKEN_ENV_7CEB2C98";
        clear_test_env(UNSET_ENV);
        Account {
            provider,
            token_env: Some(UNSET_ENV.to_owned()),
            account_id_env: None,
        }
    }

    #[test]
    fn credential_env_names_reach_the_environment_but_never_the_wire() {
        const TOKEN_ENV: &str = "VIEWPORT_TEST_CLAUDE_TOKEN_ENV_7CEB2C98";
        const ACCOUNT_ENV: &str = "VIEWPORT_TEST_CLAUDE_ACCOUNT_ENV_7CEB2C98";
        let widget = crate::config::BarWidgetConfig::Ai {
            provider: AiProvider::Claude,
            token_env: Some(TOKEN_ENV.to_owned()),
            account_id_env: Some(ACCOUNT_ENV.to_owned()),
        };
        // The compositor keeps the names so the provider lookup can reach
        // the process environment on every poll.
        let acct = account(&widget).expect("ai widget yields an account");
        assert_eq!(acct.token_env.as_deref(), Some(TOKEN_ENV));
        assert_eq!(acct.account_id_env.as_deref(), Some(ACCOUNT_ENV));
        assert!(account(&crate::config::BarWidgetConfig::Volume).is_none());

        set_test_env(TOKEN_ENV, TEST_SECRET);
        let (token, _, _) = credentials(&test_agent(), &acct).unwrap();
        clear_test_env(TOKEN_ENV);
        assert_eq!(token, TEST_SECRET);

        // Neither the env names nor the secret value cross into anything
        // serialized for the shell: the usage snapshot, the `ai.usage`
        // event carrying it, or the `ai` bar widget naming the provider.
        let usage = parse(AiProvider::Claude, r#"{"five_hour":{"utilization":10}}"#).unwrap();
        let usage_wire = serde_json::to_string(&usage).unwrap();
        let event_wire =
            serde_json::to_string(&viewport_ipc::Event::AiUsage { usage: vec![usage] }).unwrap();
        let widget_wire = serde_json::to_string(&viewport_ipc::event::BarWidget::Ai {
            provider: AiProvider::Claude.name().to_owned(),
        })
        .unwrap();
        for wire in [&usage_wire, &event_wire, &widget_wire] {
            assert!(!wire.contains(TOKEN_ENV), "env name leaked: {wire}");
            assert!(!wire.contains(ACCOUNT_ENV), "env name leaked: {wire}");
            assert!(!wire.contains(TEST_SECRET), "secret leaked: {wire}");
        }
        assert!(widget_wire.contains("\"provider\":\"claude\""));
    }

    #[test]
    fn openai_account_id_env_name_reaches_the_environment_but_not_the_wire() {
        const TOKEN_ENV: &str = "VIEWPORT_TEST_OPENAI_TOKEN_ENV_7CEB2C98";
        const ACCOUNT_ENV: &str = "VIEWPORT_TEST_OPENAI_ACCOUNT_ENV_7CEB2C98";
        const ACCOUNT_SENTINEL: &str = "viewport-test-account-sentinel";
        let widget = crate::config::BarWidgetConfig::Ai {
            provider: AiProvider::Openai,
            token_env: Some(TOKEN_ENV.to_owned()),
            account_id_env: Some(ACCOUNT_ENV.to_owned()),
        };
        let acct = account(&widget).expect("ai widget yields an account");

        set_test_env(TOKEN_ENV, TEST_SECRET);
        set_test_env(ACCOUNT_ENV, ACCOUNT_SENTINEL);
        let (token, account_id, _) = credentials(&test_agent(), &acct).unwrap();
        clear_test_env(TOKEN_ENV);
        clear_test_env(ACCOUNT_ENV);
        assert_eq!(token, TEST_SECRET);
        assert_eq!(account_id.as_deref(), Some(ACCOUNT_SENTINEL));

        let usage = parse(
            AiProvider::Openai,
            r#"{"rate_limit":{"primary_window":{"used_percent":12}}}"#,
        )
        .unwrap();
        let wire = serde_json::to_string(&usage).unwrap();
        assert!(!wire.contains(TOKEN_ENV), "env name leaked: {wire}");
        assert!(!wire.contains(ACCOUNT_ENV), "env name leaked: {wire}");
        assert!(!wire.contains(TEST_SECRET), "secret leaked: {wire}");
        assert!(
            !wire.contains(ACCOUNT_SENTINEL),
            "account id leaked: {wire}"
        );
    }

    #[test]
    fn provider_error_keeps_the_last_known_usage() {
        let agent = test_agent();
        let previous = vec![
            sample_usage("claude", 42.0),
            sample_usage("openrouter", 0.0),
        ];
        let accounts = vec![
            failing_account(AiProvider::Claude),
            failing_account(AiProvider::Openrouter),
        ];
        // A failed refresh leaves the last drawn values standing.
        assert_eq!(refresh(&agent, &accounts, &previous, false), previous);
        // With nothing known there is still nothing to draw.
        assert!(refresh(&agent, &accounts, &[], false).is_empty());
        // Another provider's last value is never misattributed.
        assert!(refresh(&agent, &accounts, &[sample_usage("openai", 1.0)], false).is_empty());
        // Removing the widget on a config reload removes its value too.
        assert!(refresh(&agent, &[], &previous, false).is_empty());
    }

    #[test]
    fn openai_login_keeps_the_last_known_usage() {
        let previous = vec![sample_usage("openai", 12.0)];
        let accounts = vec![failing_account(AiProvider::Openai)];
        assert_eq!(refresh(&test_agent(), &accounts, &previous, true), previous);
    }

    #[test]
    fn percents_clamp_to_the_displayable_range() {
        let usage = parse(
            AiProvider::Claude,
            r#"{"five_hour":{"utilization":250},"seven_day":{"utilization":-25}}"#,
        )
        .unwrap();
        assert_eq!(usage.primary, Some(100.0));
        assert_eq!(usage.secondary, Some(0.0));

        let usage = parse(
            AiProvider::Openai,
            r#"{"rate_limit":{"primary_window":{"used_percent":1e308},"secondary_window":{"used_percent":-1e308}}}"#,
        )
        .unwrap();
        assert_eq!(usage.primary, Some(100.0));
        assert_eq!(usage.secondary, Some(0.0));
    }

    #[test]
    fn openrouter_remaining_clamps_hostile_credits() {
        // Negative usage must not invent credits beyond the total.
        let usage = parse(
            AiProvider::Openrouter,
            r#"{"data":{"total_credits":20,"total_usage":-5}}"#,
        )
        .unwrap();
        assert_eq!(usage.remaining, Some(20.0));

        // Overspending still floors at zero.
        let usage = parse(
            AiProvider::Openrouter,
            r#"{"data":{"total_credits":20,"total_usage":50}}"#,
        )
        .unwrap();
        assert_eq!(usage.remaining, Some(0.0));

        // Two huge finite operands must not subtract to infinity, which
        // serde would write to the shell as null.
        let usage = parse(
            AiProvider::Openrouter,
            r#"{"data":{"total_credits":1e308,"total_usage":-1e308}}"#,
        )
        .unwrap();
        assert_eq!(usage.remaining, Some(1e308));
        assert!(usage.remaining.is_some_and(f64::is_finite));
        let wire = serde_json::to_string(&usage).unwrap();
        assert!(
            !wire.contains("null"),
            "non-finite remaining serialized as null: {wire}"
        );
    }

    #[test]
    fn unrepresentable_provider_numbers_reject_the_body() {
        // `1e400` is valid JSON but not representable as f64, so serde_json
        // refuses the body: no usage is invented, and `refresh` keeps the
        // provider's last good value.
        assert!(parse(
            AiProvider::Claude,
            r#"{"five_hour":{"utilization":1e400},"seven_day":{"utilization":10}}"#,
        )
        .is_err());
        // A quoted number is not a number either.
        assert_eq!(
            number(&serde_json::json!({"utilization": "250"}), &["utilization"]),
            None
        );
    }

    #[test]
    fn window_seconds_clamp_to_the_javascript_safe_integer() {
        let usage = parse(
            AiProvider::Openai,
            r#"{"rate_limit":{"primary_window":{"used_percent":12,"limit_window_seconds":18446744073709551615},"secondary_window":{"used_percent":34,"limit_window_seconds":3600}}}"#,
        )
        .unwrap();
        assert_eq!(usage.primary_seconds, Some(9_007_199_254_740_991));
        assert_eq!(usage.secondary_seconds, Some(3600));
    }

    #[test]
    fn poll_interval_clamps_hostile_values() {
        assert_eq!(
            poll_interval(&serde_json::json!({"interval": u64::MAX})),
            30
        );
        assert_eq!(poll_interval(&serde_json::json!({"interval": "0"})), 1);
        assert_eq!(poll_interval(&serde_json::json!({"interval": "-5"})), 5);
        assert_eq!(poll_interval(&serde_json::json!({})), 5);
    }
}
