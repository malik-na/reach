//! Omarchy Circle: this person's machines, which all let each other in over SSH
//! with pinned host keys (`omarchy circle`). How they're connected is Circle's
//! business. Reach only asks it for a connection, and listens on no network:
//! `ssh <machine> reach accept` hands the connection to the
//! Reach running there through a socket only its own user can open.

use std::fs::File;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

use rustix::fs::{FlockOperation, OFlags, fcntl_setfl, flock};

/// Firewalls limit how fast one address may open SSH connections (Omarchy's
/// refuses the sixth within 30 seconds), and everything else on Circle shares
/// that limit, so a machine where Reach isn't answering is tried this often.
const RETRY_EVERY: Duration = Duration::from_secs(15);
/// Reaching a machine and logging in to it takes longer than a TCP connect.
const SSH_CONNECT_SECONDS: u32 = 5;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ring {
    /// This machine's name in the ring.
    pub name: String,
    /// Its host key, which is what makes it the same machine under any name.
    pub key: String,
    pub machines: Vec<Machine>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Machine {
    pub name: String,
    pub key: String,
    /// Its .local name on its own network, if it has one.
    pub lan_host: Option<String>,
}

impl Ring {
    pub fn find(&self, key: &str) -> Option<&Machine> {
        self.machines.iter().find(|m| m.key == key)
    }

    /// The key of the machine called `name`, this one included.
    pub fn key_of(&self, name: &str) -> Option<&str> {
        self.all().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, key)| key)
    }

    /// What the machine with `key` is called now, this one included.
    pub fn name_of(&self, key: &str) -> Option<&str> {
        self.all().find(|(_, k)| *k == key).map(|(name, _)| name)
    }

    fn all(&self) -> impl Iterator<Item = (&str, &str)> {
        let others = self.machines.iter().map(|m| (m.name.as_str(), m.key.as_str()));
        std::iter::once((self.name.as_str(), self.key.as_str())).chain(others)
    }
}

/// What Reach needs from Circle.
pub trait Carrier: Send + Sync {
    fn ring(&self) -> Option<Ring>;
    fn listen(&self) -> io::Result<UnixListener>;
    fn connect(&self, machine: &str) -> io::Result<Tunnel>;
    fn retry_every(&self) -> Duration;
}

/// The Circle on this machine.
pub struct Circle;

impl Carrier for Circle {
    fn ring(&self) -> Option<Ring> {
        load()
    }
    fn listen(&self) -> io::Result<UnixListener> {
        listen_at(&socket_path())
    }
    fn connect(&self, machine: &str) -> io::Result<Tunnel> {
        tunnel(ssh(machine, "reach accept"))
    }
    fn retry_every(&self) -> Duration {
        RETRY_EVERY
    }
}

/// Circle keeps its files here whatever XDG_CONFIG_HOME says, since machines
/// coming in over SSH don't know a session's variables.
fn config_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config/omarchy")
}

/// Where Circle lists the machines.
pub fn path() -> PathBuf {
    config_dir().join("circle.json")
}

/// The ring this machine is in, if there's another machine in it.
pub fn load() -> Option<Ring> {
    parse(&std::fs::read_to_string(path()).ok()?)
}

pub fn parse(json: &str) -> Option<Ring> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let text = |v: &serde_json::Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_string);
    let (name, key) = (text(&value["self"]["name"])?, text(&value["self"]["host_key"])?);
    let machines: Vec<Machine> = value["peers"]
        .as_object()?
        .iter()
        .filter(|(name, peer)| valid_name(name) && peer["removed"].as_bool() != Some(true))
        .filter_map(|(name, peer)| {
            Some(Machine {
                name: name.clone(),
                key: text(&peer["host_key"])?,
                lan_host: text(&peer["lan_host"]).filter(|h| h.ends_with(".local")),
            })
        })
        .collect();
    (!machines.is_empty()).then_some(Ring { name, key, machines })
}

/// Ring names go on ssh's command line, so nothing that reads as an option.
fn valid_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn socket_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", rustix::process::getuid().as_raw())));
    dir.join("reach.sock")
}

/// Held for as long as Reach runs, so there's only ever one.
pub fn only_one() -> Result<File, String> {
    let lock = File::create(socket_path().with_extension("lock")).map_err(|e| e.to_string())?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive).map_err(|_| "Reach is already running")?;
    Ok(lock)
}

/// Listen for machines arriving through `reach accept`.
fn listen_at(path: &Path) -> io::Result<UnixListener> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

fn ssh(machine: &str, command: &str) -> Command {
    let mut ssh = Command::new("ssh");
    ssh.arg("-F").arg(config_dir().join("circle").join("ssh_config"));
    for option in [
        "BatchMode=yes",
        // A connection of its own, so nothing else sharing one slows input down.
        "ControlMaster=no",
        "ControlPath=none",
        "IPQoS=ef",
    ] {
        ssh.args(["-o", option]);
    }
    ssh.arg("-o").arg(format!("ConnectTimeout={SSH_CONNECT_SECONDS}"));
    ssh.args(["-T", "--", machine, command]);
    ssh
}

/// A connection to Reach on another machine, and the ssh carrying it.
pub struct Tunnel {
    pub stream: UnixStream,
    child: Option<Child>,
}

fn tunnel(mut command: Command) -> io::Result<Tunnel> {
    let (ours, theirs) = UnixStream::pair()?;
    let input = OwnedFd::from(theirs.try_clone()?);
    let child = command.stdin(input).stdout(OwnedFd::from(theirs)).stderr(Stdio::piped()).spawn()?;
    Ok(Tunnel { stream: ours, child: Some(child) })
}

impl Tunnel {
    /// A connection with no ssh behind it.
    #[cfg(test)]
    pub fn direct(stream: UnixStream) -> Tunnel {
        Tunnel { stream, child: None }
    }

    /// Leave ssh running until the connection closes, then clean up after it.
    pub fn keep(self) -> UnixStream {
        if let Some(mut child) = self.child {
            thread::spawn(move || {
                if let Some(mut stderr) = child.stderr.take() {
                    let _ = io::copy(&mut stderr, &mut io::sink());
                }
                let _ = child.wait();
            });
        }
        self.stream
    }

    /// Give up on it, with ssh's own reason if it had one.
    pub fn fail(self, error: io::Error) -> io::Error {
        let _ = self.stream.shutdown(Shutdown::Both);
        let Some(mut child) = self.child else { return error };
        // When ssh has already quit, killing it does nothing and its reason is there to read.
        let _ = child.kill();
        let _ = child.wait();
        let mut said = vec![];
        if let Some(mut stderr) = child.stderr.take() {
            // Only what's there: a ProxyCommand that outlives ssh keeps this open.
            let _ = fcntl_setfl(&stderr, OFlags::NONBLOCK);
            let _ = stderr.read_to_end(&mut said);
        }
        match String::from_utf8_lossy(&said).lines().rev().map(str::trim).find(|l| !l.is_empty()) {
            Some(reason) => io::Error::other(reason.to_string()),
            None => error,
        }
    }
}

/// Whether Reach answers on another machine, without connecting to it for real.
pub fn check(machine: &str) -> Result<(), String> {
    let out = ssh(machine, "reach accept --check").stdin(Stdio::null()).output().map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    Err(said.lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or("no answer").to_string())
}

/// `reach accept`, run over SSH by another machine: join its connection to the
/// Reach running here.
pub fn accept(check: bool) -> Result<(), String> {
    let stream = UnixStream::connect(socket_path()).map_err(|_| "Reach isn't running there".to_string())?;
    if check {
        return Ok(());
    }
    // Straight to the file descriptors: Rust's stdout holds back anything without a newline.
    let input = File::from(io::stdin().as_fd().try_clone_to_owned().map_err(|e| e.to_string())?);
    let output = File::from(io::stdout().as_fd().try_clone_to_owned().map_err(|e| e.to_string())?);
    let incoming = stream.try_clone().map_err(|e| e.to_string())?;
    thread::spawn(move || {
        let _ = pump(input, &incoming);
        let _ = incoming.shutdown(Shutdown::Both);
    });
    // Either side hanging up is how these end.
    let _ = pump(&stream, output);
    Ok(())
}

fn pump(mut from: impl Read, mut to: impl Write) -> io::Result<()> {
    let mut buffer = vec![0; 64 * 1024];
    loop {
        match from.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(n) => to.write_all(&buffer[..n])?,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_machines_still_in_the_ring() {
        let ring = parse(
            r#"{"self": {"name": "desk", "host_key": "D"}, "peers": {
                "laptop": {"host_key": "L", "via": "tailscale", "lan_host": "laptop.local", "removed": false},
                "server": {"host_key": "S", "via": "ssh", "lan_host": ""},
                "gone": {"host_key": "G", "removed": true, "updated_at": 5},
                "keyless": {"via": "lan"},
                "-oProxyCommand=evil": {"host_key": "E", "via": "lan"}
            }}"#,
        )
        .unwrap();
        assert_eq!(ring.name, "desk");
        let names: Vec<&str> = ring.machines.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["laptop", "server"]);
        assert_eq!(ring.find("L").unwrap().lan_host.as_deref(), Some("laptop.local"));
        assert_eq!(ring.find("S").unwrap().lan_host, None);
        assert_eq!((ring.key_of("LAPTOP"), ring.key_of("desk"), ring.key_of("gone")), (Some("L"), Some("D"), None));
        assert_eq!((ring.name_of("L"), ring.name_of("D"), ring.name_of("G")), (Some("laptop"), Some("desk"), None));
    }

    #[test]
    fn a_ring_of_one_is_no_ring() {
        assert!(parse(r#"{"self": {"name": "desk", "host_key": "D"}, "peers": {}}"#).is_none());
        assert!(parse(r#"{"self": {"name": "desk", "host_key": "D"}, "peers": {"x": {"host_key": "X", "removed": true}}}"#).is_none());
        assert!(parse("not json").is_none());
    }

    #[test]
    fn listens_where_only_this_user_can_connect_and_replaces_a_stale_socket() {
        let path = std::env::temp_dir().join(format!("reach-ring-test-{}.sock", std::process::id()));
        let first = listen_at(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        drop(first);
        listen_at(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_tunnel_carries_bytes_both_ways_and_reports_why_it_failed() {
        let mut echo = tunnel(Command::new("cat")).unwrap().keep();
        echo.write_all(b"hi").unwrap();
        let mut back = [0; 2];
        echo.read_exact(&mut back).unwrap();
        assert_eq!(&back, b"hi");

        let mut sh = Command::new("sh");
        sh.args(["-c", "echo 'Permission denied (publickey).' >&2; sleep 5 >/dev/null <&1 & exit 255"]);
        let mut failed = tunnel(sh).unwrap();
        let error = failed.stream.read_exact(&mut back).unwrap_err();
        assert_eq!(failed.fail(error).to_string(), "Permission denied (publickey).");
    }
}
