//! Database operations: initialisation, root password, SQL helpers, dumps.
//! Passwords are passed through the `MYSQL_PWD` environment variable, never on the
//! command line (visible in process lists), and stored in `etc/secrets/db-root.txt` (0600).

use crate::Veranda;
use crate::config::DbEngine;
use crate::fsutil;
use crate::packages::{Binaries, Installed, Registry};
use crate::paths::Layout;
use crate::process;
use anyhow::{Context, Result, bail};
use rand::RngExt;
use rand::distr::Alphanumeric;
use std::path::PathBuf;
use std::process::{Command, Stdio};

pub fn random_token(len: usize) -> String {
    let mut rng = rand::rng();
    (&mut rng)
        .sample_iter(Alphanumeric)
        .take(len)
        .map(char::from)
        .collect()
}

#[derive(Debug, Clone)]
pub struct DbCtx {
    pub engine: DbEngine,
    pub port: u16,
    pub pkg: Installed,
    pub data_dir: PathBuf,
    pub layout: Layout,
}

impl DbCtx {
    pub fn from_app(app: &Veranda, reg: &Registry) -> Option<Self> {
        let engine = app.config.db.engine;
        let kind = crate::services::db::kind(engine);
        let pkg = reg.active(kind, &app.config.db.version)?.clone();
        Some(Self {
            engine,
            port: app.config.db.port,
            data_dir: app.config.db_data_dir_for(&app.layout, &pkg.version),
            pkg,
            layout: app.layout.clone(),
        })
    }

    pub fn is_initialized(&self) -> bool {
        self.data_dir.join("mysql").is_dir()
    }

    pub fn server_binary(&self) -> PathBuf {
        Binaries::db_server(&self.pkg, self.engine)
    }

    pub fn is_mysql56(&self) -> bool {
        self.engine.is_mysql56(&self.pkg.version)
    }

    /// Command for one of this package's programs. MySQL 5.6 binaries carry no RUNPATH, so the
    /// libaio shim in `lib/private` (see `ensure_runtime_libs`) goes on the loader path.
    pub fn cmd<S: AsRef<std::ffi::OsStr>>(&self, program: S) -> Command {
        let mut cmd = crate::process::new_cmd(program);
        self.apply_lib_path(&mut cmd);
        cmd
    }

    pub fn apply_lib_path(&self, cmd: &mut Command) {
        if !cfg!(target_os = "linux") || !self.is_mysql56() {
            return;
        }
        let mut dirs = vec![self.pkg.path.join("lib").join("private")];
        if let Some(cur) = std::env::var_os("LD_LIBRARY_PATH") {
            dirs.extend(std::env::split_paths(&cur));
        }
        if let Ok(v) = std::env::join_paths(dirs) {
            cmd.env("LD_LIBRARY_PATH", v);
        }
    }

    /// Arguments every client tool gets first: ignore the user's own ~/.my.cnf (which may carry a
    /// password for another server) and skip TLS on loopback (MariaDB 11.4+ clients require it
    /// by default and the local server has no certificate).
    pub fn client_base_args(&self) -> Vec<String> {
        let conf = crate::services::db::conf_path(&self.layout, self.engine);
        let mut v = vec![format!("--defaults-file={}", conf.display())];
        match self.engine {
            DbEngine::MariaDb => v.push("--skip-ssl".into()),
            DbEngine::MySql if self.is_mysql56() => v.push("--skip-ssl".into()),
            // caching_sha2_password needs a secure channel for the first login after a server
            // start; without TLS that is the RSA key exchange, which the client only does when
            // asked. Otherwise every cold connection fails with ERROR 2061.
            DbEngine::MySql => {
                v.push("--ssl-mode=DISABLED".into());
                v.push("--get-server-public-key".into());
            }
        }
        v
    }

    fn client(&self, password: Option<&str>) -> Command {
        let mut cmd = self.cmd(Binaries::db_client(&self.pkg, self.engine));
        cmd.args(self.client_base_args());
        cmd.args([
            "--protocol=tcp",
            "-h",
            "127.0.0.1",
            "-P",
            &self.port.to_string(),
            "-u",
            "root",
            "--batch",
            "--skip-column-names",
        ]);
        cmd.env_remove("MYSQL_PWD");
        if let Some(pw) = password {
            cmd.env("MYSQL_PWD", pw);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    /// Client that loads SQL Veranda did not write (imports, dumps, another server). Binary mode
    /// turns off the client's own commands (`\!`, `system`, `source`, `tee`, `pager`), which would
    /// run programs or touch files on this computer; only `DELIMITER` and `\C` stay. Without
    /// local-infile the client also never sends a file of this computer (`LOAD DATA LOCAL`).
    pub(crate) fn loader(&self, password: &str) -> Command {
        let mut cmd = self.cmd(Binaries::db_client(&self.pkg, self.engine));
        // --defaults-file must stay first
        cmd.args(self.client_base_args())
            .args([
                "--binary-mode",
                "--local-infile=0",
                "--protocol=tcp",
                "-h",
                "127.0.0.1",
                "-P",
                &self.port.to_string(),
                "-u",
                "root",
            ])
            .env("MYSQL_PWD", password)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        cmd
    }

    /// Run SQL statements through the client; returns stdout.
    pub fn sql(&self, sql: &str, password: Option<&str>) -> Result<String> {
        let mut child = self
            .client(password)
            .spawn()
            .context("starting the database client")?;
        {
            use std::io::Write;
            let mut stdin = child.stdin.take().context("client stdin")?;
            stdin.write_all(sql.as_bytes())?;
            stdin.write_all(b"\n")?;
        }
        let out = child.wait_with_output()?;
        if !out.status.success() {
            bail!(
                "SQL failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

pub fn root_password_file(layout: &Layout) -> PathBuf {
    layout.secrets().join("db-root.txt")
}

/// `None` until the database was set up once; `Some("")` when root deliberately has no
/// password (Laragon/XAMPP style, see [`set_root_password`]).
pub fn root_password(layout: &Layout) -> Result<Option<String>> {
    match std::fs::read_to_string(root_password_file(layout)) {
        Ok(s) => Ok(Some(s.trim().to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Generate and persist a random root password if none exists yet.
pub fn ensure_root_password_file(layout: &Layout) -> Result<String> {
    if let Some(pw) = root_password(layout)? {
        return Ok(pw);
    }
    let pw = random_token(24);
    fsutil::write_private(&root_password_file(layout), pw.as_bytes())?;
    Ok(pw)
}

/// Create the data directory (server must be stopped).
pub fn initialize(db: &DbCtx) -> Result<()> {
    std::fs::create_dir_all(&db.data_dir)?;
    fsutil::make_private_dir(&db.data_dir)?;
    match db.engine {
        DbEngine::MariaDb => {
            let tool = Binaries::mariadb_install_db(&db.pkg)
                .context("mariadb-install-db not found in the package")?;
            let mut cmd = crate::process::new_cmd(&tool);
            cmd.arg(format!("--datadir={}", db.data_dir.display()));
            if cfg!(windows) {
                // The Windows tool also creates my.ini and sets the password directly.
                let pw = ensure_root_password_file(&db.layout)?;
                cmd.arg(format!("--password={pw}"));
            } else {
                cmd.arg(format!("--basedir={}", db.pkg.path.display()))
                    .arg("--auth-root-authentication-method=normal")
                    .arg("--skip-test-db")
                    .arg("--skip-name-resolve");
            }
            cmd.current_dir(&db.pkg.path);
            process::run_capture(cmd).context("mariadb-install-db")?;
        }
        DbEngine::MySql if db.is_mysql56() => {
            initialize_mysql56(db, crate::Platform::current().is_windows())?;
        }
        DbEngine::MySql => {
            let mut cmd = db.cmd(db.server_binary());
            cmd.arg("--initialize-insecure")
                .arg(format!("--basedir={}", db.pkg.path.display()))
                .arg(format!("--datadir={}", db.data_dir.display()))
                .arg(format!(
                    "--log-error={}",
                    db.layout.logs().join("mysql-init.log").display()
                ))
                .current_dir(&db.pkg.path);
            process::run_capture(cmd).context("mysqld --initialize-insecure")?;
        }
    }
    Ok(())
}

/// 5.6 has no --initialize. Both ways leave root with an empty password: the Perl script, and on
/// Windows the ready-made data folder of the package.
fn initialize_mysql56(db: &DbCtx, windows: bool) -> Result<()> {
    if windows {
        return crate::mysql56_windows::copy_packaged_data(&db.pkg.path, &db.data_dir);
    }
    let tool = db.pkg.path.join("scripts").join("mysql_install_db");
    if !tool.is_file() {
        bail!("scripts/mysql_install_db not found in the MySQL 5.6 package");
    }
    let mut cmd = db.cmd(&tool);
    cmd.arg("--no-defaults")
        .arg(format!("--basedir={}", db.pkg.path.display()))
        .arg(format!("--datadir={}", db.data_dir.display()))
        .arg("--keep-my-cnf")
        .arg("--skip-name-resolve")
        .current_dir(&db.pkg.path);
    process::run_capture(cmd).context("mysql_install_db")?;
    Ok(())
}

/// Change root's password (both localhost and 127.0.0.1 identities). An empty `new` removes
/// the password: the server only listens on 127.0.0.1, so this matches what projects written
/// for Laragon or XAMPP expect (`root` with no password) while staying local-only.
pub fn set_root_password(db: &DbCtx, current: Option<&str>, new: &str) -> Result<()> {
    if !new.is_empty()
        && (new.len() < 8
            || !new
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.!@#%^*+=".contains(c)))
    {
        bail!(
            "password must be at least 8 characters and only contain letters, digits and -_.!@#%^*+="
        );
    }
    let q = new.replace('\\', "\\\\").replace('\'', "\\'");
    let sql = match db.engine {
        DbEngine::MariaDb => format!(
            "ALTER USER 'root'@'localhost' IDENTIFIED BY '{q}';\nCREATE USER IF NOT EXISTS 'root'@'127.0.0.1' IDENTIFIED BY '{q}';\nGRANT ALL PRIVILEGES ON *.* TO 'root'@'127.0.0.1' WITH GRANT OPTION;\nALTER USER 'root'@'127.0.0.1' IDENTIFIED BY '{q}';\nFLUSH PRIVILEGES;"
        ),
        // 5.6 has no ALTER USER ... IDENTIFIED BY. A new data folder also has anonymous users,
        // root on ::1 and on the host name, and an open `test` database; those are removed.
        DbEngine::MySql if db.is_mysql56() => format!(
            "GRANT ALL PRIVILEGES ON *.* TO 'root'@'127.0.0.1' WITH GRANT OPTION;\nSET PASSWORD FOR 'root'@'localhost' = PASSWORD('{q}');\nSET PASSWORD FOR 'root'@'127.0.0.1' = PASSWORD('{q}');\nDELETE FROM mysql.user WHERE User = '' OR (User = 'root' AND Host NOT IN ('localhost', '127.0.0.1'));\nDELETE FROM mysql.db WHERE Db = 'test' OR Db = 'test\\\\_%';\nDROP DATABASE IF EXISTS test;\nFLUSH PRIVILEGES;"
        ),
        DbEngine::MySql => format!(
            "ALTER USER 'root'@'localhost' IDENTIFIED BY '{q}';\nCREATE USER IF NOT EXISTS 'root'@'127.0.0.1' IDENTIFIED BY '{q}';\nGRANT ALL PRIVILEGES ON *.* TO 'root'@'127.0.0.1' WITH GRANT OPTION;\nALTER USER 'root'@'127.0.0.1' IDENTIFIED BY '{q}';\nFLUSH PRIVILEGES;"
        ),
    };
    let attempt = db.sql(&sql, current);
    let result = match attempt {
        Ok(_) => Ok(()),
        // An earlier attempt may have set the password and stopped before the clean-up: run all
        // of it again with the stored password.
        Err(_) if current.is_none() && db.is_mysql56() => db
            .sql(&sql, root_password(&db.layout)?.as_deref())
            .map(|_| ()),
        // Windows mariadb-install-db already set the password from the file.
        Err(_) if current.is_none() => db
            .sql("SELECT 1", root_password(&db.layout)?.as_deref())
            .map(|_| ()),
        Err(e) => Err(e),
    };
    result?;
    fsutil::write_private(&root_password_file(&db.layout), new.as_bytes())?;
    Ok(())
}

/// A leading `-` is refused: the client tools would read the name as an option.
pub fn is_valid_db_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub fn create_database(db: &DbCtx, name: &str) -> Result<()> {
    if !is_valid_db_name(name) {
        bail!(
            "database name may only contain letters, digits, _ and - (max 64) and must not start with -"
        );
    }
    let pw = root_password(&db.layout)?
        .context("root password unknown; run `veranda db reset-password`")?;
    db.sql(&format!("CREATE DATABASE IF NOT EXISTS `{name}` CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci;"), Some(&pw))?;
    Ok(())
}

pub fn drop_database(db: &DbCtx, name: &str) -> Result<()> {
    if !is_valid_db_name(name) || SYSTEM_DBS.iter().any(|s| s.eq_ignore_ascii_case(name)) {
        bail!("refusing to drop `{name}`");
    }
    let pw = root_password(&db.layout)?.context("root password unknown")?;
    db.sql(&format!("DROP DATABASE IF EXISTS `{name}`;"), Some(&pw))?;
    Ok(())
}

/// Drop one user database after dumping it to `backups/dropped/` (outside backup rotation).
/// `confirm` must repeat the name exactly; nothing is dropped when the dump fails.
pub fn drop_database_with_backup(db: &DbCtx, name: &str, confirm: &str) -> Result<PathBuf> {
    if confirm != name {
        bail!("the confirmation does not match the database name");
    }
    if !is_valid_db_name(name) || SYSTEM_DBS.iter().any(|s| s.eq_ignore_ascii_case(name)) {
        bail!("refusing to drop `{name}`");
    }
    if !list_databases(db)?.iter().any(|n| n == name) {
        bail!("database `{name}` does not exist");
    }
    let dir = db.layout.backups().join("dropped");
    std::fs::create_dir_all(&dir)?;
    fsutil::make_private_dir(&dir)?;
    let dest = dir.join(format!("{name}-{}.sql.gz", fsutil::timestamp()));
    let pw = root_password(&db.layout)?.context("root password unknown")?;
    let mut cmd = db.cmd(Binaries::db_dump(&db.pkg, db.engine));
    cmd.args(db.client_base_args());
    cmd.args([
        "--protocol=tcp",
        "-h",
        "127.0.0.1",
        "-P",
        &db.port.to_string(),
        "-u",
        "root",
        "--single-transaction",
        "--routines",
        "--events",
        "--triggers",
        "--databases",
        name,
    ])
    .env("MYSQL_PWD", pw);
    run_dump_to(cmd, &dest).context("backup before drop failed; nothing was dropped")?;
    drop_database(db, name)?;
    Ok(dest)
}

pub fn list_databases(db: &DbCtx) -> Result<Vec<String>> {
    let pw = root_password(&db.layout)?.context("root password unknown")?;
    let out = db.sql("SHOW DATABASES;", Some(&pw))?;
    Ok(out
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect())
}

/// Databases that belong to the server itself and must never be dumped into a bundle.
pub const SYSTEM_DBS: &[&str] = &["information_schema", "performance_schema", "mysql", "sys"];

/// Dump the user databases (never the system ones) into one SQL file with `CREATE DATABASE`
/// and `USE` statements, so it can be loaded into an empty server. Returns the names.
pub fn dump_user_databases(db: &DbCtx, dest: &std::path::Path) -> Result<Vec<String>> {
    let pw = root_password(&db.layout)?.context("root password unknown")?;
    let names: Vec<String> = list_databases(db)?
        .into_iter()
        .filter(|n| !SYSTEM_DBS.contains(&n.as_str()))
        .collect();
    if names.is_empty() {
        std::fs::write(dest, "-- no user databases\n")?;
        return Ok(names);
    }
    let file = std::fs::File::create(dest)?;
    let mut cmd = db.cmd(Binaries::db_dump(&db.pkg, db.engine));
    cmd.args(db.client_base_args());
    cmd.args([
        "--protocol=tcp",
        "-h",
        "127.0.0.1",
        "-P",
        &db.port.to_string(),
        "-u",
        "root",
        "--single-transaction",
        "--skip-lock-tables",
        "--routines",
        "--events",
        "--triggers",
        "--databases",
    ])
    .args(&names)
    .env("MYSQL_PWD", pw)
    .stdin(Stdio::null())
    .stdout(Stdio::from(file))
    .stderr(Stdio::piped());
    let out = cmd.output()?;
    if !out.status.success() {
        let _ = std::fs::remove_file(dest);
        bail!(
            "dump failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    fsutil::make_private_file(dest)?;
    Ok(names)
}

/// Copy SQL to the client without the `\-` comment that newer `mariadb-dump` versions put first:
/// some clients refuse it, and binary mode already turns off what it guards against.
fn copy_sql(mut from: impl std::io::Read, to: &mut impl std::io::Write) -> std::io::Result<u64> {
    use std::io::Read;
    let mut head = Vec::new();
    from.by_ref().take(64).read_to_end(&mut head)?;
    let marked = [&b"/*!999999\\-"[..], b"/*M!999999\\-"]
        .iter()
        .any(|m| head.starts_with(m));
    let skip = match head.windows(2).position(|w| w == b"*/") {
        Some(end) if marked => end + 2,
        _ => 0,
    };
    std::io::copy(&mut head[skip..].chain(from), to)
}

/// Load a plain or gzip SQL file (as written by [`dump_user_databases`] or [`dump_all`]) into the
/// running server as root, with the checks and errors of [`import_sql`]. A dump of a server
/// without databases still holds a comment, so it is not refused as empty.
pub fn import_file(db: &DbCtx, file: &std::path::Path) -> Result<()> {
    // The cancel flag belongs to import_sql and may still be set from an earlier import.
    let never = || false;
    let total = sql_file_len(file)?;
    let gzip = file
        .extension()
        .is_some_and(|x| x.eq_ignore_ascii_case("gz"));
    let feed = Feed::new(total);
    let reader = open_sql(file, gzip, &feed, &never)?;
    let pw = root_password(&db.layout)?.context("root password unknown")?;
    run_client(db.loader(&pw), reader, feed, &never, &|_, _, _| {})
}

/// Stable texts; the UI matches them to show a translated message.
const ZIP_DAMAGED: &str = "the .sql file inside the zip is damaged (read, CRC or size error); nothing was imported from it";
const FILE_DAMAGED: &str = "the SQL file is damaged or cannot be read; nothing was imported";
const FILE_EMPTY: &str = "the SQL file is empty; nothing was imported";
const CANCELLED: &str = "import cancelled";
/// Added only when SQL was already on its way to the server.
const PARTIAL: &str = "part of the data may already be loaded";
const READ_FAILED: &str = "reading the file failed during the import; the database client was stopped and part of the data may already be loaded";

static SQL_IMPORT_RUNNING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static SQL_IMPORT_CANCEL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Stop the running [`import_sql`]: the client process is killed.
pub fn request_import_cancel() {
    SQL_IMPORT_CANCEL.store(true, std::sync::atomic::Ordering::SeqCst);
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct SqlImportOptions {
    /// Default database for statements without `USE`.
    pub database: Option<String>,
    /// Create `database` first, once the file passed its checks.
    #[serde(default)]
    pub create: bool,
    /// Empty `sql_mode` for this session only: old dumps with zero dates load.
    #[serde(default)]
    pub relaxed: bool,
}

/// Counts bytes passing through a reader; progress is read by the feeding loop.
struct Counting<R> {
    inner: R,
    n: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl<R: std::io::Read> std::io::Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let k = self.inner.read(buf)?;
        self.n
            .fetch_add(k as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(k)
    }
}

/// State shared between the reader of an SQL file and [`run_client`].
struct Feed {
    total: u64,
    /// Bytes read from the file so far.
    counter: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Reading failed; the client must be killed.
    failed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The client has ended; a reader that failed may let go of its pipe.
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Feed {
    fn new(total: u64) -> Self {
        Self {
            total,
            counter: Default::default(),
            failed: Default::default(),
            stop: Default::default(),
        }
    }
}

/// Keep only the client's `ERROR ...` lines, shortened; never the rest of stderr.
fn client_errors(stderr: &str) -> String {
    let lines: Vec<String> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("ERROR"))
        .take(3)
        .map(|l| {
            if l.chars().count() > 240 {
                format!("{}…", l.chars().take(240).collect::<String>())
            } else {
                l.to_string()
            }
        })
        .collect();
    if lines.is_empty() {
        "the database client stopped with an error".into()
    } else {
        lines.join("\n")
    }
}

/// The client failed before its first statement (no connection, login or default database):
/// only errors raised while running the file carry ` at line N` before the colon.
fn failed_before_first_statement(stderr: &str) -> bool {
    stderr
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("ERROR"))
        .and_then(|l| l.split_once(':'))
        .is_some_and(|(head, _)| {
            head.strip_prefix("ERROR ")
                .is_some_and(|c| c.starts_with(|c: char| c.is_ascii_digit()))
                && !head.contains(" at line ")
        })
}

fn is_blank(data: &[u8]) -> bool {
    data.iter().all(u8::is_ascii_whitespace)
}

fn cancel_requested() -> bool {
    SQL_IMPORT_CANCEL.load(std::sync::atomic::Ordering::SeqCst)
}

/// Size of a regular, non-empty file. Pipes are refused: the file is read twice.
fn sql_file_len(file: &std::path::Path) -> Result<u64> {
    let meta = std::fs::metadata(file).context("opening the SQL file")?;
    if !meta.is_file() {
        bail!("not a file");
    }
    if meta.len() == 0 {
        bail!(FILE_EMPTY);
    }
    Ok(meta.len())
}

/// Open a plain or gzip SQL file once it is known to have content.
fn open_sql(
    file: &std::path::Path,
    gzip: bool,
    feed: &Feed,
    cancelled: &dyn Fn() -> bool,
) -> Result<Box<dyn std::io::Read + Send>> {
    let open = || -> Result<Box<dyn std::io::Read + Send>> {
        let r = Counting {
            inner: std::io::BufReader::new(
                std::fs::File::open(file).context("opening the SQL file")?,
            ),
            n: feed.counter.clone(),
        };
        Ok(if gzip {
            // Multi-member: `cat a.gz b.gz` and parallel compressors write several gzip parts.
            Box::new(flate2::read::MultiGzDecoder::new(r))
        } else {
            Box::new(r)
        })
    };
    require_content(open()?, cancelled)?;
    feed.counter.store(0, std::sync::atomic::Ordering::Relaxed);
    open()
}

/// Refuse a file with nothing but whitespace; reads only up to the first other byte.
fn require_content(mut r: impl std::io::Read, cancelled: &dyn Fn() -> bool) -> Result<()> {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if cancelled() {
            bail!(CANCELLED);
        }
        match r.read(&mut buf) {
            Ok(0) => bail!(FILE_EMPTY),
            Ok(k) if !is_blank(&buf[..k]) => return Ok(()),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => bail!(FILE_DAMAGED),
        }
    }
}

/// Load a `.sql`, `.sql.gz` or `.zip` (one `.sql` inside) into the running server as root.
/// The file is streamed; `progress(stage, done, total)` is called about every 4 MB, with
/// stage `"check"` while a `.zip` entry is verified and `"import"` while the client loads it.
pub fn import_sql(
    db: &DbCtx,
    file: &std::path::Path,
    opts: &SqlImportOptions,
    progress: &dyn Fn(&str, u64, u64),
) -> Result<()> {
    use std::sync::atomic::Ordering;
    if SQL_IMPORT_RUNNING.swap(true, Ordering::SeqCst) {
        bail!("an SQL import is already running");
    }
    SQL_IMPORT_CANCEL.store(false, Ordering::SeqCst);
    let r = import_sql_inner(db, file, opts, progress);
    SQL_IMPORT_RUNNING.store(false, Ordering::SeqCst);
    r
}

fn import_sql_inner(
    db: &DbCtx,
    file: &std::path::Path,
    opts: &SqlImportOptions,
    progress: &dyn Fn(&str, u64, u64),
) -> Result<()> {
    use std::io::Read;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    let name = file
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if let Some(d) = &opts.database
        && !is_valid_db_name(d)
    {
        bail!("invalid database name");
    }
    let mut feed = Feed::new(sql_file_len(file)?);
    let reader: Box<dyn Read + Send> = if name.ends_with(".sql") || name.ends_with(".sql.gz") {
        open_sql(file, name.ends_with(".gz"), &feed, &cancel_requested)?
    } else if name.ends_with(".zip") {
        let input = std::fs::File::open(file).context("opening the SQL file")?;
        let mut zip =
            zip::ZipArchive::new(std::io::BufReader::new(input)).context("reading the zip")?;
        let sql: Vec<usize> = (0..zip.len())
            .filter(|&i| {
                zip.by_index_raw(i).is_ok_and(|e| {
                    e.is_file() && e.name().is_ok_and(|n| n.to_lowercase().ends_with(".sql"))
                })
            })
            .collect();
        if sql.len() != 1 {
            bail!("the zip must contain exactly one .sql file; extract it first");
        }
        let total = zip.by_index_raw(sql[0])?.size();
        let idx = sql[0];
        // Read the whole entry first (the zip reader checks size and CRC at the end), so a
        // damaged archive never reaches the client half-loaded.
        {
            progress("check", 0, total);
            let e = zip
                .by_index(idx)
                .map_err(|_| anyhow::anyhow!(ZIP_DAMAGED))?;
            let n = Arc::new(AtomicU64::new(0));
            let mut r = Counting {
                inner: e,
                n: n.clone(),
            };
            let mut buf = vec![0u8; 256 * 1024];
            let mut last = 0u64;
            let mut blank = true;
            loop {
                if cancel_requested() {
                    bail!(CANCELLED);
                }
                match r.read(&mut buf) {
                    Ok(0) => break,
                    Ok(k) => blank = blank && is_blank(&buf[..k]),
                    Err(_) => bail!(ZIP_DAMAGED),
                }
                let done = n.load(Ordering::Relaxed);
                if done >= last + 4 * 1024 * 1024 {
                    progress("check", done, total);
                    last = done;
                }
            }
            if n.load(Ordering::Relaxed) != total {
                bail!(ZIP_DAMAGED);
            }
            if blank {
                bail!(FILE_EMPTY);
            }
        }
        // The entry reader borrows the archive; a pipe thread owns both instead.
        let (pr, pw) = std::io::pipe().context("pipe")?;
        feed.total = total;
        let n = feed.counter.clone();
        let (failed, stop) = (feed.failed.clone(), feed.stop.clone());
        std::thread::spawn(move || {
            let mut pw = pw;
            let ok = match zip.by_index(idx) {
                Ok(e) => {
                    let mut r = Counting { inner: e, n };
                    match std::io::copy(&mut r, &mut pw) {
                        Ok(k) => k == total,
                        // The client went away; its own status reports why.
                        Err(e) => e.kind() == std::io::ErrorKind::BrokenPipe,
                    }
                }
                Err(_) => false,
            };
            if !ok {
                failed.store(true, Ordering::SeqCst);
                // Keep the pipe open so the client never sees a clean end of input.
                while !stop.load(Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            }
        });
        Box::new(pr)
    } else {
        bail!("choose a .sql, .sql.gz or .zip file");
    };

    let pw = root_password(&db.layout)?.context("root password unknown")?;
    if cancel_requested() {
        bail!(CANCELLED);
    }
    if let Some(d) = opts.database.as_deref().filter(|_| opts.create) {
        create_database(db, d)?;
    }
    let mut cmd = db.loader(&pw);
    if opts.relaxed {
        cmd.arg("--init-command=SET SESSION sql_mode='NO_ENGINE_SUBSTITUTION'");
    }
    cmd.arg("--max-allowed-packet=256M");
    if let Some(d) = &opts.database {
        cmd.arg(d);
    }
    run_client(cmd, reader, feed, &cancel_requested, progress)
}

/// Feed `reader` to the database client and report how it ended. [`PARTIAL`] is added to an error
/// only when SQL may already have run.
fn run_client(
    mut cmd: Command,
    reader: Box<dyn std::io::Read + Send>,
    feed: Feed,
    cancel: &dyn Fn() -> bool,
    progress: &dyn Fn(&str, u64, u64),
) -> Result<()> {
    use std::io::Read;
    use std::sync::atomic::Ordering;
    let Feed {
        total,
        counter,
        failed,
        stop,
    } = feed;
    let mut child = cmd.spawn().context("running the database client")?;
    let mut stdin = child.stdin.take().context("client stdin")?;
    let mut stderr = child.stderr.take().context("client stderr")?;
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = (&mut stderr).take(64 * 1024).read_to_end(&mut buf);
        let _ = std::io::copy(&mut stderr, &mut std::io::sink());
        String::from_utf8_lossy(&buf).into_owned()
    });
    let (feed_failed, feed_stop) = (failed.clone(), stop.clone());
    let feeder = std::thread::spawn(move || {
        let r = copy_sql(reader, &mut stdin);
        if matches!(&r, Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe) {
            feed_failed.store(true, Ordering::SeqCst);
            // Hold stdin until the client is killed, so it cannot commit a truncated tail.
            while !feed_stop.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        drop(stdin);
        r
    });

    let mut last = u64::MAX;
    let mut cancelled = false;
    let mut killed = false;
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if cancel() && !cancelled {
            cancelled = true;
            let _ = child.kill();
        }
        if failed.load(Ordering::SeqCst) && !killed {
            killed = true;
            let _ = child.kill();
        }
        let done = counter.load(Ordering::Relaxed);
        if last == u64::MAX || done >= last + 4 * 1024 * 1024 {
            progress("import", done, total);
            last = done;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    };
    stop.store(true, Ordering::SeqCst);
    let fed = feeder
        .join()
        .unwrap_or_else(|_| Err(std::io::Error::other("feeder")));
    let errs = err_reader.join().unwrap_or_default();
    if cancelled {
        if counter.load(Ordering::Relaxed) == 0 {
            bail!(CANCELLED);
        }
        bail!("{CANCELLED}\n{PARTIAL}");
    }
    if failed.load(Ordering::SeqCst) {
        bail!(READ_FAILED);
    }
    if !status.success() {
        let errors = client_errors(&errs);
        if failed_before_first_statement(&errs) {
            bail!("import failed: {errors}");
        }
        bail!("import failed: {errors}\n{PARTIAL}");
    }
    if let Err(e) = fed {
        bail!("reading the SQL file: {e}\n{PARTIAL}");
    }
    progress("import", total, total);
    Ok(())
}

/// Dump every database into `dest` (plain SQL).
pub fn dump_all(db: &DbCtx, dest: &std::path::Path) -> Result<()> {
    let pw = root_password(&db.layout)?.context("root password unknown")?;
    let mut cmd = db.cmd(Binaries::db_dump(&db.pkg, db.engine));
    cmd.args(db.client_base_args());
    cmd.args([
        "--protocol=tcp",
        "-h",
        "127.0.0.1",
        "-P",
        &db.port.to_string(),
        "-u",
        "root",
    ])
    .args([
        "--all-databases",
        "--single-transaction",
        "--routines",
        "--events",
        "--triggers",
    ])
    .env("MYSQL_PWD", pw);
    run_dump_to(cmd, dest)
}

/// Run a dump command, writing its output to `dest`; a `.gz` destination is gzip-compressed
/// on the fly (SQL dumps shrink 5-10x).
fn run_dump_to(mut cmd: Command, dest: &std::path::Path) -> Result<()> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().context("starting the dump tool")?;
    let mut pipe = child.stdout.take().context("dump pipe")?;
    let file = std::fs::File::create(dest)?;
    let gzip = dest.extension().is_some_and(|x| x == "gz");
    let copied: Result<()> = (|| {
        if gzip {
            let mut enc = flate2::write::GzEncoder::new(
                std::io::BufWriter::new(file),
                flate2::Compression::default(),
            );
            std::io::copy(&mut pipe, &mut enc)?;
            enc.finish()?
                .into_inner()
                .map_err(|e| e.into_error())?
                .sync_all()?;
        } else {
            let mut w = std::io::BufWriter::new(file);
            std::io::copy(&mut pipe, &mut w)?;
            w.into_inner().map_err(|e| e.into_error())?.sync_all()?;
        }
        Ok(())
    })();
    let out = child.wait_with_output()?;
    if !out.status.success() || copied.is_err() {
        let _ = std::fs::remove_file(dest);
        if let Err(e) = copied {
            bail!("writing the dump: {e}");
        }
        bail!(
            "dump failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    fsutil::make_private_file(dest)?;
    Ok(())
}

pub fn shutdown(db: &DbCtx, password: &str) -> Result<()> {
    let mut cmd = db.cmd(Binaries::db_admin(&db.pkg, db.engine));
    cmd.args(db.client_base_args());
    cmd.args([
        "--protocol=tcp",
        "-h",
        "127.0.0.1",
        "-P",
        &db.port.to_string(),
        "-u",
        "root",
        "shutdown",
    ])
    .env("MYSQL_PWD", password);
    process::run_capture(cmd)?;
    Ok(())
}

#[cfg(test)]
#[path = "db_live_test.rs"]
mod live;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_and_names() {
        let t = random_token(24);
        assert_eq!(t.len(), 24);
        assert!(t.chars().all(|c| c.is_ascii_alphanumeric()));
        assert!(is_valid_db_name("my_app-1"));
        assert!(!is_valid_db_name("drop table"));
        for ok in ["a", "_x", "9toko", "toko-", "a--b", &"n".repeat(64)] {
            assert!(is_valid_db_name(ok), "{ok}");
        }
        for bad in ["", "-", "-toko", "--help", &"n".repeat(65)] {
            assert!(!is_valid_db_name(bad), "{bad}");
        }
    }

    #[test]
    fn leading_dash_refused_by_every_database_action() {
        let dir = tempfile::tempdir().unwrap();
        let db = fake_ctx(dir.path());
        let err = create_database(&db, "-toko").unwrap_err().to_string();
        assert!(err.contains("must not start with -"), "{err}");
        let err = drop_database(&db, "-toko").unwrap_err().to_string();
        assert!(err.contains("refusing to drop"), "{err}");
        let err = drop_database_with_backup(&db, "-toko", "-toko").unwrap_err();
        assert!(err.to_string().contains("refusing to drop"), "{err}");
    }

    #[test]
    fn only_connection_errors_count_as_before_the_first_statement() {
        for before in [
            "ERROR 2002 (HY000): Can't connect to server",
            "note\nERROR 1045 (28000): Access denied for user 'root'@'localhost'",
            "ERROR 1049 (42000): Unknown database 'x'",
        ] {
            assert!(failed_before_first_statement(before), "{before}");
        }
        for after in [
            "ERROR 1064 (42000) at line 2: You have an error",
            "ERROR 2013 (HY000) at line 9: Lost connection to server during query",
            "ERROR at line 3: Unknown command '\\x'.",
            "ERROR: ASCII '\\0' appeared in the statement",
            "Killed",
            "",
        ] {
            assert!(!failed_before_first_statement(after), "{after}");
        }
    }

    // import_sql uses a process-wide running flag; serialise the tests that call it.
    static IMPORT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn fake_ctx(root: &std::path::Path) -> DbCtx {
        DbCtx {
            engine: DbEngine::MariaDb,
            port: 0,
            pkg: Installed {
                kind: crate::manifest::Kind::MariaDb,
                version: "0.0.0".into(),
                path: root.join("pkg"),
                source: "test".into(),
                installed_at: String::new(),
                digests: Vec::new(),
            },
            data_dir: root.join("data"),
            layout: Layout::new(root),
        }
    }

    fn fake_mysql56(root: &std::path::Path) -> DbCtx {
        let mut db = fake_ctx(root);
        db.engine = DbEngine::MySql;
        db.pkg.kind = crate::manifest::Kind::MySql;
        db.pkg.version = "5.6.51".into();
        std::fs::create_dir_all(&db.pkg.path).unwrap();
        db
    }

    #[test]
    fn foreign_sql_is_always_loaded_in_binary_mode() {
        let dir = tempfile::tempdir().unwrap();
        for (engine, version) in [
            (DbEngine::MariaDb, "13.0.2"),
            (DbEngine::MySql, "9.7.4"),
            (DbEngine::MySql, "5.6.51"),
        ] {
            let mut db = fake_ctx(dir.path());
            db.engine = engine;
            db.pkg.version = version.into();
            let cmd = db.loader("dummy");
            let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
            assert!(args[0].starts_with("--defaults-file="), "{version}");
            assert_eq!(
                args.iter().filter(|a| a.contains("binary-mode")).count(),
                1,
                "{version}"
            );
            assert!(args.contains(&"--binary-mode"), "{version}");
            let infile: Vec<_> = args.iter().filter(|a| a.contains("infile")).collect();
            assert_eq!(infile, [&"--local-infile=0"], "{version}");
            assert!(args.iter().all(|a| !a.contains("dummy")), "{version}");
        }
    }

    #[test]
    fn only_a_leading_sandbox_comment_is_left_out() {
        let copy = |sql: &[u8]| {
            let mut out = Vec::new();
            copy_sql(sql, &mut out).unwrap();
            out
        };
        for head in ["/*!999999\\-", "/*M!999999\\-"] {
            let dump = format!("{head} enable the sandbox mode */ \n-- MariaDB dump\nSELECT 1;\n");
            assert_eq!(copy(dump.as_bytes()), b" \n-- MariaDB dump\nSELECT 1;\n");
        }
        let long = [
            &b"DELIMITER ;;\r\nSELECT '\0' ;;\r\n"[..],
            &[b'x'; 200],
            b"\n/*!999999\\- enable the sandbox mode */",
        ]
        .concat();
        for sql in [&b""[..], b"SELECT 1;", b"/*!40101 SET x=1 */;\n", &long] {
            assert_eq!(copy(sql), sql);
        }
    }

    #[test]
    fn mysql56_initialisation_differs_per_platform() {
        let dir = tempfile::tempdir().unwrap();
        let db = fake_mysql56(dir.path());
        // a data folder in the package must not change what Linux does
        std::fs::create_dir_all(db.pkg.path.join("data")).unwrap();
        let err = initialize_mysql56(&db, false).unwrap_err();
        assert!(err.to_string().contains("scripts/mysql_install_db"));
        let err = initialize_mysql56(&db, true).unwrap_err();
        assert!(format!("{err:#}").contains("incomplete"));
        assert!(!db.is_initialized());
    }

    #[cfg(unix)]
    #[test]
    fn mysql56_on_linux_still_runs_the_install_script() {
        let dir = tempfile::tempdir().unwrap();
        let db = fake_mysql56(dir.path());
        let tool = db.pkg.path.join("scripts/mysql_install_db");
        std::fs::create_dir_all(tool.parent().unwrap()).unwrap();
        std::fs::write(&tool, "#!/bin/sh\nprintf '%s\\n' \"$@\" > args.txt\n").unwrap();
        fsutil::make_executable(&tool).unwrap();
        initialize_mysql56(&db, false).unwrap();
        let args = std::fs::read_to_string(db.pkg.path.join("args.txt")).unwrap();
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            [
                "--no-defaults".to_string(),
                format!("--basedir={}", db.pkg.path.display()),
                format!("--datadir={}", db.data_dir.display()),
                "--keep-my-cnf".to_string(),
                "--skip-name-resolve".to_string(),
            ]
        );
    }

    #[test]
    fn client_errors_truncates_long_lines_and_keeps_three() {
        let long = format!("ERROR 1064 (42000) at line 7: {}", "x".repeat(300));
        let stderr = format!("noise\n{long}\nERROR 2\nwarning\nERROR 3\nERROR 4\n");
        let out = client_errors(&stderr);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines.iter().all(|l| l.starts_with("ERROR")));
        assert!(lines[0].ends_with('…'));
        assert_eq!(lines[0].chars().count(), 241);
        assert_eq!(lines[1], "ERROR 2");
        assert_eq!(lines[2], "ERROR 3");
        assert_eq!(
            client_errors("no error lines"),
            "the database client stopped with an error"
        );
    }

    #[test]
    fn invalid_database_name_rejected_before_opening_file() {
        let _g = IMPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let ctx = fake_ctx(dir.path());
        for name in ["nama-tidak sah!", "-toko"] {
            let opts = SqlImportOptions {
                database: Some(name.into()),
                ..Default::default()
            };
            let err = import_sql(
                &ctx,
                &dir.path().join("tidak_ada.sql"),
                &opts,
                &|_, _, _| {},
            )
            .unwrap_err();
            assert_eq!(err.to_string(), "invalid database name");
        }
    }

    #[test]
    fn running_flag_released_after_error() {
        let _g = IMPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let ctx = fake_ctx(dir.path());
        let missing = dir.path().join("tidak_ada.sql");
        let opts = SqlImportOptions::default();
        for _ in 0..2 {
            let err = import_sql(&ctx, &missing, &opts, &|_, _, _| {}).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.starts_with("opening the SQL file"), "{msg}");
            assert!(!msg.contains("already running"), "{msg}");
            assert!(!msg.contains(PARTIAL), "{msg}");
        }
    }

    /// `import_sql` against a shell script standing in for the database client; no server.
    #[cfg(unix)]
    mod sql_import {
        use super::*;
        use std::io::Write;
        use std::path::Path;

        const SQL: &[u8] = b"CREATE TABLE t (id INT);\nINSERT INTO t VALUES (1);\n";
        /// Records its arguments and everything it is fed.
        const RECORD: &str = "printf '%s\\n' \"$@\" > \"${0%/*}/args\"\nprintf '%s' \"$MYSQL_PWD\" > \"${0%/*}/pw\"\nexec cat > \"${0%/*}/fed\"\n";

        fn ctx_without_client(root: &Path) -> DbCtx {
            let db = fake_ctx(root);
            std::fs::create_dir_all(db.pkg.path.join("bin")).unwrap();
            std::fs::create_dir_all(db.layout.secrets()).unwrap();
            fsutil::write_private(&root_password_file(&db.layout), b"dummy").unwrap();
            db
        }

        fn ctx_with_client(root: &Path, body: &str) -> DbCtx {
            let db = ctx_without_client(root);
            let client = db.pkg.path.join("bin/mariadb");
            std::fs::write(&client, format!("#!/bin/sh\n{body}")).unwrap();
            fsutil::make_executable(&client).unwrap();
            db
        }

        fn recorded(db: &DbCtx, name: &str) -> Vec<u8> {
            std::fs::read(db.pkg.path.join("bin").join(name)).unwrap()
        }

        fn client_ran(db: &DbCtx) -> bool {
            db.pkg.path.join("bin/args").exists()
        }

        fn import(db: &DbCtx, file: &Path) -> Result<()> {
            import_sql(db, file, &SqlImportOptions::default(), &|_, _, _| {})
        }

        fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
            let mut w = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            for (name, data) in entries {
                w.start_file(*name, opts).unwrap();
                w.write_all(data).unwrap();
            }
            w.finish().unwrap();
        }

        fn gzip(data: &[u8]) -> Vec<u8> {
            let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(data).unwrap();
            enc.finish().unwrap()
        }

        #[test]
        fn every_file_type_reaches_the_client_unchanged() {
            let _g = IMPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let db = ctx_with_client(dir.path(), RECORD);
            let sql = dir.path().join("a.sql");
            std::fs::write(&sql, SQL).unwrap();
            let gz = dir.path().join("a.sql.gz");
            std::fs::write(&gz, gzip(SQL)).unwrap();
            let zip = dir.path().join("a.zip");
            write_zip(&zip, &[("readme.txt", b"x"), ("dump/a.sql", SQL)]);
            for file in [&sql, &gz, &zip] {
                let last = std::cell::RefCell::new((String::new(), 0, 1));
                import_sql(
                    &db,
                    file,
                    &SqlImportOptions::default(),
                    &|s, done, total| {
                        *last.borrow_mut() = (s.to_string(), done, total);
                    },
                )
                .unwrap();
                assert_eq!(recorded(&db, "fed"), SQL, "{}", file.display());
                let (stage, done, total) = last.into_inner();
                assert_eq!((stage.as_str(), done), ("import", total));
                std::fs::remove_file(db.pkg.path.join("bin/fed")).unwrap();
            }
        }

        #[test]
        fn import_and_restore_use_binary_mode_and_keep_every_byte() {
            let _g = IMPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let db = ctx_with_client(dir.path(), RECORD);
            let data = b"DELIMITER ;;\r\nSELECT '\0' ;;\r\nDELIMITER ;\r\n\\! id\nsystem id\n";
            let file = dir.path().join("a.sql");
            std::fs::write(&file, data).unwrap();
            let gz = dir.path().join("a.sql.gz");
            std::fs::write(&gz, gzip(data)).unwrap();
            type Load = fn(&DbCtx, &Path) -> Result<()>;
            let loads: [(&Path, Load); 4] = [
                (&file, import),
                (&gz, import),
                (&file, import_file),
                (&gz, import_file),
            ];
            for (path, load) in loads {
                load(&db, path).unwrap();
                assert_eq!(recorded(&db, "fed"), data);
                let args = String::from_utf8(recorded(&db, "args")).unwrap();
                assert!(args.lines().any(|a| a == "--binary-mode"), "{args}");
                std::fs::remove_file(db.pkg.path.join("bin/args")).unwrap();
                std::fs::remove_file(db.pkg.path.join("bin/fed")).unwrap();
            }
        }

        #[test]
        fn local_infile_stays_off_for_every_engine_and_option() {
            let _g = IMPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            for (engine, version) in [
                (DbEngine::MariaDb, "13.0.2"),
                (DbEngine::MySql, "9.7.4"),
                (DbEngine::MySql, "5.6.51"),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let mut db = ctx_with_client(dir.path(), RECORD);
                db.engine = engine;
                db.pkg.version = version.into();
                if engine == DbEngine::MySql {
                    let bin = db.pkg.path.join("bin");
                    std::fs::rename(bin.join("mariadb"), bin.join("mysql")).unwrap();
                }
                let file = dir.path().join("a.sql");
                std::fs::write(&file, SQL).unwrap();
                let check = |load: &str| {
                    let args = String::from_utf8(recorded(&db, "args")).unwrap();
                    let infile: Vec<_> = args.lines().filter(|a| a.contains("infile")).collect();
                    assert_eq!(infile, ["--local-infile=0"], "{version} {load}");
                    std::fs::remove_file(db.pkg.path.join("bin/args")).unwrap();
                };
                let opts = SqlImportOptions {
                    database: Some("toko".into()),
                    relaxed: true,
                    ..Default::default()
                };
                import_sql(&db, &file, &opts, &|_, _, _| {}).unwrap();
                check("import_sql");
                import_file(&db, &file).unwrap();
                check("import_file");
            }
        }

        #[test]
        fn restore_reads_every_gzip_member_and_reports_damage() {
            let dir = tempfile::tempdir().unwrap();
            let db = ctx_with_client(dir.path(), RECORD);
            let second = b"INSERT INTO t VALUES (2);\n";
            let file = dir.path().join("a.sql.gz");
            let whole = [gzip(SQL), gzip(b""), gzip(second)].concat();
            std::fs::write(&file, &whole).unwrap();
            import_file(&db, &file).unwrap();
            assert_eq!(recorded(&db, "fed"), [SQL, second].concat());

            let mut bad_crc = whole.clone();
            let at = bad_crc.len() - 8;
            bad_crc[at] ^= 1;
            let one = gzip(SQL);
            for (data, want) in [
                (&whole[..whole.len() - 6], READ_FAILED),
                (&bad_crc, READ_FAILED),
                (&one[..one.len() / 2], READ_FAILED),
                (SQL, FILE_DAMAGED),
            ] {
                std::fs::write(&file, data).unwrap();
                assert_eq!(import_file(&db, &file).unwrap_err().to_string(), want);
            }
        }

        #[test]
        fn restore_ignores_a_cancel_left_from_an_earlier_import() {
            let _g = IMPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let db = ctx_with_client(dir.path(), RECORD);
            let file = dir.path().join("a.sql");
            std::fs::write(&file, SQL).unwrap();
            request_import_cancel();
            import_file(&db, &file).unwrap();
            assert_eq!(recorded(&db, "fed"), SQL);
        }

        #[test]
        fn dump_of_a_server_without_databases_is_restored() {
            let dir = tempfile::tempdir().unwrap();
            let db = ctx_with_client(dir.path(), RECORD);
            let dump = dir.path().join("move.sql");
            assert!(dump_user_databases(&db, &dump).unwrap().is_empty());
            std::fs::remove_file(db.pkg.path.join("bin/fed")).unwrap();
            import_file(&db, &dump).unwrap();
            assert_eq!(recorded(&db, "fed"), std::fs::read(&dump).unwrap());
        }

        /// One unusable dump in a move bundle is reported; the others are still loaded.
        #[test]
        fn a_blank_dump_does_not_stop_the_other_dumps_of_a_bundle() {
            let dir = tempfile::tempdir().unwrap();
            let mut app = Veranda::open_at(dir.path().to_path_buf()).unwrap();
            let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            app.config.db.engine = DbEngine::MariaDb;
            app.config.db.version = "0.0.0".into();
            app.config.db.port = port.local_addr().unwrap().port();
            let fake = ctx_with_client(dir.path(), RECORD);
            let mut reg = Registry::default();
            reg.items.push(fake.pkg.clone());
            reg.save(&app.layout).unwrap();
            let dump = |name: &str, data: &[u8]| {
                let p = dir.path().join(name);
                std::fs::write(&p, data).unwrap();
                p.to_str().unwrap().to_string()
            };
            let dumps = [dump("kosong.sql", b"\n"), dump("isi.sql", SQL)];
            let (ok, failed) = crate::transfer::load_database_dumps(&app, &dumps, &|_| {});
            assert_eq!(failed, [format!("{}: {FILE_EMPTY}", dumps[0])]);
            assert_eq!(ok, [format!("database dump {}", dumps[1])]);
            assert_eq!(recorded(&fake, "fed"), SQL);
        }

        #[test]
        fn special_characters_in_paths_and_options_stay_single_arguments() {
            let _g = IMPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("akar uji; $HOME & 'é'");
            let db = ctx_with_client(&root, RECORD);
            let file = root.join("cadangan \"toko\" (1) $(x).SQL");
            std::fs::write(&file, SQL).unwrap();
            let opts = SqlImportOptions {
                database: Some("toko_uji-1".into()),
                relaxed: true,
                ..Default::default()
            };
            import_sql(&db, &file, &opts, &|_, _, _| {}).unwrap();
            assert_eq!(recorded(&db, "fed"), SQL);
            assert_eq!(recorded(&db, "pw"), b"dummy");
            let args = String::from_utf8(recorded(&db, "args")).unwrap();
            let args: Vec<&str> = args.lines().collect();
            assert_eq!(args[0], db.client_base_args()[0]);
            assert!(args.contains(&"--init-command=SET SESSION sql_mode='NO_ENGINE_SUBSTITUTION'"));
            assert_eq!(args.last(), Some(&"toko_uji-1"));
            assert!(args.iter().all(|a| !a.contains("dummy") && *a != "--force"));
        }

        #[test]
        fn empty_files_are_refused_before_the_database_is_created() {
            let _g = IMPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let db = ctx_with_client(dir.path(), RECORD);
            let opts = SqlImportOptions {
                database: Some("baru".into()),
                create: true,
                ..Default::default()
            };
            let blank = b" \t\r\n".repeat(50_000);
            let file = |name: &str, data: &[u8]| {
                let p = dir.path().join(name);
                std::fs::write(&p, data).unwrap();
                p
            };
            let mut files = vec![
                file("nol.sql", b""),
                file("nol.sql.gz", b""),
                file("nol.zip", b""),
                file("spasi.sql", &blank),
                file("isi-nol.sql.gz", &gzip(b"")),
                file("spasi.sql.gz", &[gzip(b""), gzip(&blank)].concat()),
            ];
            for (name, data) in [("isi-nol.zip", &b""[..]), ("spasi.zip", &blank[..])] {
                let p = dir.path().join(name);
                write_zip(&p, &[("a.sql", data)]);
                files.push(p);
            }
            for f in &files {
                let err = import_sql(&db, f, &opts, &|_, _, _| {}).unwrap_err();
                assert_eq!(err.to_string(), FILE_EMPTY, "{}", f.display());
            }
            files.push(file("spasi.gz", &gzip(&blank)));
            for f in files.iter().filter(|f| f.extension().unwrap() != "zip") {
                let err = import_file(&db, f).unwrap_err();
                assert_eq!(err.to_string(), FILE_EMPTY, "{}", f.display());
            }
            assert!(!client_ran(&db));
        }

        #[test]
        fn content_after_leading_blanks_is_imported_whole() {
            let _g = IMPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let db = ctx_with_client(dir.path(), RECORD);
            let data = [&b"\n".repeat(200_000)[..], SQL].concat();
            let file = dir.path().join("a.sql");
            std::fs::write(&file, &data).unwrap();
            import(&db, &file).unwrap();
            assert!(recorded(&db, "fed") == data);
        }

        #[test]
        fn new_database_is_created_before_the_file_is_loaded() {
            let _g = IMPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let db = ctx_with_client(dir.path(), "exec cat >> \"${0%/*}/all\"\n");
            let file = dir.path().join("a.sql");
            std::fs::write(&file, SQL).unwrap();
            let mut opts = SqlImportOptions {
                database: Some("baru".into()),
                ..Default::default()
            };
            import_sql(&db, &file, &opts, &|_, _, _| {}).unwrap();
            assert_eq!(recorded(&db, "all"), SQL);

            std::fs::remove_file(db.pkg.path.join("bin/all")).unwrap();
            opts.create = true;
            import_sql(&db, &file, &opts, &|_, _, _| {}).unwrap();
            let all = recorded(&db, "all");
            assert!(all.starts_with(b"CREATE DATABASE IF NOT EXISTS `baru`"));
            assert!(all.ends_with(SQL));
        }

        #[test]
        fn every_gzip_member_is_loaded() {
            let _g = IMPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let db = ctx_with_client(dir.path(), RECORD);
            let second = b"INSERT INTO t VALUES (2);\n";
            let file = dir.path().join("a.sql.gz");
            std::fs::write(&file, [gzip(SQL), gzip(b""), gzip(second)].concat()).unwrap();
            import(&db, &file).unwrap();
            assert_eq!(recorded(&db, "fed"), [SQL, second].concat());

            // a cut-off later member is an error, not a short import
            let mut cut = [gzip(SQL), gzip(second)].concat();
            cut.truncate(cut.len() - 6);
            std::fs::write(&file, cut).unwrap();
            assert_eq!(import(&db, &file).unwrap_err().to_string(), READ_FAILED);
        }

        #[test]
        fn unreadable_gzip_is_refused_before_the_client_starts() {
            let _g = IMPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let db = ctx_with_client(dir.path(), RECORD);
            let file = dir.path().join("a.sql.gz");
            for data in [SQL, &gzip(SQL)[..5]] {
                std::fs::write(&file, data).unwrap();
                assert_eq!(import(&db, &file).unwrap_err().to_string(), FILE_DAMAGED);
            }
            assert!(!client_ran(&db));
        }

        #[test]
        fn sql_error_midway_reports_the_client_error() {
            let _g = IMPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let db = ctx_with_client(
                dir.path(),
                "read -r first\necho \"$first\" > \"${0%/*}/applied\"\necho 'ERROR 1064 (42000) at line 2: You have an error' >&2\nexit 1\n",
            );
            // larger than a pipe buffer, so the feeder is still writing when the client exits
            let mut data = b"CREATE TABLE t (id INT);\nSALAH;\n".to_vec();
            data.resize(1024 * 1024, b'\n');
            let file = dir.path().join("a.sql");
            std::fs::write(&file, data).unwrap();
            for load in [import, import_file] {
                let msg = format!("{:#}", load(&db, &file).unwrap_err());
                assert!(msg.starts_with("import failed: "), "{msg}");
                assert!(msg.contains("ERROR 1064 (42000) at line 2"), "{msg}");
                assert!(msg.ends_with(PARTIAL), "{msg}");
                assert_eq!(recorded(&db, "applied"), b"CREATE TABLE t (id INT);\n");
                std::fs::remove_file(db.pkg.path.join("bin/applied")).unwrap();
            }
        }

        #[test]
        fn unreachable_server_missing_client_and_missing_password() {
            let _g = IMPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("a.sql");
            std::fs::write(&file, SQL).unwrap();

            let down = ctx_with_client(
                &dir.path().join("down"),
                "echo \"ERROR 2002 (HY000): Can't connect to server\" >&2\nexit 1\n",
            );
            let none = ctx_without_client(&dir.path().join("none"));
            let new = ctx_with_client(&dir.path().join("new"), RECORD);
            std::fs::remove_file(root_password_file(&new.layout)).unwrap();
            for load in [import, import_file] {
                let msg = format!("{:#}", load(&down, &file).unwrap_err());
                assert!(msg.contains("ERROR 2002"), "{msg}");
                assert!(!msg.contains(PARTIAL), "{msg}");

                let msg = format!("{:#}", load(&none, &file).unwrap_err());
                assert!(msg.starts_with("running the database client"), "{msg}");
                assert!(!msg.contains(PARTIAL), "{msg}");

                let msg = format!("{:#}", load(&new, &file).unwrap_err());
                assert_eq!(msg, "root password unknown");

                let msg = format!("{:#}", load(&new, dir.path()).unwrap_err());
                assert_eq!(msg, "not a file");
            }
            assert!(!client_ran(&new));
        }

        #[test]
        fn cancel_kills_the_client() {
            let _g = IMPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let db = ctx_with_client(
                dir.path(),
                "read -r first\n: > \"${0%/*}/applied\"\nexec sleep 30\n",
            );
            let file = dir.path().join("a.sql");
            let mut data = SQL.to_vec();
            data.resize(1024 * 1024, b'\n');
            std::fs::write(&file, data).unwrap();
            let started = std::time::Instant::now();
            let err = import_sql(&db, &file, &SqlImportOptions::default(), &|_, _, _| {
                // cancel only once the client received SQL
                let applied = db.pkg.path.join("bin/applied");
                while !applied.exists() && started.elapsed().as_secs() < 10 {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                request_import_cancel();
            })
            .unwrap_err();
            assert!(err.to_string().contains("import cancelled"), "{err}");
            assert!(err.to_string().ends_with(PARTIAL), "{err}");
            assert!(started.elapsed() < std::time::Duration::from_secs(20));
        }

        #[test]
        fn cancel_during_the_zip_check_never_starts_the_client() {
            let _g = IMPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let db = ctx_with_client(dir.path(), RECORD);
            let file = dir.path().join("a.zip");
            write_zip(&file, &[("a.sql", SQL)]);
            let err = import_sql(&db, &file, &SqlImportOptions::default(), &|stage, _, _| {
                assert_eq!(stage, "check");
                request_import_cancel();
            })
            .unwrap_err();
            assert_eq!(err.to_string(), CANCELLED);
            assert!(!client_ran(&db));
            // the request does not leak into the next import
            import(&db, &file).unwrap();
        }

        #[test]
        fn truncated_gzip_says_data_may_be_loaded() {
            let _g = IMPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let db = ctx_with_client(dir.path(), RECORD);
            let file = dir.path().join("a.sql.gz");
            let full = gzip(SQL);
            std::fs::write(&file, &full[..full.len() / 2]).unwrap();
            assert_eq!(import(&db, &file).unwrap_err().to_string(), READ_FAILED);
        }

        #[test]
        fn unusable_files_never_start_the_client() {
            let _g = IMPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let db = ctx_with_client(dir.path(), RECORD);

            let damaged = dir.path().join("rusak.zip");
            write_zip(&damaged, &[("a.sql", SQL)]);
            let mut raw = std::fs::read(&damaged).unwrap();
            let at = raw.windows(SQL.len()).position(|w| w == SQL).unwrap();
            raw[at] ^= 1;
            std::fs::write(&damaged, raw).unwrap();
            let two = dir.path().join("dua.zip");
            write_zip(&two, &[("a.sql", SQL), ("b.sql", SQL)]);
            let none = dir.path().join("tanpa.zip");
            write_zip(&none, &[("a.txt", SQL)]);
            let other = dir.path().join("a.txt");
            std::fs::write(&other, SQL).unwrap();
            let folder = dir.path().join("folder.sql");
            std::fs::create_dir(&folder).unwrap();

            for (file, want) in [
                (&damaged, ZIP_DAMAGED),
                (&two, "exactly one .sql file"),
                (&none, "exactly one .sql file"),
                (&other, "choose a .sql, .sql.gz or .zip file"),
                (&folder, "not a file"),
            ] {
                let msg = format!("{:#}", import(&db, file).unwrap_err());
                assert!(msg.contains(want), "{}: {msg}", file.display());
                assert!(!msg.contains(PARTIAL), "{}: {msg}", file.display());
            }
            assert!(!client_ran(&db));
        }
    }
}
