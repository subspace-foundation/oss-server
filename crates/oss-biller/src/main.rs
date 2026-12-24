//! `oss-biller`: a local user database server for Open SubSpace zones.
//!
//! Point a zone at it with `Billing:IP`/`Billing:Port` in `global.conf` and
//! load `billing_ssc`. Meant for private and test zones.
//!
//! The password zones must send is read from a file (`--password-file`) or
//! from the environment (`OSS_BILLER_PASSWORD`). `--password` still works but
//! warns: anything on a command line can be read by every user on the machine
//! from the process list.

use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use clap::{Parser, ValueEnum};
use oss_biller::{Biller, BillerConfig, Registration, Store, zone_password};

/// The environment variable the zone password can be given in.
const PASSWORD_ENV: &str = "OSS_BILLER_PASSWORD";

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Reg {
    /// Unknown names are asked to register.
    Ask,
    /// Unknown names are registered at once.
    Auto,
    /// No new accounts.
    Closed,
}

#[derive(Parser)]
#[command(
    version,
    about = "Local user database server (SSC billing protocol) for Open SubSpace zones"
)]
struct Args {
    /// Address to listen on.
    #[arg(long, default_value = "127.0.0.1:1850")]
    bind: SocketAddr,
    /// SQLite database file.
    #[arg(long, default_value = "biller.db")]
    db: PathBuf,
    /// File holding the password zones must send (their Billing:Password),
    /// at most 31 bytes. One trailing newline is ignored. The password can
    /// instead be given in the OSS_BILLER_PASSWORD environment variable.
    #[arg(long, value_name = "FILE")]
    password_file: Option<PathBuf>,
    /// The zone password on the command line. Deprecated: every user on the
    /// machine can read it from the process list. Use --password-file or
    /// OSS_BILLER_PASSWORD.
    #[arg(long, value_name = "PASSWORD")]
    password: Option<String>,
    /// What to do with names that have no account.
    #[arg(long, value_enum, default_value = "ask")]
    registration: Reg,
    /// Honour trusted logins (a zone's token logins) from the zone that
    /// connects with the zone password. Only when that one zone alone holds
    /// the password; needs a password.
    #[arg(long)]
    trusted_logins: bool,
    /// Ban an account and exit.
    #[arg(long, value_name = "NAME")]
    ban: Option<String>,
    /// Lift a ban and exit.
    #[arg(long, value_name = "NAME")]
    unban: Option<String>,
}

/// Where the zone password came from.
#[derive(Debug, PartialEq, Eq)]
enum Source {
    File,
    Env,
    CommandLine,
}

/// Picks the zone password from the three places it can be given. At most one
/// may be used. `Ok(None)` means none was given, and any zone may log in.
/// The password is taken as the bytes written, as a zone takes its
/// `Billing:Password` from `global.conf`. Errors never contain the password.
fn password_from(
    file: Option<&Path>,
    env: Option<OsString>,
    arg: Option<String>,
) -> Result<Option<(String, Source)>, String> {
    let given = [file.is_some(), env.is_some(), arg.is_some()];
    if given.iter().filter(|g| **g).count() > 1 {
        return Err(format!(
            "give the zone password one way only: --password-file, {PASSWORD_ENV} \
             or --password"
        ));
    }
    let (bytes, source) = if let Some(path) = file {
        let bytes = std::fs::read(path)
            .map_err(|e| format!("can't read the password file {}: {e}", path.display()))?;
        let bytes = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
        let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
        if bytes.is_empty() {
            return Err(format!("the password file {} is empty", path.display()));
        }
        (bytes.to_vec(), Source::File)
    } else if let Some(value) = env {
        let value = value
            .into_string()
            .map_err(|_| format!("{PASSWORD_ENV} is not valid Unicode"))?;
        if value.is_empty() {
            return Err(format!(
                "{PASSWORD_ENV} is set but empty; unset it to run without a zone password"
            ));
        }
        (value.into_bytes(), Source::Env)
    } else if let Some(value) = arg {
        (value.into_bytes(), Source::CommandLine)
    } else {
        return Ok(None);
    };
    zone_password(&bytes).map(|p| Some((p, source)))
}

/// Whether `--trusted-logins` may be on with this zone password: only with
/// one that is not empty, since a zone is trusted only by a password it
/// alone holds.
fn trusted_logins_allowed(trusted_logins: bool, password: Option<&str>) -> bool {
    !trusted_logins || password.is_some_and(|p| !p.is_empty())
}

fn main() -> std::process::ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let args = Args::parse();
    let store = match Store::open(&args.db) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("can't open {}: {e}", args.db.display());
            return std::process::ExitCode::FAILURE;
        }
    };
    if let Some((name, banned)) = args
        .ban
        .as_ref()
        .map(|n| (n, true))
        .or(args.unban.as_ref().map(|n| (n, false)))
    {
        return match store.set_banned(name, banned) {
            Ok(true) => std::process::ExitCode::SUCCESS,
            Ok(false) => {
                eprintln!("no account named {name}");
                std::process::ExitCode::FAILURE
            }
            Err(e) => {
                eprintln!("{e}");
                std::process::ExitCode::FAILURE
            }
        };
    }
    let password = match password_from(
        args.password_file.as_deref(),
        std::env::var_os(PASSWORD_ENV),
        args.password,
    ) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    if !trusted_logins_allowed(
        args.trusted_logins,
        password.as_ref().map(|(p, _)| p.as_str()),
    ) {
        eprintln!(
            "--trusted-logins needs a zone password: a zone is trusted only by a password it alone holds"
        );
        return std::process::ExitCode::FAILURE;
    }
    match &password {
        Some((_, Source::CommandLine)) => tracing::warn!(
            target: "biller",
            "--password is visible to every user on this machine in the process list; \
             use --password-file or {PASSWORD_ENV} instead"
        ),
        Some(_) => {}
        None => tracing::warn!(
            target: "biller",
            "no zone password set: any zone that can reach {} may log in",
            args.bind
        ),
    }
    let cfg = BillerConfig {
        password: password.map(|(p, _)| p),
        registration: match args.registration {
            Reg::Ask => Registration::Ask,
            Reg::Auto => Registration::Auto,
            Reg::Closed => Registration::Closed,
        },
        trust_password_zone: args.trusted_logins,
        ..BillerConfig::default()
    };
    let socket = match std::net::UdpSocket::bind(args.bind) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("can't bind {}: {e}", args.bind);
            return std::process::ExitCode::FAILURE;
        }
    };
    tracing::info!(target: "biller", "listening on {}", args.bind);
    let stop = Arc::new(AtomicBool::new(false));
    match oss_biller::run(Biller::new(store, cfg), &socket, &stop) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file in the temporary directory, removed when dropped.
    struct TempFile(PathBuf);

    impl TempFile {
        fn with(tag: &str, contents: &[u8]) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "oss-biller-pw-{tag}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::write(&path, contents).expect("write");
            Self(path)
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn trusted_logins_need_a_password_that_is_not_empty() {
        assert!(!trusted_logins_allowed(true, None));
        assert!(!trusted_logins_allowed(true, Some("")));
        assert!(trusted_logins_allowed(true, Some("zone-secret")));
        assert!(trusted_logins_allowed(false, None));
        assert!(trusted_logins_allowed(false, Some("")));
    }

    #[test]
    fn none_given_means_no_password() {
        assert_eq!(password_from(None, None, None), Ok(None));
    }

    #[test]
    fn from_a_file_with_one_trailing_newline_ignored() {
        for (tag, contents) in [
            ("bare", &b"zone-secret"[..]),
            ("lf", b"zone-secret\n"),
            ("crlf", b"zone-secret\r\n"),
        ] {
            let f = TempFile::with(tag, contents);
            assert_eq!(
                password_from(Some(&f.0), None, None),
                Ok(Some(("zone-secret".into(), Source::File))),
                "{tag}"
            );
        }
        // Taken as the bytes written, one character a byte, as a zone reads
        // its global.conf: a UTF-8 `é` is two.
        let f = TempFile::with("utf8", "caf\u{e9}\n".as_bytes());
        assert_eq!(
            password_from(Some(&f.0), None, None),
            Ok(Some(("caf\u{c3}\u{a9}".into(), Source::File)))
        );
        // Only one newline is ignored. What is left must be something a
        // zone's global.conf can hold, so a second newline, or a space
        // before the newline, is refused rather than kept.
        for (tag, contents) in [
            ("two", &b"zone-secret\n\n"[..]),
            ("space", b"zone-secret \n"),
        ] {
            let f = TempFile::with(tag, contents);
            assert!(password_from(Some(&f.0), None, None).is_err(), "{tag}");
        }
    }

    #[test]
    fn from_the_environment_and_the_command_line() {
        assert_eq!(
            password_from(None, Some("env-secret".into()), None),
            Ok(Some(("env-secret".into(), Source::Env)))
        );
        assert_eq!(
            password_from(None, None, Some("arg-secret".into())),
            Ok(Some(("arg-secret".into(), Source::CommandLine)))
        );
    }

    #[test]
    fn refused_without_echoing_the_password() {
        let f = TempFile::with("both", b"file-secret");
        let both = password_from(Some(&f.0), Some("env-secret".into()), None);
        assert!(both.is_err());
        assert!(password_from(None, Some("e".into()), Some("a".into())).is_err());

        let empty = TempFile::with("empty", b"\n");
        assert!(password_from(Some(&empty.0), None, None).is_err());
        assert!(password_from(None, Some(OsString::new()), None).is_err());
        let missing = std::env::temp_dir().join("oss-biller-pw-no-such-file");
        assert!(password_from(Some(&missing), None, None).is_err());

        let long = "L".repeat(32);
        let long_file = TempFile::with("long", format!("{long}\n").as_bytes());
        for result in [
            password_from(Some(&long_file.0), None, None),
            password_from(None, Some(long.clone().into()), None),
            password_from(None, None, Some(long.clone())),
        ] {
            let e = result.expect_err("32 bytes is refused");
            assert!(e.contains("at most 31"), "{e}");
            assert!(!e.contains(&long), "{e}");
        }
        let ok = "L".repeat(31);
        assert!(password_from(None, Some(ok.into()), None).is_ok());
    }
}
