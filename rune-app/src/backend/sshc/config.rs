//! Port of sshconfig.go and `endpoint` from scanner.go: OpenSSH itself applies Host, Match
//! and Include rules through `ssh -G`. No shell is used.

use super::Connection;
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Resolves `c` through the user's SSH config with `ssh -G`, as the Go app does: the alias
/// becomes the real host name, and the user, port, identity files, IdentitiesOnly and
/// IdentityAgent are filled in. A user or port already set in `c` wins over the config.
pub fn resolve(c: &Connection) -> Result<Connection, String> {
    resolve_with_config(c, None)
}

/// [`resolve`] reading `config_file` (`ssh -F`) instead of the user's own config.
pub fn resolve_with_config(c: &Connection, config_file: Option<&Path>) -> Result<Connection, String> {
    let mut target = resolve_single(c, config_file)?;
    if let Some(jump) = target.jump.take() {
        let hop = resolve_single(&jump, config_file)?;
        if hop.jump.is_some() {
            return Err("Only one SSH jump host is supported.".into());
        }
        target.jump = Some(Box::new(hop));
    }
    Ok(target)
}

fn resolve_single(c: &Connection, config_file: Option<&Path>) -> Result<Connection, String> {
    let host = c.host.trim();
    if host.is_empty()
        || host.starts_with('-')
        || host.contains(['/', '\\', '\0', '\r', '\n', '\t', ' '])
    {
        return Err("Enter a valid SSH host or config alias.".into());
    }
    let mut cmd = Command::new("ssh");
    cmd.arg("-G");
    if let Some(file) = config_file {
        cmd.arg("-F").arg(file);
    }
    if !c.user.is_empty() {
        cmd.arg("-l").arg(&c.user);
    }
    if !c.port.is_empty() {
        cmd.arg("-p").arg(&c.port);
    }
    cmd.arg("--").arg(host);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    hide_window(&mut cmd);
    let (status, out, err) = run_with_timeout(cmd, Duration::from_secs(10))
        .map_err(|e| format!("could not read SSH configuration using ssh -G: {e}"))?;
    if !status.success() {
        let err = String::from_utf8_lossy(&err);
        let err = err.trim();
        if !err.is_empty() {
            return Err(format!("could not read SSH configuration: {err}"));
        }
        return Err(format!("could not read SSH configuration using ssh -G: {status}"));
    }
    apply_ssh_config(c, &String::from_utf8_lossy(&out))
}

#[cfg(windows)]
fn hide_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_window(_: &mut Command) {}

/// Runs `cmd`, reading its output on threads so a full pipe cannot stall it, and kills it
/// after `limit`.
fn run_with_timeout(
    mut cmd: Command,
    limit: Duration,
) -> std::io::Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>)> {
    let mut child = cmd.spawn()?;
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let out = std::thread::spawn(move || {
        let mut b = Vec::new();
        if let Some(s) = stdout.as_mut() {
            let _ = s.read_to_end(&mut b);
        }
        b
    });
    let err = std::thread::spawn(move || {
        let mut b = Vec::new();
        if let Some(s) = stderr.as_mut() {
            let _ = s.read_to_end(&mut b);
        }
        b
    });
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "ssh -G did not finish in time",
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    Ok((status, out.join().unwrap_or_default(), err.join().unwrap_or_default()))
}

/// Applies `ssh -G` output to `c`. Port of applySSHConfig.
pub(crate) fn apply_ssh_config(c: &Connection, text: &str) -> Result<Connection, String> {
    let mut c = c.clone();
    let mut values: HashMap<String, Vec<String>> = HashMap::new();
    for line in text.lines() {
        if let Some(i) = line.find(' ')
            && i > 0
        {
            values
                .entry(line[..i].to_ascii_lowercase())
                .or_default()
                .push(line[i + 1..].trim().to_string());
        }
    }
    let first = |key: &str| -> String {
        values.get(key).and_then(|v| v.first()).cloned().unwrap_or_default()
    };
    let jump=first("proxyjump");
    if !jump.is_empty() && !jump.eq_ignore_ascii_case("none") {
        let (user, host) = jump.split_once('@').unwrap_or(("", &jump));
        let (host, port) = if host.ends_with(']') { (host, "") } else { host.rsplit_once(':').unwrap_or((host, "")) };
        let host = host.trim_matches(['[', ']']);
        if host.is_empty()
            || host.starts_with('-')
            || !host.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-:".contains(&c))
            || !user.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        {
            return Err("Use one SSH jump host in [user@]host[:port] form.".into());
        }
        let hop = Connection { host: host.into(), port: port.into(), user: user.into(), ..Default::default() };
        endpoint(&hop)?;
        c.jump = Some(Box::new(hop));
    }
    for key in ["proxycommand"] {
        let v = first(key);
        if !v.is_empty() && !v.eq_ignore_ascii_case("none") {
            return Err(format!("SSH config uses {key}, which this version does not support."));
        }
    }
    let h = first("hostname");
    if !h.is_empty() {
        c.host = h;
    }
    if c.user.is_empty() {
        c.user = first("user");
    }
    if c.port.is_empty() {
        c.port = first("port");
    }
    endpoint(&c)?;
    if c.user.is_empty() {
        return Err("The SSH config did not specify a username.".into());
    }
    c.identity_files = values
        .get("identityfile")
        .map(|files| {
            files
                .iter()
                .filter(|p| !p.eq_ignore_ascii_case("none"))
                .map(|p| expand_identity(p, &c))
                .collect()
        })
        .unwrap_or_default();
    c.identities_only = first("identitiesonly").eq_ignore_ascii_case("yes");
    c.agent_path = first("identityagent");
    if !c.agent_path.is_empty()
        && c.agent_path != "SSH_AUTH_SOCK"
        && !c.agent_path.eq_ignore_ascii_case("none")
    {
        if let Some(name) = c.agent_path.strip_prefix('$') {
            let name = name.to_string();
            match std::env::var(&name) {
                Ok(value) if !value.is_empty() => c.agent_path = value,
                _ => {
                    return Err(format!(
                        "SSH config IdentityAgent references unset environment variable {name}"
                    ));
                }
            }
        } else {
            c.agent_path = expand_identity(&c.agent_path, &c);
        }
    }
    Ok(c)
}

/// Expands `~` and the `%d %h %r %p %u %%` tokens of an IdentityFile or IdentityAgent path.
pub(crate) fn expand_identity(p: &str, c: &Connection) -> String {
    let home = dirs::home_dir()
        .map(|h| h.to_string_lossy().into_owned())
        .unwrap_or_default();
    let local = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default();
    let p = if p == "~" {
        home.clone()
    } else if let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
        Path::new(&home).join(rest).to_string_lossy().into_owned()
    } else {
        p.to_string()
    };
    let mut out = String::with_capacity(p.len());
    let mut chars = p.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '%' {
            out.push(ch);
            continue;
        }
        let replacement = match chars.peek() {
            Some('%') => Some("%"),
            Some('d') => Some(home.as_str()),
            Some('h') => Some(c.host.as_str()),
            Some('r') => Some(c.user.as_str()),
            Some('p') => Some(c.port.as_str()),
            Some('u') => Some(local.as_str()),
            _ => None,
        };
        match replacement {
            Some(r) => {
                out.push_str(r);
                chars.next();
            }
            None => out.push('%'),
        }
    }
    out
}

/// The `host:port` address to dial (`[v6]:port` for IPv6), with port 22 when none is set.
/// It is also the name host keys are checked and saved under.
pub fn endpoint(c: &Connection) -> Result<String, String> {
    let host = c.host.trim();
    let port = c.port.trim();
    if host.is_empty() || host.contains(['/', '\\', '\0', '\r', '\n']) {
        return Err("Enter a valid host name or IP address.".into());
    }
    let port = if port.is_empty() { "22" } else { port };
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) || port.parse::<u16>().is_err() {
        return Err("Enter a valid SSH port.".into());
    }
    Ok(join_host_port(host.trim_matches(['[', ']']), port))
}

/// Go's net.JoinHostPort.
pub(crate) fn join_host_port(host: &str, port: &str) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_ssh_config_reads_values() {
        let c = apply_ssh_config(
            &Connection { host: "alias".into(), ..Default::default() },
            "hostname actual.example\nuser remote\nport 2205\nidentityfile ~/.ssh/id_ed25519\nidentitiesonly yes\n",
        )
        .unwrap();
        assert_eq!(c.host, "actual.example");
        assert_eq!(c.user, "remote");
        assert_eq!(c.port, "2205");
        assert!(c.identities_only);
        assert_eq!(c.identity_files.len(), 1);
        assert!(!c.identity_files[0].starts_with('~'));
        let target = apply_ssh_config(
            &Connection { password: "destination".into(), ..Default::default() },
            "hostname internal\nuser abc\nproxyjump ops@jump.example:2222\n",
        )
        .unwrap();
        let hop = target.jump.unwrap();
        assert_eq!(hop.host, "jump.example");
        assert_eq!(hop.port, "2222");
        assert_eq!(hop.user, "ops");
        assert!(hop.password.is_empty());
        for s in ["proxycommand ssh other"] {
            let text = format!("hostname actual.example\nuser remote\nport 22\n{s}\n");
            let err = apply_ssh_config(&Connection { host: "alias".into(), ..Default::default() }, &text)
                .unwrap_err();
            assert!(err.contains("does not support"), "accepted unsupported {s}: {err}");
        }
        // "none" disables a proxy and an identity file.
        let c = apply_ssh_config(
            &Connection { host: "alias".into(), user: "me".into(), ..Default::default() },
            "hostname h\nuser other\nport 22\nproxyjump none\nidentityfile none\nidentityagent none\n",
        )
        .unwrap();
        assert_eq!(c.user, "me", "a user given by the window wins");
        assert!(c.identity_files.is_empty());
        assert_eq!(c.agent_path, "none");
    }

    #[test]
    fn apply_ssh_config_validates() {
        let base = Connection { host: "alias".into(), ..Default::default() };
        assert_eq!(
            apply_ssh_config(&base, "hostname h\nport 22\n").unwrap_err(),
            "The SSH config did not specify a username."
        );
        assert_eq!(
            apply_ssh_config(&base, "hostname h\nuser u\nport 99999\n").unwrap_err(),
            "Enter a valid SSH port."
        );
        let err = apply_ssh_config(
            &base,
            "hostname h\nuser u\nport 22\nidentityagent $KAMKM_SURELY_UNSET_VARIABLE\n",
        )
        .unwrap_err();
        assert_eq!(
            err,
            "SSH config IdentityAgent references unset environment variable KAMKM_SURELY_UNSET_VARIABLE"
        );
    }

    #[test]
    fn expands_tokens() {
        let c = Connection { host: "h.example".into(), user: "bob".into(), port: "2200".into(), ..Default::default() };
        assert_eq!(expand_identity("/k/%h-%r-%p-%%", &c), "/k/h.example-bob-2200-%");
        assert_eq!(expand_identity("/k/%x", &c), "/k/%x");
        let home = dirs::home_dir().unwrap().to_string_lossy().into_owned();
        assert_eq!(expand_identity("~", &c), home);
        assert!(expand_identity("~/.ssh/id", &c).starts_with(&home));
        assert_eq!(expand_identity("%d/x", &c), format!("{home}/x"));
    }

    #[test]
    fn endpoints() {
        let c = |host: &str, port: &str| Connection { host: host.into(), port: port.into(), ..Default::default() };
        assert_eq!(endpoint(&c("example.com", "")).unwrap(), "example.com:22");
        assert_eq!(endpoint(&c(" example.com ", "2222")).unwrap(), "example.com:2222");
        assert_eq!(endpoint(&c("[::1]", "22")).unwrap(), "[::1]:22");
        assert_eq!(endpoint(&c("::1", "2")).unwrap(), "[::1]:2");
        assert_eq!(endpoint(&c("", "22")).unwrap_err(), "Enter a valid host name or IP address.");
        assert_eq!(endpoint(&c("a/b", "22")).unwrap_err(), "Enter a valid host name or IP address.");
        assert_eq!(endpoint(&c("a", "x")).unwrap_err(), "Enter a valid SSH port.");
        assert_eq!(endpoint(&c("a", "70000")).unwrap_err(), "Enter a valid SSH port.");
    }

    #[test]
    fn resolve_rejects_bad_hosts() {
        for host in ["", "-oProxyCommand=x", "a b", "a/b", "a\\b"] {
            let err = resolve(&Connection { host: host.into(), ..Default::default() }).unwrap_err();
            assert_eq!(err, "Enter a valid SSH host or config alias.");
        }
    }

    /// Port of TestOpenSSHConfigResolution: Include, Host and overrides through real OpenSSH.
    #[test]
    fn openssh_config_resolution() {
        if cfg!(windows) {
            // Windows OpenSSH rejects the ACLs of temporary files; exercised on Linux.
            return;
        }
        if Command::new("ssh").arg("-V").output().is_err() {
            return; // OpenSSH not installed
        }
        let dir = std::env::temp_dir().join(format!("sshc-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let included = dir.join("included");
        std::fs::write(&included, "Host buildbox\n  HostName build.example\n  User deploy\n  Port 2224\n").unwrap();
        let config = dir.join("config");
        std::fs::write(
            &config,
            format!("Include {}\nHost *\n  IdentityFile ~/.ssh/example_key\n", included.display()),
        )
        .unwrap();
        let c = resolve_with_config(&Connection { host: "buildbox".into(), ..Default::default() }, Some(&config)).unwrap();
        assert_eq!((c.host.as_str(), c.user.as_str(), c.port.as_str()), ("build.example", "deploy", "2224"));
        assert!(!c.identity_files.is_empty());
        let c = resolve_with_config(
            &Connection { host: "buildbox".into(), user: "override".into(), port: "2022".into(), ..Default::default() },
            Some(&config),
        )
        .unwrap();
        assert_eq!((c.user.as_str(), c.port.as_str()), ("override", "2022"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
