use std::{path::PathBuf, sync::Arc};

use anyhow::{Context as _, Result, bail};
use assets::Assets;
use client::{Client, UserStore};
use db::{AppDatabase, kvp::KeyValueStore};
use fs::{Fs, WebFs};
use futures::{FutureExt as _, StreamExt as _};
use git::GitHostingProviderRegistry;
use gpui::{App, AppContext as _, AsyncApp, UpdateGlobal as _};
use language::{
    LanguageRegistry, LanguageServerName, LoadedLanguage, LspAdapter, LspAdapterDelegate,
    LspInstaller,
};
use lsp::LanguageServerBinary;
use release_channel::AppVersion;
use session::{AppSession, Session};
use settings::{KeymapFile, Settings as _, SettingsStore};
use util::ResultExt as _;
use vim_mode_setting::{HelixModeSetting, VimModeSetting};
use workspace::{AppState, WorkspaceDb, WorkspaceStore};

use crate::{browser, project_picker, terminal_keybar, web_workspace};

/// Holds the settings file once it differs from `SETTINGS`, because `WebFs` only exists as long as
/// the page.
const SETTINGS_KEY: &str = "zed_web_settings";

/// Where `agent_ui` keeps unsent prompts.
const DRAFT_PROMPTS_NAMESPACE: &str = "agent_draft_prompts";

/// The initial contents of the settings file.
const SETTINGS: &str = r#"{
  "telemetry": { "diagnostics": false, "metrics": false },
  "auto_update": false,
  "use_system_path_prompts": false,
  "when_closing_with_no_tabs": "keep_window_open",
  "project_panel": { "dock": "left" },
  "git_panel": { "dock": "left" },
  "agent": { "dock": "right", "prevent_idle_sleep": false }
}
"#;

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
    let key_value_store = KeyValueStore::from_app_db(&database);
    // The threads that they belong to are gone with the page that created them.
    key_value_store
        .scoped(DRAFT_PROMPTS_NAMESPACE)
        .delete_all()
        .await
        .log_err();
    let settings = key_value_store
        .read_kvp(SETTINGS_KEY)?
        .unwrap_or_else(|| SETTINGS.to_string());
    let file_system: Arc<dyn Fs> = WebFs::new();
    file_system.create_dir(paths::config_dir()).await?;
    file_system
        .atomic_write(paths::settings_file().clone(), settings.clone())
        .await?;
    cx.update(|cx| {
        cx.set_global(database);
        let app_state = initialize_globals(session, &settings, file_system.clone(), cx)?;
        watch_settings_file(file_system, cx);
        bind_keys(cx)?;
        let mut keymap_settings = KeymapSettings::read(cx);
        cx.observe_global::<SettingsStore>(move |cx| {
            let new_settings = KeymapSettings::read(cx);
            if std::mem::replace(&mut keymap_settings, new_settings) != new_settings {
                cx.clear_key_bindings();
                bind_keys(cx).log_err();
            }
        })
        .detach();
        Ok(app_state)
    })
}

fn initialize_globals(
    session: Session,
    settings: &str,
    file_system: Arc<dyn Fs>,
    cx: &mut App,
) -> Result<Arc<AppState>> {
    let trusted_worktrees = WorkspaceDb::global(cx)
        .fetch_trusted_worktrees()
        .log_err()
        .unwrap_or_default();
    project::trusted_worktrees::init(trusted_worktrees, cx);
    browser::restore_preferences(cx);
    release_channel::init(AppVersion::load(env!("CARGO_PKG_VERSION"), None, None), cx);
    settings::init(cx);
    SettingsStore::update_global(cx, |store, cx| {
        // Settings that an earlier visit left behind must not keep the app from starting.
        store
            .set_user_settings(settings, cx)
            .result()
            .or_else(|error| {
                log::error!("could not apply the saved settings: {error:#}");
                store.set_user_settings(SETTINGS, cx).result()
            })
    })
    .context("could not apply the settings")?;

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

    command_palette::init(cx);
    language_model::init(cx);
    web_workspace::init(cx);
    editor::init(cx);
    diagnostics::init(cx);
    workspace::init(app_state.clone(), cx);
    go_to_line::init(cx);
    file_finder::init(cx);
    project_panel::init(cx);
    search::init(cx);
    terminal_keybar::init(cx);
    web_workspace::register_terminal_toolbar_items(cx);
    vim::init(cx);
    terminal_view::init(cx);
    language_selector::init(cx);
    git_ui::init(cx);
    markdown_preview::init(cx);
    svg_preview::init(cx);
    acp_tools::init(cx);
    agent_ui::init(
        app_state.fs.clone(),
        app_state.languages.clone(),
        true,
        false,
        cx,
    );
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

/// Applies and saves changes to the settings file, which actions such as toggling Vim mode make.
fn watch_settings_file(file_system: Arc<dyn Fs>, cx: &mut App) {
    let (mut contents, watcher) = settings::watch_config_file(
        cx.background_executor(),
        file_system,
        paths::settings_file().clone(),
    );
    cx.spawn(async move |cx| {
        let _watcher = watcher;
        while let Some(contents) = contents.next().await {
            cx.update(|cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.set_user_settings(&contents, cx).result()
                })
                .context("could not apply the settings")
                .log_err();
                if browser::read_preference(SETTINGS_KEY, cx)
                    .as_deref()
                    .unwrap_or(SETTINGS)
                    != contents
                {
                    browser::write_preference(SETTINGS_KEY, contents, cx);
                }
                cx.refresh_windows();
            });
        }
    })
    .detach();
}

/// The settings that decide which keymaps apply.
#[derive(Clone, Copy, PartialEq, Eq)]
struct KeymapSettings {
    vim_mode: bool,
    helix_mode: bool,
}

impl KeymapSettings {
    fn read(cx: &App) -> Self {
        Self {
            vim_mode: VimModeSetting::get_global(cx).0,
            helix_mode: HelixModeSetting::get_global(cx).0,
        }
    }
}

fn bind_keys(cx: &mut App) -> Result<()> {
    let KeymapSettings {
        vim_mode,
        helix_mode,
    } = KeymapSettings::read(cx);
    // The paths in `settings` are for the platform that the app was built for.
    let (default_keymap, overrides_keymap) = if is_apple_platform() {
        (
            "keymaps/default-macos.json",
            "keymaps/specific-overrides-macos.json",
        )
    } else {
        (
            settings::DEFAULT_KEYMAP_PATH,
            settings::SPECIFIC_OVERRIDES_KEYMAP_PATH,
        )
    };
    let keymaps = [
        (default_keymap, true),
        (settings::VIM_KEYMAP_PATH, vim_mode || helix_mode),
        (settings::HELIX_KEYMAP_PATH, helix_mode),
        (overrides_keymap, true),
    ];
    for (keymap, is_enabled) in keymaps {
        if is_enabled {
            // The keymaps also cover features that this app doesn't have.
            cx.bind_keys(KeymapFile::load_asset_allow_partial_failure(keymap, cx)?);
        }
    }
    browser::bind_fallback_keys(cx);
    project_picker::bind_keys(cx);
    crate::text_input::bind_keys(cx);
    crate::validation_view::bind_keys(cx);
    Ok(())
}

pub fn is_apple_platform() -> bool {
    web_sys::window()
        .and_then(|window| window.navigator().platform().ok())
        .is_some_and(|platform| {
            ["Mac", "iPhone", "iPad"]
                .iter()
                .any(|name| platform.starts_with(name))
        })
}
