//! MySQL 5.6 on Windows: first data folder and Visual C++ runtime check. The Windows zip is
//! expected to carry a ready-made `data/` folder (its install script is Perl), which is copied.
//! Nothing here is behind `cfg(windows)`, so it is compiled and tested on every platform.

use crate::fsutil;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

const STAGING_SUFFIX: &str = ".veranda-copy";
const MARKER: &str = ".veranda-mysql56-copy";

/// Files a usable 5.6 system folder must have.
const REQUIRED: [&str; 8] = [
    "ibdata1",
    "mysql/user.frm",
    "mysql/user.MYD",
    "mysql/user.MYI",
    "mysql/db.frm",
    "mysql/db.MYD",
    "mysql/db.MYI",
    "mysql/innodb_table_stats.frm",
];

fn check_complete(dir: &Path) -> Result<()> {
    crate::services::db::refuse_newer_than_56(dir)?;
    let missing: Vec<&str> = REQUIRED
        .into_iter()
        .filter(|f| !dir.join(f).is_file())
        .collect();
    if !missing.is_empty() {
        bail!(
            "the MySQL 5.6 data folder {} is incomplete (missing: {})",
            dir.display(),
            missing.join(", ")
        );
    }
    Ok(())
}

fn is_empty_dir(dir: &Path) -> Result<bool> {
    Ok(std::fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .next()
        .is_none())
}

fn staging_dir(target: &Path) -> Result<PathBuf> {
    let name = target.file_name().context("data folder has no name")?;
    Ok(target.with_file_name(format!(".{}{STAGING_SUFFIX}", name.to_string_lossy())))
}

/// Remove what an interrupted copy left behind. The marker goes last, so this can itself be
/// interrupted; a folder without our marker is never touched.
fn clear_staging(staging: &Path) -> Result<()> {
    let Ok(meta) = std::fs::symlink_metadata(staging) else {
        return Ok(());
    };
    if !meta.is_dir() {
        bail!("{} is in the way; move it first", staging.display());
    }
    let marker = staging.join(MARKER);
    if marker.is_file() {
        fsutil::remove_dir_all_if_exists(&staging.join("data"))?;
        std::fs::remove_file(&marker)?;
    }
    // only succeeds on an empty folder
    std::fs::remove_dir(staging).with_context(|| {
        format!(
            "{} holds files Veranda did not create; move it first",
            staging.display()
        )
    })
}

fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir(dst).with_context(|| format!("creating {}", dst.display()))?;
    for e in std::fs::read_dir(src).with_context(|| format!("reading {}", src.display()))? {
        let e = e?;
        let (from, to) = (e.path(), dst.join(e.file_name()));
        let ty = e.file_type()?;
        if ty.is_dir() {
            copy_tree(&from, &to)?;
            continue;
        }
        if !ty.is_file() {
            bail!("{} is not a regular file", from.display());
        }
        // auto.cnf holds a server id that must be unique; the server writes a new one
        let name = e.file_name().to_string_lossy().to_ascii_lowercase();
        if name == "auto.cnf" || name.ends_with(".pid") || name.ends_with(".err") {
            continue;
        }
        // not fs::copy: it would carry over a read-only attribute
        let copy = || -> std::io::Result<()> {
            let mut input = std::fs::File::open(&from)?;
            let mut out = std::fs::File::create_new(&to)?;
            std::io::copy(&mut input, &mut out)?;
            out.sync_all()
        };
        copy().with_context(|| format!("copying {}", from.display()))?;
    }
    Ok(())
}

/// Copy the package's `data/` folder to `target`, which must be missing or empty. The copy is
/// made next to `target` and renamed into place when complete, so an interrupted copy never
/// looks initialised and the next start simply repeats it.
pub fn copy_packaged_data(pkg_dir: &Path, target: &Path) -> Result<()> {
    let source = pkg_dir.join("data");
    if !source.is_dir() {
        bail!(
            "the MySQL 5.6 package has no data folder ({}); reinstall it from the Versions tab",
            source.display()
        );
    }
    check_complete(&source).context("reinstall MySQL 5.6 from the Versions tab")?;

    let target_exists = match std::fs::symlink_metadata(target) {
        Ok(m) if !m.is_dir() => bail!("{} is a link or not a folder", target.display()),
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e).with_context(|| format!("reading {}", target.display())),
    };
    if target_exists && !is_empty_dir(target)? {
        bail!(
            "{} is not empty; nothing was copied and nothing was changed",
            target.display()
        );
    }

    let staging = staging_dir(target)?;
    clear_staging(&staging)?;
    std::fs::create_dir_all(&staging)?;
    fsutil::make_private_dir(&staging)?;
    std::fs::write(staging.join(MARKER), b"")?;
    let data = staging.join("data");
    let result = copy_tree(&source, &data)
        .and_then(|()| check_complete(&data))
        .and_then(|()| fsutil::make_private_dir(&data))
        .and_then(|()| {
            if target_exists {
                // only succeeds on an empty folder; Windows cannot rename over a folder
                std::fs::remove_dir(target)
                    .with_context(|| format!("replacing the empty {}", target.display()))?;
            }
            std::fs::rename(&data, target)
                .with_context(|| format!("moving the copy to {}", target.display()))
        });
    if let Err(e) = clear_staging(&staging) {
        tracing::warn!("cleaning up {}: {e:#}", staging.display());
    }
    result.context("copying the initial MySQL 5.6 data folder")
}

/// Visual C++ runtime DLLs named in a program (`msvcr*`, `msvcp*`, `vcruntime*` with a version
/// number). Import names are plain NUL-terminated text in the file.
fn vc_dlls(bytes: &[u8]) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for i in 0..bytes.len() {
        if !matches!(bytes[i], b'm' | b'M' | b'v' | b'V')
            || (i > 0 && bytes[i - 1].is_ascii_alphanumeric())
        {
            continue;
        }
        let rest = &bytes[i..bytes.len().min(i + 32)];
        let Some(end) = rest.iter().position(|b| *b == 0) else {
            continue;
        };
        let Ok(name) = std::str::from_utf8(&rest[..end]) else {
            continue;
        };
        let name = name.to_ascii_lowercase();
        if vc_number(&name).is_some() && !found.contains(&name) {
            found.push(name);
        }
    }
    found
}

/// `120` for `msvcr120.dll`; None for anything else, including the system's `msvcrt.dll`.
fn vc_number(dll: &str) -> Option<u32> {
    let stem = dll.strip_suffix(".dll")?;
    let rest = ["msvcr", "msvcp", "vcruntime"]
        .iter()
        .find_map(|p| stem.strip_prefix(p))?;
    rest.split('_').next()?.parse().ok()
}

fn vc_product(dll: &str) -> &'static str {
    match vc_number(dll) {
        Some(90) => "Visual C++ 2008 Redistributable",
        Some(100) => "Visual C++ 2010 Redistributable",
        Some(110) => "Visual C++ 2012 Redistributable",
        Some(120) => "Visual C++ 2013 Redistributable",
        Some(140) => "Visual C++ 2015-2022 Redistributable",
        _ => "a Visual C++ Redistributable",
    }
}

/// First runtime DLL `program` names that is in none of `dirs`.
fn missing_vc_dll(program: &Path, dirs: &[PathBuf]) -> Option<String> {
    let bytes = std::fs::read(program).ok()?;
    vc_dlls(&bytes)
        .into_iter()
        .find(|dll| !dirs.iter().any(|d| d.join(dll).is_file()))
}

/// Checked before the start: Windows itself only shows a system dialog and the process hangs or
/// ends without a log. The UI matches "runtime file … is missing" to show its translated hint.
pub fn ensure_vc_runtime(program: &Path) -> Result<()> {
    let Some(system) = std::env::var_os("SystemRoot") else {
        return Ok(());
    };
    let mut dirs = vec![PathBuf::from(system).join("System32")];
    dirs.extend(program.parent().map(Path::to_path_buf));
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path));
    }
    match missing_vc_dll(program, &dirs) {
        Some(dll) => bail!("{}", missing_vc_message(&dll)),
        None => Ok(()),
    }
}

fn missing_vc_message(dll: &str) -> String {
    format!(
        "MySQL 5.6 cannot start: the runtime file {dll} is missing. It comes with \
         {} (x64) from Microsoft. Veranda does not install it for you",
        vc_product(dll)
    )
}

/// Appended when the server ends without listening although no missing DLL was found.
pub const VC_MAYBE: &str = "If the logs are empty, Visual C++ 2010 Redistributable (x64) may be \
     missing; MySQL 5.6 needs it";

#[cfg(test)]
#[path = "mysql56_live_test.rs"]
mod live;

#[cfg(test)]
mod tests {
    use super::*;

    fn package(root: &Path) -> PathBuf {
        let pkg = root.join("pkg");
        std::fs::create_dir_all(pkg.join("data/mysql")).unwrap();
        std::fs::create_dir_all(pkg.join("data/test")).unwrap();
        for f in REQUIRED {
            std::fs::write(pkg.join("data").join(f), f).unwrap();
        }
        std::fs::write(pkg.join("data/auto.cnf"), "server-uuid=x").unwrap();
        pkg
    }

    #[test]
    fn copies_into_missing_or_empty_folder() {
        let d = tempfile::tempdir().unwrap();
        let pkg = package(d.path());
        for (name, create) in [("a", false), ("b", true)] {
            let target = d.path().join(name);
            if create {
                std::fs::create_dir(&target).unwrap();
            }
            copy_packaged_data(&pkg, &target).unwrap();
            for f in REQUIRED {
                assert_eq!(std::fs::read_to_string(target.join(f)).unwrap(), f);
            }
            assert!(target.join("test").is_dir());
            assert!(!target.join("auto.cnf").exists());
            assert!(!target.join(MARKER).exists());
            assert!(!target.join(".veranda-ready").exists());
            assert!(!staging_dir(&target).unwrap().exists());
        }
        // the package itself stays as it was
        assert!(pkg.join("data/auto.cnf").is_file());
        check_complete(&pkg.join("data")).unwrap();
    }

    #[test]
    fn never_overwrites_existing_data() {
        let d = tempfile::tempdir().unwrap();
        let pkg = package(d.path());
        let target = d.path().join("mysql-5.6");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("ibdata1"), "mine").unwrap();
        let err = copy_packaged_data(&pkg, &target).unwrap_err();
        assert!(format!("{err:#}").contains("not empty"));
        assert_eq!(
            std::fs::read_to_string(target.join("ibdata1")).unwrap(),
            "mine"
        );
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 1);
    }

    #[test]
    fn interrupted_copy_is_not_ready_and_is_repeated() {
        let d = tempfile::tempdir().unwrap();
        let pkg = package(d.path());
        let target = d.path().join("mysql-5.6");
        std::fs::create_dir(&target).unwrap();
        let staging = staging_dir(&target).unwrap();
        std::fs::create_dir_all(staging.join("data/mysql")).unwrap();
        std::fs::write(staging.join(MARKER), "").unwrap();
        std::fs::write(staging.join("data/ibdata1"), "half").unwrap();
        assert!(!target.join("mysql").exists());
        copy_packaged_data(&pkg, &target).unwrap();
        assert_eq!(
            std::fs::read_to_string(target.join("ibdata1")).unwrap(),
            "ibdata1"
        );
        assert!(!staging.exists());
    }

    #[test]
    fn foreign_staging_folder_is_left_alone() {
        let d = tempfile::tempdir().unwrap();
        let pkg = package(d.path());
        let target = d.path().join("mysql-5.6");
        let staging = staging_dir(&target).unwrap();
        std::fs::create_dir(&staging).unwrap();
        std::fs::write(staging.join("notes.txt"), "mine").unwrap();
        assert!(copy_packaged_data(&pkg, &target).is_err());
        assert!(staging.join("notes.txt").is_file());
        assert!(!target.exists());
    }

    #[test]
    fn missing_or_incomplete_package_data_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("mysql-5.6");
        let err = copy_packaged_data(&d.path().join("none"), &target).unwrap_err();
        assert!(format!("{err:#}").contains("no data folder"));

        let pkg = package(d.path());
        std::fs::remove_file(pkg.join("data/mysql/user.MYD")).unwrap();
        let err = copy_packaged_data(&pkg, &target).unwrap_err();
        assert!(format!("{err:#}").contains("mysql/user.MYD"));
        assert!(!target.exists());
    }

    #[test]
    fn finds_the_missing_runtime_dll() {
        let d = tempfile::tempdir().unwrap();
        let exe = d.path().join("mysqld.exe");
        std::fs::write(
            &exe,
            b"MZ\0KERNEL32.dll\0msvcrt.dll\0MSVCR120.dll\0text msvcr90.dll in a sentence\0",
        )
        .unwrap();
        let sys = d.path().join("sys");
        std::fs::create_dir(&sys).unwrap();
        let dirs = [sys.clone()];
        assert_eq!(missing_vc_dll(&exe, &dirs).as_deref(), Some("msvcr120.dll"));
        let msg = missing_vc_message("msvcr120.dll");
        assert!(msg.contains("runtime file msvcr120.dll is missing"));
        assert!(msg.contains("It comes with Visual C++ 2013 Redistributable (x64)"));
        let msg = missing_vc_message("msvcr100.dll");
        assert!(msg.contains("It comes with Visual C++ 2010 Redistributable (x64)"));
        std::fs::write(sys.join("msvcr120.dll"), "").unwrap();
        assert_eq!(missing_vc_dll(&exe, &dirs), None);
        assert_eq!(vc_number("vcruntime140_1.dll"), Some(140));
    }
}
