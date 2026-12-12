//! Frontend-only entrypoint for the original OpenCode UI. Adapted from
//! packages/cli-rs/crates/cli/src/commands/default.rs at OpenCode v2.5.1.
//! No background service, backend discovery, account state or external plugins.
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use opencode_api::client::{Auth, Client};
use opencode_api::generated::{FileListInput, LocationGetInput, LocationQueryInput, SessionID};
use opencode_local::cli_config::{CliConfig, Resolved};
use opencode_local::paths::{self, Paths};
use opencode_tui::{Args, Deps, Launch, Route, app::Roots};
use opencode_util::{bail, err, error};

const VERSION: &str = env!("CARGO_PKG_VERSION");

struct Options {
    addr: SocketAddr,
    session: Option<SessionID>,
}

fn parse(mut args: impl Iterator<Item = String>) -> error::Result<Options> {
    let mut addr = None;
    let mut session = None;
    while let Some(option) = args.next() {
        match option.as_str() {
            "--server" if addr.is_none() => {
                let origin = args.next().unwrap_or_default();
                let Some(value) = origin.strip_prefix("http://").and_then(|s| s.parse::<SocketAddr>().ok()) else {
                    bail!("Нужен адрес локального адаптера Proteus");
                };
                if value.ip() != Ipv4Addr::LOCALHOST || value.port() == 0 {
                    bail!("Адаптер Proteus должен слушать 127.0.0.1");
                }
                addr = Some(value);
            }
            "--session" if session.is_none() => {
                let id = args.next().unwrap_or_default();
                if id.is_empty()
                    || id.starts_with('-')
                    || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                {
                    bail!("Неверный идентификатор чата");
                }
                session = Some(SessionID(id));
            }
            // Recognise the native client's flag. External plugins are never enabled here.
            "--no-plugins" => {}
            _ => bail!("Допустимы только --server и --session. Для запуска используйте proteus tui"),
        }
    }
    Ok(Options {
        addr: addr.ok_or_else(|| err!("Не указан --server. Для запуска используйте proteus tui"))?, session
    })
}

async fn server_directory(client: &Client, directory: &str) -> error::Result<String> {
    let location = Some(LocationQueryInput { directory: Some(directory.to_owned()) });
    if let Ok(listed) = client.file_list(&FileListInput { location, path: None }).await {
        return Ok(listed.location.directory.0);
    }
    let info = client.location_get(&LocationGetInput { location: None }).await?;
    Ok(info.directory.0)
}

async fn open(client: &Client, session: Option<SessionID>) -> error::Result<(String, Route)> {
    client.server_info().await.map_err(|error| err!("Не удалось открыть адаптер Proteus ({})", error.reason()))?;
    let route = match session {
        Some(id) => {
            if opencode_store::target::find_session(client, &id).await?.is_none() {
                bail!("Выбранный чат не найден");
            }
            Route::Session { id }
        }
        None => Route::Home,
    };
    // As in OpenCode's remote mode, the server owns the canonical project directory.
    let directory = server_directory(client, &paths::current_dir()?.to_string_lossy()).await?;
    Ok((directory, route))
}

/// Called by main before Tokio, OpenTUI, or any other thread starts.
#[allow(unsafe_code)]
fn take_password() -> error::Result<String> {
    let password = std::env::var("OPENCODE_PASSWORD")
        .ok()
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or_else(|| err!("Нет одноразового пароля адаптера. Для запуска используйте proteus tui"))?;
    // SAFETY: only the main thread exists. Editors and other children of
    // the TUI must never inherit the credential for the Core adapter.
    unsafe { std::env::remove_var("OPENCODE_PASSWORD") };
    Ok(password)
}

fn run(options: Options, password: String) -> error::Result<()> {
    let client = Client::new(&format!("http://{}", options.addr))?.auth(Auth::password(password));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("proteus-tui")
        .build()?;
    let (directory, route) = runtime
        .block_on(async { tokio::time::timeout(Duration::from_secs(30), open(&client, options.session)).await })
        .map_err(|_| err!("Истекло время подключения к адаптеру Proteus"))??;
    let paths = Paths::from_env()?;
    let info = CliConfig::new(&paths).get()?;
    let config = Resolved::new(info, |name| std::env::var(name).ok());
    let args = Args { version: VERSION.to_owned(), cwd: Some(directory.clone()), no_plugins: true, ..Args::default() };
    // OpenTUI schedules worker tasks on the runtime entered by the UI thread.
    let _guard = runtime.enter();
    opencode_tui::run(Launch {
        deps: Deps {
            client,
            directory,
            config,
            roots: Some(Roots { paths, storage_channel: "proteus".into() }),
            route,
            continue_: false,
            events: true,
            builtins: vec![opencode_mermaid::plugin().into(), opencode_latex::plugin().into()],
        },
        args,
        keep: Box::new(()),
        plugins: None,
        resume_token: None,
    })?;
    Ok(())
}

fn main() -> std::process::ExitCode {
    opencode_util::memory::tune();
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if matches!(args.as_slice(), [arg] if matches!(arg.as_str(), "--version" | "-V")) {
        println!("proteus-tui {VERSION}");
        return std::process::ExitCode::SUCCESS;
    }
    if matches!(args.as_slice(), [arg] if matches!(arg.as_str(), "--help" | "-h")) {
        println!("Нативный интерфейс Proteus. Запускайте через proteus tui.");
        return std::process::ExitCode::SUCCESS;
    }
    match parse(args.into_iter()).and_then(|options| run(options, take_password()?)) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("proteus-tui: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(args: &[&str]) -> error::Result<Options> {
        parse(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn only_explicit_authenticated_loopback_mode_can_start() {
        let server = "http://127.0.0.1:48600";
        for args in [
            vec![],
            vec!["--server", "http://192.0.2.1:99"],
            vec!["--server", "http://127.0.0.1:0"],
            vec!["--server", "http://127.0.0.1:99/path"],
            vec!["--server", server, "--standalone"],
            vec!["--server", server, "--auto"],
            vec!["--server", server, "--session", "--no-plugins"],
            vec!["--server", server, "--server", server],
        ] {
            assert!(options(&args).is_err());
        }
        let input = options(&["--server", server, "--no-plugins", "--session", "ses_example"]).unwrap();
        assert_eq!(input.session.unwrap().0, "ses_example");
        assert_eq!(input.addr.port(), 48600);
    }
}
