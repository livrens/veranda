//! SQL import against real MariaDB and MySQL servers that are already installed. Ignored by
//! default and never run by CI; nothing is downloaded.
//!
//! `VERANDA_TEST_ROOT` is a Veranda folder with the packages in `bin/`; only its programs are
//! used, never its data or settings. `VERANDA_TEST_DIR` is an existing folder for temporary files,
//! best on the same disk, so the programs are linked instead of copied. Keep its path short: the
//! server socket must fit in it.

use super::*;
use crate::manifest::{Kind, parse_version};
use crate::packages::package_dir;
use crate::services::{self, ServiceId};
use anyhow::ensure;
use std::io::Write;
use std::path::Path;
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::Duration;

const DB: &str = "veranda_live";
const NAME: &str = "Kafé Niño";
/// UTF-8 bytes of [`NAME`].
const NAME_HEX: &str = "4B6166C3A9204E69C3B16F";
/// A server still running after this long is stopped, which also ends a client that hangs.
const TIME_LIMIT: Duration = Duration::from_secs(10 * 60);

/// Stops the server when the test ends in any way, or when it takes longer than [`TIME_LIMIT`].
struct ServerGuard {
    layout: Layout,
    done: Option<Sender<()>>,
    timer: Option<std::thread::JoinHandle<()>>,
}

impl ServerGuard {
    fn new(layout: &Layout) -> Self {
        let (done, wait) = channel();
        let own = layout.clone();
        let timer = std::thread::spawn(move || {
            if wait.recv_timeout(TIME_LIMIT) == Err(RecvTimeoutError::Timeout) {
                eprintln!("time limit reached; stopping the server");
                request_import_cancel();
                stop_server(&own);
            }
        });
        Self {
            layout: layout.clone(),
            done: Some(done),
            timer: Some(timer),
        }
    }
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        self.done.take();
        if let Some(t) = self.timer.take() {
            let _ = t.join();
        }
        stop_server(&self.layout);
    }
}

/// By signal, then by force: unlike `services::stop` this never waits for a client program.
fn stop_server(layout: &Layout) {
    if let Err(e) = process::stop_named(layout, "db", Duration::from_secs(20)) {
        eprintln!("stopping the server: {e:#}");
    }
}

/// Two independent signs: only a live process has a program file.
fn is_running(pid: u32) -> bool {
    process::is_pid_alive(pid) || process::pid_exe(pid).is_some()
}

fn redact(layout: &Layout, text: &str) -> String {
    match root_password(layout) {
        Ok(Some(pw)) if !pw.is_empty() => text.replace(&pw, "<password>"),
        _ => text.to_string(),
    }
}

fn env_dir(name: &str) -> Result<PathBuf> {
    let dir = PathBuf::from(
        std::env::var_os(name).with_context(|| format!("set {name}; see db_live_test.rs"))?,
    );
    ensure!(dir.is_dir(), "{name} is not a folder: {}", dir.display());
    dir.canonicalize().context("resolving the folder")
}

/// Newest complete package of `kind`. The registry is not loaded: that may write to the folder.
fn find_programs(root: &Path, kind: Kind) -> Result<Installed> {
    let folder = Layout::new(root).bin_kind(kind.id());
    let mut found: Vec<Installed> = std::fs::read_dir(&folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|v| !v.starts_with('.') && !DbEngine::MySql.is_mysql56(v))
        .map(|version| Installed {
            kind,
            path: folder.join(&version),
            version,
            source: "test".into(),
            installed_at: String::new(),
            digests: Vec::new(),
        })
        .collect();
    ensure!(
        !found.is_empty(),
        "no {} in {}; install it in Veranda first",
        kind.display(),
        folder.display()
    );
    found.retain(|i| !i.is_incomplete());
    found
        .into_iter()
        .max_by_key(|i| parse_version(&i.version))
        .with_context(|| {
            format!(
                "the {} package in {} has no server or client program; install it again in Veranda",
                kind.display(),
                folder.display()
            )
        })
}

/// Start-up may add a library link to the package, so the server runs from its own folder.
fn link_tree(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let (src, dst) = (e.path(), to.join(e.file_name()));
        let kind = e.file_type()?;
        if kind.is_dir() {
            link_tree(&src, &dst)?;
        } else if kind.is_file() {
            if std::fs::hard_link(&src, &dst).is_err() {
                std::fs::copy(&src, &dst)?;
            }
        } else {
            #[cfg(unix)]
            std::os::unix::fs::symlink(std::fs::read_link(&src)?, &dst)?;
        }
    }
    Ok(())
}

fn gzip(data: &[u8]) -> Result<Vec<u8>> {
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), Default::default());
    enc.write_all(data)?;
    Ok(enc.finish()?)
}

/// Two gzip parts, cut in the middle of the SQL.
fn gzip_parts(sql: &str) -> Result<Vec<u8>> {
    let (a, b) = sql.as_bytes().split_at(sql.len() / 2);
    let mut parts = gzip(a)?;
    parts.extend(gzip(b)?);
    Ok(parts)
}

fn table(name: &str, value: &str) -> String {
    format!(
        "CREATE DATABASE IF NOT EXISTS `{DB}` CHARACTER SET utf8mb4;\nUSE `{DB}`;\n\
         CREATE TABLE {name} (id INT PRIMARY KEY, v VARCHAR(50));\n\
         INSERT INTO {name} VALUES (1, '{value}');\n"
    )
}

struct Live<'a> {
    app: &'a Veranda,
    db: DbCtx,
    pw: String,
    files: &'a Path,
}

impl Live<'_> {
    fn one(&self, sql: &str) -> Result<String> {
        Ok(self.db.sql(sql, Some(&self.pw))?.trim().to_string())
    }

    fn count(&self, table: &str) -> Result<String> {
        self.one(&format!("SELECT COUNT(*) FROM `{DB}`.{table};"))
    }

    fn write(&self, name: &str, data: &[u8]) -> Result<PathBuf> {
        let f = self.files.join(name);
        std::fs::write(&f, data)?;
        Ok(f)
    }

    fn load(&self, file: &Path) -> Result<()> {
        import_sql(&self.db, file, &SqlImportOptions::default(), &|_, _, _| {})
    }

    /// The error of an import that must fail, printed as the user would see it.
    fn refused(&self, what: &str, result: Result<()>) -> Result<String> {
        let Err(e) = result else {
            bail!("no error for: {what}");
        };
        let text = redact(&self.app.layout, &format!("{e:#}"));
        println!("refused, {what}: {text}");
        Ok(text)
    }

    fn check_isolation(&self) -> Result<()> {
        println!("server version: {}", self.one("SELECT VERSION();")?);
        ensure!(
            self.one("SELECT @@bind_address;")? == "127.0.0.1",
            "the server does not listen on 127.0.0.1 only"
        );
        if cfg!(unix) {
            for var in ["datadir", "socket"] {
                let path = self.one(&format!("SELECT @@{var};"))?;
                ensure!(
                    Path::new(&path).starts_with(self.app.layout.root()),
                    "{var} is outside the test folder; use a shorter VERANDA_TEST_DIR"
                );
            }
        }
        Ok(())
    }

    /// a: accents, DELIMITER and a stored procedure.
    fn check_valid_file(&self) -> Result<()> {
        let sql = format!(
            "SET NAMES utf8mb4;\n{}DELIMITER ;;\nCREATE PROCEDURE check_name()\nBEGIN\n  \
             INSERT INTO plain VALUES (2, '{NAME}');\nEND ;;\nDELIMITER ;\nCALL check_name();\n",
            table("plain", NAME)
        );
        self.load(&self.write("plain.sql", sql.as_bytes())?)?;
        let rows = self.one(&format!("SELECT id, HEX(v) FROM `{DB}`.plain ORDER BY id;"))?;
        let rows: Vec<&str> = rows.split_whitespace().collect();
        ensure!(
            rows == ["1", NAME_HEX, "2", NAME_HEX],
            "wrong rows: {rows:?}"
        );
        Ok(())
    }

    /// b and g: `\!` is refused; the same file without `--binary-mode` shows what is prevented.
    fn check_shell_command(&self) -> Result<()> {
        let marker = self.files.join("bang-marker");
        let sql = format!(
            "USE `{DB}`;\nCREATE TABLE IF NOT EXISTS early (id INT);\nINSERT INTO early VALUES (1);\n\
             \\! echo x > \"{}\"\nSELECT 2;\n",
            Layout::slashes(&marker)
        );
        let file = self.write("bang.sql", sql.as_bytes())?;

        let result = self.load(&file);
        ensure!(!marker.exists(), "import_sql ran the \\! command");
        let text = self.refused("\\! with import_sql", result)?;
        ensure!(
            text.contains(PARTIAL),
            "the message does not say that data may be loaded"
        );
        ensure!(self.count("early")? == "1", "the rows before \\! are gone");

        let result = import_file(&self.db, &file);
        ensure!(!marker.exists(), "import_file ran the \\! command");
        let text = self.refused("\\! with import_file", result)?;
        ensure!(
            text.contains(PARTIAL),
            "import_file does not say that data may be loaded"
        );
        ensure!(self.count("early")? == "2", "the rows before \\! are gone");

        self.control(&file, &marker)
    }

    /// Does the client run `\!` once `--binary-mode` is left out? Newer MySQL clients refuse it by
    /// themselves, so they are asked again with `--commands`, with and without binary mode.
    fn control(&self, file: &Path, marker: &Path) -> Result<()> {
        if self.control_run(file, marker, false, false) {
            return Ok(());
        }
        if self.control_run(file, marker, false, true) {
            ensure!(
                !self.control_run(file, marker, true, true),
                "the client runs \\! in binary mode"
            );
        }
        Ok(())
    }

    /// True when the client ran `\!`.
    fn control_run(&self, file: &Path, marker: &Path, binary: bool, commands: bool) -> bool {
        let loader = self.db.loader(&self.pw);
        let mut cmd = self.db.cmd(loader.get_program());
        cmd.args(
            loader
                .get_args()
                .filter(|a| binary || *a != "--binary-mode"),
        );
        if commands {
            cmd.args(["--commands", "--system-command"]);
        }
        cmd.env("MYSQL_PWD", &self.pw)
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let outcome = std::fs::File::open(file)
            .and_then(|f| cmd.stdin(Stdio::from(f)).output())
            .map(|out| {
                let errors = String::from_utf8_lossy(&out.stderr);
                format!("{}; {}", out.status, errors.trim())
            })
            .unwrap_or_else(|e| format!("the client could not be started: {e}"));
        let outcome = redact(&self.app.layout, &outcome);
        let ran = marker.exists();
        println!(
            "CONTROL {} --binary-mode, {} --commands: marker {} ({outcome})",
            if binary { "with" } else { "without" },
            if commands { "with" } else { "without" },
            if ran { "created" } else { "not created" },
        );
        let _ = std::fs::remove_file(marker);
        ran
    }

    /// c: each command is judged by what it would leave behind, then by the error.
    fn check_client_commands(&self) -> Result<()> {
        let inner = self.write("inner.sql", table("sourced", "x").as_bytes())?;
        let inner = Layout::slashes(&inner);
        let sourced = format!(
            "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = '{DB}' AND table_name = 'sourced';"
        );
        let marker = self.files.join("command-marker");
        let path = Layout::slashes(&marker);
        for line in [
            format!("system echo x > \"{path}\""),
            format!("source {inner}"),
            format!("\\. {inner}"),
            format!("tee {path}"),
            format!("\\T {path}"),
            format!("pager cat > \"{path}\""),
            format!("\\P cat > \"{path}\""),
        ] {
            let sql = format!("SELECT 1;\n{line}\nSELECT 2;\n");
            let result = self.load(&self.write("command.sql", sql.as_bytes())?);
            ensure!(!marker.exists(), "the client ran: {line}");
            ensure!(self.one(&sourced)? == "0", "the client ran: {line}");
            let name = line.split(' ').next().unwrap_or_default();
            self.refused(name, result)?;
        }
        Ok(())
    }

    /// d: a file of this computer is never sent, whatever the server allows.
    fn check_local_infile(&self) -> Result<()> {
        // no "local" in the name: the error text is searched for it
        let csv = Layout::slashes(&self.write("rows.csv", b"9,secret\n")?);
        let load = format!(
            "USE `{DB}`;\nLOAD DATA LOCAL INFILE '{csv}' INTO TABLE plain FIELDS TERMINATED BY ',';\n"
        );
        for (what, sql) in [
            ("LOAD DATA LOCAL", load.clone()),
            (
                "LOAD DATA LOCAL after SET GLOBAL",
                format!("SET GLOBAL local_infile=1;\n{load}"),
            ),
        ] {
            let result = self.load(&self.write("infile.sql", sql.as_bytes())?);
            ensure!(self.count("plain")? == "2", "{what} added rows");
            let text = self.refused(what, result)?;
            ensure!(
                text.to_lowercase().contains("local") && !text.contains("ERROR 1064"),
                "{what} failed for another reason"
            );
        }
        ensure!(
            self.one("SELECT @@GLOBAL.local_infile;")? == "1",
            "SET GLOBAL did not run, so the second check proves nothing"
        );
        Ok(())
    }

    /// e: every gzip part is loaded, also from a zip; an empty file changes nothing.
    fn check_archives(&self) -> Result<()> {
        for (first, second, whole) in [("gz_a", "gz_b", false), ("gz_c", "gz_d", true)] {
            let sql = table(first, "a") + &table(second, "b");
            let file = self.write("parts.sql.gz", &gzip_parts(&sql)?)?;
            if whole {
                import_file(&self.db, &file).context("import_file")?;
            } else {
                self.load(&file).context("import_sql")?;
            }
            ensure!(
                self.count(first)? == "1" && self.count(second)? == "1",
                "a gzip part is missing"
            );
        }

        let zipped = self.files.join("one.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&zipped)?);
        zip.start_file("one.sql", zip::write::SimpleFileOptions::default())?;
        zip.write_all(table("zipped", "c").as_bytes())?;
        zip.finish()?;
        self.load(&zipped).context(".zip")?;
        ensure!(self.count("zipped")? == "1", "the zip was not loaded");

        let opts = SqlImportOptions {
            database: Some("veranda_empty".into()),
            create: true,
            ..Default::default()
        };
        for (name, data) in [
            ("empty.sql", Vec::new()),
            ("blank.sql", b" \n\n".to_vec()),
            ("empty.sql.gz", gzip(b"")?),
        ] {
            let file = self.write(name, &data)?;
            for (how, result) in [
                (
                    "import_sql",
                    import_sql(&self.db, &file, &opts, &|_, _, _| {}),
                ),
                ("import_file", import_file(&self.db, &file)),
            ] {
                let text = self.refused(&format!("{name} with {how}"), result)?;
                ensure!(
                    text == FILE_EMPTY,
                    "{name} with {how} failed for another reason"
                );
            }
            ensure!(
                !list_databases(&self.db)?.contains(&"veranda_empty".to_string()),
                "{name} created a database"
            );
        }
        Ok(())
    }

    fn snapshot(&self) -> Result<String> {
        self.one(&format!(
            "SELECT id, HEX(v) FROM `{DB}`.plain ORDER BY id;\n\
             SELECT id, HEX(v) FROM `{DB}`.zipped ORDER BY id;\n\
             SELECT table_name FROM information_schema.tables WHERE table_schema = '{DB}' ORDER BY table_name;\n\
             SELECT routine_name, HEX(routine_definition) FROM information_schema.routines WHERE routine_schema = '{DB}';"
        ))
    }

    /// f: the server's own dump program, then both ways to load its file.
    fn check_dump(&self) -> Result<()> {
        let before = self.snapshot()?;
        ensure!(
            before.matches(NAME_HEX).count() == 3,
            "two rows and the procedure should hold the accented text"
        );
        let dump = self.files.join("dump.sql");
        ensure!(
            dump_user_databases(&self.db, &dump)? == [DB],
            "unexpected databases in the dump"
        );
        for whole in [true, false] {
            drop_database(&self.db, DB)?;
            if whole {
                import_file(&self.db, &dump).context("import_file")?;
            } else {
                self.load(&dump).context("import_sql")?;
            }
            ensure!(self.snapshot()? == before, "the restored data differs");
            self.one(&format!(
                "DELETE FROM `{DB}`.plain WHERE id = 2;\nCALL `{DB}`.check_name();"
            ))
            .context("running the restored procedure")?;
            ensure!(
                self.snapshot()? == before,
                "the restored procedure works differently"
            );
        }
        Ok(())
    }

    fn check_restart(&self) -> Result<()> {
        let before = self.snapshot()?;
        self.stop()?;
        services::start(self.app, ServiceId::Db).context("second start")?;
        ensure!(self.snapshot()? == before, "the data changed on restart");
        self.stop()
    }

    fn stop(&self) -> Result<()> {
        let pid = process::read_pid(&self.app.layout, "db").context("no server pid")?;
        let started = std::time::Instant::now();
        services::stop(self.app, ServiceId::Db)?;
        println!("server stopped in {:.1}s", started.elapsed().as_secs_f32());
        ensure!(
            !is_running(pid) && !process::port_accepting(self.db.port),
            "the server still runs"
        );
        Ok(())
    }
}

fn exercise(app: &Veranda, files: &Path) -> Result<()> {
    let reg = Registry::load(&app.layout)?;
    let db = DbCtx::from_app(app, &reg).context("the package is not registered")?;
    ensure!(
        db.data_dir.starts_with(app.layout.root()) && db.pkg.path.starts_with(app.layout.root()),
        "the server would run outside the test folder"
    );
    services::start(app, ServiceId::Db).context("first start")?;
    let pw = root_password(&app.layout)?.context("no root password was stored")?;
    let live = Live { app, db, pw, files };
    type Check = fn(&Live) -> Result<()>;
    let checks: [(&str, Check); 8] = [
        ("isolation", |l| l.check_isolation()),
        ("a: valid file", |l| l.check_valid_file()),
        ("b, g: \\! command", |l| l.check_shell_command()),
        ("c: client commands", |l| l.check_client_commands()),
        ("d: LOAD DATA LOCAL", |l| l.check_local_infile()),
        ("e: .sql.gz, .zip and empty files", |l| l.check_archives()),
        ("f: dump and restore", |l| l.check_dump()),
        ("restart", |l| l.check_restart()),
    ];
    for (name, check) in checks {
        check(&live).context(name)?;
        println!("passed: {name}");
    }
    Ok(())
}

fn run(engine: DbEngine) {
    let kind = crate::services::db::kind(engine);
    let setup = || -> Result<(tempfile::TempDir, Veranda)> {
        let programs = find_programs(&env_dir("VERANDA_TEST_ROOT")?, kind)?;
        let dir = tempfile::Builder::new()
            .prefix("veranda-live-")
            .tempdir_in(env_dir("VERANDA_TEST_DIR")?)?;
        let mut app = Veranda::open_at(dir.path().join("root"))?;
        println!("{} {}", kind.display(), programs.version);
        link_tree(
            &programs.path,
            &package_dir(&app.layout, kind, &programs.version),
        )?;
        app.config.db.engine = engine;
        app.config.db.version = programs.version;
        app.config.db.port = process::next_free_port(33570).context("no free port")?;
        Ok((dir, app))
    };
    let (dir, app) = setup().unwrap_or_else(|e| panic!("{e:#}"));
    let files = dir.path().join("files");
    std::fs::create_dir_all(&files).unwrap();
    let server = ServerGuard::new(&app.layout);
    let result = exercise(&app, &files);
    drop(server);
    if let Err(e) = result {
        panic!("{}", redact(&app.layout, &format!("{e:#}")));
    }
}

#[test]
#[ignore = "runs a real server; needs VERANDA_TEST_ROOT and VERANDA_TEST_DIR"]
fn live_import_mariadb() {
    run(DbEngine::MariaDb);
}

#[test]
#[ignore = "runs a real server; needs VERANDA_TEST_ROOT and VERANDA_TEST_DIR"]
fn live_import_mysql() {
    run(DbEngine::MySql);
}

#[test]
fn missing_programs_are_named() {
    let root = tempfile::tempdir().unwrap();
    let layout = Layout::new(root.path());
    let find = || {
        find_programs(root.path(), Kind::MariaDb)
            .unwrap_err()
            .to_string()
    };
    assert!(find().contains("no MariaDB in"));
    let plugin = package_dir(&layout, Kind::MariaDb, "13.1.2").join("lib/plugin");
    std::fs::create_dir_all(plugin).unwrap();
    assert!(find().contains("has no server or client program"));
}
