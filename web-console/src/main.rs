use std::{env, net::SocketAddr, path::PathBuf, process::ExitCode, sync::Arc};

use cerebro_tui::{Programs, ReaderPaths, RealCommands, SupervisionMode};
use cerebro_web::ReadOnlyService;

/// What the launcher exports, in the order a missing one is reported. The binary resolves no root
/// of its own: `scripts/consumer-root` is the one place that is answered (cb-cfch).
const REQUIRED: [&str; 4] = [
    "CEREBRO_CONSUMER_ROOT",
    "CEREBRO_CONSUMER_SHARED_ROOT",
    "CEREBRO_CONSUMER_MOUNT",
    "CEREBRO_SCRIPTS",
];

/// The launcher's roots and the directory of the built page, which comes from the mount.
struct Roots {
    consumer_root: PathBuf,
    shared_root: PathBuf,
    scripts_dir: PathBuf,
    assets_dir: PathBuf,
}

/// An empty value is missing, the same accident as never exporting it.
fn roots(read: impl Fn(&str) -> Option<String>) -> Result<Roots, String> {
    let mut values = Vec::new();
    for name in REQUIRED {
        match read(name) {
            Some(value) if !value.is_empty() => values.push(value),
            _ => {
                return Err(
                    "cerebro-web: start it with .cerebro/cerebro/scripts/cerebro-web - it finds the project and the page for you"
                        .to_string(),
                )
            }
        }
    }
    let consumer_root = PathBuf::from(&values[0]);
    // The mount is relative to the enclosing root, so a worktree serves its own page.
    let assets_dir = consumer_root.join(&values[2]).join("web-console/ui/dist");
    Ok(Roots {
        consumer_root,
        shared_root: PathBuf::from(&values[1]),
        scripts_dir: PathBuf::from(&values[3]),
        assets_dir,
    })
}

#[tokio::main]
async fn main() -> ExitCode {
    let roots = match roots(|name| env::var(name).ok()) {
        Ok(roots) => roots,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    match serve(roots).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::from(2)
        }
    }
}

async fn serve(roots: Roots) -> Result<(), String> {
    let requested = env::var("CEREBRO_WEB_ADDRESS").unwrap_or_else(|_| "127.0.0.1:7171".to_string());
    let address = requested
        .parse::<SocketAddr>()
        .map_err(|error| format!("cerebro-web: {requested} is not an address - {error}"))?;
    let Roots { consumer_root, shared_root, scripts_dir, assets_dir } = roots;
    // Claude Code keeps a project's transcripts under its root's path, spelled with every other
    // character as '-'; the consumer's kept copies are read beside them.
    let claude_projects = env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude")))
        .map(|dir| {
            let encoded: String = shared_root
                .to_string_lossy()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            dir.join("projects").join(encoded)
        });
    let transcript_dirs: Vec<PathBuf> = std::iter::once(shared_root.join(".cerebro/state/transcripts"))
        .chain(claude_projects)
        .collect();
    let reader_paths = ReaderPaths {
        scripts_dir,
        consumer_root,
        shared_root,
    };
    let (epic_ux, epic_ux_complaint) = cerebro_tui::readers::read_epic_ux(&reader_paths, &RealCommands);
    if let Some(complaint) = epic_ux_complaint {
        eprintln!("cerebro-web: {complaint}");
    }
    let service = ReadOnlyService::new(
        reader_paths,
        Programs::default(),
        Arc::new(RealCommands),
        SupervisionMode::ReadOnly(cerebro_tui::ReadOnlyReason::NotOwned),
        assets_dir,
    )
    .with_transcript_dirs(transcript_dirs)
    .with_epic_ux(epic_ux);
    service
        .validate_listener_address(address)
        .map_err(|error| format!("cerebro-web: {error}"))?;

    let listener = tokio::net::TcpListener::bind(address).await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::AddrInUse {
            in_use_line(address)
        } else {
            format!("cerebro-web: cannot listen on {address} - {error}")
        }
    })?;
    let bound = listener.local_addr().map_err(|error| format!("cerebro-web: {error}"))?;
    println!("{}", serving_line(bound));
    axum::serve(listener, service.router())
        .await
        .map_err(|error| format!("cerebro-web: {error}"))
}

fn serving_line(bound: SocketAddr) -> String {
    format!("cerebro-web: serving http://{bound} - Ctrl-C stops it")
}

fn in_use_line(address: SocketAddr) -> String {
    format!(
        "cerebro-web: {address} is already in use - is the web console already running? CEREBRO_WEB_ADDRESS sets another address"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(name: &str) -> Option<String> {
        Some(match name {
            "CEREBRO_CONSUMER_ROOT" => "/work/tree",
            "CEREBRO_CONSUMER_SHARED_ROOT" => "/work/main",
            "CEREBRO_CONSUMER_MOUNT" => "vendor/cerebro",
            _ => "/work/tree/vendor/cerebro/scripts",
        }
        .to_string())
    }

    #[test]
    fn the_page_is_found_from_the_mount_of_the_enclosing_root() {
        let roots = roots(all).unwrap();
        assert_eq!(roots.assets_dir, PathBuf::from("/work/tree/vendor/cerebro/web-console/ui/dist"));
        assert_eq!(roots.shared_root, PathBuf::from("/work/main"));
        assert_eq!(roots.scripts_dir, PathBuf::from("/work/tree/vendor/cerebro/scripts"));
    }

    #[test]
    fn a_missing_or_empty_root_refuses_naming_the_start_command() {
        let line = "cerebro-web: start it with .cerebro/cerebro/scripts/cerebro-web - it finds the project and the page for you";
        for missing in REQUIRED {
            let refused = roots(|n| if n == missing { None } else { all(n) }).err().unwrap();
            assert_eq!(refused, line, "{missing} unset");
            let refused = roots(|n| if n == missing { Some(String::new()) } else { all(n) }).err().unwrap();
            assert_eq!(refused, line, "{missing} empty");
        }
    }

    #[test]
    fn the_lines_name_the_address_in_play() {
        let address: SocketAddr = "127.0.0.1:7171".parse().unwrap();
        assert_eq!(serving_line(address), "cerebro-web: serving http://127.0.0.1:7171 - Ctrl-C stops it");
        assert_eq!(
            in_use_line(address),
            "cerebro-web: 127.0.0.1:7171 is already in use - is the web console already running? CEREBRO_WEB_ADDRESS sets another address"
        );
    }
}
