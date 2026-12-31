use serde_json::{Value, json};

use crate::app::{App, NODE_VERSION, VERSION, version_parts};
use crate::web::{self, Request, Response};

fn enabled_names(section: &Value, enabled: impl Fn(&Value) -> bool) -> Vec<String> {
    section
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, value)| enabled(value))
        .map(|(name, _)| name.clone())
        .collect()
}

pub async fn handle(app: &App, request: &Request) -> Response {
    let sources = app.enabled_sources();
    let filters = enabled_names(app.setting("playback.filters.enabled"), |flag| flag == &Value::Bool(true));
    let info = json!({
        "version": version_parts(),
        "buildTime": app.git.commit_time,
        "git": {"branch": app.git.branch, "commit": app.git.commit, "commitTime": app.git.commit_time},
        "node": NODE_VERSION,
        "voice": {"name": "rustlink", "version": VERSION},
        "isRustlink": true,
        "sourceManagers": sources,
        "filters": filters,
        "plugins": app.plugins.list()
    });
    web::json(request, 200, &info).await
}
