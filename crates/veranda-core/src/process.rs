//! Child process control: detached spawn with log files, pid files, graceful stop, port checks.

use crate::manifest::Kind;
use crate::paths::Layout;
use anyhow::{Context, Result, bail};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

/// Spawn `cmd` detached from our console, redirect output to `<logs>/<name>.log`,
/// write `<run>/<name>.pid`. Returns the pid.
pub fn spawn_detached(layout: &Layout, name: &str, mut cmd: Command) -> Result<u32> {
    let log_path = layout.logs().join(format!("{name}.log"));
    let _ = crate::slim::trim_log(&log_path);
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let log_err = log.try_clone()?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
    let child = cmd
        .spawn()
        .with_context(|| format!("starting {name}: {:?}", cmd.get_program()))?;
    let pid = child.id();
    write_pid(layout, name, pid)?;
    // The child keeps running; we intentionally do not wait on it.
    std::mem::forget(child);
    Ok(pid)
}

/// On Windows a GUI app spawning a console program opens a console window for a moment
/// (the "terminal flashing" on Start all). Hide it for helper commands we only run to completion.
pub fn quiet(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// `Command::new` that never opens a console window on Windows. Use this everywhere instead
/// of `std::process::Command::new` for helper programs (clients, initdb, netstat, git, …).
pub fn new_cmd<S: AsRef<std::ffi::OsStr>>(program: S) -> Command {
    let mut cmd = Command::new(program);
    quiet(&mut cmd);
    cmd
}

/// Run a command to completion, capturing output; fails on non-zero exit.
pub fn run_capture(mut cmd: Command) -> Result<String> {
    quiet(&mut cmd);
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("running {:?}", cmd.get_program()))?;
    if !out.status.success() {
        bail!(
            "{:?} failed ({}):\n{}{}",
            cmd.get_program(),
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn pid_file(layout: &Layout, name: &str) -> PathBuf {
    layout.run().join(format!("{name}.pid"))
}

pub fn write_pid(layout: &Layout, name: &str, pid: u32) -> Result<()> {
    crate::fsutil::write_atomic(&pid_file(layout, name), pid.to_string().as_bytes())
}

pub fn read_pid(layout: &Layout, name: &str) -> Option<u32> {
    std::fs::read_to_string(pid_file(layout, name))
        .ok()?
        .trim()
        .parse()
        .ok()
}

pub fn clear_pid(layout: &Layout, name: &str) {
    let _ = std::fs::remove_file(pid_file(layout, name));
}

/// The recorded pid, when that process is certainly the server Veranda started as `name`.
/// Pids are reused, so a pid file left by a crash or a reboot may name any other program.
pub fn running_pid(layout: &Layout, name: &str) -> Option<u32> {
    let pid = read_pid(layout, name)?;
    (owner(layout, name, pid) == Owner::Ours).then_some(pid)
}

/// Like [`running_pid`], but also true when the process cannot be identified.
pub fn may_be_running(layout: &Layout, name: &str) -> bool {
    read_pid(layout, name)
        .is_some_and(|pid| matches!(owner(layout, name, pid), Owner::Ours | Owner::Unknown))
}

/// May the server recorded as `name` be running from a `kind` package?
pub fn may_run_from(layout: &Layout, name: &str, kind: Kind) -> bool {
    let Some(pid) = read_pid(layout, name) else {
        return false;
    };
    match see(pid) {
        Ok(None) => false,
        Err(_) => true,
        Ok(Some(seen)) => match judge(layout, name, &seen) {
            Owner::Ended | Owner::Foreign => false,
            Owner::Unknown => true,
            Owner::Ours => seen
                .program()
                .is_none_or(|p| is_inside(&p, &layout.bin_kind(kind.id()))),
        },
    }
}

/// Remove the pid file of a server that is not running; refused when that cannot be told.
pub fn clear_stale_pid(layout: &Layout, name: &str) -> Result<()> {
    if let Some(pid) = read_pid(layout, name)
        && owner(layout, name, pid) == Owner::Unknown
    {
        return Err(unidentified(layout, name, pid));
    }
    clear_pid(layout, name);
    Ok(())
}

/// The window translates this text (`processText` in app.js).
fn unidentified(layout: &Layout, name: &str, pid: u32) -> anyhow::Error {
    anyhow::anyhow!(
        "cannot tell whether process {pid} is Veranda's {name} server, so it was left alone; if it is another program, delete {} and try again",
        pid_file(layout, name).display()
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Owner {
    Ended,
    Ours,
    Foreign,
    /// Alive, but the system does not show which program it runs.
    Unknown,
}

/// What the system shows about a live process.
struct Seen {
    exe: Option<PathBuf>,
    /// Short name, readable even when `exe` is not.
    name: String,
    args: Vec<String>,
    other_user: bool,
}

impl Seen {
    /// A program with file capabilities (nginx on port 80) hides its path from its own user; the
    /// first argument is then the full path Veranda started it with.
    fn program(&self) -> Option<PathBuf> {
        self.exe
            .clone()
            .or_else(|| self.args.first().map(PathBuf::from))
            .filter(|p| p.is_absolute())
    }
}

fn owner(layout: &Layout, name: &str, pid: u32) -> Owner {
    match see(pid) {
        Ok(Some(seen)) => judge(layout, name, &seen),
        Ok(None) => Owner::Ended,
        Err(_) => Owner::Unknown,
    }
}

fn judge(layout: &Layout, name: &str, seen: &Seen) -> Owner {
    if seen
        .program()
        .is_some_and(|p| is_package_server(layout, name, &p))
    {
        return Owner::Ours;
    }
    if name == "web" && is_web_server_with_our_config(layout, seen) {
        return Owner::Ours;
    }
    if seen.exe.is_some() || seen.other_user {
        Owner::Foreign
    } else {
        Owner::Unknown
    }
}

/// Package folders and server programs behind a pid file name.
fn servers_of(name: &str) -> (&'static [Kind], &'static [&'static str]) {
    match name {
        "web" => (&[Kind::Nginx, Kind::Apache], &["nginx", "httpd"]),
        "pg" => (&[Kind::Postgres], &["postgres"]),
        "mongodb" => (&[Kind::MongoDb], &["mongod"]),
        n if n == "php" || n.starts_with("php-") => (&[Kind::Php], &["php-fpm", "php-cgi"]),
        _ => (&[Kind::MariaDb, Kind::MySql], &["mariadbd", "mysqld"]),
    }
}

fn is_package_server(layout: &Layout, name: &str, program: &Path) -> bool {
    let (kinds, servers) = servers_of(name);
    let file = program
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    servers.iter().any(|s| file.starts_with(s))
        && kinds
            .iter()
            .any(|k| is_inside(program, &layout.bin_kind(k.id())))
}

/// Compared as written and with links resolved, also for a version folder that is itself a link.
/// The program file may be gone already: an update replaces it while the server still runs.
fn is_inside(program: &Path, folder: &Path) -> bool {
    let real_program = program.canonicalize().ok();
    let inside = |dir: &Path| {
        program.starts_with(dir) || real_program.as_ref().is_some_and(|p| p.starts_with(dir))
    };
    if inside(folder) || folder.canonicalize().is_ok_and(|d| inside(&d)) {
        return true;
    }
    // the kind folder is gone after its last version was removed
    if let (Some(bin), Some(kind)) = (folder.parent(), folder.file_name())
        && bin.canonicalize().is_ok_and(|b| inside(&b.join(kind)))
    {
        return true;
    }
    std::fs::read_dir(folder).is_ok_and(|rd| {
        rd.flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_symlink()))
            .any(|e| e.path().canonicalize().is_ok_and(|d| inside(&d)))
    })
}

/// nginx or Apache of the system (see `services::web::Server`) runs outside the package folder;
/// it is ours when it was started with the configuration in Veranda's `etc/`.
fn is_web_server_with_our_config(layout: &Layout, seen: &Seen) -> bool {
    let name = match &seen.exe {
        Some(p) => p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        None => seen.name.clone(),
    };
    if !["nginx", "httpd", "apache2"]
        .iter()
        .any(|s| name.starts_with(s))
    {
        return false;
    }
    // nginx rewrites its arguments into one title that still holds them
    let args = seen.args.join(" ");
    let etc = layout.etc();
    [Some(etc.clone()), etc.canonicalize().ok()]
        .into_iter()
        .flatten()
        .flat_map(|e| {
            [
                e.join("nginx").join("nginx.conf"),
                e.join("apache").join("httpd.conf"),
            ]
        })
        .any(|conf| args.contains(&*conf.to_string_lossy()))
}

/// None when the process is gone or has ended.
fn see(pid: u32) -> Result<Option<Seen>> {
    let mut sys = System::new().map_err(|_| anyhow::anyhow!("cannot read the process list"))?;
    let id = Pid::from_u32(pid);
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[id]),
        true,
        ProcessRefreshKind::nothing()
            .with_exe(UpdateKind::Always)
            .with_cmd(UpdateKind::Always),
    );
    let Some(p) = sys.process(id).filter(|p| !has_ended(p)) else {
        return Ok(None);
    };
    #[cfg(target_os = "linux")]
    let (exe, other_user) = (linux_exe(pid), linux_other_user(pid));
    #[cfg(not(target_os = "linux"))]
    let (exe, other_user) = (p.exe().map(Path::to_path_buf), false);
    Ok(Some(Seen {
        exe: exe.filter(|e| !e.as_os_str().is_empty()),
        name: p.name().to_string_lossy().into_owned(),
        args: p
            .cmd()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect(),
        other_user,
    }))
}

/// Program file from `/proc`. The kernel adds " (deleted)" once the file was replaced. A main
/// thread that ended has no program any more, but the threads still running do.
#[cfg(target_os = "linux")]
fn linux_exe(pid: u32) -> Option<PathBuf> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let exe = std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .or_else(|| {
            std::fs::read_dir(format!("/proc/{pid}/task"))
                .ok()?
                .flatten()
                .find_map(|t| std::fs::read_link(t.path().join("exe")).ok())
        })?;
    let bytes = exe.as_os_str().as_bytes();
    let bytes = bytes.strip_suffix(b" (deleted)").unwrap_or(bytes);
    Some(std::ffi::OsString::from_vec(bytes.to_vec()).into())
}

/// Veranda starts its servers as the user it runs as.
#[cfg(target_os = "linux")]
fn linux_other_user(pid: u32) -> bool {
    let uid = |pid: &str| {
        std::fs::read_to_string(format!("/proc/{pid}/status"))
            .ok()?
            .lines()
            .find_map(|l| l.strip_prefix("Uid:"))?
            .split_ascii_whitespace()
            .next()?
            .parse::<u32>()
            .ok()
    };
    matches!((uid(&pid.to_string()), uid("self")), (Some(a), Some(b)) if a != b)
}

/// A `System` with only `pid` refreshed.
fn refreshed(pid: u32) -> Option<System> {
    let mut sys = System::new().ok()?;
    sys.refresh_processes(ProcessesToUpdate::Some(&[Pid::from_u32(pid)]), true);
    Some(sys)
}

/// Program file of a live process; None when it is gone or not readable.
pub fn pid_exe(pid: u32) -> Option<PathBuf> {
    refreshed(pid)?
        .process(Pid::from_u32(pid))?
        .exe()
        .map(Path::to_path_buf)
}

pub fn is_pid_alive(pid: u32) -> bool {
    refreshed(pid)
        .and_then(|s| s.process(Pid::from_u32(pid)).map(|p| !has_ended(p)))
        .unwrap_or(false)
}

/// Servers are never waited on (see [`spawn_detached`]), so one that ended stays listed as a
/// zombie until Veranda itself exits.
fn has_ended(p: &sysinfo::Process) -> bool {
    #[cfg(target_os = "linux")]
    if let Some(ended) = std::fs::read(format!("/proc/{}/stat", p.pid()))
        .ok()
        .and_then(|stat| stat_has_ended(&stat))
    {
        return ended;
    }
    cfg!(target_os = "macos")
        && matches!(
            p.status(),
            sysinfo::ProcessStatus::Zombie | sysinfo::ProcessStatus::Dead
        )
}

/// Reads `pid (name) state …`. The name may hold spaces, parentheses and any bytes, so the
/// fields start after the last `)`. None when the text is not understood.
#[cfg(target_os = "linux")]
fn stat_has_ended(stat: &[u8]) -> Option<bool> {
    let end = stat.iter().rposition(|b| *b == b')')?;
    let mut fields = std::str::from_utf8(&stat[end + 1..])
        .ok()?
        .split_ascii_whitespace();
    match fields.next()? {
        "X" | "x" => Some(true),
        // The main thread is a zombie while other threads are still running or shutting down.
        "Z" => Some(fields.nth(16)?.parse::<u32>().ok()? <= 1),
        _ => Some(false),
    }
}

/// Stop the server recorded as `name` and remove its pid file: SIGTERM (unix) / TerminateProcess
/// (windows), wait up to `grace`, then SIGKILL. A pid that now belongs to another program is never
/// signalled; one that cannot be identified is an error and keeps its pid file.
pub fn stop_named(layout: &Layout, name: &str, grace: Duration) -> Result<()> {
    if let Some(pid) = read_pid(layout, name) {
        stop_pid(layout, name, pid, grace)?;
    }
    clear_pid(layout, name);
    Ok(())
}

fn stop_pid(layout: &Layout, name: &str, pid: u32, grace: Duration) -> Result<()> {
    if !signal_ours(layout, name, pid, false)? {
        return Ok(());
    }
    let start = Instant::now();
    while start.elapsed() < grace {
        // a server that is shutting down may be unidentifiable for a moment
        if matches!(owner(layout, name, pid), Owner::Ended | Owner::Foreign) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    signal_ours(layout, name, pid, true)?;
    Ok(())
}

/// Signal `pid` if it is our server at this moment; false when it is not running any more.
fn signal_ours(layout: &Layout, name: &str, pid: u32, force: bool) -> Result<bool> {
    let Some(sys) = refreshed(pid) else {
        return Err(unidentified(layout, name, pid));
    };
    match owner(layout, name, pid) {
        Owner::Ended | Owner::Foreign => return Ok(false),
        Owner::Unknown => return Err(unidentified(layout, name, pid)),
        Owner::Ours => {}
    }
    if let Some(p) = sys.process(Pid::from_u32(pid)) {
        if force || cfg!(windows) {
            p.kill();
        } else {
            let _ = p.kill_with(sysinfo::Signal::Term);
        }
    }
    Ok(true)
}

/// True if something listens on 127.0.0.1:port.
pub fn port_in_use(port: u16) -> bool {
    !matches!(port_state(port), PortState::Free)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortState {
    Free,
    InUse,
    /// The OS refused the bind: on Linux, ports below 1024 need root or CAP_NET_BIND_SERVICE.
    Denied,
}

pub fn port_state(port: u16) -> PortState {
    match TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)) {
        Ok(_) => PortState::Free,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => PortState::Denied,
        Err(_) => PortState::InUse,
    }
}

/// True once something accepts connections on 127.0.0.1:port.
pub fn port_accepting(port: u16) -> bool {
    TcpStream::connect_timeout(
        &SocketAddrV4::new(Ipv4Addr::LOCALHOST, port).into(),
        Duration::from_millis(300),
    )
    .is_ok()
}

pub fn wait_for_port(port: u16, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if port_accepting(port) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    false
}

/// Best-effort description of the process occupying a port (for error messages only).
pub fn port_owner(port: u16) -> Option<String> {
    #[cfg(target_os = "linux")]
    let out = Command::new("ss")
        .args(["-ltnp", &format!("sport = :{port}")])
        .output()
        .ok()?;
    #[cfg(target_os = "macos")]
    let out = Command::new("lsof")
        .args(["-nP", "-iTCP", &format!(":{port}"), "-sTCP:LISTEN"])
        .output()
        .ok()?;
    #[cfg(target_os = "windows")]
    let out = new_cmd("netstat")
        .args(["-ano", "-p", "tcp"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().skip(1).find(|l| {
        l.contains(&format!(":{port} "))
            || l.contains(&format!(":{port}\t"))
            || l.contains(&format!(":{port}"))
    })?;
    Some(pretty_owner(line.trim()))
}

/// Turn a raw `ss` / `lsof` / `netstat` line into "name (pid N)" when possible.
fn pretty_owner(line: &str) -> String {
    // ss: ... users:(("apache2",pid=1234,fd=4))
    if let Some(i) = line.find("users:((\"") {
        let rest = &line[i + 9..];
        let name = rest.split('"').next().unwrap_or("");
        let pid = rest
            .split("pid=")
            .nth(1)
            .and_then(|p| p.split(|c: char| !c.is_ascii_digit()).next())
            .unwrap_or("");
        if !name.is_empty() {
            return if pid.is_empty() {
                name.to_string()
            } else {
                format!("{name} (pid {pid})")
            };
        }
    }
    let cols: Vec<&str> = line.split_whitespace().collect();
    if cfg!(target_os = "macos") && cols.len() >= 2 {
        return format!("{} (pid {})", cols[0], cols[1]);
    }
    if cfg!(target_os = "windows")
        && let Some(pid) = cols.last()
        && pid.chars().all(|c| c.is_ascii_digit())
    {
        return format!("pid {pid}");
    }
    let mut short = line.to_string();
    if short.len() > 80 {
        short.truncate(80);
        short.push('…');
    }
    short
}

/// Kill (SIGKILL) direct child processes of this process whose name starts with `prefix`.
/// Used for WebKitGTK's helper processes at exit: letting them exit normally trips a
/// use-after-free in libEGL's exit handlers on some Mesa builds, which the desktop reports as a
/// crash. A hard kill runs no exit handlers, so nothing is reported and nothing is lost (the
/// helpers hold no user data).
pub fn kill_children_named(prefix: &str) -> usize {
    let me = Pid::from_u32(std::process::id());
    let mut sys = match System::new() {
        Ok(s) => s,
        Err(_) => return 0,
    };
    sys.refresh_processes(ProcessesToUpdate::All, true);
    let mut n = 0;
    for p in sys.processes().values() {
        if p.parent() == Some(me) && p.name().to_string_lossy().starts_with(prefix) && p.kill() {
            n += 1;
        }
    }
    n
}

/// First port at or above `from` that nothing uses and we may bind (at most 200 tried).
pub fn next_free_port(from: u16) -> Option<u16> {
    (from..from.saturating_add(200)).find(|p| matches!(port_state(*p), PortState::Free))
}

/// Build a `Command` for an executable with `PATH` prefixed by our runtime dirs.
pub fn command(exe: &Path, path_prefix: &[PathBuf]) -> Command {
    let mut cmd = Command::new(exe);
    quiet(&mut cmd);
    if !path_prefix.is_empty() {
        cmd.env("PATH", env_path(path_prefix));
    }
    cmd
}

/// Compose a PATH value with `prefix` entries in front of the current PATH.
pub fn env_path(prefix: &[PathBuf]) -> std::ffi::OsString {
    let current = std::env::var_os("PATH").unwrap_or_default();
    let mut all: Vec<PathBuf> = prefix.to_vec();
    all.extend(std::env::split_paths(&current));
    std::env::join_paths(all.iter().filter(|p| !p.as_os_str().is_empty())).unwrap_or(current)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_port_detect() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        assert!(port_in_use(port));
        drop(l);
        assert!(!port_in_use(port));
    }

    #[test]
    fn unknown_pid_is_not_alive() {
        // above the highest pid Linux and macOS hand out
        let pid = 2_000_000_000;
        assert!(!is_pid_alive(pid));
        assert!(is_pid_alive(std::process::id()));
    }

    fn seen(exe: Option<&Path>, name: &str, args: &[&str]) -> Seen {
        Seen {
            exe: exe.map(Path::to_path_buf),
            name: name.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            other_user: false,
        }
    }

    #[test]
    fn owner_by_program_folder() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path());
        let bin = layout.bin();
        let check = |name: &str, exe: PathBuf| judge(&layout, name, &seen(Some(&exe), "x", &[]));

        for (name, exe) in [
            ("db", "mariadb/13.1.2/bin/mariadbd"),
            ("db", "mysql/9.7.4/bin/mysqld"),
            ("db-migrate", "mysql/9.7.4/bin/mysqld"),
            ("mysql56-import", "mysql/5.6.51/bin/mysqld"),
            ("web", "nginx/1.31.2/nginx"),
            ("web", "apache/2.4.68/bin/httpd"),
            ("php", "php/8.5.8/php-fpm"),
            ("php-1", "php/8.5.8/php-cgi.exe"),
            ("pg", "postgres/18.1.0/bin/postgres"),
            ("mongodb", "mongodb/8.2.0/bin/mongod"),
        ] {
            assert_eq!(check(name, bin.join(exe)), Owner::Ours, "{name}: {exe}");
        }
        // our own packages, but not the server this pid file is for
        for (name, exe) in [
            ("db", "php/8.5.8/php"),
            ("php", "php/8.5.8/php"),
            ("db", "mysql/9.7.4/bin/mysql"),
            ("web", "mysql/9.7.4/bin/mysqld"),
        ] {
            assert_eq!(check(name, bin.join(exe)), Owner::Foreign, "{name}: {exe}");
        }
        assert_eq!(check("db", "/usr/sbin/mysqld".into()), Owner::Foreign);
        let similar = dir.path().join("bin-old/mysql/9.7.4/bin/mysqld");
        assert_eq!(check("db", similar), Owner::Foreign);
    }

    #[cfg(unix)]
    #[test]
    fn owner_of_web_servers_and_hidden_programs() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path());
        let conf = layout.etc().join("nginx").join("nginx.conf");
        let conf = conf.to_str().unwrap();
        let own = layout.bin().join("nginx/1.31.2/nginx");
        let own = own.to_str().unwrap();
        let system = Path::new("/usr/sbin/nginx");
        let title = |program: &str, conf: &str| {
            format!("nginx: master process {program} -p /x -c {conf} -g daemon off;")
        };
        let web = |s: Seen| judge(&layout, "web", &s);

        let ours = title("/usr/sbin/nginx", conf);
        let other = title("/usr/sbin/nginx", "/etc/nginx/nginx.conf");
        assert_eq!(web(seen(Some(system), "nginx", &[&ours])), Owner::Ours);
        assert_eq!(web(seen(Some(system), "nginx", &[&other])), Owner::Foreign);
        let editor = seen(Some(Path::new("/usr/bin/vim")), "vim", &["vim", conf]);
        assert_eq!(web(editor), Owner::Foreign);
        let db = judge(&layout, "db", &seen(Some(system), "nginx", &[&ours]));
        assert_eq!(db, Owner::Foreign);

        // the program path is not readable
        assert_eq!(web(seen(None, "nginx", &[&title(own, conf)])), Owner::Ours);
        assert_eq!(web(seen(None, "httpd", &[own])), Owner::Ours);
        assert_eq!(web(seen(None, "nginx", &[&other])), Owner::Unknown);
        assert_eq!(web(seen(None, "", &[])), Owner::Unknown);
        assert_eq!(web(seen(None, "nginx", &["nginx"])), Owner::Unknown);
        let mut root = seen(None, "systemd", &["/sbin/init"]);
        root.other_user = true;
        assert_eq!(web(root), Owner::Foreign);
    }

    #[test]
    fn unidentified_process_error() {
        let layout = Layout::new("/v");
        let text = unidentified(&layout, "db", 7).to_string();
        // `processText` in app.js looks for exactly these parts
        assert!(text.starts_with(
            "cannot tell whether process 7 is Veranda's db server, so it was left alone; if it is another program, delete "
        ));
        assert!(text.ends_with(" and try again"));
    }

    #[cfg(target_os = "linux")]
    mod linux {
        use super::*;
        use std::process::Child;

        /// A shell that lives until its input is closed.
        fn waiting(shell: &Path) -> Child {
            Command::new(shell)
                .args(["-c", "read line"])
                .stdin(Stdio::piped())
                .spawn()
                .unwrap()
        }

        fn ends_soon(pid: u32) -> bool {
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(10) {
                if !is_pid_alive(pid) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            false
        }

        fn test_layout(dir: &tempfile::TempDir) -> Layout {
            let layout = Layout::new(dir.path());
            std::fs::create_dir_all(layout.run()).unwrap();
            std::fs::create_dir_all(layout.logs()).unwrap();
            layout
        }

        /// Still listed by the system, so the pid checks had to look at the state.
        fn is_listed(pid: u32) -> bool {
            Path::new(&format!("/proc/{pid}/stat")).exists()
        }

        #[test]
        fn stat_line_states() {
            let stat = |name: &str, state: &str, threads: u32| {
                let line =
                    format!("7 ({name}) {state} 1 7 7 0 -1 4 0 0 0 0 0 0 0 0 20 0 {threads} 0");
                stat_has_ended(line.as_bytes())
            };
            assert_eq!(stat("mysqld", "S", 40), Some(false));
            assert_eq!(stat("mysqld", "Z", 1), Some(true));
            assert_eq!(stat("mysqld", "Z", 3), Some(false));
            assert_eq!(stat("mysqld", "X", 0), Some(true));
            assert_eq!(stat("a) Z 1 (b c", "S", 1), Some(false));
            assert_eq!(stat("a) S 1 (b c", "Z", 1), Some(true));
            assert_eq!(stat_has_ended(b"7 (\xff\xfe) R 1 7"), Some(false));
            for bad in [&b""[..], b"7 mysqld S", b"7 (mysqld)", b"7 (mysqld) Z 1"] {
                assert_eq!(stat_has_ended(bad), None);
            }
        }

        #[test]
        fn ended_child_is_not_alive() {
            let mut child = waiting(Path::new("/bin/sh"));
            let pid = child.id();
            assert!(is_pid_alive(pid));
            drop(child.stdin.take());
            assert!(ends_soon(pid));
            assert!(is_listed(pid));
            child.wait().unwrap();
            assert!(!is_pid_alive(pid));
        }

        #[test]
        fn odd_program_name() {
            let dir = tempfile::tempdir().unwrap();
            let shell = dir.path().join("a) Z 1 (b c");
            std::os::unix::fs::symlink("/bin/sh", &shell).unwrap();
            let mut child = waiting(&shell);
            let pid = child.id();
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
            assert!(stat.contains("(a) Z 1 (b c)"), "{stat}");
            assert!(is_pid_alive(pid));
            drop(child.stdin.take());
            assert!(ends_soon(pid));
            child.wait().unwrap();
        }

        /// A shell in the place of a database server program.
        fn fake_server(bin: &Path) -> PathBuf {
            let program = bin.join("mysql").join("1.0.0").join("bin").join("mysqld");
            std::fs::create_dir_all(program.parent().unwrap()).unwrap();
            put_shell(&program);
            program
        }

        fn put_shell(program: &Path) {
            std::fs::copy("/bin/sh", program).unwrap();
            // a test forking in another thread may hold the new file open for a moment
            for _ in 0..200 {
                match Command::new(program).args(["-c", "exit 0"]).status() {
                    Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    other => {
                        assert!(other.unwrap().success());
                        return;
                    }
                }
            }
            panic!("the program stays busy");
        }

        /// Stops a recorded server and checks that it is gone.
        fn assert_stops(layout: &Layout, mut child: Child) {
            let pid = child.id();
            write_pid(layout, "db", pid).unwrap();
            assert_eq!(running_pid(layout, "db"), Some(pid));
            stop_named(layout, "db", Duration::from_secs(20)).unwrap();
            assert!(!is_pid_alive(pid));
            assert_eq!(read_pid(layout, "db"), None);
            assert!(!child.wait().unwrap().success());
        }

        #[test]
        fn stop_leaves_another_program_alone() {
            let dir = tempfile::tempdir().unwrap();
            let layout = test_layout(&dir);
            fake_server(&layout.bin());
            // same program name, but not in Veranda's package folder
            let other = dir.path().join("mysqld");
            put_shell(&other);
            let mut child = waiting(&other);
            let pid = child.id();

            write_pid(&layout, "db", pid).unwrap();
            assert_eq!(running_pid(&layout, "db"), None);
            assert!(!may_be_running(&layout, "db"));
            assert!(!may_run_from(&layout, "db", Kind::MySql));
            stop_named(&layout, "db", Duration::ZERO).unwrap();
            assert_eq!(read_pid(&layout, "db"), None);

            write_pid(&layout, "db", pid).unwrap();
            clear_stale_pid(&layout, "db").unwrap();
            assert_eq!(read_pid(&layout, "db"), None);

            // the pid is reused between SIGTERM and SIGKILL
            assert!(!signal_ours(&layout, "db", pid, true).unwrap());

            std::thread::sleep(Duration::from_millis(200));
            assert!(is_pid_alive(pid));
            drop(child.stdin.take());
            // ended by its closed input, not by a signal
            assert_eq!(child.wait().unwrap().code(), Some(1));
        }

        #[test]
        fn stop_ends_our_server() {
            let dir = tempfile::tempdir().unwrap();
            let layout = test_layout(&dir);
            let child = waiting(&fake_server(&layout.bin()));
            write_pid(&layout, "db", child.id()).unwrap();
            assert!(may_be_running(&layout, "db"));
            assert!(may_run_from(&layout, "db", Kind::MySql));
            assert!(!may_run_from(&layout, "db", Kind::MariaDb));
            assert_stops(&layout, child);
        }

        #[test]
        fn stop_forces_a_server_that_ignores_sigterm() {
            use std::io::{BufRead, BufReader};
            use std::os::unix::process::ExitStatusExt;
            let dir = tempfile::tempdir().unwrap();
            let layout = test_layout(&dir);
            let mut child = Command::new(fake_server(&layout.bin()))
                .args(["-c", "trap '' TERM; echo ready; read line"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut line = String::new();
            BufReader::new(child.stdout.take().unwrap())
                .read_line(&mut line)
                .unwrap();
            assert_eq!(line, "ready\n");
            write_pid(&layout, "db", child.id()).unwrap();
            stop_named(&layout, "db", Duration::from_millis(500)).unwrap();
            assert_eq!(child.wait().unwrap().signal(), Some(9));
        }

        #[test]
        fn stop_works_after_the_program_was_replaced() {
            let dir = tempfile::tempdir().unwrap();
            let layout = test_layout(&dir);
            let program = fake_server(&layout.bin());
            let child = waiting(&program);
            std::fs::remove_file(&program).unwrap();
            std::fs::write(&program, "a newer version").unwrap();
            let exe = std::fs::read_link(format!("/proc/{}/exe", child.id())).unwrap();
            assert!(exe.to_string_lossy().ends_with(" (deleted)"), "{exe:?}");
            assert_stops(&layout, child);

            // the last version was removed together with its folders
            put_shell_again(&program);
            let child = waiting(&program);
            std::fs::remove_dir_all(layout.bin().join("mysql")).unwrap();
            assert_stops(&layout, child);
        }

        fn put_shell_again(program: &Path) {
            std::fs::remove_file(program).unwrap();
            put_shell(program);
        }

        #[test]
        fn stop_works_through_linked_folders() {
            use std::os::unix::fs::symlink;
            let dir = tempfile::tempdir().unwrap();
            let layout = test_layout(&dir);
            fake_server(&layout.bin());

            // the whole Veranda folder is a link
            let link = tempfile::tempdir().unwrap();
            let root = link.path().join("veranda");
            symlink(dir.path(), &root).unwrap();
            let linked = Layout::new(&root);
            let program = "mysql/1.0.0/bin/mysqld";
            assert_stops(&linked, waiting(&linked.bin().join(program)));
            assert_stops(&layout, waiting(&linked.bin().join(program)));

            // `bin/` or one version is a link to another disk
            for part in ["bin", "bin/mysql/1.0.0"] {
                let home = tempfile::tempdir().unwrap();
                let layout = test_layout(&home);
                let at = home.path().join(part);
                std::fs::create_dir_all(at.parent().unwrap()).unwrap();
                symlink(dir.path().join(part), &at).unwrap();
                assert_stops(&layout, waiting(&layout.bin().join(program)));
            }
        }

        #[test]
        fn stop_does_not_wait_for_a_zombie() {
            let dir = tempfile::tempdir().unwrap();
            let layout = test_layout(&dir);
            let mut child = waiting(&fake_server(&layout.bin()));
            let pid = child.id();
            for _ in 0..2 {
                write_pid(&layout, "db", pid).unwrap();
                let start = Instant::now();
                stop_named(&layout, "db", Duration::from_secs(20)).unwrap();
                assert!(start.elapsed() < Duration::from_secs(5));
                assert!(!is_pid_alive(pid));
                assert!(is_listed(pid));
                assert_eq!(read_pid(&layout, "db"), None);
            }
            child.wait().unwrap();
        }

        #[test]
        fn server_that_ended_by_itself_can_be_started_again() {
            let dir = tempfile::tempdir().unwrap();
            let layout = test_layout(&dir);
            let program = fake_server(&layout.bin());
            let shell = |script: &str| {
                let mut cmd = Command::new(&program);
                cmd.args(["-c", script]);
                cmd
            };
            let first = spawn_detached(&layout, "db", shell("exit 1")).unwrap();
            assert!(ends_soon(first));
            assert!(is_listed(first));
            assert_eq!(read_pid(&layout, "db"), Some(first));
            assert_eq!(running_pid(&layout, "db"), None);

            // ends by itself after a minute if this test fails
            let script = "i=0; while [ $i -lt 60 ]; do sleep 1; i=$((i+1)); done";
            let second = spawn_detached(&layout, "db", shell(script)).unwrap();
            assert_eq!(running_pid(&layout, "db"), Some(second));
            stop_named(&layout, "db", Duration::from_secs(20)).unwrap();
            assert!(!is_pid_alive(second));
            assert_eq!(read_pid(&layout, "db"), None);
        }
    }
}
