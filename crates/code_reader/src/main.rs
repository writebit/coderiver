//! Entry point for the read-only code reader.
//!
//! This is a trimmed-down version of Zed's boot sequence
//! (`crates/zed/src/main.rs`). It wires up only the services needed to browse a
//! project and run language-server powered navigation, leaving out telemetry,
//! authentication, AI, collaboration, extensions, terminal and debugging.

use std::path::PathBuf;
use std::sync::Arc;

use assets::Assets;
use client::{Client, UserStore};
use fs::{Fs, RealFs};
use gpui::{App, AppContext as _, TitlebarOptions, UpdateGlobal as _, WindowOptions, block_on};
use settings::SettingsStore;
use language::LanguageRegistry;
use node_runtime::{NodeBinaryOptions, NodeRuntime};
use release_channel::AppVersion;
use reqwest_client::ReqwestClient;
use session::{AppSession, Session};
use theme::{ActiveTheme as _, GlobalTheme};
use util::ResultExt as _;
use workspace::{AppState, OpenOptions, WorkspaceStore};

/// Loads every `.ttf` bundled in the `fonts/` asset directory into the text
/// system, so configured font families (the bundled defaults and Berkeley Mono)
/// are actually available for the editor to use.
fn load_embedded_fonts(cx: &App) {
    let asset_source = cx.asset_source();
    let Some(font_paths) = asset_source.list("fonts").log_err() else {
        return;
    };
    let mut embedded_fonts = Vec::new();
    for font_path in &font_paths {
        if !font_path.ends_with(".ttf") {
            continue;
        }
        if let Some(Some(font_bytes)) = asset_source.load(font_path).log_err() {
            embedded_fonts.push(font_bytes);
        }
    }
    cx.text_system().add_fonts(embedded_fonts).log_err();
}

fn build_window_options(_display: Option<uuid::Uuid>, _cx: &mut App) -> WindowOptions {
    WindowOptions {
        focus: true,
        show: true,
        app_id: Some("code-reader".to_owned()),
        titlebar: Some(TitlebarOptions {
            title: Some("Code Reader".into()),
            appears_transparent: true,
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn main() {
    // Capturing a worktree's shell environment re-runs this binary as
    // `<exe> --printenv` inside the directory (see `util::shell_env`). Handle it
    // before any app setup and exit; otherwise `--printenv` is mistaken for a
    // path and a stray window opens for it.
    if std::env::args().any(|arg| arg == "--printenv") {
        util::shell_env::print_env();
        return;
    }

    zlog::init();
    zlog::init_output_stderr();

    // Only open a project when a path is given on the command line. We do not
    // fall back to the process's working directory, so launching the reader with
    // no argument opens an empty window instead of the current folder.
    let path_arg = std::env::args().nth(1);

    let app = gpui_platform::application().with_assets(Assets);
    let app_db = db::AppDatabase::new();
    let fs: Arc<dyn Fs> = Arc::new(RealFs::new(None, app.background_executor()));

    app.run(move |cx| {
        let abs_path = path_arg
            .as_ref()
            .map(|path| std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path)));

        // Build the session's key-value store before handing the database to the
        // global, so we don't depend on `AppDatabase` being cloneable.
        let kvp = db::kvp::KeyValueStore::from_app_db(&app_db);
        cx.set_global(app_db);

        // --- Core settings & platform services ---
        release_channel::init(
            AppVersion::load(env!("CARGO_PKG_VERSION"), None, None),
            cx,
        );
        gpui_tokio::init(cx);
        menu::init();
        zed_actions::init();
        settings::init(cx);
        load_embedded_fonts(cx);
        // Reader-appropriate setting overrides:
        // - `trust_all_worktrees`: a read-only reader needs language servers to
        //   run on whatever folder it is pointed at, so skip the "Restricted
        //   Mode" trust prompt that otherwise blocks LSP.
        // - `restore_on_startup: none`: open only the folder given on the command
        //   line, instead of reopening the previous session's windows.
        // - the project tree and outline are combined into a single left-dock
        //   container (`NavPanel`) shown side by side, so their individual `dock`
        //   settings no longer apply; only the in-editor concerns remain here.
        // - `diagnostics_max_severity: off` / `project_panel.show_diagnostics: off`:
        //   suppress the diagnostic squiggles in the editor and the error-colored
        //   filenames in the project panel, which are noise for a code reader.
        const READER_SETTINGS: &str = r#"{
            "buffer_font_family": "Berkeley Mono",
            "disable_ai": true,
            "diagnostics_max_severity": "off",
            "session": { "trust_all_worktrees": true },
            "restore_on_startup": "none",
            "project_panel": { "show_diagnostics": "off" }
        }"#;
        SettingsStore::update_global(cx, |store, cx| {
            store.set_user_settings(READER_SETTINGS, cx).result().log_err();
        });
        project::trusted_worktrees::init(Default::default(), cx);

        // --- HTTP client (needed for language-server downloads) ---
        let user_agent = format!(
            "CodeReader/{} ({}; {})",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
        );
        let http = {
            let _guard = gpui_tokio::Tokio::handle(cx).enter();
            Arc::new(
                ReqwestClient::user_agent(&user_agent).expect("failed to construct HTTP client"),
            )
        };
        cx.set_http_client(http.clone());
        <dyn Fs>::set_global(fs.clone(), cx);

        // --- Languages + node runtime (auto-downloads language servers) ---
        let mut languages = LanguageRegistry::new(cx.background_executor().clone());
        languages.set_language_server_download_dir(paths::languages_dir().clone());
        let languages = Arc::new(languages);

        let node_options = watch::Receiver::constant(Some(NodeBinaryOptions {
            allow_path_lookup: true,
            allow_binary_download: true,
            use_paths: None,
        }));
        let node_runtime = NodeRuntime::new(http.clone(), None, node_options);
        languages::init(languages.clone(), fs.clone(), node_runtime.clone(), cx);

        // --- Client (offline: never authenticates or connects) + project ---
        let client = Client::production(cx);
        Client::set_global(client.clone(), cx);
        project::Project::init(&client, cx);
        client::init(&client, cx);

        // --- Themes ---
        theme_settings::init(theme::LoadThemes::All(Box::new(Assets)), cx);

        // Resolve the active theme's syntax colors into the loaded grammars'
        // highlight maps, and keep them in sync when the theme changes. Without
        // this the editor has no color for any highlight capture and renders
        // every token in the default foreground color (no syntax highlighting).
        languages.set_theme(cx.theme().clone());
        cx.observe_global::<GlobalTheme>({
            let languages = languages.clone();
            move |cx| languages.set_theme(cx.theme().clone())
        })
        .detach();

        // --- Stores + session for the workspace ---
        let user_store = cx.new(|cx| UserStore::new(client.clone(), cx));
        let workspace_store = cx.new(|cx| WorkspaceStore::new(client.clone(), cx));
        let session = block_on(Session::new(uuid::Uuid::new_v4().to_string(), kvp));
        let app_session = cx.new(|cx| AppSession::new(session, cx));

        let app_state = Arc::new(AppState {
            languages: languages.clone(),
            client: client.clone(),
            user_store,
            workspace_store,
            fs: fs.clone(),
            build_window_options,
            node_runtime,
            session: app_session,
        });
        AppState::set_global(app_state.clone(), cx);

        // --- Feature crates we keep (each `init` also registers settings/actions) ---
        editor::init(cx);
        workspace::init(app_state.clone(), cx);
        project_panel::init(cx);
        outline_panel::init(cx);
        outline::init(cx);
        project_symbols::init(cx);
        file_finder::init(cx);
        go_to_line::init(cx);
        search::init(cx);
        command_palette::init(cx);

        // --- Our read-only shell ---
        code_reader::init(cx);
        code_reader::load_keymap(cx);
        code_reader::initialize_workspace(app_state.clone(), cx);

        // --- Open the requested folder, or an empty window when none was given ---
        let open_task = match abs_path {
            Some(abs_path) => {
                log::info!("opening {abs_path:?}");
                let task = workspace::open_paths(&[abs_path], app_state, OpenOptions::default(), cx);
                cx.spawn(async move |_cx| task.await.map(|_| ()))
            }
            None => {
                log::info!("no path given; opening an empty window");
                workspace::open_new(OpenOptions::default(), app_state, cx, |_, _, _| {})
            }
        };
        cx.spawn(async move |_cx| {
            if let Err(error) = open_task.await {
                log::error!("failed to open project: {error:#}");
            }
        })
        .detach();
    });
}
