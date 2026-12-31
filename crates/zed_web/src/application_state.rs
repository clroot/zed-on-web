use std::{path::PathBuf, sync::Arc};

use anyhow::{Context as _, Result, bail};
use assets::Assets;
use client::{Client, UserStore};
use db::{AppDatabase, kvp::KeyValueStore};
use fs::{Fs, WebFs};
use futures::FutureExt as _;
use git::GitHostingProviderRegistry;
use gpui::{App, AppContext as _, AsyncApp, UpdateGlobal as _};
use language::{
    LanguageRegistry, LanguageServerName, LoadedLanguage, LspAdapter, LspAdapterDelegate,
    LspInstaller,
};
use lsp::LanguageServerBinary;
use release_channel::AppVersion;
use session::{AppSession, Session};
use settings::{KeymapFile, SettingsStore};
use workspace::{AppState, WorkspaceStore};

/// Overrides Zed's default settings, because there is no settings file to change them in.
const SETTINGS: &str = r#"{ "telemetry": { "diagnostics": false, "metrics": false } }"#;

/// The bundled languages, and the names of the language servers that the `languages` crate, which
/// can't run in a browser, provides for each.
const LANGUAGES: &[(&str, &[&str])] = &[
    ("bash", &["bash-language-server"]),
    ("c", &["clangd"]),
    ("cpp", &["clangd"]),
    (
        "css",
        &["vscode-css-language-server", "tailwindcss-language-server"],
    ),
    ("diff", &[]),
    ("env", &[]),
    ("gitcommit", &[]),
    ("go", &["gopls"]),
    ("gomod", &["gopls"]),
    ("gowork", &["gopls"]),
    (
        "javascript",
        &[
            "typescript-language-server",
            "vtsls",
            "tailwindcss-language-server",
            "eslint",
        ],
    ),
    ("jsdoc", &["typescript-language-server", "vtsls"]),
    ("json", &["json-language-server", "package-version-server"]),
    ("jsonc", &["json-language-server"]),
    ("markdown", &[]),
    ("markdown-inline", &[]),
    (
        "python",
        &["basedpyright", "ruff", "ty", "pyright", "pylsp", "pyrefly"],
    ),
    ("regex", &[]),
    ("rust", &["rust-analyzer"]),
    (
        "tsx",
        &[
            "typescript-language-server",
            "vtsls",
            "tailwindcss-language-server",
            "eslint",
        ],
    ),
    (
        "typescript",
        &[
            "typescript-language-server",
            "vtsls",
            "tailwindcss-language-server",
            "eslint",
        ],
    ),
    ("yaml", &["yaml-language-server"]),
    ("zed-keybind-context", &[]),
];

/// Initializes the parts of Zed that this app uses, in the order the desktop app does.
pub async fn initialize(cx: &mut AsyncApp) -> Result<Arc<AppState>> {
    let database = AppDatabase::new();
    let session = Session::new(
        uuid::Uuid::new_v4().to_string(),
        KeyValueStore::from_app_db(&database),
    )
    .await;
    cx.update(|cx| {
        cx.set_global(database);
        let app_state = initialize_globals(session, cx)?;
        bind_keys(cx)?;
        Ok(app_state)
    })
}

fn initialize_globals(session: Session, cx: &mut App) -> Result<Arc<AppState>> {
    project::trusted_worktrees::init(Default::default(), cx);
    release_channel::init(AppVersion::load(env!("CARGO_PKG_VERSION"), None, None), cx);
    settings::init(cx);
    SettingsStore::update_global(cx, |store, cx| {
        store.set_user_settings(SETTINGS, cx).result()
    })
    .context("could not apply the settings")?;

    let file_system: Arc<dyn Fs> = WebFs::new();
    <dyn Fs>::set_global(file_system.clone(), cx);
    GitHostingProviderRegistry::set_global(Arc::new(GitHostingProviderRegistry::new()), cx);
    git_hosting_providers::init(cx);
    extension::init(cx);

    let client = Client::production(cx);
    let languages = Arc::new(LanguageRegistry::new(cx.background_executor().clone()));
    register_languages(&languages);
    ui::observe_scrollbar_settings::<SettingsStore>(cx);
    let managed_resources = AppState::create_managed_resources(file_system.clone(), cx);
    let user_store = cx.new(|cx| UserStore::new(client.clone(), cx));
    let workspace_store = cx.new(|cx| WorkspaceStore::new(client.clone(), cx));
    Client::set_global(client.clone(), cx);
    project::Project::init(&client, cx);
    client::init(&client, cx);

    let session = cx.new(|cx| AppSession::new(session, cx));
    let app_state = Arc::new(AppState {
        languages: languages.clone(),
        client,
        user_store,
        workspace_store,
        fs: file_system,
        build_window_options: |_, _| Default::default(),
        managed_resources,
        session,
    });
    AppState::set_global(app_state.clone(), cx);

    // The web platform starts with an empty font database.
    Assets.load_fonts(cx).context("could not load the fonts")?;
    theme_settings::init(theme::LoadThemes::All(Box::new(Assets)), cx);
    languages.set_theme(theme::GlobalTheme::theme(cx).clone());
    cx.observe_global::<theme::GlobalTheme>(move |cx| {
        languages.set_theme(theme::GlobalTheme::theme(cx).clone());
    })
    .detach();

    editor::init(cx);
    workspace::init(app_state.clone(), cx);
    Ok(app_state)
}

/// A language server that runs next to the files. The project only sends requests to servers whose
/// names are registered for the buffer's language.
struct RemoteLspAdapter(LanguageServerName);

impl LspAdapter for RemoteLspAdapter {
    fn name(&self) -> LanguageServerName {
        self.0.clone()
    }
}

impl LspInstaller for RemoteLspAdapter {
    type BinaryVersion = ();

    async fn fetch_latest_server_version(
        &self,
        _: &Arc<dyn LspAdapterDelegate>,
        _: bool,
        _: &mut AsyncApp,
    ) -> Result<()> {
        bail!("{} can't be installed in a browser", self.0)
    }

    fn fetch_server_binary(
        &self,
        _: (),
        _: PathBuf,
        _: &Arc<dyn LspAdapterDelegate>,
        _: AsyncApp,
    ) -> impl Future<Output = Result<LanguageServerBinary>> + use<> {
        let name = self.0.clone();
        async move { bail!("{name} can't be installed in a browser") }
    }

    async fn cached_server_binary(
        &self,
        _: PathBuf,
        _: &dyn LspAdapterDelegate,
        _: AsyncApp,
    ) -> Option<LanguageServerBinary> {
        None
    }
}

fn register_languages(languages: &LanguageRegistry) {
    languages.register_native_grammars(grammars::native_grammars());
    for (name, language_servers) in LANGUAGES {
        let config = grammars::load_config(name);
        for language_server in *language_servers {
            languages.register_lsp_adapter(
                config.name.clone(),
                Arc::new(RemoteLspAdapter(LanguageServerName::new_static(
                    language_server,
                ))),
            );
        }
        languages.register_language(
            config.name.clone(),
            config.grammar.clone(),
            config.matcher.clone(),
            config.hidden,
            None,
            Arc::new(move || {
                let config = config.clone();
                async move {
                    Ok(LoadedLanguage {
                        config,
                        queries: grammars::load_queries(name),
                        context_provider: None,
                        toolchain_provider: None,
                        manifest_name: None,
                    })
                }
                .boxed()
            }),
        );
    }
}

fn bind_keys(cx: &mut App) -> Result<()> {
    let keymap = if is_apple_platform() {
        "keymaps/default-macos.json"
    } else {
        settings::DEFAULT_KEYMAP_PATH
    };
    // The keymap also covers features that this app doesn't have.
    cx.bind_keys(KeymapFile::load_asset_allow_partial_failure(keymap, cx)?);
    crate::text_input::bind_keys(cx);
    crate::validation_view::bind_keys(cx);
    crate::workspace_view::bind_keys(cx);
    Ok(())
}

fn is_apple_platform() -> bool {
    web_sys::window()
        .and_then(|window| window.navigator().platform().ok())
        .is_some_and(|platform| {
            ["Mac", "iPhone", "iPad"]
                .iter()
                .any(|name| platform.starts_with(name))
        })
}
