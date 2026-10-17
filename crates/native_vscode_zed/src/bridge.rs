//! The language server Codoxa gives every language: the language features of
//! the running VS Code extensions (formatting, completion, hover, diagnostics…)
//! over LSP.
//!
//! The extensions run once, in Codoxa. A Unix socket serves them to the
//! `native-osscode-lsp --connect` relays that Codoxa starts as language
//! servers, one per project (not per language): they cost a few megabytes each,
//! where a copy of every extension's runtime would cost tens.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use gpui::AsyncApp;
use language::{LanguageRegistry, LspAdapter, LspAdapterDelegate, LspInstaller, Toolchain};
use lsp::{LanguageServerBinary, LanguageServerName};
use native_osscode_lsp::Hub;

/// The name the language server has in settings and in the status bar.
pub(crate) const SERVER_NAME: &str = "vscode-extensions";

/// The relay program: `CODOXA_VSCODE_LSP_BIN`, or next to Codoxa's own binary.
pub(crate) fn relay_binary() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("CODOXA_VSCODE_LSP_BIN") {
        let path = PathBuf::from(path);
        if !path.is_file() {
            log::error!("CODOXA_VSCODE_LSP_BIN is not a file: {}", path.display());
            return None;
        }
        return Some(path);
    }
    let beside = std::env::current_exe()
        .ok()?
        .with_file_name("native-osscode-lsp");
    beside.is_file().then_some(beside)
}

/// Longest socket path that is certain to fit `sockaddr_un.sun_path`.
const MAX_SOCKET_PATH: usize = 100;

/// A folder only the person can enter, for the socket: the session's runtime
/// folder, or one under Codoxa's data folder, or (when those paths are too long
/// for a socket) one in the temporary folder.
#[cfg(unix)]
fn socket_dir() -> Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    let long_enough = |directory: &Path| {
        directory
            .join(format!("hub-{}.sock", u32::MAX))
            .as_os_str()
            .len()
            <= MAX_SOCKET_PATH
    };
    let preferred = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
        .unwrap_or_else(|| paths::data_dir().join("run"))
        .join("codoxa");
    let directory = if long_enough(&preferred) {
        preferred
    } else {
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc_getuid() };
        std::env::temp_dir().join(format!("codoxa-{uid}"))
    };
    std::fs::create_dir_all(&directory)?;
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
    anyhow::ensure!(
        long_enough(&directory),
        "no folder short enough for a socket"
    );
    Ok(directory)
}

#[cfg(unix)]
unsafe extern "C" {
    #[link_name = "getuid"]
    fn libc_getuid() -> u32;
}

/// Sockets nobody listens on any more (a Codoxa that did not exit cleanly).
/// Asked of the socket itself: a process id says nothing across containers,
/// nor on systems without /proc.
#[cfg(unix)]
fn remove_stale_sockets(directory: &Path) {
    use std::os::unix::net::UnixStream;
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !(name.starts_with("hub-") && name.ends_with(".sock")) {
            continue;
        }
        let refused = matches!(
            UnixStream::connect(entry.path()),
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused
        );
        if refused {
            std::fs::remove_file(entry.path()).ok();
        }
    }
}

/// Serves `hub` on a socket; its path. Each connection is one language server
/// of the editor.
#[cfg(unix)]
pub(crate) fn serve(hub: Arc<Hub>) -> Result<PathBuf> {
    use std::io::BufReader;
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::net::UnixListener;

    let directory = socket_dir().context("the folder of the language server socket")?;
    remove_stale_sockets(&directory);
    let path = directory.join(format!("hub-{}.sock", std::process::id()));
    std::fs::remove_file(&path).ok();
    let listener =
        UnixListener::bind(&path).with_context(|| format!("binding {}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    std::thread::Builder::new()
        .name("vscode-lsp-hub".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let stream = match stream {
                    Ok(stream) => stream,
                    Err(error) => {
                        // Out of file descriptors, say: do not spin on it.
                        log::error!("accepting a language server connection: {error}");
                        std::thread::sleep(std::time::Duration::from_millis(200));
                        continue;
                    }
                };
                let hub = hub.clone();
                std::thread::spawn(move || {
                    let Ok(clone) = stream.try_clone() else {
                        return;
                    };
                    if let Err(error) = hub.serve(BufReader::new(clone), Box::new(stream)) {
                        log::debug!("a VS Code language server connection ended: {error}");
                    }
                });
            }
        })?;
    Ok(path)
}

#[cfg(not(unix))]
pub(crate) fn serve(_hub: Arc<Hub>) -> Result<PathBuf> {
    Err(anyhow::anyhow!(
        "the VS Code language server needs Unix sockets"
    ))
}

/// The adapter every language gets.
pub(crate) struct VsCodeBridge {
    relay: PathBuf,
    socket: PathBuf,
}

impl VsCodeBridge {
    pub(crate) fn new(relay: PathBuf, socket: PathBuf) -> Self {
        Self { relay, socket }
    }

    fn binary(&self) -> LanguageServerBinary {
        LanguageServerBinary {
            path: self.relay.clone(),
            arguments: vec![
                OsString::from("--connect"),
                self.socket.clone().into_os_string(),
            ],
            env: None,
        }
    }
}

impl LspInstaller for VsCodeBridge {
    type BinaryVersion = ();

    async fn check_if_user_installed(
        &self,
        _: &Arc<dyn LspAdapterDelegate>,
        _: Option<Toolchain>,
        _: &AsyncApp,
    ) -> Option<LanguageServerBinary> {
        Some(self.binary())
    }

    async fn fetch_latest_server_version(
        &self,
        _: &Arc<dyn LspAdapterDelegate>,
        _: bool,
        _: &mut AsyncApp,
    ) -> Result<()> {
        Ok(())
    }

    fn check_if_version_installed(
        &self,
        _: &(),
        _: &PathBuf,
        _: &Arc<dyn LspAdapterDelegate>,
    ) -> impl Send + std::future::Future<Output = Option<LanguageServerBinary>> + use<> {
        let binary = self.binary();
        async move { Some(binary) }
    }

    fn fetch_server_binary(
        &self,
        _: (),
        _: PathBuf,
        _: &Arc<dyn LspAdapterDelegate>,
    ) -> impl Send + std::future::Future<Output = Result<LanguageServerBinary>> + use<> {
        let binary = self.binary();
        async move { Ok(binary) }
    }

    async fn cached_server_binary(
        &self,
        _: PathBuf,
        _: &dyn LspAdapterDelegate,
    ) -> Option<LanguageServerBinary> {
        Some(self.binary())
    }
}

#[async_trait(?Send)]
impl LspAdapter for VsCodeBridge {
    fn name(&self) -> LanguageServerName {
        LanguageServerName(SERVER_NAME.into())
    }

    /// The ids VS Code gives these languages: what `onLanguage:` activation
    /// events and document selectors name.
    fn language_ids(&self) -> collections::HashMap<language::LanguageName, String> {
        crate::format::SPECIAL_LANGUAGE_IDS
            .iter()
            .map(|(name, id)| (language::LanguageName::new_static(name), (*id).to_string()))
            .collect()
    }
}

/// Gives every language, now and as extensions add more, the language server.
pub(crate) fn register_everywhere(
    languages: Arc<LanguageRegistry>,
    adapter: Arc<VsCodeBridge>,
    cx: &mut gpui::App,
) {
    let mut done: HashMap<language::LanguageName, ()> = HashMap::new();
    let register = move |languages: &LanguageRegistry| {
        for name in languages.language_names() {
            if done.insert(name.clone(), ()).is_none() {
                languages.register_lsp_adapter(name, adapter.clone());
            }
        }
    };
    let mut register = register;
    register(&languages);
    let mut changes = languages.subscribe();
    cx.spawn(async move |_| {
        use futures::StreamExt as _;
        while changes.next().await.is_some() {
            register(&languages);
        }
    })
    .detach();
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use native_osscode_lsp::{read_message, write_message};
    use serde_json::json;
    use std::io::BufReader;
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::net::UnixStream;

    #[test]
    fn the_socket_is_private_and_serves_the_hub() {
        let hub = Hub::new();
        let path = serve(hub).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(
            mode(path.parent().unwrap()),
            0o700,
            "only the person may enter the folder"
        );
        let mut stream = UnixStream::connect(&path).unwrap();
        write_message(
            &mut stream,
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "capabilities": {} } }),
        )
        .unwrap();
        let answer = read_message(&mut BufReader::new(stream.try_clone().unwrap()))
            .unwrap()
            .unwrap();
        assert_eq!(answer["result"]["serverInfo"]["name"], "native-osscode-lsp");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn the_language_server_is_the_relay_pointed_at_the_socket() {
        let adapter = VsCodeBridge::new("/opt/relay".into(), "/run/codoxa/hub.sock".into());
        let binary = adapter.binary();
        assert_eq!(binary.path, Path::new("/opt/relay"));
        assert_eq!(binary.arguments, ["--connect", "/run/codoxa/hub.sock"]);
        assert_eq!(adapter.name().0.as_ref(), SERVER_NAME);
    }

    #[test]
    fn only_sockets_nobody_listens_on_are_removed() {
        use std::os::unix::net::UnixListener;
        let directory = std::env::temp_dir().join(format!("codoxa-sockets-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        // A socket file left by a process that is gone: bound, then abandoned.
        let dead = directory.join("hub-1.sock");
        drop(UnixListener::bind(&dead).unwrap());
        // One that is served, and a file that is not ours.
        let alive = directory.join("hub-2.sock");
        let _listener = UnixListener::bind(&alive).unwrap();
        let other = directory.join("notes.txt");
        std::fs::write(&other, "").unwrap();
        remove_stale_sockets(&directory);
        assert!(!dead.exists(), "nobody listens on it");
        assert!(alive.exists(), "someone does");
        assert!(other.exists());
        std::fs::remove_dir_all(&directory).ok();
    }

    #[test]
    fn the_language_server_sends_the_ids_format_document_uses() {
        let adapter = VsCodeBridge::new("/opt/relay".into(), "/run/hub.sock".into());
        let ids = adapter.language_ids();
        for (name, id) in crate::format::SPECIAL_LANGUAGE_IDS {
            assert_eq!(
                ids.get(&language::LanguageName::new_static(name)),
                Some(&id.to_string())
            );
            assert_eq!(&crate::format::language_id(name), id);
        }
        assert!(
            ids.get(&language::LanguageName::new_static("TSX"))
                .is_some_and(|id| id == "typescriptreact")
        );
    }

    #[test]
    fn the_socket_folder_is_short_enough_whatever_the_data_folder() {
        let directory = socket_dir().unwrap();
        let path = directory.join(format!("hub-{}.sock", u32::MAX));
        assert!(
            path.as_os_str().len() <= MAX_SOCKET_PATH,
            "{}",
            path.display()
        );
    }

    #[gpui::test]
    async fn every_language_gets_the_server_even_those_added_later(cx: &mut TestAppContext) {
        let languages = Arc::new(LanguageRegistry::test(cx.background_executor.clone()));
        let adapter = Arc::new(VsCodeBridge::new(
            "/opt/relay".into(),
            "/run/hub.sock".into(),
        ));
        let named = |name: &'static str| language::LanguageName::new_static(name);
        languages.register_test_language(language::LanguageConfig {
            name: "First".into(),
            ..Default::default()
        });
        cx.update(|cx| register_everywhere(languages.clone(), adapter, cx));
        let has_server = |name: &'static str| {
            languages
                .lsp_adapters(&named(name))
                .iter()
                .any(|adapter| adapter.name.0.as_ref() == SERVER_NAME)
        };
        assert!(has_server("First"));
        languages.register_test_language(language::LanguageConfig {
            name: "Second".into(),
            ..Default::default()
        });
        cx.run_until_parked();
        assert!(
            has_server("Second"),
            "a language that appears later is covered too"
        );
        let count = languages
            .lsp_adapters(&named("First"))
            .iter()
            .filter(|adapter| adapter.name.0.as_ref() == SERVER_NAME)
            .count();
        assert_eq!(count, 1, "and none is registered twice");
    }
}
