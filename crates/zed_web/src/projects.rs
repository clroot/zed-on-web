//! Which project this page shows, and which ones were opened before.

/// How many projects the browser remembers.
const MAXIMUM_RECENT_PROJECTS: usize = 20;

/// What the text in the project picker asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathQuery {
    /// The directory to list, or `None` for the one that browsing starts in.
    pub directory: Option<String>,
    /// What the names in it have to contain.
    pub filter: String,
}

impl PathQuery {
    /// Relative paths start in `start_directory`.
    pub fn parse(query: &str, start_directory: Option<&str>) -> Self {
        let query = query.trim_start();
        if query == "~" {
            return Self {
                directory: Some("~/".into()),
                filter: String::new(),
            };
        }
        let Some((directory, filter)) = query.rsplit_once('/') else {
            return Self {
                directory: None,
                filter: query.into(),
            };
        };
        let directory = match start_directory {
            Some(start_directory)
                if !directory.is_empty() && !directory.starts_with(['/', '~']) =>
            {
                format!("{}{directory}/", with_trailing_separator(start_directory))
            }
            _ => format!("{directory}/"),
        };
        Self {
            directory: Some(directory),
            filter: filter.into(),
        }
    }
}

pub fn with_trailing_separator(path: &str) -> String {
    if path.ends_with('/') {
        path.to_string()
    } else {
        format!("{path}/")
    }
}

/// The last part of the path, or all of it if there are no parts.
pub fn project_name(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(path)
}

pub fn is_inside(path: &str, directory: &str) -> bool {
    path == directory || path.starts_with(&with_trailing_separator(directory))
}

/// The directories that lead to `path`, each with its name. Those above `root` are left out.
pub fn breadcrumbs(path: &str, root: Option<&str>) -> Vec<(String, String)> {
    let root = root.filter(|root| is_inside(path, root)).unwrap_or("/");
    let mut directory = root.to_string();
    let mut breadcrumbs = vec![(root.to_string(), directory.clone())];
    let rest = path.strip_prefix(root).unwrap_or_default();
    for name in rest.split('/').filter(|name| !name.is_empty()) {
        directory = format!("{}{name}", with_trailing_separator(&directory));
        breadcrumbs.push((name.to_string(), directory.clone()));
    }
    breadcrumbs
}

/// Returns the indices of the names that contain `filter`, those that start with it first.
pub fn matching_indices<'a>(names: impl Iterator<Item = &'a str>, filter: &str) -> Vec<usize> {
    let filter = filter.to_lowercase();
    let mut matches = names
        .enumerate()
        .filter_map(|(index, name)| {
            let position = name.to_lowercase().find(&filter)?;
            Some((position > 0, index))
        })
        .collect::<Vec<_>>();
    matches.sort();
    matches.into_iter().map(|(_, index)| index).collect()
}

/// Puts the project in front of the others.
pub fn add_recent_project(projects: &mut Vec<String>, path: &str) {
    projects.retain(|project| project != path);
    projects.insert(0, path.to_string());
    projects.truncate(MAXIMUM_RECENT_PROJECTS);
}

#[cfg(target_family = "wasm")]
pub use page::*;

#[cfg(target_family = "wasm")]
mod page {
    use anyhow::{Context as _, Result, anyhow, ensure};
    use gpui::{App, AsyncWindowContext, Global, WeakEntity};
    use serde::Deserialize;
    use util::ResultExt as _;
    use workspace::{CloseIntent, Workspace};

    use crate::{
        browser,
        configuration::{Configuration, fetch_json},
    };

    const RECENT_PROJECTS_KEY: &str = "zed_web_recent_projects";
    const FOLDER_PARAMETER: &str = "folder";

    /// A directory on the server, as described by `/api/fs/list`.
    #[derive(Clone, Deserialize)]
    pub struct DirectoryListing {
        pub path: String,
        pub parent: Option<String>,
        pub root_dir: Option<String>,
        pub entries: Vec<DirectoryEntry>,
    }

    #[derive(Clone, Deserialize)]
    pub struct DirectoryEntry {
        pub name: String,
        pub path: String,
        pub is_git_repo: bool,
    }

    pub async fn list_directory(
        path: Option<&str>,
        include_hidden: bool,
    ) -> Result<DirectoryListing> {
        let mut url = format!("/api/fs/list?include_hidden={include_hidden}");
        if let Some(path) = path {
            url.push_str("&path=");
            url.push_str(&encode(path));
        }
        fetch_json(&url).await
    }

    fn encode(value: &str) -> String {
        js_sys::encode_uri_component(value).into()
    }

    /// The project that this page shows, if any.
    struct CurrentProject(Option<String>);

    impl Global for CurrentProject {}

    pub fn current_project(cx: &App) -> Option<&str> {
        cx.try_global::<CurrentProject>()?.0.as_deref()
    }

    /// Remembers the project, and makes the address lead to it.
    pub fn set_current_project(path: Option<String>, cx: &mut App) {
        if let Some(path) = &path {
            let mut projects = recent_projects(cx);
            super::add_recent_project(&mut projects, path);
            if let Some(projects) = serde_json::to_string(&projects).log_err() {
                browser::write_preference(RECENT_PROJECTS_KEY, projects, cx);
            }
            show_in_address_bar(path).log_err();
        }
        cx.set_global(CurrentProject(path));
    }

    /// The most recent one comes first. Other tabs add to these as well.
    pub fn recent_projects(cx: &App) -> Vec<String> {
        browser::read_preference(RECENT_PROJECTS_KEY, cx)
            .and_then(|projects| serde_json::from_str(&projects).log_err())
            .unwrap_or_default()
    }

    /// Finds out what to open when the page has loaded. Also returns what is wrong with the
    /// project in the address, if it can't be opened.
    pub async fn initial_project(
        configuration: &Configuration,
    ) -> (Option<String>, Option<anyhow::Error>) {
        let default = configuration.workspace_path.clone();
        match requested_folder() {
            Ok(Some(folder)) => match list_directory(Some(&folder), false).await {
                // Unlike the folder, this has no links or `~` in it.
                Ok(listing) => (Some(listing.path), None),
                Err(error) => {
                    let error = error.context(format!("Could not open {folder}"));
                    (default, Some(error))
                }
            },
            Ok(None) => (default, None),
            Err(error) => (default, Some(error)),
        }
    }

    fn requested_folder() -> Result<Option<String>> {
        let query = window()?.location().search().map_err(describe_error)?;
        let parameters = web_sys::UrlSearchParams::new_with_str(&query).map_err(describe_error)?;
        Ok(parameters
            .get(FOLDER_PARAMETER)
            .filter(|folder| !folder.is_empty()))
    }

    fn project_url(path: &str) -> String {
        // Slashes don't have to be encoded in a query, and the address is easier to read this way.
        format!("/?{FOLDER_PARAMETER}={}", encode(path).replace("%2F", "/"))
    }

    fn show_in_address_bar(path: &str) -> Result<()> {
        window()?
            .history()
            .and_then(|history| {
                history.replace_state_with_url(
                    &wasm_bindgen::JsValue::NULL,
                    "",
                    Some(&project_url(path)),
                )
            })
            .map_err(describe_error)
    }

    pub fn open_in_new_tab(path: &str) -> Result<()> {
        browser::open_tab(&project_url(path))
    }

    /// Loads the page again with another project, unless the user wants to keep unsaved changes.
    pub async fn open_in_this_tab(
        path: &str,
        workspace: &WeakEntity<Workspace>,
        cx: &mut AsyncWindowContext,
    ) -> Result<()> {
        if cx.update(|_, cx| current_project(cx) == Some(path))? {
            return Ok(());
        }
        let is_ready = workspace
            .update_in(cx, |workspace, window, cx| {
                // The workspace doesn't ask about changes that it can't save.
                ensure!(
                    !workspace.project().read(cx).is_disconnected(cx)
                        || !workspace.items(cx).any(|item| item.is_dirty(cx)),
                    "There are unsaved changes. Reconnect first, or open the project in a new tab"
                );
                Ok(workspace.prepare_to_close(CloseIntent::ReplaceWindow, window, cx))
            })??
            .await?;
        if is_ready {
            window()?
                .location()
                .assign(&project_url(path))
                .map_err(describe_error)?;
        }
        Ok(())
    }

    fn window() -> Result<web_sys::Window> {
        web_sys::window().context("no browser window is available")
    }

    fn describe_error(error: wasm_bindgen::JsValue) -> anyhow::Error {
        anyhow!("{error:?}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(directory: Option<&str>, filter: &str) -> PathQuery {
        PathQuery {
            directory: directory.map(str::to_string),
            filter: filter.into(),
        }
    }

    #[test]
    fn test_path_queries() {
        for (text, expected) in [
            ("", query(None, "")),
            ("zed", query(None, "zed")),
            ("/", query(Some("/"), "")),
            ("/Us", query(Some("/"), "Us")),
            ("/Users/me/", query(Some("/Users/me/"), "")),
            ("/Users/me/한글", query(Some("/Users/me/"), "한글")),
            ("~", query(Some("~/"), "")),
            ("~/work", query(Some("~/"), "work")),
            ("work/zed", query(Some("/home/me/work/"), "zed")),
        ] {
            assert_eq!(PathQuery::parse(text, Some("/home/me")), expected, "{text}");
        }
    }

    #[test]
    fn test_names_and_breadcrumbs() {
        assert_eq!(project_name("/Users/me/zed"), "zed");
        assert_eq!(project_name("/"), "/");
        assert!(is_inside("/a/b", "/a"));
        assert!(is_inside("/a", "/a"));
        assert!(is_inside("/a", "/"));
        assert!(!is_inside("/ab", "/a"));

        let paths = |path, root| {
            breadcrumbs(path, root)
                .into_iter()
                .map(|(name, path)| format!("{name}={path}"))
                .collect::<Vec<_>>()
        };
        assert_eq!(paths("/a/b", None), ["/=/", "a=/a", "b=/a/b"]);
        assert_eq!(paths("/", None), ["/=/"]);
        assert_eq!(paths("/a/b/c", Some("/a/b")), ["/a/b=/a/b", "c=/a/b/c"]);
    }

    #[test]
    fn test_matches_that_start_with_the_filter_come_first() {
        let names = ["my-zed", "Zed", "other", "zed-web"];
        assert_eq!(matching_indices(names.into_iter(), "ZED"), [1, 3, 0]);
        assert_eq!(matching_indices(names.into_iter(), ""), [0, 1, 2, 3]);
    }

    #[test]
    fn test_recent_projects_are_unique_and_limited() {
        let mut projects = Vec::new();
        for index in 0..30 {
            add_recent_project(&mut projects, &format!("/{index}"));
        }
        add_recent_project(&mut projects, "/15");
        assert_eq!(projects.len(), MAXIMUM_RECENT_PROJECTS);
        assert_eq!(projects[..3], ["/15", "/29", "/28"]);
        assert_eq!(
            projects.iter().filter(|project| *project == "/15").count(),
            1
        );
    }
}
