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
    fn head_start(&self) -> Duration {
        Duration::from_secs(6)
    }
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
    fn head_start(&self) -> Duration {
        // On macOS, Remote Login (sshd) is typically off, so wait briefly rather than
        // 6s before dialing out to the Omarchy peer.
        #[cfg(target_os = "macos")]
        {
            Duration::from_secs(1)
        }
        #[cfg(not(target_os = "macos"))]
        {
            Duration::from_secs(6)
        }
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
        .unwrap_or_else(default_runtime_dir);
    dir.join("reach.sock")
}

fn default_runtime_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
            .join("Library/Caches/org.omarchy.reach")
    }
    #[cfg(not(target_os = "macos"))]
    {
        PathBuf::from(format!("/run/user/{}", rustix::process::getuid().as_raw()))
    }
}

fn ensure_runtime_dir(path: &Path) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        #[cfg(target_os = "macos")]
        {
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
    }
    Ok(())
}

/// Held for as long as Reach runs, so there's only ever one.
pub fn only_one() -> Result<File, String> {
    let lock_path = socket_path().with_extension("lock");
    ensure_runtime_dir(&lock_path).map_err(|e| e.to_string())?;
    let lock = File::create(&lock_path).map_err(|e| e.to_string())?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive).map_err(|_| "Reach is already running")?;
    Ok(lock)
}

/// Listen for machines arriving through `reach accept`.
fn listen_at(path: &Path) -> io::Result<UnixListener> {
    ensure_runtime_dir(path)?;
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

/// Join an Omarchy machine's Circle over SSH without requiring `omarchy-circle`
/// locally or Remote Login (`sshd`) on macOS.
///
/// Usage: `reach join <user@host> [--name <local-name>] [--peer-name <remote-name>] [--identity <ssh-key>] [--lan-host <peer.local>]`
pub fn join(args: &[String]) -> Result<(), String> {
    let mut target: Option<String> = None;
    let mut local_name: Option<String> = None;
    let mut peer_name_override: Option<String> = None;
    let mut identity: Option<String> = None;
    let mut peer_lan_override: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--name" => {
                i += 1;
                local_name = Some(args.get(i).ok_or("--name requires a value")?.clone());
            }
            "--peer-name" => {
                i += 1;
                peer_name_override = Some(args.get(i).ok_or("--peer-name requires a value")?.clone());
            }
            "-i" | "--identity" => {
                i += 1;
                identity = Some(args.get(i).ok_or("--identity requires a path")?.clone());
            }
            "--lan-host" => {
                i += 1;
                peer_lan_override = Some(args.get(i).ok_or("--lan-host requires a value")?.clone());
            }
            "-h" | "--help" => {
                println!(
                    "Usage: reach join <user@host> [--name <local-name>] [--peer-name <remote-name>] [--identity <key>] [--lan-host <peer.local>]"
                );
                return Ok(());
            }
            arg if arg.starts_with('-') => {
                return Err(format!("unknown option `{arg}` for `reach join`"));
            }
            arg => {
                if target.is_some() {
                    return Err(format!("unexpected extra argument `{arg}` for `reach join`"));
                }
                target = Some(arg.to_string());
            }
        }
        i += 1;
    }

    let target = target.ok_or(
        "usage: reach join <user@host> [--name <local-name>] [--peer-name <remote-name>] [--identity <key>]",
    )?;
    let (target_user, target_host) = match target.split_once('@') {
        Some((u, h)) if !u.is_empty() && !h.is_empty() => (Some(u.to_string()), h.to_string()),
        None if !target.is_empty() => (None, target.clone()),
        _ => return Err(format!("invalid SSH target `{target}`")),
    };

    let existing_local = std::fs::read_to_string(path())
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());

    let my_name = match local_name {
        Some(n) => sanitize_ring_name(&n)?,
        None => existing_local
            .as_ref()
            .and_then(|v| v["self"]["name"].as_str())
            .filter(|s| valid_name(s))
            .map(str::to_string)
            .unwrap_or_else(|| default_ring_name(&crate::config::hostname())),
    };

    let circle_dir = config_dir().join("circle");
    std::fs::create_dir_all(&circle_dir).map_err(|e| format!("{}: {e}", circle_dir.display()))?;
    std::fs::set_permissions(&circle_dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("{}: {e}", circle_dir.display()))?;

    let key_path = circle_dir.join("id_ed25519");
    let pub_path = circle_dir.join("id_ed25519.pub");
    if !key_path.exists() || !pub_path.exists() {
        let status = Command::new("ssh-keygen")
            .args(["-t", "ed25519", "-N", "", "-C", &format!("omarchy-circle-{my_name}"), "-f"])
            .arg(&key_path)
            .stdout(Stdio::null())
            .status()
            .map_err(|e| format!("failed to run ssh-keygen: {e}"))?;
        if !status.success() {
            return Err("ssh-keygen failed while creating ~/.config/omarchy/circle/id_ed25519".into());
        }
        let _ = std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600));
    }

    let my_pub_full = std::fs::read_to_string(&pub_path)
        .map_err(|e| format!("{}: {e}", pub_path.display()))?
        .trim()
        .to_string();
    let my_key = normalize_ssh_pubkey(&my_pub_full)
        .ok_or_else(|| format!("invalid public key in {}", pub_path.display()))?;

    let raw_host = crate::config::hostname();
    let my_lan_host = if raw_host.ends_with(".local") {
        raw_host
    } else {
        format!("{raw_host}.local")
    };

    // Bootstrap the remote Omarchy peer in a single SSH invocation:
    // - appends our Circle pubkey to remote ~/.ssh/authorized_keys (idempotently)
    // - registers this machine in remote ~/.config/omarchy/circle.json
    // - returns remote peer name, host key, and SSH host ed25519 key as JSON.
    // Hex-encoding both the script and JSON args makes the remote command 100%
    // immune to ssh's remote-shell argument joining across bash/zsh/fish/sh while
    // keeping stdin inherited for interactive SSH password/host-key prompts.
    let remote_cmd = build_join_remote_command(
        &my_name,
        &my_key,
        &my_pub_full,
        &my_lan_host,
        peer_name_override.as_deref().unwrap_or(""),
    )?;

    let mut cmd = Command::new("ssh");
    cmd.args(["-o", "StrictHostKeyChecking=accept-new", "-o", "ConnectTimeout=10"]);
    if let Some(ref id_path) = identity {
        cmd.arg("-i").arg(id_path);
    }
    cmd.args(["--", &target, &remote_cmd]);
    // Inherit stdin & stderr so interactive password or host-key prompts work naturally.
    let out = cmd
        .stdin(Stdio::inherit())
        .stderr(Stdio::inherit())
        .stdout(Stdio::piped())
        .output()
        .map_err(|e| format!("failed to run ssh: {e}"))?;
    if !out.status.success() {
        return Err(format!("ssh join to `{target}` failed (exit {})", out.status));
    }

    let remote_stdout = String::from_utf8_lossy(&out.stdout);
    let info_line = remote_stdout
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with('{'))
        .ok_or_else(|| format!("unexpected output from `{target}` during join"))?;
    let remote: serde_json::Value =
        serde_json::from_str(info_line).map_err(|e| format!("invalid join metadata from `{target}`: {e}"))?;

    let peer_name_raw = peer_name_override
        .as_deref()
        .or_else(|| remote["peer_name"].as_str())
        .ok_or("remote did not report peer_name")?;
    let peer_name = sanitize_ring_name(peer_name_raw)?;
    let peer_key = remote["peer_key"]
        .as_str()
        .and_then(normalize_ssh_pubkey)
        .ok_or("remote did not report valid peer_key")?;
    let ssh_host_key = remote["ssh_host_key"]
        .as_str()
        .and_then(normalize_ssh_pubkey)
        .ok_or("remote did not report valid ssh_host_key")?;
    let peer_user = target_user
        .or_else(|| remote["peer_user"].as_str().filter(|s| !s.is_empty()).map(str::to_string))
        .unwrap_or_else(|| std::env::var("USER").unwrap_or_else(|_| "root".into()));
    let peer_lan_host = peer_lan_override.unwrap_or_else(|| {
        if target_host.ends_with(".local") {
            target_host.clone()
        } else {
            let h = remote["peer_hostname"].as_str().unwrap_or(&peer_name);
            format!("{h}.local")
        }
    });

    // 1. Update ~/.config/omarchy/circle/known_hosts (0600)
    let known_hosts_path = circle_dir.join("known_hosts");
    upsert_known_host(&known_hosts_path, &target_host, &ssh_host_key)?;
    if peer_lan_host != target_host {
        upsert_known_host(&known_hosts_path, &peer_lan_host, &ssh_host_key)?;
    }

    // 2. Update ~/.config/omarchy/circle/ssh_config (0600)
    let ssh_config_path = circle_dir.join("ssh_config");
    upsert_ssh_config_peer(
        &ssh_config_path,
        &peer_name,
        &target_host,
        &peer_user,
        &key_path,
        &known_hosts_path,
    )?;

    // 3. Update ~/.config/omarchy/circle.json (preserving any other peers)
    upsert_local_circle_json(
        &path(),
        &my_name,
        &my_key,
        &peer_name,
        &peer_key,
        &peer_lan_host,
    )?;

    println!("joined Circle as `{my_name}` with peer `{peer_name}` ({peer_user}@{target_host})");
    match check(&peer_name) {
        Ok(()) => println!("{peer_name}: Reach is running there"),
        Err(e) => println!("{peer_name}: SSH Circle link verified, Reach status: {e}"),
    }
    println!("next: arrange your machines left to right with `reach arrange {my_name} {peer_name}`");
    Ok(())
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn build_join_remote_command(
    my_name: &str,
    my_key: &str,
    my_pub_full: &str,
    my_lan_host: &str,
    peer_override: &str,
) -> Result<String, String> {
    const REMOTE_PY: &str = r#"import binascii, json, os, socket, sys
args = json.loads(binascii.unhexlify(sys.argv[2]).decode("utf-8"))
my_name = args["my_name"]
my_key = args["my_key"]
my_pub_full = args["my_pub_full"]
my_lan_host = args["my_lan_host"]
peer_override = args["peer_override"]

def norm_key(text):
    parts = text.strip().split()
    return f"{parts[0]} {parts[1]}" if len(parts) >= 2 else ""

ssh_host_key = ""
for p in ("/etc/ssh/ssh_host_ed25519_key.pub", "/etc/ssh/ssh_host_ecdsa_key.pub", "/etc/ssh/ssh_host_rsa_key.pub"):
    if os.path.exists(p):
        with open(p, "r", encoding="utf-8") as f:
            ssh_host_key = norm_key(f.read())
        if ssh_host_key:
            break
if not ssh_host_key:
    sys.stderr.write("reach join: could not read /etc/ssh/ssh_host_ed25519_key.pub on remote host\n")
    sys.exit(1)

ssh_dir = os.path.expanduser("~/.ssh")
os.makedirs(ssh_dir, mode=0o700, exist_ok=True)
auth_path = os.path.join(ssh_dir, "authorized_keys")
existing_lines = []
if os.path.exists(auth_path):
    with open(auth_path, "r", encoding="utf-8") as f:
        existing_lines = f.read().splitlines()
if not any(norm_key(line) == my_key for line in existing_lines):
    with open(auth_path, "a", encoding="utf-8") as f:
        if existing_lines and existing_lines[-1] != "":
            f.write("\n")
        f.write(my_pub_full + "\n")
os.chmod(auth_path, 0o600)

cfg_dir = os.path.expanduser("~/.config/omarchy")
os.makedirs(cfg_dir, mode=0o755, exist_ok=True)
circle_path = os.path.join(cfg_dir, "circle.json")
doc = {}
if os.path.exists(circle_path):
    try:
        with open(circle_path, "r", encoding="utf-8") as f:
            doc = json.load(f)
    except Exception:
        doc = {}

hostname = socket.gethostname().split(".")[0] or "omarchy"
self_obj = doc.get("self") if isinstance(doc.get("self"), dict) else {}
peer_name = peer_override or self_obj.get("name") or hostname
peer_key = self_obj.get("host_key") or ssh_host_key
doc["self"] = {"name": peer_name, "host_key": peer_key}
peers = doc.get("peers") if isinstance(doc.get("peers"), dict) else {}
peers[my_name] = {
    "host_key": my_key,
    "via": "lan",
    "lan_host": my_lan_host,
    "removed": False,
}
doc["peers"] = peers
tmp_path = circle_path + f".{os.getpid()}.tmp"
with open(tmp_path, "w", encoding="utf-8") as f:
    json.dump(doc, f, indent=2)
    f.write("\n")
os.replace(tmp_path, circle_path)

print(json.dumps({
    "peer_name": peer_name,
    "peer_key": peer_key,
    "ssh_host_key": ssh_host_key,
    "peer_hostname": hostname,
    "peer_user": os.environ.get("USER") or "",
}))
"#;

    let payload = serde_json::json!({
        "my_name": my_name,
        "my_key": my_key,
        "my_pub_full": my_pub_full,
        "my_lan_host": my_lan_host,
        "peer_override": peer_override,
    });
    let payload_json = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
    let script_hex = hex_encode(REMOTE_PY.as_bytes());
    let args_hex = hex_encode(payload_json.as_bytes());
    Ok(format!(
        "python3 -c 'import binascii,sys; exec(binascii.unhexlify(sys.argv[1]).decode(\"utf-8\"))' {script_hex} {args_hex}"
    ))
}

fn normalize_ssh_pubkey(text: &str) -> Option<String> {
    let mut parts = text.split_whitespace();
    let alg = parts.next()?;
    let b64 = parts.next()?;
    if !alg.starts_with("ssh-") && !alg.starts_with("ecdsa-") && !alg.starts_with("sk-") {
        return None;
    }
    Some(format!("{alg} {b64}"))
}

fn sanitize_ring_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if valid_name(trimmed) {
        Ok(trimmed.to_string())
    } else {
        Err(format!("invalid Circle machine name `{trimmed}` (use ASCII letters, digits, '.', '_', '-')"))
    }
}

fn default_ring_name(hostname: &str) -> String {
    let base = hostname.strip_suffix(".local").unwrap_or(hostname);
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    if trimmed.is_empty() {
        "mac".into()
    } else {
        trimmed.to_string()
    }
}

fn upsert_known_host(path: &Path, host: &str, ssh_host_key: &str) -> Result<(), String> {
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<String> = existing
        .lines()
        .filter(|line| {
            let first = line.split_whitespace().next().unwrap_or("");
            first != host
        })
        .map(str::to_string)
        .collect();
    lines.push(format!("{host} {ssh_host_key}"));
    let content = format!("{}\n", lines.join("\n"));
    std::fs::write(path, content).map_err(|e| format!("{}: {e}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(())
}

fn upsert_ssh_config_peer(
    path: &Path,
    peer_name: &str,
    host_name: &str,
    user: &str,
    identity_file: &Path,
    known_hosts_file: &Path,
) -> Result<(), String> {
    let begin = format!("# BEGIN reach-peer {peer_name}");
    let end = format!("# END reach-peer {peer_name}");
    let existing = std::fs::read_to_string(path).unwrap_or_default();

    let mut kept = Vec::new();
    let mut skipping = false;
    for line in existing.lines() {
        if line.trim() == begin {
            skipping = true;
            continue;
        }
        if skipping {
            if line.trim() == end {
                skipping = false;
            }
            continue;
        }
        kept.push(line.to_string());
    }
    while kept.last().is_some_and(|l| l.trim().is_empty()) {
        kept.pop();
    }

    let stanza = format!(
        "{begin}\nHost {peer_name}\n    HostName {host_name}\n    User {user}\n    IdentityFile \"{}\"\n    UserKnownHostsFile \"{}\"\n    StrictHostKeyChecking yes\n    IdentitiesOnly yes\n{end}",
        identity_file.display(),
        known_hosts_file.display(),
    );
    if !kept.is_empty() {
        kept.push(String::new());
    }
    kept.push(stanza);

    let content = format!("{}\n", kept.join("\n"));
    std::fs::write(path, content).map_err(|e| format!("{}: {e}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(())
}

fn upsert_local_circle_json(
    path: &Path,
    my_name: &str,
    my_key: &str,
    peer_name: &str,
    peer_key: &str,
    peer_lan_host: &str,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let mut doc: serde_json::Value = std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .filter(|v: &serde_json::Value| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}));

    doc["self"] = serde_json::json!({
        "name": my_name,
        "host_key": my_key,
    });
    if !doc["peers"].is_object() {
        doc["peers"] = serde_json::json!({});
    }
    doc["peers"][peer_name] = serde_json::json!({
        "host_key": peer_key,
        "via": "lan",
        "lan_host": peer_lan_host,
        "removed": false,
    });

    let serialized = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())? + "\n";
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, serialized)
        .and_then(|_| std::fs::rename(&tmp, path))
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("{}: {e}", path.display())
        })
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

    #[test]
    fn join_helpers_upsert_circle_ssh_config_and_known_hosts_idempotently() {
        let dir = std::env::temp_dir().join(format!("reach-join-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let kh = dir.join("known_hosts");
        upsert_known_host(&kh, "192.168.1.3", "ssh-ed25519 AAAA1").unwrap();
        upsert_known_host(&kh, "192.168.1.3", "ssh-ed25519 AAAA2").unwrap();
        let kh_text = std::fs::read_to_string(&kh).unwrap();
        assert_eq!(kh_text.lines().count(), 1);
        assert!(kh_text.contains("192.168.1.3 ssh-ed25519 AAAA2"));

        let cfg = dir.join("ssh_config");
        upsert_ssh_config_peer(&cfg, "omarchy", "192.168.1.3", "naeem", &dir.join("id"), &kh).unwrap();
        upsert_ssh_config_peer(&cfg, "omarchy", "192.168.1.9", "naeem", &dir.join("id"), &kh).unwrap();
        let cfg_text = std::fs::read_to_string(&cfg).unwrap();
        assert_eq!(cfg_text.matches("Host omarchy").count(), 1);
        assert!(cfg_text.contains("HostName 192.168.1.9"));

        let circle = dir.join("circle.json");
        upsert_local_circle_json(
            &circle,
            "macbook",
            "ssh-ed25519 MACKEY",
            "omarchy",
            "ssh-ed25519 OMAKEY",
            "omarchy.local",
        )
        .unwrap();
        let parsed = parse(&std::fs::read_to_string(&circle).unwrap()).unwrap();
        assert_eq!(parsed.name, "macbook");
        assert_eq!(parsed.key, "ssh-ed25519 MACKEY");
        assert_eq!(parsed.machines.len(), 1);
        assert_eq!(parsed.machines[0].name, "omarchy");
        assert_eq!(parsed.machines[0].lan_host.as_deref(), Some("omarchy.local"));

        let remote_cmd = build_join_remote_command(
            "macbook",
            "ssh-ed25519 AAAA_KEY",
            "ssh-ed25519 AAAA_KEY omarchy-circle-macbook",
            "macbook.local",
            "",
        )
        .unwrap();
        assert!(!remote_cmd.contains('\n'));
        assert!(remote_cmd.starts_with("python3 -c '"));

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
