//! Real MySQL 5.6 on Windows through the same code the app uses. Downloads 452 MB, so it is
//! ignored by default; run by `.github/workflows/mysql56-windows.yml`.

use crate::config::DbEngine;
use crate::db::{self, DbCtx};
use crate::manifest::{Kind, Manifest};
use crate::packages::Registry;
use crate::services::{self, ServiceId};
use crate::{Layout, Platform, Veranda, process};
use anyhow::{Context, Result, ensure};
use std::path::PathBuf;

const VERSION: &str = "5.6.51";
const DB: &str = "veranda_ci";
const TEXT: &str = "Beranda é 漢字";
const LOGS: [&str; 2] = ["db.log", "mysql.log"];

/// Stops the server on every way out, including a panic.
struct StopOnDrop<'a>(&'a Veranda);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        if process::read_pid(&self.0.layout, "db").is_some()
            && let Err(e) = services::stop(self.0, ServiceId::Db)
        {
            eprintln!("stopping the server: {}", redact(&self.0.layout, &e));
        }
    }
}

fn redact(layout: &Layout, e: &anyhow::Error) -> String {
    hide_password(layout, format!("{e:#}"))
}

fn hide_password(layout: &Layout, text: String) -> String {
    match db::root_password(layout) {
        Ok(Some(pw)) if !pw.is_empty() => text.replace(&pw, "<password>"),
        _ => text,
    }
}

fn read_logs(layout: &Layout) -> String {
    LOGS.iter()
        .filter_map(|name| std::fs::read(layout.logs().join(name)).ok())
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .collect()
}

fn print_log_tails(layout: &Layout) {
    for name in LOGS {
        println!("--- last lines of {name}");
        match std::fs::read(layout.logs().join(name)) {
            Ok(bytes) => {
                let text = hide_password(layout, String::from_utf8_lossy(&bytes).into_owned());
                let lines: Vec<&str> = text.lines().collect();
                for line in &lines[lines.len().saturating_sub(60)..] {
                    println!("{line}");
                }
            }
            Err(e) => println!("(not readable: {e})"),
        }
    }
}

/// Local addresses `pid` listens on, from `netstat -ano`. A listening socket has remote port 0;
/// the state column is not used because Windows translates it.
fn listening(netstat: &str, pid: u32) -> Vec<String> {
    let pid = pid.to_string();
    netstat
        .lines()
        .filter_map(|line| {
            let cols: Vec<&str> = line.split_whitespace().collect();
            (cols.len() >= 5
                && cols[0] == "TCP"
                && cols[2].ends_with(":0")
                && cols.last() == Some(&pid.as_str()))
            .then(|| cols[1].to_string())
        })
        .collect()
}

#[test]
fn listening_reads_only_the_given_process() {
    let text = "\r\n  Proto  Local Address  Foreign Address  State  PID\r\n  \
        TCP    127.0.0.1:33560   0.0.0.0:0        LISTENING    42\r\n  \
        TCP    127.0.0.1:33560   127.0.0.1:50111  ESTABLISHED  42\r\n  \
        TCP    [::]:33560        [::]:0           LISTENING    42\r\n  \
        TCP    0.0.0.0:445       0.0.0.0:0        LISTENING    4\r\n  \
        UDP    0.0.0.0:123       *:*                           42\r\n";
    assert_eq!(listening(text, 42), ["127.0.0.1:33560", "[::]:33560"]);
}

fn check_loopback_only(app: &Veranda) -> Result<()> {
    let pid = process::running_pid(&app.layout, "db").context("the server is not running")?;
    let mut cmd = process::new_cmd("netstat");
    cmd.arg("-ano");
    let found = listening(&process::run_capture(cmd)?, pid);
    println!("listening on: {found:?}");
    ensure!(
        found == [format!("127.0.0.1:{}", app.config.db.port)],
        "expected only 127.0.0.1, found {found:?}"
    );
    Ok(())
}

fn check_accounts(db: &DbCtx, password: &str) -> Result<()> {
    for empty in [None, Some("")] {
        match db.sql("SELECT 1;", empty) {
            Ok(_) => anyhow::bail!("root is accepted without a password"),
            Err(e) => ensure!(
                format!("{e:#}").contains("Access denied"),
                "expected Access denied, got: {e:#}"
            ),
        }
    }
    let one =
        |sql: &str| -> Result<String> { Ok(db.sql(sql, Some(password))?.trim_end().to_string()) };
    let version = one("SELECT VERSION();")?;
    println!("server version: {version}");
    ensure!(
        version == VERSION || version.starts_with(&format!("{VERSION}-")),
        "unexpected version {version}"
    );
    let anonymous = one("SELECT COUNT(*) FROM mysql.user WHERE User = '';")?;
    ensure!(anonymous == "0", "{anonymous} anonymous users left");
    let grants = one("SELECT COUNT(*) FROM mysql.db WHERE Db LIKE 'test%';")?;
    ensure!(grants == "0", "{grants} grants on test databases left");
    let names = db::list_databases(db)?;
    ensure!(
        !names.iter().any(|n| n == "test"),
        "the test database is still there"
    );
    Ok(())
}

fn check_rows(db: &DbCtx, password: &str) -> Result<()> {
    let rows = db.sql(
        &format!("SELECT id, name FROM `{DB}`.items ORDER BY id;"),
        Some(password),
    )?;
    let rows: Vec<&str> = rows.lines().map(str::trim_end).collect();
    ensure!(
        rows == ["1\tfirst".to_string(), format!("2\t{TEXT}")],
        "unexpected rows: {rows:?}"
    );
    Ok(())
}

/// A killed server leaves no "Shutdown complete" line.
fn stop_cleanly(app: &Veranda) -> Result<()> {
    let count = || {
        read_logs(&app.layout)
            .matches(": Shutdown complete")
            .count()
    };
    let pid = process::running_pid(&app.layout, "db").context("the server is not running")?;
    let before = count();
    let started = std::time::Instant::now();
    services::stop(app, ServiceId::Db)?;
    println!("stopped in {:.1}s", started.elapsed().as_secs_f32());
    ensure!(
        !process::is_pid_alive(pid),
        "the server still runs after stop"
    );
    ensure!(
        !process::port_in_use(app.config.db.port),
        "the port is still in use after stop"
    );
    ensure!(
        count() > before,
        "no \"Shutdown complete\" in the logs: the server was killed"
    );
    Ok(())
}

fn exercise(app: &Veranda) -> Result<()> {
    let catalog = Manifest::builtin()?;
    let pkg = catalog
        .packages
        .iter()
        .find(|p| p.kind == Kind::MySql && p.version == VERSION && p.matches(Platform::current()))
        .context("MySQL 5.6 is not in the catalog for this platform")?;
    let installed = tokio::runtime::Runtime::new()?
        .block_on(crate::packages::install(&app.layout, pkg, None))
        .context("installing the package")?;
    println!("package digests: {:?}", installed.digests);

    let reg = Registry::load(&app.layout)?;
    let db = DbCtx::from_app(app, &reg).context("the package is not registered")?;
    ensure!(db.is_mysql56(), "the active package is not MySQL 5.6");
    ensure!(
        db.data_dir.starts_with(app.layout.root()),
        "the data folder is outside the test folder"
    );
    let dlls = super::vc_dlls(&std::fs::read(db.server_binary())?);
    println!("Visual C++ DLLs named in mysqld.exe: {dlls:?}");

    services::start(app, ServiceId::Db).context("first start")?;
    let pw = db::root_password(&app.layout)?.context("no root password was stored")?;
    ensure!(!pw.is_empty(), "the stored root password is empty");
    check_loopback_only(app)?;
    check_accounts(&db, &pw)?;
    db::create_database(&db, DB)?;
    db.sql(
        &format!(
            "CREATE TABLE `{DB}`.items (id INT PRIMARY KEY, name VARCHAR(50)) ENGINE=InnoDB;\n\
             INSERT INTO `{DB}`.items VALUES (1, 'first'), (2, '{TEXT}');"
        ),
        Some(&pw),
    )?;
    check_rows(&db, &pw)?;
    stop_cleanly(app).context("first stop")?;

    services::start(app, ServiceId::Db).context("second start")?;
    ensure!(
        db::root_password(&app.layout)?.as_deref() == Some(pw.as_str()),
        "the root password changed on the second start"
    );
    check_loopback_only(app)?;
    check_accounts(&db, &pw)?;
    check_rows(&db, &pw)?;
    ensure!(
        !read_logs(&app.layout).contains("not shutdown normally"),
        "InnoDB reports an unclean shutdown"
    );
    stop_cleanly(app).context("second stop")
}

/// `VERANDA_TEST_DIR` picks the parent of the temporary folder. On Windows it must be a long path:
/// `running_pid` compares it with the program's path, which never has 8.3 names.
#[test]
#[ignore = "downloads 452 MB and runs a real server; Windows only"]
fn real_mysql56_on_windows() {
    if !cfg!(windows) {
        eprintln!("skipped: Windows only");
        return;
    }
    let parent = std::env::var_os("VERANDA_TEST_DIR")
        .map(PathBuf::from)
        .expect("set VERANDA_TEST_DIR to a folder for temporary files");
    let dir = tempfile::Builder::new()
        .prefix("veranda-mysql56-")
        .tempdir_in(parent)
        .unwrap();
    let mut app = Veranda::open_at(dir.path().join("root")).unwrap();
    app.config.db.engine = DbEngine::MySql;
    app.config.db.version = VERSION.into();
    app.config.db.port = process::next_free_port(33560).expect("a free port");

    let server = StopOnDrop(&app);
    let result = exercise(&app);
    drop(server);
    if let Err(e) = result {
        print_log_tails(&app.layout);
        panic!("{}", redact(&app.layout, &e));
    }
}
