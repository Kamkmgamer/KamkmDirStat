//! Port of auth.go and agent_unix.go / agent_windows.go: password, a chosen private key
//! with its passphrase, or the SSH agent's keys plus the config's unencrypted identity
//! files, with IdentitiesOnly filtering. The plan is prepared before connecting; keys are
//! only offered, and the agent only asked to sign, after the host key has been accepted.

use super::Connection;
use russh::client::Handle;
use russh::keys::agent::AgentIdentity;
use russh::keys::agent::client::{AgentClient, AgentStream};
use russh::keys::{HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKey, PublicKeyBase64};
use std::sync::Arc;
use std::time::Duration;

pub(crate) type Agent = AgentClient<Box<dyn AgentStream + Send + Unpin + 'static>>;

/// How to authenticate, worked out before connecting.
pub(crate) enum AuthPlan {
    Password(String),
    Keys {
        agent: Option<Agent>,
        /// The agent's keys, after IdentitiesOnly filtering.
        agent_keys: Vec<PublicKey>,
        /// Keys loaded from files, not already in the agent.
        files: Vec<Arc<PrivateKey>>,
    },
}

/// Port of authMethods.
pub(crate) async fn auth_plan(c: &Connection) -> Result<AuthPlan, String> {
    if c.method == "password" || c.method.is_empty() && !c.password.is_empty() {
        if c.password.is_empty() {
            return Err("Enter an SSH password.".into());
        }
        return Ok(AuthPlan::Password(c.password.clone()));
    }
    if c.method == "key" || c.method.is_empty() && !c.key_file.is_empty() {
        if c.key_file.is_empty() {
            return Err("Enter a private key path.".into());
        }
        let text = std::fs::read(&c.key_file).map_err(|e| format!("read private key: {e}"))?;
        let text = String::from_utf8_lossy(&text);
        let passphrase = (!c.passphrase.is_empty()).then_some(c.passphrase.as_str());
        let key = russh::keys::decode_secret_key(&text, passphrase)
            .map_err(|e| format!("read private key: {}", key_error(&e, passphrase.is_some())))?;
        return Ok(AuthPlan::Keys { agent: None, agent_keys: vec![], files: vec![Arc::new(key)] });
    }

    let mut agent = None;
    let mut agent_keys: Vec<PublicKey> = Vec::new();
    let mut agent_err = None;
    if !c.agent_path.eq_ignore_ascii_case("none") {
        match dial_agent(&c.agent_path).await {
            Ok(mut client) => match client.request_identities().await {
                Ok(ids) => {
                    agent_keys = ids
                        .into_iter()
                        .filter_map(|id| match id {
                            AgentIdentity::PublicKey { key, .. } => Some(key),
                            _ => None,
                        })
                        .collect();
                    agent = Some(client);
                }
                Err(e) => agent_err = Some(e.to_string()),
            },
            Err(e) => agent_err = Some(e),
        }
    }
    if c.identities_only {
        let allowed = identity_public_keys(&c.identity_files);
        agent_keys.retain(|k| {
            let blob = k.public_key_bytes();
            allowed.iter().any(|a| *a == blob)
        });
    }
    let mut key_err = None;
    let mut files = Vec::new();
    for file in &c.identity_files {
        let Ok(text) = std::fs::read(file) else {
            continue;
        };
        let key = match russh::keys::decode_secret_key(&String::from_utf8_lossy(&text), None) {
            Ok(k) => k,
            Err(e) => {
                key_err = Some(key_error(&e, false));
                continue;
            }
        };
        let blob = key.public_key().public_key_bytes();
        let duplicate = agent_keys.iter().any(|k| k.public_key_bytes() == blob)
            || files.iter().any(|f: &Arc<PrivateKey>| f.public_key().public_key_bytes() == blob);
        if !duplicate {
            files.push(Arc::new(key));
        }
    }
    if agent_keys.is_empty() && files.is_empty() {
        if let Some(e) = key_err {
            return Err(format!(
                "No usable SSH key found. Add your encrypted key to ssh-agent or select Private key and enter its passphrase: {e}"
            ));
        }
        if let Some(e) = agent_err {
            return Err(format!(
                "No usable SSH key found. Start ssh-agent and add a key, or select a private key: {e}"
            ));
        }
        return Err("No usable SSH key found in the agent or SSH config. Add a key or select Private key.".into());
    }
    if agent_keys.is_empty() {
        agent = None;
    }
    Ok(AuthPlan::Keys { agent, agent_keys, files })
}

/// A key-loading error in the words of Go's x/crypto/ssh where they differ.
fn key_error(e: &russh::keys::Error, had_passphrase: bool) -> String {
    match e {
        russh::keys::Error::KeyIsEncrypted => "ssh: this private key is passphrase protected".into(),
        russh::keys::Error::IO(io) => io.to_string(),
        _ if had_passphrase => format!("{e} (is the passphrase right?)"),
        _ => e.to_string(),
    }
}

/// The public keys of the identity files, from `file.pub` or else the unencrypted key.
fn identity_public_keys(files: &[String]) -> Vec<Vec<u8>> {
    let mut keys = Vec::new();
    for file in files {
        if let Ok(k) = russh::keys::load_public_key(format!("{file}.pub")) {
            keys.push(k.public_key_bytes());
            continue;
        }
        if let Ok(k) = russh::keys::load_secret_key(file, None) {
            keys.push(k.public_key().public_key_bytes());
        }
    }
    keys
}

/// Whether the address names the agent from the environment.
fn from_env(address: &str) -> bool {
    address.is_empty() || address == "SSH_AUTH_SOCK" || address == "$SSH_AUTH_SOCK"
}

const AGENT_TIMEOUT: Duration = Duration::from_secs(3);

/// Opens the agent at `address`: a Unix socket from SSH_AUTH_SOCK by default.
#[cfg(unix)]
pub(crate) async fn dial_agent(address: &str) -> Result<Agent, String> {
    let address = if from_env(address) {
        std::env::var("SSH_AUTH_SOCK").unwrap_or_default()
    } else {
        address.to_string()
    };
    if address.is_empty() {
        return Err("SSH_AUTH_SOCK is not set".into());
    }
    let stream = tokio::time::timeout(AGENT_TIMEOUT, tokio::net::UnixStream::connect(&address))
        .await
        .map_err(|_| format!("dial unix {address}: i/o timeout"))?
        .map_err(|e| format!("dial unix {address}: {e}"))?;
    Ok(AgentClient::connect(stream).dynamic())
}

/// Opens the agent at `address`: SSH_AUTH_SOCK if set, else the Windows OpenSSH agent's
/// pipe. Any `\\.\pipe\` name is opened as a named pipe.
#[cfg(windows)]
pub(crate) async fn dial_agent(address: &str) -> Result<Agent, String> {
    let mut address = if from_env(address) {
        std::env::var("SSH_AUTH_SOCK").unwrap_or_default()
    } else {
        address.to_string()
    };
    if address.is_empty() {
        address = r"\\.\pipe\openssh-ssh-agent".to_string();
    }
    if !address.to_ascii_lowercase().starts_with(r"\\.\pipe\") {
        // Go dials AF_UNIX sockets here too; tokio has no Unix sockets on Windows.
        return Err(format!("dial unix {address}: Unix-socket agents are not supported on Windows; use a named pipe"));
    }
    const ERROR_PIPE_BUSY: i32 = 231;
    let open = async {
        loop {
            match tokio::net::windows::named_pipe::ClientOptions::new().open(&address) {
                Ok(pipe) => return Ok(pipe),
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    tokio::time::sleep(Duration::from_millis(50)).await
                }
                Err(e) => return Err(e),
            }
        }
    };
    let pipe = tokio::time::timeout(AGENT_TIMEOUT, open)
        .await
        .map_err(|_| format!("open {address}: i/o timeout"))?
        .map_err(|e| format!("open {address}: {e}"))?;
    Ok(AgentClient::connect(pipe).dynamic())
}

#[cfg(not(any(unix, windows)))]
pub(crate) async fn dial_agent(_address: &str) -> Result<Agent, String> {
    Err("SSH agents are not supported on this system".into())
}

/// Authenticates with the plan, trying each key in turn as Go's ssh.PublicKeys does.
pub(crate) async fn authenticate<H: russh::client::Handler>(
    handle: &mut Handle<H>,
    user: &str,
    plan: AuthPlan,
) -> Result<(), String> {
    let methods;
    match plan {
        AuthPlan::Password(password) => {
            methods = "none password";
            let r = handle
                .authenticate_password(user, password)
                .await
                .map_err(|e| e.to_string())?;
            if r.success() {
                return Ok(());
            }
        }
        AuthPlan::Keys { mut agent, agent_keys, files } => {
            methods = "none publickey";
            let mut rsa_hash: Option<Option<HashAlg>> = None;
            let mut last_err = None;
            for key in agent_keys {
                let Some(client) = agent.as_mut() else { break };
                let hash = rsa_hash_for(handle, key.algorithm().is_rsa(), &mut rsa_hash).await;
                match handle.authenticate_publickey_with(user, key, hash, client).await {
                    Ok(r) if r.success() => return Ok(()),
                    Ok(_) => {}
                    Err(e) => last_err = Some(e.to_string()),
                }
            }
            for key in files {
                let hash = rsa_hash_for(handle, key.algorithm().is_rsa(), &mut rsa_hash).await;
                match handle
                    .authenticate_publickey(user, PrivateKeyWithHashAlg::new(key, hash))
                    .await
                {
                    Ok(r) if r.success() => return Ok(()),
                    Ok(_) => {}
                    Err(e) => last_err = Some(e.to_string()),
                }
            }
            if let Some(e) = last_err
                && handle.is_closed()
            {
                return Err(e);
            }
        }
    }
    Err(format!(
        "ssh: handshake failed: ssh: unable to authenticate, attempted methods [{methods}], no supported methods remain"
    ))
}

/// The RSA signature hash the server prefers, asked once per connection.
async fn rsa_hash_for<H: russh::client::Handler>(
    handle: &Handle<H>,
    is_rsa: bool,
    cache: &mut Option<Option<HashAlg>>,
) -> Option<HashAlg> {
    if !is_rsa {
        return None;
    }
    if cache.is_none() {
        let best = tokio::time::timeout(Duration::from_secs(5), handle.best_supported_rsa_hash())
            .await
            .ok()
            .and_then(|r| r.ok())
            .flatten()
            .unwrap_or(Some(HashAlg::Sha256));
        *cache = Some(best);
    }
    cache.flatten()
}
