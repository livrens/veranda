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

pub fn is_valid_db_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub fn create_database(db: &DbCtx, name: &str) -> Result<()> {
    if !is_valid_db_name(name) {
        bail!("database name may only contain letters, digits, _ and - (max 64)");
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

/// Load a plain SQL file (as written by [`dump_user_databases`] or [`dump_all`]) into the
/// running server as root.
pub fn import_file(db: &DbCtx, file: &std::path::Path) -> Result<()> {
    let pw = root_password(&db.layout)?.context("root password unknown")?;
    let input = std::fs::File::open(file).with_context(|| format!("opening {}", file.display()))?;
    let gzip = file.extension().is_some_and(|x| x == "gz");
    let mut cmd = db.cmd(Binaries::db_client(&db.pkg, db.engine));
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
    .env("MYSQL_PWD", pw)
    .stdin(Stdio::piped())
    .stdout(Stdio::null())
    .stderr(Stdio::piped());
    let mut child = cmd.spawn().context("running the database client")?;
    let mut stdin = child.stdin.take().context("client stdin")?;
    let fed: std::io::Result<u64> = if gzip {
        let mut dec = flate2::read::GzDecoder::new(std::io::BufReader::new(input));
        std::io::copy(&mut dec, &mut stdin)
    } else {
        let mut r = std::io::BufReader::new(input);
        std::io::copy(&mut r, &mut stdin)
    };
    drop(stdin);
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!(
            "import failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    fed.context("reading the dump")?;
    Ok(())
}

/// Stable text; the UI matches it to show a translated message.
const ZIP_DAMAGED: &str = "the .sql file inside the zip is damaged (read, CRC or size error); nothing was imported from it";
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
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    let name = file
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if let Some(d) = &opts.database
        && !is_valid_db_name(d)
    {
        bail!("invalid database name");
    }
    let meta = std::fs::metadata(file).context("opening the SQL file")?;
    if !meta.is_file() {
        bail!("not a file");
    }
    let input = std::fs::File::open(file).context("opening the SQL file")?;
    let counter = Arc::new(AtomicU64::new(0));
    let failed = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let (reader, total): (Box<dyn Read + Send>, u64) = if name.ends_with(".sql") {
        let r = Counting {
            inner: std::io::BufReader::new(input),
            n: counter.clone(),
        };
        (Box::new(r), meta.len())
    } else if name.ends_with(".sql.gz") {
        let r = Counting {
            inner: std::io::BufReader::new(input),
            n: counter.clone(),
        };
        (Box::new(flate2::read::GzDecoder::new(r)), meta.len())
    } else if name.ends_with(".zip") {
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
            loop {
                if SQL_IMPORT_CANCEL.load(Ordering::SeqCst) {
                    bail!("import cancelled");
                }
                match r.read(&mut buf) {
                    Ok(0) => break,
                    Ok(_) => {}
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
        }
        // The entry reader borrows the archive; a pipe thread owns both instead.
        let (pr, pw) = std::io::pipe().context("pipe")?;
        let n = counter.clone();
        let (failed, stop) = (failed.clone(), stop.clone());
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
        (Box::new(pr), total)
    } else {
        bail!("choose a .sql, .sql.gz or .zip file");
    };

    let pw = root_password(&db.layout)?.context("root password unknown")?;
    let mut cmd = db.cmd(Binaries::db_client(&db.pkg, db.engine));
    cmd.args(db.client_base_args());
    if opts.relaxed {
        cmd.arg("--init-command=SET SESSION sql_mode='NO_ENGINE_SUBSTITUTION'");
    }
    cmd.args([
        "--max-allowed-packet=256M",
        "--protocol=tcp",
        "-h",
        "127.0.0.1",
        "-P",
        &db.port.to_string(),
        "-u",
        "root",
    ]);
    if let Some(d) = &opts.database {
        cmd.arg(d);
    }
    cmd.env("MYSQL_PWD", pw)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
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
        let mut reader = reader;
        let r = std::io::copy(&mut reader, &mut stdin);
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
        if SQL_IMPORT_CANCEL.load(Ordering::SeqCst) && !cancelled {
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
        bail!("import cancelled");
    }
    if failed.load(Ordering::SeqCst) {
        bail!(READ_FAILED);
    }
    if !status.success() {
        bail!("import failed: {}", client_errors(&errs));
    }
    fed.context("reading the SQL file")?;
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
mod tests {
    use super::*;

    #[test]
    fn tokens_and_names() {
        let t = random_token(24);
        assert_eq!(t.len(), 24);
        assert!(t.chars().all(|c| c.is_ascii_alphanumeric()));
        assert!(is_valid_db_name("my_app-1"));
        assert!(!is_valid_db_name("drop table"));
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
        let opts = SqlImportOptions {
            database: Some("nama-tidak sah!".into()),
            relaxed: false,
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
        }
    }
}
